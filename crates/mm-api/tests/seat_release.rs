//! Viewers' seats are given back: the pool sync against a stand-in media server, the routes a
//! share-link guest uses, and a real Postgres. The rules one by one, on an artificial clock, are
//! in `mm_api::seats`; here the clock is real and the limit short.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use api_server::ApiServer;
use mm_api::pool_sync::{PoolSyncContext, sync_once};
use mm_api::seats::{LINK_JOINS_PER_MINUTE, take_viewer_seat};
use mm_api::switch_pool::SwitchPool;
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_core::switch_auth::generate_switch_token;
use mm_core::switch_client::{SwitchClient, switch_source_id, switch_viewer_id};
use mm_core::types::{ParticipantRole, PauseReason, StreamId, UserId};
use mm_db::Database;
use mm_db::share_grants_db::{ShareType, insert_share_grant, new_share_grant_id};

const SECRET: &str = "seat-release-switch-secret";
/// How long a viewer may be away in these tests.
const LIMIT: Duration = Duration::from_millis(400);

/// One pool sync looks at every live broadcast and relay in the shared database.
static SERIAL: Mutex<()> = Mutex::const_new(());

/// What a stand-in media server lists, and whom it was told to disconnect.
#[derive(Default)]
struct Switch {
    sources: Vec<Value>,
    viewers: Vec<(String, String, bool)>,
    /// Answer every list with a 500.
    silent: bool,
    source_lists: usize,
    hung_up: Vec<String>,
}

type Shared = Arc<Mutex<Switch>>;

async fn media_server() -> (String, Shared) {
    let switch = Shared::default();
    let app = Router::new()
        .route(
            "/api/sources",
            get(|State(s): State<Shared>| async move {
                let mut s = s.lock().await;
                s.source_lists += 1;
                if s.silent {
                    return Err(StatusCode::INTERNAL_SERVER_ERROR);
                }
                Ok(Json(json!({ "sources": s.sources })))
            }),
        )
        .route(
            "/api/viewers",
            get(|State(s): State<Shared>| async move {
                let s = s.lock().await;
                if s.silent {
                    return Err(StatusCode::INTERNAL_SERVER_ERROR);
                }
                let viewers: Vec<Value> = s
                    .viewers
                    .iter()
                    .map(|(id, source, connected)| {
                        json!({ "id": id, "current_source": source, "connected": connected })
                    })
                    .collect();
                Ok(Json(json!({ "viewers": viewers })))
            }),
        )
        .route(
            "/api/viewers/{id}",
            delete(|State(s): State<Shared>, Path(id): Path<String>| async move {
                let mut s = s.lock().await;
                s.viewers.retain(|(v, _, _)| *v != id);
                s.hung_up.push(id);
                Json(json!({ "ok": "true" }))
            }),
        )
        .with_state(switch.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), switch)
}

/// A server with one media server and one live broadcast, published to that media server.
struct World {
    s: ApiServer,
    pool: Arc<SwitchPool>,
    ctx: PoolSyncContext,
    switch: Shared,
    stream: String,
    room: String,
    room_row: i64,
    host: String,
}

async fn world() -> Option<World> {
    let (url, switch) = media_server().await;
    let pool = Arc::new(SwitchPool::new(Arc::new(SwitchClient::with_auth(&url, SECRET.into()))));
    let state_pool = pool.clone();
    let s = api_server::start_custom(
        |c| c.advertising.switch_auth_secret = SECRET.into(),
        |state| state.switch_pool = Some(state_pool),
    )
    .await?;
    // Relays another test program left behind would be asked, and never answer.
    sqlx::query("UPDATE mm_fleet_nodes SET state = 'gone' WHERE flavor = 'fanout'")
        .execute(&s.pool)
        .await
        .expect("clear the relays");
    let (room, room_row) = s.room().await;
    let host = api_server::user("host");
    let stream = s.stream(room_row, &host, None).await.id;
    s.db.add_participant(
        &StreamId(stream.clone()),
        &UserId(host.clone()),
        ParticipantRole::Host,
        None,
    )
    .await
    .expect("seat the host");
    switch.lock().await.sources =
        vec![json!({ "id": switch_source_id(&stream), "type": "webrtc", "active": true })];
    Some(World { ctx: context(), s, pool, switch, stream, room, room_row, host })
}

