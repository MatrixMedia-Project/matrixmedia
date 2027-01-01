//! Keeping MatrixMedia out of a reported channel, and closing one: what ends, what goes on, and what
//! the moderator is told. Through the real routes and a real Postgres (`just test-db`), with a stub
//! homeserver that closes channels as Synapse 1.163.0 was measured to.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;
#[path = "support/stub_sfu.rs"]
mod stub_sfu;
#[path = "support/stub_stripe_api.rs"]
mod stub_stripe_api;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use api_server::{ApiServer, start_custom, user};
use axum::http::StatusCode;
use mm_api::account_notices::SubscriberNotifier;
use mm_fleet::credit_notices::CreditNotifier;
use serde_json::{Value, json};
use stub_homeserver::chat::{File, Message, Room};
use stub_stripe_api::StubStripeApi;
use uuid::Uuid;

/// Keeps what the bot was asked to say.
#[derive(Default)]
struct Bot {
    said: Mutex<Vec<(String, String)>>,
    /// Nobody can be reached.
    away: AtomicBool,
}

#[async_trait::async_trait]
impl CreditNotifier for Bot {
    async fn send(&self, who: &str, text: &str) -> Result<(), String> {
        if self.away.load(Ordering::Relaxed) {
            return Err("not now".into());
        }
        self.said.lock().unwrap().push((who.into(), text.into()));
        Ok(())
    }
}

impl Bot {
    fn told(&self, who: &str) -> Vec<String> {
        self.said.lock().unwrap().iter().filter(|(to, _)| to == who).map(|(_, text)| text.clone()).collect()
    }
}

async fn server() -> Option<(ApiServer, Arc<Bot>)> {
    server_with("hs", None).await
}

/// `name`: of the Matrix server. The list for the search is one for all servers of a name, and the tests
/// share a database.
async fn server_with(name: &str, stripe: Option<&StubStripeApi>) -> Option<(ApiServer, Arc<Bot>)> {
    let client = stripe.map(|s| stripe::Client::from_url(s.base().as_str(), "sk_test_stub"));
    let registry = stripe.map(|s| {
        let mut registry = mm_payment::PaymentProviderRegistry::new();
        let to_stub = mm_payment::stripe::StripeProvider::with_api_base(s.base().as_str(), "sk_test_stub", "whsec");
        registry.register(Arc::new(to_stub));
        Arc::new(registry)
    });
    let bot = Arc::new(Bot::default());
    let notifier = SubscriberNotifier::new(bot.clone());
    let s = start_custom(
        |config| {
            config.matrix.server_name = name.into();
            config.matrix.bot_localpart = "bot".into();
            config.matrix.as_token = "as".into();
            config.matrix.alert_matrix_room = Some("!alerts:hs".into());
        },
        |state| {
            state.sfu = Box::new(stub_sfu::StubSfu);
            state.subscriber_notifier = Some(notifier);
            state.stripe_client = client;
            state.payment_registry = registry.or(state.payment_registry.take());
        },
    )
    .await?;
    s.homeserver.open_chat(s.state.hs_client.bot_user_id());
    Some((s, bot))
}

macro_rules! server_or_skip {
    () => {{
        let Some(server) = server().await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        server
    }};
}

/// A public channel with `people` of this server and one of another.
struct Channel {
    id: String,
    row: i64,
    host: String,
    report: String,
}

async fn channel(s: &ApiServer, name: &str) -> Channel {
    let (id, row) = s.room().await;
    let host = user("host");
    let room = Room {
        version: "12".into(),
        bot_level: Some(100),
        name: Some(name.into()),
        here: vec![host.clone(), user("member")],
        elsewhere: vec!["@far:elsewhere.example".into()],
        addresses: vec![format!("#{}:hs", id.trim_start_matches('!').trim_end_matches(":hs"))],
        public: true,
        ..Room::default()
    };
    s.homeserver.with_chat(|c| c.rooms.insert(id.clone(), room));
    s.joins(&host, &[id.as_str()]);
    let report = report(s, &id).await;
    Channel { id, row, host, report }
}

async fn report(s: &ApiServer, room: &str) -> String {
    let report = mm_db::moderation_db::NewReport {
        source: "matrix",
        target_type: "room",
        target_id: room,
        room_id: Some(room),
        reported_user_id: None,
        reporter_id: Some("@reporter:hs"),
        reason: "Spam",
        details: None,
        in_synapse: None,
    };
    mm_db::moderation_db::insert_report(&s.pool, &report).await.unwrap().unwrap().to_string()
}

async fn act(s: &ApiServer, action: &str, c: &Channel) -> (StatusCode, Value) {
    let body = json!({
        "action_type": action, "target_type": "room", "target_id": c.id, "report_id": c.report,
        "reason": "a test",
    });
    s.admin_post("/moderation/actions", body).await
}

async fn fine(s: &ApiServer, action: &str, c: &Channel) -> Value {
    let (status, body) = act(s, action, c).await;
    assert_eq!(status, StatusCode::OK, "{action}: {body}");
    body
}