fn context() -> PoolSyncContext {
    PoolSyncContext::new(ConfigHandle::new(Config::default()), Some(SECRET.into()), None)
        .with_seat_limit(LIMIT)
}

macro_rules! world_or_skip {
    () => {
        match world().await {
            Some(w) => w,
            None => {
                eprintln!("MM_DATABASE_URL not set — skipping");
                return;
            }
        }
    };
}

impl World {
    /// Seat `user` and let the media server list them, or not.
    async fn viewer(&self, user: &str, watching: bool) -> String {
        if take_viewer_seat(&self.s.db, &self.stream, &UserId(user.into())).await.is_err() {
            panic!("no seat for {user}")
        }
        if watching {
            self.appears(user).await;
        }
        user.to_string()
    }

    async fn appears(&self, user: &str) {
        let entry = (switch_viewer_id(&self.stream, user), switch_source_id(&self.stream), true);
        self.switch.lock().await.viewers.push(entry);
    }

    async fn vanishes(&self, user: &str) {
        let id = switch_viewer_id(&self.stream, user);
        self.switch.lock().await.viewers.retain(|(v, _, _)| *v != id);
    }

    /// Pool sync ticks for `time`.
    async fn sync_for(&self, time: Duration) {
        let start = Instant::now();
        loop {
            sync_once(&self.pool, &self.s.pool, &self.ctx).await;
            if start.elapsed() >= time {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Who holds a viewer's seat, sorted. The host must always hold theirs.
    async fn seated(&self) -> Vec<String> {
        let rows = self.s.db.list_participants(&StreamId(self.stream.clone())).await.unwrap();
        assert!(rows.iter().any(|p| p.user_id == self.host), "the host lost their seat");
        let mut users: Vec<String> =
            rows.into_iter().map(|p| p.user_id).filter(|u| *u != self.host).collect();
        users.sort();
        users
    }

    async fn set_seats(&self, seats: i32) {
        sqlx::query("UPDATE mm_rooms SET max_participants = $1 WHERE id = $2")
            .bind(seats)
            .bind(self.room_row)
            .execute(&self.s.pool)
            .await
            .unwrap();
    }

    async fn counts(&self) -> (i32, i32) {
        sqlx::query_as("SELECT participant_count, peak_participants FROM mm_streams WHERE id = $1")
            .bind(&self.stream)
            .fetch_one(&self.s.pool)
            .await
            .unwrap()
    }

    async fn sql(&self, statement: &str) {
        sqlx::query(statement).bind(&self.stream).execute(&self.s.pool).await.expect(statement);
    }

    /// A public share link for the broadcast.
    async fn link(&self, share_type: ShareType) -> String {
        self.sql("UPDATE mm_streams SET link_access = 'public' WHERE id = $1").await;
        let grant = new_share_grant_id();
        insert_share_grant(
            &self.s.pool,
            &grant,
            "stream",
            &self.stream,
            &self.host,
            chrono::Utc::now() + chrono::Duration::hours(1),
            share_type,
        )
        .await
        .expect("mint a link");
        grant
    }

    async fn post(&self, what: &str, who: Option<&str>, body: Value) -> (StatusCode, Value) {
        self.s.call("POST", &format!("/streams/{}/{what}", self.stream), who, Some(body)).await
    }

    /// A browser opens the link: its viewer id and token, or the refusal.
    async fn open(&self, grant: &str) -> Result<(String, String), (StatusCode, String)> {
        let (status, body) = self.post("public-join", None, json!({ "grant_id": grant })).await;
        if status != StatusCode::OK {
            return Err((status, body["error"].as_str().unwrap_or_default().to_string()));
        }
        let text = |key: &str| body[key].as_str().expect(key).to_string();
        Ok((text("switch_viewer_id"), text("switch_viewer_token")))
    }

    async fn leave(&self, token: &str) -> StatusCode {
        self.post("public-leave", None, json!({ "viewer_token": token })).await.0
    }

    async fn ends(self) {
        self.s.db.end_stream_if_active(&StreamId(self.stream.clone())).await.unwrap();
    }
}

/// Two viewers, one closes the tab: their seat is free after the limit, the other viewer and
/// the host keep theirs, and the highest number of viewers stays.
#[tokio::test]
async fn a_closed_tab_gives_its_seat_back() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    let ann = w.viewer("@ann:hs", true).await;
    let bob = w.viewer("@bob:hs", true).await;
    w.viewer("@never-connected:hs", false).await;
    w.sync_for(Duration::ZERO).await;
    assert_eq!(w.seated().await.len(), 3, "nobody was away for long");

    w.vanishes(&bob).await;
    w.sync_for(LIMIT / 2).await;
    assert!(w.seated().await.contains(&bob), "still within the limit");
    w.sync_for(LIMIT).await;
    assert_eq!(w.seated().await, [ann]);
    assert_eq!(w.counts().await, (2, 4), "the host and Ann now, four at most");
    w.ends().await;
}

/// Everybody a media server lists is there: somebody still connecting, and somebody in an ad
/// break, whose source is not the broadcast.
#[tokio::test]
async fn a_viewer_in_an_ad_break_or_still_connecting_keeps_the_seat() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    for user in ["@ad:hs", "@connecting:hs"] {
        w.viewer(user, true).await;
    }
    {
        let mut switch = w.switch.lock().await;
        switch.viewers[0].1 = "ad-creative-1".into();
        switch.viewers[1].2 = false;
    }
    w.sync_for(LIMIT * 2).await;
    assert_eq!(w.seated().await, ["@ad:hs", "@connecting:hs"]);
    w.ends().await;
}

/// A media server that does not answer frees nobody, however long, and when it is back every
/// viewer it lost has the full time to return.
#[tokio::test]
async fn nobody_is_freed_while_the_media_server_does_not_answer() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    let ann = w.viewer("@ann:hs", true).await;
    w.sync_for(Duration::ZERO).await;
    {
        let mut switch = w.switch.lock().await;
        switch.silent = true;
        switch.viewers.clear();
    }
    w.sync_for(LIMIT * 2).await;
    assert_eq!(w.seated().await, [ann.clone()]);