/// What the page shows.
async fn page(s: &ApiServer, c: &Channel) -> Value {
    let (status, body) = s.admin_get(&format!("/moderation/reports/{}/content", c.report)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The report as it stands now, and what was done about it, the newest first.
async fn outcome(s: &ApiServer, c: &Channel) -> (String, Vec<Value>) {
    let (_, body) = s.admin_get(&format!("/moderation/reports/{}", c.report)).await;
    let status = body["report"]["status"].as_str().unwrap().to_owned();
    (status, body["actions"].as_array().unwrap().clone())
}

async fn go_live(s: &ApiServer, c: &Channel) -> (StatusCode, Value) {
    let start = json!({ "room_id": c.id, "media_type": "video", "title": "Here I am" });
    s.call("POST", "/streams", Some(&c.host), Some(start)).await
}

/// Can its own host see it?
async fn is_shown(s: &ApiServer, c: &Channel, recording: &str) -> bool {
    let (status, body) = s.call("GET", &format!("/recordings/{recording}"), Some(&c.host), None).await;
    assert!(matches!(status, StatusCode::OK | StatusCode::NOT_FOUND), "{status} {body}");
    let shown = status == StatusCode::OK;
    let list = s.state.db.list_room_recordings(c.row, 50, None, None).await.unwrap();
    assert_eq!(list.iter().any(|r| r.id == recording), shown, "the list says the same");
    shown
}

/// The job looks at all channels, and the tests share a database. One test at a time that has it run, or
/// leaves it something to do, or is half through with closing a channel.
static JOB: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// As if the channel had been blocked some minutes ago.
async fn minutes_pass(s: &ApiServer, c: &Channel) {
    sqlx::query("UPDATE mm_blocked_channels SET blocked_at = now() - interval '3 minutes' WHERE room_id = $1")
        .bind(&c.id)
        .execute(&s.pool)
        .await
        .unwrap();
}

const BLOCKED: &str = "This channel was blocked by the operators of this server";

async fn status_of(s: &ApiServer, stream: &str) -> String {
    sqlx::query_scalar("SELECT status FROM mm_streams WHERE id = $1")
        .bind(stream)
        .fetch_one(&s.pool)
        .await
        .unwrap()
}

// ---- What the page shows -----------------------------------------------------

#[tokio::test]
async fn the_page_shows_which_channel_was_reported() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    let stream = s.stream(c.row, &c.host, None).await;
    s.recording(&stream, None).await;
    s.subscribe(&user("fan"), &c.host, &c.id, 1).await;
    let shown = page(&s, &c).await;
    assert_eq!((&shown["state"], &shown["name"]), (&json!("open"), &json!("Cats")), "{shown}");
    assert_eq!((&shown["people"], &shown["people_here"]), (&json!(3), &json!(2)));
    assert_eq!((&shown["broadcasts"], &shown["recordings"]), (&json!(1), &json!(1)));
    assert_eq!((&shown["subscribers"], &shown["public"]), (&json!(1), &json!(true)));
    assert_eq!((&shown["can_act"], &shown["why_not"]), (&json!(true), &Value::Null));
}

// ---- Blocking ------------------------------------------------------------------

#[tokio::test]
async fn in_a_blocked_channel_nothing_is_broadcast_and_nothing_is_shown() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    let stream = s.stream(c.row, &c.host, None).await;
    let recording = s.recording(&stream, None).await;
    let other = s.stream(s.room().await.1, &c.host, None).await;

    fine(&s, "block_channel", &c).await;
    assert_eq!(status_of(&s, &stream.id).await, "ended");
    assert_eq!(status_of(&s, &other.id).await, "active", "the same person in another channel");
    assert!(!is_shown(&s, &c, &recording.id).await);
    let (status, body) = go_live(&s, &c).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["message"], BLOCKED);
    // OBS: a key that broadcasts into it.
    for (method, path) in [
        ("PUT", "/creator/me/ingest-key/default-room"),
        ("POST", "/creator/me/ingest-key"),
        ("POST", "/creator/me/ingest-key/rotate"),
        ("POST", "/creator/me/keys"),
    ] {
        let key = json!({ "default_room_id": c.id, "label": "OBS", "scopes": ["ingest.publish"] });
        let key = if path.ends_with("keys") { key } else { json!({ "default_room_id": c.id }) };
        let (_, body) = s.call(method, path, Some(&c.host), Some(key)).await;
        assert_eq!(body["message"], BLOCKED, "{method} {path}: {body}");
    }

    assert_eq!(page(&s, &c).await["state"], "blocked");
    let (state, done) = outcome(&s, &c).await;
    assert_eq!((state.as_str(), done.len()), ("actioned", 1));
    assert_eq!(done[0]["metadata"]["ended_streams"], json!([stream.id]), "{done:?}");
    s.homeserver.with_chat(|chat| assert_eq!(chat.rooms[&c.id].here.len(), 2, "people can go on writing"));
}

/// The block hides them, and nothing else is changed about them: what was hidden for another reason,
/// before or meanwhile, stays hidden.
#[tokio::test]
async fn unblocking_shows_again_what_was_not_hidden_otherwise() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    let mut recordings = Vec::new();
    for _ in 0..3 {
        let stream = s.stream(c.row, &c.host, None).await;
        recordings.push(s.recording(&stream, None).await.id);
        sqlx::query("UPDATE mm_streams SET status = 'ended' WHERE id = $1")
            .bind(&stream.id)
            .execute(&s.pool)
            .await
            .unwrap();
    }
    let hide = |id: &str| {
        sqlx::query("UPDATE mm_recordings SET hidden = true WHERE id = $1").bind(id.to_owned()).execute(&s.pool)
    };
    hide(&recordings[0]).await.unwrap();
    fine(&s, "block_channel", &c).await;
    hide(&recordings[1]).await.unwrap();
    for recording in &recordings {
        assert!(!is_shown(&s, &c, recording).await);
    }

    fine(&s, "unblock_channel", &c).await;
    assert!(!is_shown(&s, &c, &recordings[0]).await, "hidden before");
    assert!(!is_shown(&s, &c, &recordings[1]).await, "hidden since");
    assert!(is_shown(&s, &c, &recordings[2]).await);
    assert_eq!(page(&s, &c).await["state"], "open");
    let (status, body) = go_live(&s, &c).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(act(&s, "unblock_channel", &c).await.0, StatusCode::BAD_REQUEST);
}

/// Somebody's account is closed while the channel is blocked, and opened again: that shows their
/// recordings, but not those in here.
#[tokio::test]
async fn nothing_else_shows_a_recording_of_a_blocked_channel() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    let recording = s.recording(&s.stream(c.row, &c.host, None).await, None).await.id;
    fine(&s, "block_channel", &c).await;
    sqlx::query("UPDATE mm_recordings SET hidden = false, hidden_at = NULL WHERE id = $1")
        .bind(&recording)
        .execute(&s.pool)
        .await
        .unwrap();
    assert!(!is_shown(&s, &c, &recording).await);
}

#[tokio::test]
async fn unblocking_does_not_deal_with_a_report() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    fine(&s, "block_channel", &c).await;
    let c = Channel { report: report(&s, &c.id).await, ..c };
    fine(&s, "unblock_channel", &c).await;
    assert_eq!(outcome(&s, &c).await.0, "open");
}

#[tokio::test]
async fn a_channel_is_blocked_also_when_synapse_does_not_answer() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    s.homeserver.with_chat(|chat| chat.broken = Some("rooms/".into()));
    let shown = page(&s, &c).await;
    assert_eq!((&shown["state"], &shown["can_act"]), (&json!("open"), &json!(true)), "{shown}");
    assert!(shown["silent"].is_string() && shown["people"].is_null(), "{shown}");
    fine(&s, "block_channel", &c).await;
    assert_eq!(page(&s, &c).await["state"], "blocked");
    s.homeserver.with_chat(|chat| chat.broken = None);
    assert_eq!(go_live(&s, &c).await.0, StatusCode::UNAUTHORIZED);
}

/// It hangs, which is worse than an error.
#[tokio::test]
async fn a_synapse_that_hangs_does_not_keep_an_operator_from_blocking() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    let _never = s.homeserver.hold(&format!("/admin/v1/rooms/{}", c.id));
    let both = async {
        assert!(page(&s, &c).await["silent"].is_string());
        fine(&s, "block_channel", &c).await;
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), both).await.expect("within seconds");
    assert_eq!(go_live(&s, &c).await.0, StatusCode::UNAUTHORIZED);
}