    w.switch.lock().await.silent = false;
    w.sync_for(LIMIT / 2).await;
    assert_eq!(w.seated().await, [ann], "back, but only just");
    w.sync_for(LIMIT).await;
    assert!(w.seated().await.is_empty());
    w.ends().await;
}

/// A paused broadcast frees nobody, and neither does one the media server holds or does not
/// carry (published through LiveKit): its viewers are not listed there.
#[tokio::test]
async fn nobody_is_freed_while_the_broadcast_does_not_run_on_the_media_server() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    let ann = w.viewer("@ann:hs", false).await;
    let id = StreamId(w.stream.clone());
    w.s.db.mark_stream_paused(&id, PauseReason::Host, chrono::Utc::now()).await.unwrap();
    w.sync_for(LIMIT * 2).await;
    assert_eq!(w.seated().await, [ann.clone()], "marked paused");
    w.s.db.clear_stream_pause(&id).await.unwrap();

    let source = switch_source_id(&w.stream);
    let running = w.switch.lock().await.sources.clone();
    for (sources, what) in [
        (vec![json!({ "id": source, "type": "webrtc", "active": false, "paused": true })], "held"),
        (vec![json!({ "id": source, "type": "livekit", "active": true })], "through LiveKit"),
        (vec![], "not carried"),
    ] {
        w.switch.lock().await.sources = sources;
        w.sync_for(LIMIT * 2).await;
        assert_eq!(w.seated().await, [ann.clone()], "{what}");
    }

    w.switch.lock().await.sources = running;
    w.sync_for(LIMIT * 2).await;
    assert!(w.seated().await.is_empty());
    w.ends().await;
}

/// The media server is asked for its sources only when a seat is about to be freed.
#[tokio::test]
async fn the_source_list_is_read_only_when_a_seat_is_due() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    w.viewer("@ann:hs", true).await;
    w.viewer("@bob:hs", false).await;
    w.sync_for(LIMIT / 2).await;
    assert_eq!(w.switch.lock().await.source_lists, 0);
    w.sync_for(LIMIT).await;
    assert_eq!(w.switch.lock().await.source_lists, 1);
    w.ends().await;
}

/// Without the switch secret a viewer's id on the media server is whatever they send, so
/// absence means nothing.
#[tokio::test]
async fn nobody_is_freed_without_the_switch_secret() {
    let _serial = SERIAL.lock().await;
    let mut w = world_or_skip!();
    w.ctx = PoolSyncContext::new(ConfigHandle::new(Config::default()), None, None)
        .with_seat_limit(LIMIT);
    w.viewer("@ann:hs", false).await;
    w.sync_for(LIMIT * 2).await;
    assert_eq!(w.seated().await, ["@ann:hs"]);
    w.ends().await;
}