/// What began in the moment of the block, or could not be ended then, ends some minutes later.
#[tokio::test]
async fn what_still_runs_in_a_blocked_channel_is_ended_later() {
    let _alone = JOB.lock().await;
    let (s, bot) = server_or_skip!();
    let (c, open) = (channel(&s, "Cats").await, channel(&s, "Dogs").await);
    let (late, of_open) = (user("late"), user("of-open"));
    fine(&s, "block_channel", &c).await;
    let stream = s.stream(c.row, &c.host, None).await;
    s.subscribe(&late, &c.host, &c.id, 1).await;
    s.subscribe(&of_open, &open.host, &open.id, 1).await;
    let elsewhere = s.stream(open.row, &open.host, None).await;

    let (_, body) = s.call("POST", &format!("/streams/{}/resume", stream.id), Some(&c.host), None).await;
    assert_eq!(body["message"], BLOCKED, "its host does not get back into it: {body}");
    assert_eq!(page(&s, &c).await["renewing"], 1);

    mm_api::channels::keep_blocked(&s.state).await;
    assert!(renews(&s, &late).await, "the block itself is perhaps still at it");
    minutes_pass(&s, &c).await;
    for _ in 0..2 {
        mm_api::channels::keep_blocked(&s.state).await;
    }
    assert_eq!(status_of(&s, &stream.id).await, "ended");
    assert!(!renews(&s, &late).await);
    assert_eq!(bot.told(&late).len(), 1);
    assert!(renews(&s, &of_open).await && status_of(&s, &elsewhere.id).await == "active");
    assert_eq!(page(&s, &c).await["renewing"], 0);
    let (_, done) = outcome(&s, &c).await;
    assert_eq!(done.len(), 2, "the operator finds it on the report, once: {done:?}");
    let by_itself = done.iter().find(|a| a["operator_id"] == "mm-core").unwrap();
    assert_eq!(by_itself["metadata"]["ended_streams"], json!([stream.id]));
}

/// The channel is closed because of what was broadcast there: an operator has to be able to delete it.
#[tokio::test]
async fn an_operator_can_delete_a_recording_of_a_blocked_channel() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    let mut recordings = Vec::new();
    for _ in 0..2 {
        recordings.push(s.recording(&s.stream(c.row, &c.host, None).await, None).await.id);
    }
    fine(&s, "block_channel", &c).await;
    let (status, body) = s.admin_delete(&format!("/recordings/{}", recordings[0])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let on_the_report = json!({
        "action_type": "delete_recording", "target_type": "recording", "target_id": recordings[1], "reason": "x",
    });
    let (status, body) = s.admin_post("/moderation/actions", on_the_report).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for recording in &recordings {
        let status: String = sqlx::query_scalar("SELECT status FROM mm_recordings WHERE id = $1")
            .bind(recording)
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(status, "deleted");
    }
}

/// The homeserver is asked several things before a broadcast is there to be ended.
#[tokio::test]
async fn a_broadcast_that_is_just_starting_does_not_slip_through() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    // After the first question whether the channel is blocked, and before the broadcast is there.
    let go_on = s.homeserver.hold("m.room.member");
    let block = async {
        while !s.homeserver.recorded().iter().any(|r| r.path.contains("m.room.member")) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let answer = act(&s, "block_channel", &c).await.0;
        go_on.send(true).unwrap();
        answer
    };
    let both = async { tokio::join!(go_live(&s, &c), block) };
    let (started, blocked) =
        tokio::time::timeout(std::time::Duration::from_secs(20), both).await.expect("no waiting for ever");
    assert_eq!(blocked, StatusCode::OK);
    assert_eq!(started.1["message"], BLOCKED, "{started:?}");
    let live: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_streams WHERE room_id = $1 AND status = 'active'")
        .bind(c.row)
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert_eq!(live, 0);
}

// ---- Feed and search ---------------------------------------------------------------

#[tokio::test]
async fn its_cards_leave_the_feed_also_the_copies_for_followers() {
    let (s, _) = server_or_skip!();
    let (c, fan) = (channel(&s, "Cats").await, user("fan"));
    let stream = s.stream(c.row, &c.host, None).await;
    let elsewhere = s.stream(s.room().await.1, &c.host, None).await;
    let card = |room: &str, payload: Value| {
        let event = format!("${}", Uuid::new_v4().simple());
        sqlx::query(
            "INSERT INTO mm_feed_items (id, user_id, room_id, event_id, kind, ts, origin, payload)
             VALUES (decode(md5($1), 'hex'), $2, $3, $1, 'broadcast.started', 1790000000000, 'hs', $4)",
        )
        .bind(event)
        .bind(fan.clone())
        .bind(room.to_owned())
        .bind(payload)
        .execute(&s.pool)
    };
    let of = |stream: &str| json!({ "stream_id": stream, "host": c.host });
    card(&c.id, of(&stream.id)).await.unwrap();
    card(&c.id, json!({ "text": "A post, of no broadcast", "author": c.host })).await.unwrap();
    card("!followers-own-room:hs", of(&stream.id)).await.unwrap();
    card("!another:hs", of(&elsewhere.id)).await.unwrap();
    s.joins(&fan, &[c.id.as_str(), "!another:hs", "!followers-own-room:hs"]);
    let cards = async || {
        let page = mm_db::feed_db::get_feed_items(&s.pool, &fan, None, 50, &[], None, &[]).await.unwrap();
        page.items.len()
    };
    assert_eq!(cards().await, 4);
    fine(&s, "block_channel", &c).await;
    assert_eq!(cards().await, 1, "only the one from another channel");
    fine(&s, "unblock_channel", &c).await;
    assert_eq!(cards().await, 4);
}

/// The channel and what is in it, in the list for the search and after the list was made anew, as happens
/// every day.
#[tokio::test]
async fn it_leaves_the_search_and_comes_back_only_when_it_is_unblocked() {
    let here = format!("h{}.example", Uuid::new_v4().simple());
    let Some((s, _)) = server_with(&here, None).await else { return };
    let (c, other) = (channel(&s, "Cats").await, channel(&s, "Dogs").await);
    let mut ids = Vec::new();
    for channel in [&c, &other] {
        let stream = s.stream(channel.row, &channel.host, None).await;
        let recording = s.recording(&stream, None).await.id;
        sqlx::query("UPDATE mm_streams SET status = 'ended', discoverable = true WHERE id = $1")
            .bind(&stream.id)
            .execute(&s.pool)
            .await
            .unwrap();
        ids.push([channel.id.clone(), recording]);
    }
    let public = json!({ "chunk": [
        { "room_id": c.id, "name": "Cats", "join_rule": "public" },
        { "room_id": other.id, "name": "Dogs", "join_rule": "public" },
    ]});
    s.homeserver.answer_post("/publicRooms", StatusCode::OK, public);
    let anew = async || {
        let (status, body) = s.admin_post("/catalogue/backfill", json!({ "dry_run": false })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };
    let listed = async || {
        let all: Vec<String> = sqlx::query_scalar("SELECT resource_id FROM mm_public_catalogue WHERE origin_server = $1")
            .bind(&here)
            .fetch_all(&s.pool)
            .await
            .unwrap();
        ids.iter().map(|of| of.iter().filter(|id| all.contains(id)).count()).collect::<Vec<_>>()
    };
    anew().await;
    assert_eq!(listed().await, [2, 2], "a channel and its recording, twice");
    fine(&s, "block_channel", &c).await;
    assert_eq!(listed().await, [0, 2]);
    anew().await;
    assert_eq!(listed().await, [0, 2], "not by itself");
    fine(&s, "unblock_channel", &c).await;
    assert_eq!(listed().await, [2, 2]);
}

// ---- Money --------------------------------------------------------------------------

async fn renews(s: &ApiServer, who: &str) -> bool {
    sqlx::query_scalar(
        "SELECT status = 'active' AND NOT cancel_at_period_end FROM mm_subscriptions WHERE subscriber_user_id = $1",
    )
    .bind(who)
    .fetch_one(&s.pool)
    .await
    .unwrap()
}

/// What a subscription is for says its tier, not the channel in which it was bought.
#[tokio::test]
async fn only_subscriptions_to_this_channel_stop_and_what_is_paid_stays() {
    let (s, bot) = server_or_skip!();
    let c = channel(&s, "Cats https://evil.example").await;
    let (fan, of_all, of_another) = (user("fan"), user("of-all"), user("of-another"));
    s.subscribe(&fan, &c.host, &c.id, 1).await;
    s.subscribe(&of_another, &c.host, &s.room().await.0, 1).await;
    // A tier for all channels of the creator, bought in this one.
    s.subscribe(&of_all, &c.host, &c.id, 2).await;
    sqlx::query("UPDATE mm_subscription_tiers SET room_id = NULL WHERE creator_user_id = $1 AND tier_level = 2")
        .bind(&c.host)
        .execute(&s.pool)
        .await
        .unwrap();

    fine(&s, "block_channel", &c).await;
    assert!(!renews(&s, &fan).await);
    assert!(renews(&s, &of_all).await && renews(&s, &of_another).await);
    let (status, ends): (String, Option<chrono::DateTime<chrono::Utc>>) = sqlx::query_as(
        "SELECT status, current_period_end FROM mm_subscriptions WHERE subscriber_user_id = $1",
    )
    .bind(&fan)
    .fetch_one(&s.pool)
    .await
    .unwrap();
    assert_eq!(status, "active", "the month that is paid goes on");
    let told = bot.told(&fan);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("the channel “Cats https evil example”"), "{told:?}");
    assert!(told[0].contains(&ends.unwrap().format("%Y-%m-%d").to_string()), "{told:?}");
    assert!(bot.told(&of_all).is_empty() && bot.told(&of_another).is_empty());
    assert_eq!(outcome(&s, &c).await.1[0]["metadata"]["stopped_subscriptions"], 1);

    // Nobody is told twice, and nobody starts it again.
    fine(&s, "close_channel", &c).await;
    assert_eq!(bot.told(&fan).len(), 1);
}

/// What is not paid ends at once, and the bot names no day that is not true.
#[tokio::test]
async fn what_costs_nothing_or_is_not_paid_ends_at_once() {
    let (s, bot) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    let (free, owes, unfinished) = (user("free"), user("owes"), user("unfinished"));
    for (who, set) in [
        (&free, "is_free = true"),
        (&owes, "status = 'past_due'"),
        (&unfinished, "status = 'incomplete'"),
    ] {
        s.subscribe(who, &c.host, &c.id, 1).await;
        sqlx::query(&format!("UPDATE mm_subscriptions SET {set} WHERE subscriber_user_id = $1"))
            .bind(who)
            .execute(&s.pool)
            .await
            .unwrap();
    }
    fine(&s, "block_channel", &c).await;
    for who in [&free, &owes, &unfinished] {
        let status: String = sqlx::query_scalar("SELECT status FROM mm_subscriptions WHERE subscriber_user_id = $1")
            .bind(who)
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(status, "cancelled", "{who}");
    }
    for who in [&free, &owes] {
        let told = bot.told(who);
        assert!(told.len() == 1 && told[0].contains("has ended.") && !told[0].contains("20"), "{told:?}");
    }
    assert!(bot.told(&unfinished).is_empty(), "it was no subscription yet");
}

/// A creator with a Stripe account who sells a tier for this channel only.
async fn sells(s: &ApiServer, c: &Channel) -> (String, Uuid) {
    let account = format!("acct_{}", Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO mm_creator_profiles (user_id, display_name, stripe_account_id, stripe_connect_mode, onboarding_complete)
         VALUES ($1, 'Ada', $2, 'direct', true)",
    )
    .bind(&c.host)
    .bind(&account)
    .execute(&s.pool)
    .await
    .unwrap();
    let tier = sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers (creator_user_id, room_id, tier_level, name, price_cents, currency)
         VALUES ($1, $2, 1, 'Gold', 500, 'usd') RETURNING id",
    )
    .bind(&c.host)
    .bind(&c.id)
    .fetch_one(&s.pool)
    .await
    .unwrap();
    (account, tier)
}

/// `who` pays for this channel, here and at Stripe. Returns its id there.
async fn pays(s: &ApiServer, stripe: &StubStripeApi, c: &Channel, tier: Uuid, account: &str, who: &str) -> String {
    let id = format!("sub_{}", Uuid::new_v4().simple());
    let ends = chrono::Utc::now() + chrono::Duration::days(20);
    stripe.put_subscription_in(Some(account), &id, "active", false, ends.timestamp(), "price_x");
    sqlx::query(
        "INSERT INTO mm_subscriptions (subscriber_user_id, creator_user_id, room_id, tier_id, status,
                                       current_period_end, stripe_subscription_id, stripe_account_id)
         VALUES ($1, $2, $3, $4, 'active', $5, $6, $7)",
    )
    .bind(who)
    .bind(&c.host)
    .bind(&c.id)
    .bind(tier)
    .bind(ends)
    .bind(&id)
    .bind(account)
    .execute(&s.pool)
    .await
    .unwrap();
    id
}

/// The creator has disconnected Stripe: nobody here can stop it there, and the subscriber has to know.
#[tokio::test]
async fn who_may_still_be_charged_is_told_so() {
    let stripe = StubStripeApi::start().await;
    let Some((s, bot)) = server_with("hs", Some(&stripe)).await else { return };
    let c = channel(&s, "Cats").await;
    let (account, tier) = sells(&s, &c).await;
    let fan = user("fan");
    pays(&s, &stripe, &c, tier, &account, &fan).await;
    // Somebody else has left the payment page. There is nothing of theirs at Stripe.
    let left = user("left");
    pays(&s, &stripe, &c, tier, &account, &left).await;
    sqlx::query("UPDATE mm_subscriptions SET status = 'incomplete', stripe_subscription_id = $2 WHERE subscriber_user_id = $1")
        .bind(&left)
        .bind(format!("cs_{}", Uuid::new_v4().simple()))
        .execute(&s.pool)
        .await
        .unwrap();
    stripe.lose_account(&account);
    let body = fine(&s, "block_channel", &c).await;
    assert!(body["note"].as_str().unwrap().starts_with("1 subscriptions ended here only"), "{body}");
    assert!(bot.told(&left).is_empty());
    let told = bot.told(&fan);
    assert!(told.len() == 1 && told[0].contains("Stripe may go on charging"), "{told:?}");
}