/// A broadcast that can be on relays: a viewer the relay lists is there, and while a relay is
/// silent, or draining and no longer asked, nobody is freed.
#[tokio::test]
async fn viewers_on_relays_keep_their_seats() {
    let _serial = SERIAL.lock().await;
    let mut w = world_or_skip!();
    let (relay_url, relay) = media_server().await;
    w.ctx = context().with_relay_base_url(move |_| relay_url.clone());
    let node = format!("0-seats-{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO mm_fleet_nodes (mm_node_id, flavor, ownership, provider, state, public_ip,
                                     funding, viewer_capacity)
         VALUES ($1, 'fanout', 'owned', 'scaleway', 'healthy', '192.0.2.77'::inet, 'operator', 250)",
    )
    .bind(&node)
    .execute(&w.s.pool)
    .await
    .expect("insert relay");
    let set_node = |state: &'static str| {
        let (db, node) = (w.s.pool.clone(), node.clone());
        async move {
            sqlx::query("UPDATE mm_fleet_nodes SET state = $1 WHERE mm_node_id = $2")
                .bind(state)
                .bind(node)
                .execute(&db)
                .await
                .expect("set the relay's state")
        }
    };
    w.sql("UPDATE mm_streams SET media_path = 'relay_after_threshold' WHERE id = $1").await;

    // Moved from the main media server to the relay.
    let moved = w.viewer("@moved:hs", true).await;
    let gone = w.viewer("@gone:hs", true).await;
    w.sync_for(Duration::ZERO).await;
    w.vanishes(&moved).await;
    w.vanishes(&gone).await;
    let on_relay = (switch_viewer_id(&w.stream, &moved), switch_source_id(&w.stream), true);
    relay.lock().await.viewers = vec![on_relay];

    relay.lock().await.silent = true;
    w.sync_for(LIMIT * 2).await;
    assert_eq!(w.seated().await, [gone.clone(), moved.clone()], "the relay is silent");

    relay.lock().await.silent = false;
    set_node("draining").await;
    w.sync_for(LIMIT * 2).await;
    assert_eq!(w.seated().await, [gone.clone(), moved.clone()], "the relay is not asked");

    set_node("healthy").await;
    w.sync_for(LIMIT * 2).await;
    assert_eq!(w.seated().await, [moved.clone()], "the relay lists one of them");

    // The relay is destroyed, and its viewer does not come back.
    set_node("gone").await;
    w.sync_for(LIMIT * 2).await;
    assert!(w.seated().await.is_empty());
    w.ends().await;
}

/// 60 reloads of a link: every page leaves as it goes, so one seat is enough for all of them.
#[tokio::test]
async fn a_link_reloaded_sixty_times_takes_one_seat() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    w.set_seats(2).await;
    let link = w.link(ShareType::ShareForAllFree).await;
    for reload in 0..60 {
        let (viewer, token) = w.open(&link).await.unwrap_or_else(|e| panic!("reload {reload}: {e:?}"));
        assert_eq!(w.seated().await.len(), 1);
        w.switch.lock().await.viewers.push((viewer, switch_source_id(&w.stream), true));
        assert_eq!(w.leave(&token).await, StatusCode::OK);
    }
    assert!(w.seated().await.is_empty());
    assert_eq!(w.counts().await, (1, 2));

    // The media server was told to hang up on each of them.
    for _ in 0..100 {
        if w.switch.lock().await.hung_up.len() == 60 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let switch = w.switch.lock().await;
    assert_eq!((switch.hung_up.len(), switch.viewers.len()), (60, 0));
    drop(switch);
    w.ends().await;
}

/// A page that closes without a word keeps its seat for the limit; then the same link lets the
/// next visitor in, or the same one again.
#[tokio::test]
async fn a_full_broadcast_has_room_again_after_the_tabs_closed() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    w.set_seats(3).await;
    let link = w.link(ShareType::ShareForAllFree).await;
    for _ in 0..2 {
        w.open(&link).await.expect("a seat");
    }
    let full = Err((StatusCode::CONFLICT, "MM_ROOM_FULL".to_string()));
    assert_eq!(w.open(&link).await, full);
    w.sync_for(LIMIT * 2).await;
    assert!(w.seated().await.is_empty());
    w.open(&link).await.expect("the same link opens again");
    w.ends().await;
}