/// The money is at Stripe, and its word about that is still on the way. They get what they have paid for,
/// it does not renew, and they are told.
#[tokio::test]
async fn who_has_paid_in_this_moment_keeps_what_is_paid() {
    let _alone = JOB.lock().await;
    let stripe = StubStripeApi::start().await;
    let Some((s, bot)) = server_with("hs", Some(&stripe)).await else { return };
    let c = channel(&s, "Cats").await;
    let (account, tier) = sells(&s, &c).await;
    let fan = user("fan");
    let id = pays(&s, &stripe, &c, tier, &account, &fan).await;
    let page = format!("cs_{}", Uuid::new_v4().simple());
    stripe.put_checkout_session_in(Some(&account), &page, "complete", Some(&id));
    let row = async |set: &str, stripe_id: &str| {
        sqlx::query(&format!("UPDATE mm_subscriptions SET {set}, stripe_subscription_id = $2 WHERE subscriber_user_id = $1"))
            .bind(&fan)
            .bind(stripe_id)
            .execute(&s.pool)
            .await
            .unwrap();
    };
    row("status = 'incomplete'", &page).await;

    // Stripe fails once. That must not end in cancelling what is paid.
    stripe.fail_next_on("POST", 1);
    let (status, body) = act(&s, "block_channel", &c).await;
    assert!(status.is_server_error() && body["message"].as_str().unwrap().contains("may still be charged"), "{body}");
    assert_eq!(stripe.subscription_status(&id), "active");

    let body = fine(&s, "block_channel", &c).await;
    assert!(body["note"].as_str().unwrap().starts_with("1 subscriptions are still to be stopped"), "{body}");
    assert_eq!(stripe.subscription_status(&id), "active", "what they have just paid for is not cancelled");
    let at_stripe = format!("/v1/subscriptions/{id}");
    let ends = |(m, p, body): &(String, String, String)| m == "POST" && *p == at_stripe && body.contains("cancel_at_period_end=true");
    assert!(stripe.requests().iter().any(ends), "nobody is charged again, whether Stripe's word arrives or not");
    assert!(bot.told(&fan).is_empty());

    // Stripe's word arrives.
    row("status = 'active'", &id).await;
    minutes_pass(&s, &c).await;
    mm_api::channels::keep_blocked(&s.state).await;
    assert!(!renews(&s, &fan).await);
    assert_eq!(stripe.subscription_status(&id), "active", "until the end of the month");
    let told = bot.told(&fan);
    assert!(told.len() == 1 && told[0].contains("will not renew; it ends on"), "{told:?}");
}

/// The same, but Stripe's word arrives while the block is busy with somebody else.
#[tokio::test]
async fn who_becomes_a_subscriber_while_others_are_stopped_is_told() {
    let stripe = StubStripeApi::start().await;
    let Some((s, bot)) = server_with("hs", Some(&stripe)).await else { return };
    let c = channel(&s, "Cats").await;
    let (account, tier) = sells(&s, &c).await;
    let (first, late) = (user("first"), user("late"));
    let id = pays(&s, &stripe, &c, tier, &account, &first).await;
    pays(&s, &stripe, &c, tier, &account, &late).await;
    let set = async |status: &str| {
        sqlx::query("UPDATE mm_subscriptions SET status = $2 WHERE subscriber_user_id = $1")
            .bind(&late)
            .bind(status)
            .execute(&s.pool)
            .await
            .unwrap();
    };
    set("incomplete").await;
    let mut stopping = stripe.hold_next("GET", &format!("/v1/subscriptions/{id}"));
    let word = async {
        stopping.reached().await;
        set("active").await;
        stopping.release();
    };
    let both = async { tokio::join!(act(&s, "block_channel", &c), word) };
    tokio::time::timeout(std::time::Duration::from_secs(20), both).await.expect("no waiting for ever");
    assert!(!renews(&s, &late).await);
    assert_eq!(bot.told(&late).len(), 1, "stopped, so they have to know");
}

/// The wrong channel, and the operator notices at once. What is not stopped by then goes on, and whoever
/// was stopped hears of it although the channel is open again.
#[tokio::test]
async fn unblocking_ends_a_block_that_is_still_at_work() {
    let _alone = JOB.lock().await;
    let stripe = StubStripeApi::start().await;
    let Some((s, bot)) = server_with("hs", Some(&stripe)).await else { return };
    let c = channel(&s, "Cats").await;
    let (account, tier) = sells(&s, &c).await;
    let (first, second) = (user("first"), user("second"));
    let id = pays(&s, &stripe, &c, tier, &account, &first).await;
    pays(&s, &stripe, &c, tier, &account, &second).await;
    let mut stopping = stripe.hold_next("GET", &format!("/v1/subscriptions/{id}"));
    let unblock = async {
        stopping.reached().await;
        fine(&s, "unblock_channel", &c).await;
        stopping.release();
    };
    let both = async { tokio::join!(act(&s, "block_channel", &c), unblock) };
    tokio::time::timeout(std::time::Duration::from_secs(20), both).await.expect("no waiting for ever");
    assert!(renews(&s, &second).await, "their channel is open");

    assert!(!renews(&s, &first).await);
    let told = bot.told(&first);
    assert!(told.len() == 1 && told[0].contains("is open again") && told[0].contains("start it again"), "{told:?}");
    assert!(bot.told(&second).is_empty());
}

/// The same, when the bot did not reach them before.
#[tokio::test]
async fn who_was_stopped_before_an_unblocking_hears_of_it_later() {
    let _alone = JOB.lock().await;
    let (s, bot) = server_or_skip!();
    let (c, fan) = (channel(&s, "Cats").await, user("fan"));
    s.subscribe(&fan, &c.host, &c.id, 1).await;
    bot.away.store(true, Ordering::Relaxed);
    fine(&s, "block_channel", &c).await;
    fine(&s, "unblock_channel", &c).await;
    bot.away.store(false, Ordering::Relaxed);
    for _ in 0..2 {
        mm_api::channels::keep_blocked(&s.state).await;
    }
    let told = bot.told(&fan);
    assert!(told.len() == 1 && told[0].contains("the channel “Cats” for a while, and it is open again"), "{told:?}");
}

/// Whoever cannot be reached now is told later, and everybody once.
#[tokio::test]
async fn who_was_not_told_is_told_later() {
    let _alone = JOB.lock().await;
    let (s, bot) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    let fans: Vec<String> = (0..5).map(|_| user("fan")).collect();
    for fan in &fans {
        s.subscribe(fan, &c.host, &c.id, 1).await;
    }
    bot.away.store(true, Ordering::Relaxed);
    let body = fine(&s, "block_channel", &c).await;
    assert!(body["note"].as_str().unwrap().starts_with("5 subscribers do not know yet"), "{body}");
    assert_eq!(outcome(&s, &c).await.1[0]["metadata"]["not_told_yet"], 5);

    bot.away.store(false, Ordering::Relaxed);
    minutes_pass(&s, &c).await;
    for _ in 0..2 {
        mm_api::channels::keep_blocked(&s.state).await;
    }
    for fan in &fans {
        assert_eq!(bot.told(fan).len(), 1);
    }
}

/// Somebody who cannot be reached is left in peace after a day.
#[tokio::test]
async fn nobody_is_told_days_later() {
    let _alone = JOB.lock().await;
    let (s, bot) = server_or_skip!();
    let (c, fan) = (channel(&s, "Cats").await, user("fan"));
    s.subscribe(&fan, &c.host, &c.id, 1).await;
    bot.away.store(true, Ordering::Relaxed);
    fine(&s, "block_channel", &c).await;
    bot.away.store(false, Ordering::Relaxed);
    minutes_pass(&s, &c).await;
    sqlx::query("UPDATE mm_blocked_channel_subscriptions SET stopped_at = now() - interval '25 hours' WHERE room_id = $1")
        .bind(&c.id)
        .execute(&s.pool)
        .await
        .unwrap();
    mm_api::channels::keep_blocked(&s.state).await;
    assert!(bot.told(&fan).is_empty());
}

/// Somebody is on the way to the payment page when the channel is blocked. They must not get there.
#[tokio::test]
async fn a_payment_that_is_just_beginning_does_not_slip_through() {
    let stripe = StubStripeApi::start().await;
    let Some((s, _)) = server_with("hs", Some(&stripe)).await else { return };
    let c = channel(&s, "Cats").await;
    let (_, tier) = sells(&s, &c).await;
    let fan = user("fan");
    let mut checkout = stripe.hold_next("POST", "/v1/checkout/sessions");
    let block = async {
        checkout.reached().await;
        fine(&s, "block_channel", &c).await;
        checkout.release();
    };
    let subscribe = s.call("POST", "/subscriptions", Some(&fan), Some(json!({ "tier_id": tier })));
    let both = async { tokio::join!(subscribe, block) };
    let ((_, body), ()) =
        tokio::time::timeout(std::time::Duration::from_secs(20), both).await.expect("no waiting for ever");
    assert_eq!(body["message"], BLOCKED, "{body}");
    let (status, session): (String, String) =
        sqlx::query_as("SELECT status, stripe_subscription_id FROM mm_subscriptions WHERE subscriber_user_id = $1")
            .bind(&fan)
            .fetch_one(&s.pool)
            .await
            .unwrap();
    assert_eq!(status, "cancelled");
    let shut = format!("/v1/checkout/sessions/{session}/expire");
    assert!(stripe.requests().iter().any(|(m, p, _)| m == "POST" && *p == shut), "nobody can pay there any more");
}

#[tokio::test]
async fn nobody_subscribes_to_a_blocked_channel() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    let fan = user("fan");
    s.subscribe(&fan, &c.host, &c.id, 1).await;
    let (subscription, tier): (Uuid, Uuid) =
        sqlx::query_as("SELECT id, tier_id FROM mm_subscriptions WHERE subscriber_user_id = $1")
            .bind(&fan)
            .fetch_one(&s.pool)
            .await
            .unwrap();
    let request: Uuid = sqlx::query_scalar(
        "WITH free AS (INSERT INTO mm_subscription_tiers
                           (creator_user_id, room_id, tier_level, name, price_cents, needs_approval)
                       VALUES ($1, $2, 2, 'Family', 0, true) RETURNING id)
         INSERT INTO mm_tier_requests (creator_user_id, subscriber_user_id, tier_id)
         SELECT $1, $3, id FROM free RETURNING id",
    )
    .bind(&c.host)
    .bind(&c.id)
    .bind(user("asks"))
    .fetch_one(&s.pool)
    .await
    .unwrap();
    fine(&s, "block_channel", &c).await;
    let new = json!({ "name": "x", "tier_level": 3, "price_cents": 0, "room_id": c.id, "permissions": {} });
    for (path, who, body) in [
        ("/subscriptions".to_owned(), user("new"), json!({ "tier_id": tier })),
        (format!("/subscriptions/{subscription}/resume"), fan.clone(), json!({})),
        (format!("/subscriptions/{subscription}/change-tier"), fan, json!({ "tier_id": tier, "new_tier_id": tier })),
        (format!("/creator/me/tier-requests/{request}/accept"), c.host.clone(), json!({})),
        ("/creator/tiers".to_owned(), c.host.clone(), new),
    ] {
        let (_, body) = s.call("POST", &path, Some(&who), Some(body)).await;
        assert_eq!(body["message"], BLOCKED, "{path}: {body}");
    }
}

// ---- Closing --------------------------------------------------------------------------

#[tokio::test]
async fn a_closed_channel_is_empty_and_its_people_are_told() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats & Dogs").await;
    let member = s.homeserver.with_chat(|chat| {
        chat.closing_takes = 3;
        let here = chat.rooms[&c.id].here.clone();
        // Synapse names them as one who could not be taken out.
        chat.suspended.insert(c.host.clone());
        here[1].clone()
    });
    let stream = s.stream(c.row, &c.host, None).await;
    let body = fine(&s, "close_channel", &c).await;
    assert!(body.get("note").is_none(), "{body}");

    s.homeserver.with_chat(|chat| {
        let room = &chat.rooms[&c.id];
        assert!(room.here.is_empty() && room.blocked && room.addresses.is_empty());
        assert_eq!(room.elsewhere.len(), 1, "people of other servers go on");
        let notice = chat.rooms.values().find(|r| r.notice.is_some()).expect("a notice");
        assert_eq!((notice.name.as_deref(), &notice.here), (Some("Channel closed"), &vec![member.clone()]));
        assert!(!notice.public && notice.addresses.is_empty(), "nobody else reads it");
        let text = notice.notice.as_deref().unwrap();
        assert!(text.starts_with("The channel “Cats & Dogs” was closed by the operators"), "{text}");
        assert!(!text.contains("renew"), "what becomes of a subscription says the bot, to each who has one");
    });
    assert_eq!(status_of(&s, &stream.id).await, "ended");
    // Nobody is in it any more, and "you are no member" would not say why.
    s.joins(&c.host, &[]);
    assert_eq!(go_live(&s, &c).await.1["message"], "This channel was closed by the operators of this server");

    let shown = page(&s, &c).await;
    assert_eq!((&shown["state"], &shown["name"]), (&json!("closed"), &json!("Cats & Dogs")), "{shown}");
    let (state, done) = outcome(&s, &c).await;
    assert_eq!((state.as_str(), done.len()), ("actioned", 1));
    assert_eq!((&done[0]["metadata"]["people_here"], &done[0]["metadata"]["people_elsewhere"]), (&json!(2), &json!(1)));
    let (status, body) = act(&s, "unblock_channel", &c).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(page(&s, &c).await["state"], "closed");
}

#[tokio::test]
async fn whoever_is_still_in_it_is_counted_and_closing_again_does_the_rest() {
    let _alone = JOB.lock().await;
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    s.homeserver.with_chat(|chat| chat.stuck.insert(c.host.clone()));
    let (status, body) = act(&s, "close_channel", &c).await;
    assert!(status.is_server_error() && body["message"].as_str().unwrap().contains("1 people"), "{body}");
    assert_eq!(page(&s, &c).await["state"], "closing");
    let (state, done) = outcome(&s, &c).await;
    assert!(state == "open" && done[0]["metadata"]["unfinished"].is_array(), "{done:?}");
    assert_eq!(act(&s, "unblock_channel", &c).await.0, StatusCode::BAD_REQUEST, "half of them are out");

    s.homeserver.with_chat(|chat| chat.stuck.clear());
    fine(&s, "close_channel", &c).await;
    assert_eq!((outcome(&s, &c).await.0.as_str(), &page(&s, &c).await["state"]), ("actioned", &json!("closed")));
}