/// Leaving takes the guest's own token, however old, and does nothing else.
#[tokio::test]
async fn only_a_guests_own_token_gives_their_seat_back() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    let link = w.link(ShareType::ShareForAllFree).await;
    let (viewer, _) = w.open(&link).await.unwrap();
    let member = w.viewer("@member:hs", false).await;
    let token = |secret: &str, role: &str, sub: &str| generate_switch_token(secret, role, sub, 300);
    let other_stream = switch_viewer_id("another", "guest:x:y");
    for (wrong, what) in [
        (token("wrong", "viewer", &viewer), "another secret"),
        (token(SECRET, "publisher", &viewer), "another role"),
        (token(SECRET, "viewer", &other_stream), "another stream"),
        ("no-token".to_string(), "no token"),
    ] {
        assert_eq!(w.leave(&wrong).await, StatusCode::UNAUTHORIZED, "{what}");
    }
    // A member's token is no guest's: members leave signed in.
    let members = token(SECRET, "viewer", &switch_viewer_id(&w.stream, &member));
    assert_eq!(w.leave(&members).await, StatusCode::OK);
    assert_eq!(w.seated().await.len(), 2, "nobody left");

    // The viewer token lives five minutes, a visit longer. (Signed 1000 s ago, dead since 700 s.)
    let old = expired_token(&viewer);
    assert_eq!(w.leave(&old).await, StatusCode::OK);
    assert_eq!(w.seated().await, [member.clone()]);
    assert_eq!(w.leave(&old).await, StatusCode::OK, "leaving twice is fine");

    // A broadcast that ended keeps its numbers.
    let (_, last) = w.open(&link).await.unwrap();
    let before = w.counts().await;
    w.s.db.end_stream_if_active(&StreamId(w.stream.clone())).await.unwrap();
    assert_eq!(w.leave(&last).await, StatusCode::OK);
    assert_eq!(w.counts().await, before);
}

/// A token for `viewer` that ran out long ago, signed as mm-core signs them.
fn expired_token(viewer: &str) -> String {
    use base64::Engine;
    use hmac::Mac;
    let now = chrono::Utc::now().timestamp();
    let payload = json!({ "role": "viewer", "sub": viewer, "exp": now - 700 }).to_string();
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
    let message = format!("{payload}.{}", now - 1000);
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(message.as_bytes());
    format!("{message}.{}", hex::encode(mac.finalize().into_bytes()))
}

/// Giving the seat back and watching on is no way around the limit: a guest the media server
/// still lists gets a seat again, and is disconnected when there is none.
#[tokio::test]
async fn a_guest_who_left_and_still_watches_needs_a_seat() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    w.set_seats(2).await;
    let link = w.link(ShareType::ShareForAllFree).await;
    let (viewer, token) = w.open(&link).await.unwrap();
    assert_eq!(w.leave(&token).await, StatusCode::OK);
    let watching = (viewer.clone(), switch_source_id(&w.stream), true);
    // The media server hangs up on leaving; then the guest offers with the token again.
    tokio::time::sleep(Duration::from_millis(200)).await;
    w.switch.lock().await.hung_up.clear();
    w.switch.lock().await.viewers.push(watching);

    // One look can be a goodbye in progress. Two are not.
    w.sync_for(Duration::ZERO).await;
    assert!(w.seated().await.is_empty());
    w.sync_for(Duration::ZERO).await;
    assert_eq!(w.seated().await.len(), 1, "there is room: seated again");

    // The same with a full room.
    assert_eq!(w.leave(&token).await, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(200)).await;
    w.viewer("@ann:hs", true).await;
    w.switch.lock().await.hung_up.clear();
    w.appears_as(&viewer).await;
    w.sync_for(Duration::ZERO).await;
    w.sync_for(Duration::ZERO).await;
    assert_eq!(w.seated().await, ["@ann:hs"]);
    assert_eq!(w.switch.lock().await.hung_up, [viewer]);
    w.ends().await;
}

impl World {
    async fn appears_as(&self, viewer_id: &str) {
        let entry = (viewer_id.to_string(), switch_source_id(&self.stream), true);
        self.switch.lock().await.viewers.push(entry);
    }
}