/// From the moment Synapse is asked nobody can unblock it: it would be empty and look open.
#[tokio::test]
async fn a_channel_on_its_way_out_cannot_be_unblocked() {
    let _alone = JOB.lock().await;
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    let go_on = s.homeserver.hold("/delete_status");
    let unblock = async {
        while !s.homeserver.recorded().iter().any(|r| r.path.contains("/delete_status")) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let answer = act(&s, "unblock_channel", &c).await.0;
        go_on.send(true).unwrap();
        answer
    };
    let both = async { tokio::join!(act(&s, "close_channel", &c), unblock) };
    let (closed, unblocked) =
        tokio::time::timeout(std::time::Duration::from_secs(20), both).await.expect("no waiting for ever");
    assert_eq!((closed.0, unblocked), (StatusCode::OK, StatusCode::BAD_REQUEST), "{}", closed.1);
    assert_eq!(page(&s, &c).await["state"], "closed");
}

#[tokio::test]
async fn a_channel_that_synapse_did_not_begin_to_close_is_only_blocked() {
    let _alone = JOB.lock().await;
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    s.homeserver.with_chat(|chat| chat.refuses_to_close = true);
    let (status, body) = act(&s, "close_channel", &c).await;
    assert!(status.is_server_error() && body["message"].as_str().unwrap().contains("Not now"), "{body}");
    assert_eq!(page(&s, &c).await["state"], "blocked");
    fine(&s, "unblock_channel", &c).await;
    assert_eq!(page(&s, &c).await["state"], "open");
}

/// Synapse has taken it on, and then its answers fail. It will close the channel, so this is not "only
/// blocked". And the next try finds it, although Synapse does not name one that waits for its turn.
#[tokio::test]
async fn what_synapse_has_taken_on_is_neither_undone_nor_begun_twice() {
    let _alone = JOB.lock().await;
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    s.homeserver.with_chat(|chat| (chat.closing_waits, chat.broken) = (true, Some("rooms/delete_status/".into())));
    assert!(act(&s, "close_channel", &c).await.0.is_server_error());
    assert_eq!(page(&s, &c).await["state"], "closing");
    assert_eq!(act(&s, "unblock_channel", &c).await.0, StatusCode::BAD_REQUEST);
    s.homeserver.with_chat(|chat| {
        chat.broken = None;
        // Not everybody is out as long as it waits.
        chat.rooms.get_mut(&c.id).unwrap().here = vec![user("member")];
    });
    act(&s, "close_channel", &c).await;
    assert_eq!(orders_to_close(&s, &c), 1);
}

/// A big channel takes longer than an operator waits.
#[tokio::test]
async fn what_synapse_is_still_closing_is_finished_later() {
    let _alone = JOB.lock().await;
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    s.homeserver.with_chat(|chat| chat.broken = Some("rooms/delete_status/".into()));
    assert!(act(&s, "close_channel", &c).await.0.is_server_error());
    s.homeserver.with_chat(|chat| {
        chat.broken = None;
        chat.rooms.get_mut(&c.id).unwrap().here = vec![user("member")];
    });
    mm_api::channels::keep_blocked(&s.state).await;
    assert_eq!(page(&s, &c).await["state"], "closing", "somebody is still in it");

    s.homeserver.with_chat(|chat| chat.rooms.get_mut(&c.id).unwrap().here.clear());
    for _ in 0..2 {
        mm_api::channels::keep_blocked(&s.state).await;
    }
    assert_eq!(page(&s, &c).await["state"], "closed");
    assert_eq!(orders_to_close(&s, &c), 1);
    s.homeserver.with_chat(|chat| {
        let notice = chat.rooms.values().find(|r| r.notice.is_some()).unwrap();
        assert!(!notice.public && notice.addresses.is_empty(), "nobody else reads it");
    });
    let (_, done) = outcome(&s, &c).await;
    let by_itself: Vec<_> = done.iter().filter(|a| a["operator_id"] == "mm-core").collect();
    assert_eq!((by_itself.len(), &by_itself[0]["action_type"]), (1, &json!("close_channel")), "{done:?}");
}

fn orders_to_close(s: &ApiServer, c: &Channel) -> usize {
    s.homeserver.recorded().iter().filter(|r| r.method == "DELETE" && r.path.ends_with(&c.id)).count()
}

/// Two moderators, or one who lost patience: Synapse is not asked to do it twice at the same time.
#[tokio::test]
async fn a_channel_on_its_way_out_is_not_closed_a_second_time() {
    let _alone = JOB.lock().await;
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    s.homeserver.with_chat(|chat| chat.closing_takes = 4);
    let again = async {
        while !s.homeserver.recorded().iter().any(|r| r.path.contains("/delete_status/")) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        act(&s, "close_channel", &c).await
    };
    let both = async { tokio::join!(act(&s, "close_channel", &c), again) };
    let (one, two) =
        tokio::time::timeout(std::time::Duration::from_secs(20), both).await.expect("no waiting for ever");
    assert_eq!((one.0, two.0), (StatusCode::OK, StatusCode::BAD_REQUEST), "{one:?} {two:?}");
    assert_eq!(orders_to_close(&s, &c), 1);
    fine(&s, "close_channel", &c).await;
    assert_eq!(orders_to_close(&s, &c), 1, "nobody is in it any more");
}

#[tokio::test]
async fn a_channel_with_nobody_of_this_server_is_only_shut() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    s.homeserver.with_chat(|chat| chat.rooms.get_mut(&c.id).unwrap().here.clear());
    fine(&s, "close_channel", &c).await;
    s.homeserver.with_chat(|chat| {
        assert!(chat.rooms[&c.id].blocked && chat.rooms[&c.id].addresses.is_empty());
        assert!(chat.rooms.values().all(|r| r.notice.is_none()), "nobody has to be told");
    });
    assert_eq!(page(&s, &c).await["state"], "closed");
}

/// Synapse lets nobody in any more, and then does not answer. That is not "only blocked".
#[tokio::test]
async fn a_channel_that_is_shut_cannot_be_unblocked() {
    let _alone = JOB.lock().await;
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    s.homeserver.with_chat(|chat| chat.rooms.get_mut(&c.id).unwrap().here.clear());
    let go_on = s.homeserver.hold("/block");
    let fails = async {
        while !s.homeserver.recorded().iter().any(|r| r.method == "PUT" && r.path.ends_with("/block")) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        s.homeserver.with_chat(|chat| chat.broken = Some("/members".into()));
        go_on.send(true).unwrap();
    };
    let both = async { tokio::join!(act(&s, "close_channel", &c), fails) };
    let (closed, ()) =
        tokio::time::timeout(std::time::Duration::from_secs(20), both).await.expect("no waiting for ever");
    assert!(closed.0.is_server_error(), "{closed:?}");
    s.homeserver.with_chat(|chat| chat.broken = None);
    assert_eq!(page(&s, &c).await["state"], "closing");
    assert_eq!(act(&s, "unblock_channel", &c).await.0, StatusCode::BAD_REQUEST);
    fine(&s, "close_channel", &c).await;
    assert_eq!(page(&s, &c).await["state"], "closed");
}