/// One link takes 60 new viewers a minute; another link is not affected.
#[tokio::test]
async fn joins_over_one_link_are_limited_per_minute() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    w.set_seats(1000).await;
    let link = w.link(ShareType::ShareForAllFree).await;
    let mut let_in = 0;
    let refusal = loop {
        match w.open(&link).await {
            Ok(_) => let_in += 1,
            Err(refusal) => break refusal,
        }
        assert!(let_in < 1000, "never refused");
    };
    // The quota refills by one a second while the loop runs.
    assert!((LINK_JOINS_PER_MINUTE..LINK_JOINS_PER_MINUTE + 30).contains(&let_in), "{let_in}");
    assert_eq!(refusal, (StatusCode::TOO_MANY_REQUESTS, "MM_RATE_LIMITED".to_string()));
    let other = w.link(ShareType::ShareForAllFree).await;
    w.open(&other).await.expect("another link");
    w.ends().await;
}

/// The last seat and two single-use links at the same moment: one gets in, and the link of the
/// other is not spent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_viewer_does_not_spend_their_single_use_link() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    w.set_seats(2).await;
    for round in 0..10 {
        let links =
            [w.link(ShareType::SingleShareFree).await, w.link(ShareType::SingleShareFree).await];
        let (a, b) = tokio::join!(w.open(&links[0]), w.open(&links[1]));
        assert_eq!([&a, &b].iter().filter(|r| r.is_ok()).count(), 1, "round {round}: {a:?} {b:?}");
        for (link, answer) in links.iter().zip([&a, &b]) {
            let spent: bool = sqlx::query_scalar(
                "SELECT consumed_at IS NOT NULL FROM mm_share_grants WHERE id::text = $1",
            )
            .bind(link)
            .fetch_one(&w.s.pool)
            .await
            .unwrap();
            assert_eq!(spent, answer.is_ok(), "round {round}: {answer:?}");
        }
        let token = a.or(b).unwrap().1;
        assert_eq!(w.leave(&token).await, StatusCode::OK);
        assert!(w.seated().await.is_empty(), "round {round}");
    }
    w.ends().await;
}

/// Two browsers on one single-use link: the one who comes too late leaves no seat behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_loser_of_a_single_use_link_holds_no_seat() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    for round in 1..=10 {
        let link = w.link(ShareType::SingleShareFree).await;
        let (a, b) = tokio::join!(w.open(&link), w.open(&link));
        assert_eq!([&a, &b].iter().filter(|r| r.is_ok()).count(), 1, "round {round}: {a:?} {b:?}");
        assert_eq!(w.seated().await.len(), round);
    }
    w.ends().await;
}

/// A signed-in viewer whose seat was freed joins again and has one; with every seat taken they
/// are told so.
#[tokio::test]
async fn a_member_whose_seat_was_freed_joins_again() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    w.set_seats(2).await;
    let ann = api_server::user("ann");
    w.s.joins(&ann, &[&w.room]);
    assert_eq!(w.post("join", Some(&ann), json!({})).await.0, StatusCode::OK);
    w.sync_for(LIMIT * 2).await;
    assert!(w.seated().await.is_empty());
    assert_eq!(w.post("join", Some(&ann), json!({})).await.0, StatusCode::OK);
    assert_eq!(w.seated().await, [ann.clone()]);

    w.sync_for(LIMIT * 2).await;
    w.viewer("@bob:hs", true).await;
    let (status, body) = w.post("join", Some(&ann), json!({})).await;
    assert_eq!((status, body["error"].as_str()), (StatusCode::CONFLICT, Some("MM_ROOM_FULL")));
    w.ends().await;
}

/// The creator's statistics show the highest number of viewers, not the last one.
#[tokio::test]
async fn statistics_keep_the_highest_number_of_viewers() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!();
    for n in 0..4 {
        w.viewer(&format!("@v{n}:hs"), false).await;
    }
    w.sync_for(LIMIT * 2).await;
    assert!(w.seated().await.is_empty());

    let room = w.room.replace('!', "%21").replace(':', "%3A");
    let path = format!("/creator/me/analytics/rooms/{room}");
    let (status, summary) = w.s.call("GET", &format!("{path}/summary"), Some(&w.host), None).await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["peak_viewers_30d"], 5, "{summary}");
    let series = format!("{path}/timeseries?metric=viewers&range=7d");
    let (status, series) = w.s.call("GET", &series, Some(&w.host), None).await;
    assert_eq!(status, StatusCode::OK, "{series}");
    assert_eq!(series["buckets"][0]["value"], 5.0, "{series}");
    w.ends().await;
}