/// Synapse says "complete" also to closing a channel that never existed.
#[tokio::test]
async fn a_channel_that_synapse_does_not_know_is_not_called_closed() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    s.homeserver.with_chat(|chat| chat.rooms.remove(&c.id));
    let shown = page(&s, &c).await;
    assert_eq!((&shown["state"], &shown["can_act"]), (&json!("unknown"), &json!(false)), "{shown}");
    for action in ["block_channel", "close_channel", "lock_channel_files"] {
        assert_eq!(act(&s, action, &c).await.0, StatusCode::NOT_FOUND, "{action}");
    }
    assert_eq!((outcome(&s, &c).await.0.as_str(), outcome(&s, &c).await.1.len()), ("open", 0));
}

/// Somebody could report the room in which the operators read the reports.
#[tokio::test]
async fn our_own_rooms_cannot_be_closed() {
    let (s, _) = server_or_skip!();
    let closed = channel(&s, "Cats").await;
    fine(&s, "close_channel", &closed).await;
    let notice = s.homeserver.with_chat(|chat| {
        chat.rooms.iter().find(|(_, r)| r.notice.is_some()).map(|(id, _)| id.clone()).unwrap()
    });
    let mut own = vec!["!alerts:hs".to_owned(), notice];
    for insert in [
        "INSERT INTO mm_follow_rooms (follower_user_id, creator_user_id, room_id) VALUES ($1, '@c:hs', $2)",
        "INSERT INTO mm_account_rooms (user_id, room_id) VALUES ($1, $2)",
        "INSERT INTO mm_report_rooms (user_id, room_id) VALUES ($1, $2)",
    ] {
        let room = s.room().await.0;
        sqlx::query(insert).bind(user("somebody")).bind(&room).execute(&s.pool).await.unwrap();
        own.push(room);
    }
    for room in own {
        s.homeserver.with_chat(|chat| {
            let inside = Room { version: "12".into(), here: vec![user("operator")], ..Room::default() };
            chat.rooms.insert(room.clone(), inside);
        });
        let c = Channel { report: report(&s, &room).await, id: room, row: 0, host: String::new() };
        assert_eq!(page(&s, &c).await["can_act"], false, "{}", c.id);
        for action in ["block_channel", "close_channel", "lock_channel_files"] {
            assert_eq!(act(&s, action, &c).await.0, StatusCode::BAD_REQUEST, "{action} {}", c.id);
        }
        s.homeserver.with_chat(|chat| assert_eq!(chat.rooms[&c.id].here.len(), 1));
    }
}

#[tokio::test]
async fn only_the_channel_that_was_reported_can_be_closed() {
    let (s, _) = server_or_skip!();
    let (c, other) = (channel(&s, "Cats").await, channel(&s, "Dogs").await);
    let wrong = Channel { report: c.report.clone(), ..other };
    assert_eq!(act(&s, "close_channel", &wrong).await.0, StatusCode::BAD_REQUEST);
    let as_a_message = json!({
        "action_type": "delete_message", "target_type": "room", "target_id": c.id, "report_id": c.report, "reason": "x",
    });
    assert_eq!(s.admin_post("/moderation/actions", as_a_message).await.0, StatusCode::BAD_REQUEST);
    s.homeserver.with_chat(|chat| assert!(chat.rooms.values().all(|r| !r.blocked)));
}

// ---- Its files --------------------------------------------------------------------------

#[tokio::test]
async fn all_files_of_a_channel_are_locked_and_only_those() {
    let (s, _) = server_or_skip!();
    let c = channel(&s, "Cats").await;
    let (ana, bystander) = (user("ana"), user("bystander"));
    let file = |by: &str| {
        let uri = format!("mxc://hs/{}", Uuid::new_v4().simple());
        let file = File {
            uploaded_by: Some(by.into()),
            name: "x.png".into(),
            media_type: "image/png".into(),
            size: 1,
            locked: false,
            protected: false,
            hash: uri.clone(),
        };
        s.homeserver.with_chat(|chat| chat.files.insert(uri.clone(), file));
        uri
    };
    let post = |room: &str, content: Value, deleted: bool| {
        let id = format!("${}", Uuid::new_v4().simple());
        let message = Message {
            id: id.clone(),
            room: room.into(),
            author: ana.clone(),
            sent_at: 1_790_000_000_000,
            kind: "m.room.message".into(),
            content,
            deleted,
        };
        s.homeserver.with_chat(|chat| chat.messages.push(message));
        id
    };
    let picture = |url: &str| json!({ "msgtype": "m.image", "body": "x", "url": url });
    let (first, deleted, edited, theirs, elsewhere) =
        (file(&ana), file(&ana), file(&ana), file(&bystander), file(&ana));
    let message = post(&c.id, picture(&first), false);
    post(&c.id, picture(&deleted), true);
    for _ in 0..7 {
        post(&c.id, json!({ "msgtype": "m.text", "body": theirs, "url": theirs }), false);
    }
    // Anybody can send the address of somebody else's picture, also where apps show it.
    post(&c.id, picture(&theirs), false);
    let edit = json!({
        "msgtype": "m.text", "body": "* x", "m.new_content": picture(&edited),
        "m.relates_to": { "rel_type": "m.replace", "event_id": message },
    });
    post(&c.id, edit, false);
    post("!another:hs", picture(&elsewhere), false);

    let body = fine(&s, "lock_channel_files", &c).await;
    let said = body["note"].as_str().unwrap();
    assert!(said.contains("are locked: 3.") && said.contains("has uploaded them: 1."), "{body}");
    let locked = |uri: &str| s.homeserver.with_chat(|chat| chat.is_locked(uri));
    assert!(locked(&first) && locked(&deleted) && locked(&edited));
    assert!(!locked(&theirs) && !locked(&elsewhere));
    let (state, done) = outcome(&s, &c).await;
    assert_eq!((state.as_str(), &done[0]["metadata"]["files"]), ("open", &json!(3)), "the channel is still there");

    // "Unlock its files" on one message must not open what the channel has locked.
    let of_message = mm_db::moderation_db::NewReport {
        source: "matrix",
        target_type: "event",
        target_id: &message,
        room_id: Some(&c.id),
        reported_user_id: Some(&ana),
        reporter_id: Some("@reporter:hs"),
        reason: "Spam",
        details: None,
        in_synapse: None,
    };
    let id = mm_db::moderation_db::insert_report(&s.pool, &of_message).await.unwrap().unwrap();
    // As if this message had locked it first.
    s.homeserver.with_chat(|chat| chat.files.get_mut(&first).unwrap().locked = false);
    for (action, expected) in [("lock_files", StatusCode::OK), ("unlock_files", StatusCode::BAD_REQUEST)] {
        let body = json!({
            "action_type": action, "target_type": "event", "target_id": message, "report_id": id, "reason": "x",
        });
        assert_eq!(s.admin_post("/moderation/actions", body).await.0, expected, "{action}");
    }
    assert!(locked(&first));
}
