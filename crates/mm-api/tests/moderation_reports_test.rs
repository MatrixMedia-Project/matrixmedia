//! What becomes of a report: it reaches the moderation page whatever it is about, somebody is
//! told, and what a moderator does then takes effect, also for people from other servers.
//! Through the real routes and a real Postgres (`just test-db`), with a stub homeserver that
//! lists reports as Synapse does.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;
#[path = "support/stub_mail_server.rs"]
mod stub_mail_server;
#[path = "support/stub_sfu.rs"]
mod stub_sfu;

use std::sync::OnceLock;

use api_server::{ApiServer, start_custom, user};
use axum::http::StatusCode;
use mm_api::reports::check_reports;
use serde_json::{Value, json};
use tokio::sync::{Mutex, MutexGuard};
use uuid::Uuid;

const OPS: &str = "!ops:hs";

/// A server without reports. The tests take turns, because what is fetched and what is told goes
/// by everything in the table.
async fn server() -> Option<(ApiServer, MutexGuard<'static, ()>)> {
    static TURN: OnceLock<Mutex<()>> = OnceLock::new();
    let turn = TURN.get_or_init(Mutex::default).lock().await;
    let s = start_custom(
        |config| {
            config.matrix.server_name = "hs".into();
            config.matrix.bot_localpart = "bot".into();
            config.matrix.as_token = "as".into();
            config.matrix.alert_matrix_room = Some(OPS.into());
        },
        |state| state.sfu = Box::new(stub_sfu::StubSfu),
    )
    .await?;
    sqlx::query("DELETE FROM mm_moderation_reports").execute(&s.pool).await.expect("no reports");
    Some((s, turn))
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

/// As in Synapse's list of reported messages.
fn message_report(id: i64) -> Value {
    json!({
        "id": id, "received_ts": 1_790_000_000_000_i64 + id, "room_id": "!chat:hs",
        "event_id": format!("$message-{id}"), "user_id": "@reporter:hs", "sender": "@author:hs",
        "reason": "Spam", "score": null, "name": "Chat", "canonical_alias": null,
    })
}

/// As in Synapse's list of reported people.
fn person_report(id: i64, who: &str) -> Value {
    json!({
        "id": id, "received_ts": 1_790_000_000_000_i64 + id, "target_user_id": who,
        "user_id": "@reporter:hs", "reason": "Harassment",
    })
}

/// A far person: an account of another Matrix server.
fn far_user(role: &str) -> String {
    format!("@{role}-{}:elsewhere.example", Uuid::new_v4().simple())
}

/// The moderation page's queue.
async fn queue(s: &ApiServer) -> Vec<Value> {
    let (status, body) = s.admin_get("/moderation/reports?limit=200").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["reports"].as_array().unwrap().clone()
}

async fn targets(s: &ApiServer) -> Vec<String> {
    queue(s).await.iter().map(|r| r["target_id"].as_str().unwrap().to_owned()).collect()
}

async fn act(s: &ApiServer, action: &str, kind: &str, target: &str) -> (StatusCode, Value) {
    s.admin_post(
        "/moderation/actions",
        json!({ "action_type": action, "target_type": kind, "target_id": target, "reason": "a test" }),
    )
    .await
}

async fn actions(s: &ApiServer, kind: &str, target: &str) -> Vec<Value> {
    let path = format!("/moderation/audit?target_type={kind}&target_id={}", urlencoding::encode(target));
    let (status, body) = s.admin_get(&path).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["actions"].as_array().unwrap().clone()
}

async fn is_kept_out(s: &ApiServer, who: &str) -> bool {
    mm_db::moderation_db::is_user_suspended(&s.pool, who).await.unwrap()
}

/// What the operators' room was told, in order.
fn told(s: &ApiServer) -> Vec<String> {
    let sends = s.homeserver.sends("m.room.message");
    let to_ops = sends.iter().filter(|r| r.path.contains(OPS) && r.event_id.is_some());
    to_ops.map(|r| r.body["body"].as_str().unwrap().to_owned()).collect()
}

/// A report as a Matrix app sends it, with the Matrix token `token`.
async fn matrix_report(s: &ApiServer, path: &str, token: Option<&str>, body: Value) -> (StatusCode, Value) {
    let mut request = reqwest::Client::new()
        .post(format!("{}/_matrix/client/v3/{path}", s.root))
        .json(&body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let answer = request.send().await.expect("request");
    (answer.status(), answer.json().await.unwrap_or(Value::Null))
}

/// From now on the homeserver knows every Matrix token as the one of `who`.
fn signed_in(s: &ApiServer, who: &str) {
    s.homeserver.answer_get(
        "/account/whoami",
        StatusCode::OK,
        json!({ "user_id": who, "device_id": "PHONE", "is_guest": false }),
    );
}

// ---- What Synapse lists ----------------------------------------------------

#[tokio::test]
async fn new_reports_of_messages_arrive_also_after_the_first_hundred() {
    let (s, _turn) = server_or_skip!();
    s.homeserver.add_reports("event_reports", (1..=250).map(message_report));
    let (status, body) = s.admin_post("/moderation/reports/sync", json!({})).await;
    assert_eq!((status, &body["inserted"]), (StatusCode::OK, &json!(250)), "{body}");

    s.homeserver.add_reports("event_reports", [message_report(251)]);
    let (_, body) = s.admin_post("/moderation/reports/sync", json!({})).await;
    assert_eq!(body["inserted"], json!(1), "only the new one: {body}");
    assert_eq!(targets(&s).await[0], "$message-251");
}

#[tokio::test]
async fn nothing_new_costs_one_question_for_each_list() {
    let (s, _turn) = server_or_skip!();
    s.homeserver.add_reports("event_reports", (1..=250).map(message_report));
    s.homeserver.add_reports("user_reports", []);
    s.admin_post("/moderation/reports/sync", json!({})).await;
    let asked = || s.homeserver.recorded().iter().filter(|r| r.path.contains("_reports")).count();
    let before = asked();
    s.admin_post("/moderation/reports/sync", json!({})).await;
    assert_eq!(asked() - before, 2);
}

/// Synapse hands out the numbers before it writes the reports, so a lower one can become visible
/// after a higher one.
#[tokio::test]
async fn a_report_that_becomes_visible_late_is_not_passed_over() {
    let (s, _turn) = server_or_skip!();
    s.homeserver.add_reports("event_reports", [message_report(1), message_report(3)]);
    s.admin_post("/moderation/reports/sync", json!({})).await;
    s.homeserver.add_reports("event_reports", [message_report(2)]);
    let (_, body) = s.admin_post("/moderation/reports/sync", json!({})).await;
    assert_eq!(body["inserted"], json!(1), "{body}");
}

#[tokio::test]
async fn reports_of_people_arrive_beside_those_of_messages_with_the_same_number() {
    let (s, _turn) = server_or_skip!();
    s.homeserver.add_reports("event_reports", (1..=3).map(message_report));
    s.homeserver.add_reports("user_reports", (1..=3).map(|id| person_report(id, "@rude:hs")));
    for new in [6, 0] {
        let (_, body) = s.admin_post("/moderation/reports/sync", json!({})).await;
        assert_eq!(body["inserted"], json!(new), "{body}");
    }
    let queue = queue(&s).await;
    let person = queue.iter().find(|r| r["target_type"] == "user").expect("a person");
    assert_eq!(person["target_id"], "@rude:hs");
    assert_eq!(person["reported_user_id"], "@rude:hs", "the page offers to suspend them");
    assert_eq!(person["reporter_id"], "@reporter:hs");
    assert_eq!((&person["source"], &person["reason"]), (&json!("matrix"), &json!("Harassment")));
}

/// Synapse lists reports of people since version 1.152.
#[tokio::test]
async fn an_older_synapse_still_gives_the_reports_of_messages() {
    let (s, _turn) = server_or_skip!();
    s.homeserver.add_reports("event_reports", [message_report(1)]);
    let (status, body) = s.admin_post("/moderation/reports/sync", json!({})).await;
    assert_eq!((status, &body["inserted"]), (StatusCode::OK, &json!(1)), "{body}");
}

// ---- What Synapse does not list: Matrix's own calls, answered here -----------

#[tokio::test]
async fn a_channel_and_a_person_from_elsewhere_are_reported_by_matrixs_own_call() {
    let (s, _turn) = server_or_skip!();
    let me = user("reporter");
    signed_in(&s, &me);
    let far = far_user("rude");
    let about_far = format!("users/{}/report", urlencoding::encode(&far));
    for path in ["rooms/%21channel%3Ahs/report", about_far.as_str()] {
        let (status, body) =
            matrix_report(&s, path, Some("syt_phone"), json!({ "reason": "Impersonation" })).await;
        assert_eq!((status, body), (StatusCode::OK, json!({})), "{path}");
    }

    let queue = queue(&s).await;
    assert_eq!(queue.len(), 2, "{queue:?}");
    let [person, channel] = [&queue[0], &queue[1]];
    assert_eq!((&channel["target_type"], &channel["target_id"]), (&json!("room"), &json!("!channel:hs")));
    assert_eq!(channel["room_id"], "!channel:hs");
    assert_eq!((&person["target_type"], &person["target_id"]), (&json!("user"), &json!(far)));
    assert_eq!(person["reported_user_id"], json!(far));
    for report in [person, channel] {
        assert_eq!(report["source"], "matrix");
        assert_eq!(report["reporter_id"], json!(me));
        assert_eq!(report["reason"], "Impersonation");
    }
}

/// The apps sign people out when they hear that their token is unknown. So that is said only when
/// the homeserver says it, in its own words.
#[tokio::test]
async fn only_the_homeserver_says_that_a_token_is_unknown() {
    let (s, _turn) = server_or_skip!();
    let path = "rooms/%21channel%3Ahs/report";
    let reason = json!({ "reason": "Spam" });

    let expired = json!({ "errcode": "M_UNKNOWN_TOKEN", "error": "Access token has expired", "soft_logout": true });
    s.homeserver.answer_get("/account/whoami", StatusCode::UNAUTHORIZED, expired.clone());
    let answer = matrix_report(&s, path, Some("syt_old"), reason.clone()).await;
    assert_eq!(answer, (StatusCode::UNAUTHORIZED, expired));

    s.homeserver.answer_get("/account/whoami", StatusCode::BAD_GATEWAY, json!({}));
    let (status, body) = matrix_report(&s, path, Some("syt_good"), reason.clone()).await;
    assert_eq!((status, &body["errcode"]), (StatusCode::SERVICE_UNAVAILABLE, &json!("M_UNKNOWN")));

    let (status, body) = matrix_report(&s, path, None, reason.clone()).await;
    assert_eq!((status, &body["errcode"]), (StatusCode::UNAUTHORIZED, &json!("M_MISSING_TOKEN")));

    s.homeserver.answer_get(
        "/account/whoami",
        StatusCode::OK,
        json!({ "user_id": "@guest:hs", "is_guest": true }),
    );
    let (status, body) = matrix_report(&s, path, Some("syt_guest"), reason).await;
    assert_eq!(
        (status, &body["errcode"]),
        (StatusCode::FORBIDDEN, &json!("M_GUEST_ACCESS_FORBIDDEN"))
    );
    assert_eq!(queue(&s).await.len(), 0);
}

#[tokio::test]
async fn a_matrix_report_is_refused_in_the_words_of_matrix() {
    let (s, _turn) = server_or_skip!();
    let me = user("reporter");
    signed_in(&s, &me);
    let room = "rooms/%21channel%3Ahs/report";
    for (path, body, code) in [
        (room, json!({}), "M_BAD_JSON"),
        (room, json!({ "reason": 7 }), "M_BAD_JSON"),
        (room, json!({ "reason": "x".repeat(1001) }), "M_BAD_JSON"),
        ("rooms/channel/report", json!({ "reason": "Spam" }), "M_INVALID_PARAM"),
        ("users/rude/report", json!({ "reason": "Spam" }), "M_INVALID_PARAM"),
    ] {
        let (status, answer) = matrix_report(&s, path, Some("syt_phone"), body).await;
        assert_eq!((status, &answer["errcode"]), (StatusCode::BAD_REQUEST, &json!(code)), "{path}");
    }
    // A reason may be empty. Ten reports in an hour are taken from one person.
    for _ in 0..10 {
        let (status, _) = matrix_report(&s, room, Some("syt_phone"), json!({ "reason": "" })).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, answer) = matrix_report(&s, room, Some("syt_phone"), json!({ "reason": "" })).await;
    assert_eq!(
        (status, &answer["errcode"]),
        (StatusCode::TOO_MANY_REQUESTS, &json!("M_LIMIT_EXCEEDED"))
    );
    assert!(answer["retry_after_ms"].as_u64() > Some(0), "{answer}");
    assert_eq!(queue(&s).await.len(), 10);
}

/// Where the proxy hands the calls for people to this server, those of its own people come here
/// as well. They are not in Synapse's list then, and once in the queue.
#[tokio::test]
async fn a_person_of_this_server_is_reported_once() {
    let (s, _turn) = server_or_skip!();
    signed_in(&s, &user("reporter"));
    s.homeserver.add_reports("user_reports", []);
    matrix_report(&s, "users/%40rude%3Ahs/report", Some("syt_phone"), json!({ "reason": "Spam" })).await;
    check_reports(&s.state).await;
    assert_eq!(targets(&s).await, ["@rude:hs"]);
}

/// A Matrix app in a browser may run on any site, as with Synapse. Our own routes stay closed.
#[tokio::test]
async fn a_matrix_app_on_any_site_may_send_a_report() {
    use tower::ServiceExt;
    let (s, _turn) = server_or_skip!();
    let auth = mm_api::middleware::AuthConfig {
        jwt_signing_key: api_server::JWT_KEY.into(),
        admin_token: api_server::ADMIN_TOKEN.into(),
        hs_token: String::new(),
        matrix_homeserver_url: String::new(),
    };
    let router = mm_api::middleware::apply_middleware(
        mm_api::client_router(s.state.clone()),
        s.state.config_handle.clone(),
        auth,
    );
    for (path, open) in [
        ("/_matrix/client/v3/rooms/%21channel%3Ahs/report", true),
        ("/_matrix/client/v3/users/%40rude%3Ahs/report", true),
        ("/_mm/client/v1/moderation/report", false),
    ] {
        let ask = axum::http::Request::builder()
            .method("OPTIONS")
            .uri(path)
            .header("origin", "https://chat.example")
            .header("access-control-request-method", "POST")
            .header("access-control-request-headers", "authorization,content-type")
            .body(axum::body::Body::empty())
            .unwrap();
        let answer = router.clone().oneshot(ask).await.unwrap();
        let allowed = answer.headers().get("access-control-allow-origin");
        assert_eq!(allowed.is_some(), open, "{path}: {allowed:?}");
    }
}

#[tokio::test]
async fn our_own_route_takes_all_kinds() {
    let (s, _turn) = server_or_skip!();
    let me = user("reporter");
    for (kind, id) in [
        ("stream", "stream-1"),
        ("recording", "stream-1_rec1"),
        ("user", "@rude:elsewhere.example"),
        ("room", "!channel:hs"),
    ] {
        let report = json!({ "target_type": kind, "target_id": id, "reason": "Spam" });
        let (status, body) = s.call("POST", "/moderation/report", Some(&me), Some(report)).await;
        assert_eq!(status, StatusCode::OK, "{kind}: {body}");
    }
    let queue = queue(&s).await;
    assert_eq!(queue.len(), 4);
    assert_eq!(queue[0]["room_id"], "!channel:hs");
}

// ---- Somebody is told ------------------------------------------------------

#[tokio::test]
async fn somebody_is_told_once_and_child_safety_comes_first() {
    let (s, _turn) = server_or_skip!();
    let me = user("reporter");
    signed_in(&s, &me);
    s.homeserver.add_reports("event_reports", [message_report(1)]);
    let secret = "my neighbour told me a secret";
    for (room, reason) in [("other", secret), ("bad", "Child safety / CSAE")] {
        let path = format!("rooms/%21{room}%3Ahs/report");
        matrix_report(&s, &path, Some("syt_phone"), json!({ "reason": reason })).await;
    }
    check_reports(&s.state).await;
    check_reports(&s.state).await;

    let told = told(&s);
    assert_eq!(told.len(), 1, "one message for all, once: {told:?}");
    let lines: Vec<&str> = told[0].lines().collect();
    assert!(lines[0].contains("CHILD SAFETY"), "{told:?}");
    assert!(lines[1].contains("CHILD SAFETY") && lines[1].contains("!bad:hs"), "{told:?}");
    assert!(told[0].contains("!other:hs") && told[0].contains("$message-1"), "{told:?}");
    assert!(told[0].contains("https://mm.example/_mm/dashboard/moderation"), "{told:?}");
    for private in [me.as_str(), "@reporter:hs", secret] {
        assert!(!told[0].contains(private), "who reported and their words stay on the page: {told:?}");
    }
    assert_eq!(targets(&s).await[0], "!bad:hs", "first on the page, too");
}

#[tokio::test]
async fn a_message_that_does_not_get_through_is_sent_again() {
    let (s, _turn) = server_or_skip!();
    s.homeserver.add_reports("event_reports", [message_report(1)]);
    s.homeserver.fail_times(OPS, 1);
    check_reports(&s.state).await;
    assert_eq!(told(&s).len(), 0);
    check_reports(&s.state).await;
    assert_eq!(told(&s).len(), 1);

    // Synapse takes a message with a number it has seen for the same message, also after a
    // restart of this server. So no two have the same.
    s.homeserver.add_reports("event_reports", [message_report(2)]);
    check_reports(&s.state).await;
    let sends = s.homeserver.sends("m.room.message");
    let number = |r: &stub_homeserver::Recorded| r.path.rsplit('/').next().unwrap().to_owned();
    assert!(sends.iter().all(|r| number(r).len() > 30), "{sends:?}");
}

/// Two servers on one database look at the same moment: one of them tells it.
#[tokio::test]
async fn two_servers_do_not_tell_the_same() {
    use mm_db::moderation_db::{hand_out, take_for};
    let (s, _turn) = server_or_skip!();
    s.homeserver.add_reports("event_reports", [message_report(1)]);
    s.admin_post("/moderation/reports/sync", json!({})).await;
    let way = "person:@ana:hs".to_owned();
    hand_out(&s.pool, std::slice::from_ref(&way)).await.unwrap();
    let (mut one, mut other) = (s.pool.begin().await.unwrap(), s.pool.begin().await.unwrap());
    assert_eq!(take_for(&mut one, &way).await.unwrap().len(), 1);
    assert_eq!(take_for(&mut other, &way).await.unwrap().len(), 0, "without waiting");
    // The first one did not get its message through.
    one.rollback().await.unwrap();
    assert_eq!(take_for(&mut other, &way).await.unwrap().len(), 1);
}

/// Names who is told from now on.
fn tell_whom(s: &ApiServer, accounts: &[&str], mail: Option<(&str, &str)>) {
    let mut config = (*s.state.config()).clone();
    config.reports.notify_accounts = accounts.iter().map(|a| a.to_string()).collect();
    let (server, address) = mail.unzip();
    config.reports.notify_emails = address.into_iter().map(str::to_owned).collect();
    config.email.smtp_url = server.unwrap_or_default().to_owned();
    config.email.from = "matrixmedia@example.org".into();
    s.state.config_handle.store(config);
}

/// What was sent into rooms, in order: room and text.
fn posted(s: &ApiServer) -> Vec<(String, String)> {
    let sends = s.homeserver.sends("m.room.message");
    let taken = sends.iter().filter(|r| r.event_id.is_some());
    taken
        .map(|r| {
            let room = r.path.split("/rooms/").nth(1).unwrap().split('/').next().unwrap();
            (room.to_owned(), r.body["body"].as_str().unwrap().to_owned())
        })
        .collect()
}

#[tokio::test]
async fn the_admin_is_told_in_a_private_room_and_by_email() {
    let (s, _turn) = server_or_skip!();
    let (mail, server) = stub_mail_server::spawn().await;
    let admin = user("admin");
    tell_whom(&s, &[admin.as_str()], Some((&server, "admin@example.org")));
    signed_in(&s, &user("reporter"));
    let reason = json!({ "reason": "Child safety / CSAE" });
    matrix_report(&s, "rooms/%21bad%3Ahs/report", Some("syt_phone"), reason.clone()).await;
    check_reports(&s.state).await;
    matrix_report(&s, "rooms/%21worse%3Ahs/report", Some("syt_phone"), reason).await;
    check_reports(&s.state).await;

    let made: Vec<_> =
        s.homeserver.recorded().into_iter().filter(|r| r.path.ends_with("/createRoom")).collect();
    assert_eq!(made.len(), 1, "one room for all reports: {made:?}");
    assert_eq!(made[0].body["invite"], json!([admin]));
    assert_eq!(made[0].body["is_direct"], json!(true));
    assert_eq!(made[0].body["name"], "MatrixMedia reports");
    let posted = posted(&s);
    assert_eq!(posted.len(), 2, "{posted:?}");
    assert_eq!(posted[0].0, posted[1].0);
    assert_ne!(posted[0].0, OPS, "the room for alerts is only for when nobody is named");
    assert!(posted[0].1.contains("CHILD SAFETY") && posted[0].1.contains("!bad:hs"), "{posted:?}");

    let mails = mail.taken();
    assert_eq!(mails.len(), 2, "{mails:?}");
    let (to, text) = &mails[0];
    assert_eq!(to, "admin@example.org");
    assert!(text.contains("Subject: CHILD SAFETY: 1 new report on hs"), "{text}");
    assert!(text.contains("- channel: 1"), "{text}");
    assert!(text.contains("Message-ID: <") && text.contains("@example.org>"), "{text}");
    assert!(text.contains("https://mm.example/_mm/dashboard/moderation"), "{text}");
    assert!(!text.contains("!bad:hs") && !text.contains("@reporter"), "no names: {text}");
}

/// One way that does not work holds up no other, and nothing is lost with it.
#[tokio::test]
async fn a_mail_server_that_refuses_is_asked_again_later_and_the_room_is_told_once() {
    let (s, _turn) = server_or_skip!();
    let (mail, server) = stub_mail_server::spawn().await;
    let admin = user("admin");
    tell_whom(&s, &[admin.as_str()], Some((&server, "typo@example.org")));
    mail.refuse(true);
    s.homeserver.add_reports("event_reports", [message_report(1)]);
    for _ in 0..3 {
        check_reports(&s.state).await;
    }
    assert_eq!(posted(&s).len(), 1);
    assert_eq!(mail.visits(), 1, "not every minute");

    // The address is corrected: what nobody got there goes to the new one, at once.
    mail.refuse(false);
    tell_whom(&s, &[admin.as_str()], Some((&server, "admin@example.org")));
    check_reports(&s.state).await;
    let mails = mail.taken();
    assert_eq!(mails.len(), 1, "{mails:?}");
    assert_eq!(mails[0].0, "admin@example.org");
}

#[tokio::test]
async fn a_test_message_says_which_way_works() {
    let (s, _turn) = server_or_skip!();
    let (mail, server) = stub_mail_server::spawn().await;
    let admin = user("admin");
    tell_whom(&s, &[admin.as_str()], Some((&server, "admin@example.org")));
    mail.refuse(true);
    let (status, body) = s.admin_post("/moderation/reports/tell-test", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let told = body["told"].as_array().unwrap();
    assert_eq!((&told[0]["way"], &told[0]["sent"]), (&json!(format!("person:{admin}")), &json!(true)));
    assert_eq!((&told[1]["way"], &told[1]["sent"]), (&json!("email:admin@example.org"), &json!(false)));
    assert!(told[1]["error"].as_str().unwrap().contains("no such person"), "{body}");
    assert_eq!(queue(&s).await.len(), 0, "it is no report");
    let posted = posted(&s);
    assert!(posted[0].1.starts_with("This is a test from hs. Nobody has reported"), "{posted:?}");
}

#[tokio::test]
async fn reports_from_before_a_room_is_named_are_told_later() {
    let (s, _turn) = server_or_skip!();
    s.homeserver.add_reports("event_reports", (1..=40).map(message_report));
    let edit = |room: Option<&str>| {
        let mut config = (*s.state.config()).clone();
        config.matrix.alert_matrix_room = room.map(str::to_owned);
        s.state.config_handle.store(config);
    };
    edit(None);
    check_reports(&s.state).await;
    assert_eq!((told(&s).len(), queue(&s).await.len()), (0, 40));
    edit(Some(OPS));
    check_reports(&s.state).await;
    let told = told(&s);
    assert_eq!(told.len(), 1, "one message, not forty: {told:?}");
    assert!(told[0].contains("40 new reports") && told[0].lines().count() < 20, "{told:?}");
}

// ---- What a moderator does ---------------------------------------------------

#[tokio::test]
async fn a_person_from_another_server_is_kept_out_and_let_in_again() {
    let (s, _turn) = server_or_skip!();
    let far = far_user("rude");
    // As Synapse answers for somebody else's account.
    s.homeserver.fail_always(&format!("/suspend/{far}"));

    assert_eq!(act(&s, "suspend_user", "user", &far).await.0, StatusCode::OK);
    assert!(is_kept_out(&s, &far).await);
    let (channel, _) = s.room().await;
    s.joins(&far, &[channel.as_str()]);
    let start = json!({ "room_id": channel, "media_type": "video", "title": "Here I am" });
    let (status, body) = s.call("POST", "/streams", Some(&far), Some(start)).await;
    assert_eq!((status, &body["message"]), (StatusCode::UNAUTHORIZED, &json!("account suspended")));

    assert_eq!(act(&s, "unsuspend_user", "user", &far).await.0, StatusCode::OK);
    assert!(!is_kept_out(&s, &far).await);
    assert_eq!(actions(&s, "user", &far).await.len(), 2);
}

#[tokio::test]
async fn an_account_of_another_server_cannot_be_closed_here_and_the_answer_says_so() {
    let (s, _turn) = server_or_skip!();
    let far = far_user("rude");
    let (status, body) = act(&s, "deactivate_user", "user", &far).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["message"].as_str().unwrap().contains("another Matrix server"), "{body}");
    assert!(!is_kept_out(&s, &far).await, "nothing happened");
    assert!(actions(&s, "user", &far).await.is_empty());
}

/// Keeping somebody out here does not wait for the homeserver, and the moderator learns that it
/// did not play along.
#[tokio::test]
async fn a_homeserver_that_does_not_answer_does_not_keep_somebody_in() {
    let (s, _turn) = server_or_skip!();
    let near = user("rude");
    s.homeserver.fail_times(&format!("/suspend/{near}"), 2);

    let (status, body) = act(&s, "suspend_user", "user", &near).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body["message"].as_str().unwrap().contains("kept out of MatrixMedia"), "{body}");
    assert!(is_kept_out(&s, &near).await);
    let written = actions(&s, "user", &near).await;
    assert!(written[0]["metadata"]["homeserver_error"].is_string(), "{written:?}");

    // Nor does it keep somebody out for good.
    let (status, body) = act(&s, "unsuspend_user", "user", &near).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body["message"].as_str().unwrap().contains("let into MatrixMedia again"), "{body}");
    assert!(!is_kept_out(&s, &near).await);
    assert_eq!(act(&s, "unsuspend_user", "user", &near).await.0, StatusCode::OK);
}

/// The homeserver is asked several things before a broadcast is there to be ended.
#[tokio::test]
async fn a_broadcast_that_is_just_starting_does_not_slip_through() {
    let (s, _turn) = server_or_skip!();
    let rude = user("rude");
    let (channel, room) = s.room().await;
    s.joins(&rude, &[channel.as_str()]);
    let go_on = s.homeserver.hold("joined_rooms");
    let start = json!({ "room_id": channel, "media_type": "video", "title": "Quick" });
    let suspend = async {
        while !s.homeserver.recorded().iter().any(|r| r.path.contains("joined_rooms")) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let answer = act(&s, "suspend_user", "user", &rude).await.0;
        go_on.send(true).unwrap();
        answer
    };
    let (started, suspended) =
        tokio::join!(s.call("POST", "/streams", Some(&rude), Some(start)), suspend);
    assert_eq!(suspended, StatusCode::OK);
    assert_eq!(started.1["message"], "account suspended", "{started:?}");
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mm_streams WHERE room_id = $1 AND status = 'active'",
    )
    .bind(room)
    .fetch_one(&s.pool)
    .await
    .unwrap();
    assert_eq!(live, 0);
}

#[tokio::test]
async fn a_suspension_ends_the_running_broadcast_and_keeps_its_recording_back() {
    let (s, _turn) = server_or_skip!();
    let (rude, other) = (user("rude"), user("other"));
    let (_, room) = s.room().await;
    let stream = s.stream(room, &rude, None).await;
    let recording = s.recording(&stream, None).await;
    sqlx::query("UPDATE mm_recordings SET status = 'recording' WHERE id = $1")
        .bind(&recording.id)
        .execute(&s.pool)
        .await
        .expect("being made");
    let untouched = s.stream(s.room().await.1, &other, None).await;

    assert_eq!(act(&s, "suspend_user", "user", &rude).await.0, StatusCode::OK);

    assert_eq!(status_of(&s, &stream.id).await, "ended");
    assert_eq!(status_of(&s, &untouched.id).await, "active");
    let hidden: bool = sqlx::query_scalar("SELECT hidden FROM mm_recordings WHERE id = $1")
        .bind(&recording.id)
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert!(hidden);
    let written = actions(&s, "user", &rude).await;
    assert_eq!(written[0]["metadata"]["ended_streams"], json!([stream.id]), "{written:?}");
    assert_eq!(written[0]["metadata"]["withheld_recordings"], json!([recording.id]), "{written:?}");
}

async fn status_of(s: &ApiServer, stream: &str) -> String {
    sqlx::query_scalar("SELECT status FROM mm_streams WHERE id = $1")
        .bind(stream)
        .fetch_one(&s.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_suspended_account_takes_no_subscription() {
    let (s, _turn) = server_or_skip!();
    let (creator, rude) = (user("creator"), user("rude"));
    let tier = json!({
        "name": "Free", "tier_level": 1, "price_cents": 0, "permissions": { "can_read": true },
    });
    let (_, tier) = s.call("POST", "/creator/tiers", Some(&creator), Some(tier)).await;
    let take = json!({ "tier_id": tier["id"] });
    assert_eq!(act(&s, "suspend_user", "user", &rude).await.0, StatusCode::OK);
    let (status, body) = s.call("POST", "/subscriptions", Some(&rude), Some(take.clone())).await;
    assert_eq!((status, &body["message"]), (StatusCode::UNAUTHORIZED, &json!("account suspended")));

    assert_eq!(act(&s, "unsuspend_user", "user", &rude).await.0, StatusCode::OK);
    let (status, body) = s.call("POST", "/subscriptions", Some(&rude), Some(take)).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Nor another one, when it has one.
    let more = json!({
        "name": "More", "tier_level": 2, "price_cents": 0, "permissions": { "can_read": true },
    });
    let (_, more) = s.call("POST", "/creator/tiers", Some(&creator), Some(more)).await;
    assert_eq!(act(&s, "suspend_user", "user", &rude).await.0, StatusCode::OK);
    let change = format!("/subscriptions/{}/change-tier", body["subscription_id"].as_str().unwrap());
    let to = json!({ "tier_id": more["id"] });
    let (status, body) = s.call("POST", &change, Some(&rude), Some(to)).await;
    assert_eq!((status, &body["message"]), (StatusCode::UNAUTHORIZED, &json!("account suspended")));
}

#[tokio::test]
async fn a_suspended_account_is_not_let_into_a_tier() {
    let (s, _turn) = server_or_skip!();
    let (creator, rude) = (user("creator"), user("rude"));
    let tier = json!({
        "name": "Friends", "tier_level": 1, "price_cents": 0, "needs_approval": true,
        "permissions": { "can_read": true },
    });
    let (_, tier) = s.call("POST", "/creator/tiers", Some(&creator), Some(tier)).await;
    let ask = format!("/tiers/{}/request", tier["id"].as_str().unwrap());
    let (status, body) = s.call("POST", &ask, Some(&rude), Some(json!({}))).await;
    assert!(status.is_success(), "{body}");
    assert_eq!(act(&s, "suspend_user", "user", &rude).await.0, StatusCode::OK);
    let (_, asked) = s.call("GET", "/creator/me/tier-requests", Some(&creator), None).await;
    let id = asked["requests"][0]["id"].as_str().unwrap_or_else(|| panic!("{asked}"));
    let accept = format!("/creator/me/tier-requests/{id}/accept");
    let (status, body) = s.call("POST", &accept, Some(&creator), None).await;
    assert_eq!(
        (status, &body["message"]),
        (StatusCode::FORBIDDEN, &json!("Their account is suspended"))
    );
}

#[tokio::test]
async fn what_is_done_outside_of_the_moderation_page_is_written_down_too() {
    let (s, _turn) = server_or_skip!();
    let host = user("host");
    let stream = s.stream(s.room().await.1, &host, None).await;
    let recording = s.recording(&stream, None).await;
    let other = s.stream(s.room().await.1, &host, None).await;

    assert_eq!(s.admin_delete(&format!("/streams/{}", stream.id)).await.0, StatusCode::OK);
    assert_eq!(s.admin_delete(&format!("/recordings/{}", recording.id)).await.0, StatusCode::OK);
    let close = format!("/synapse/deactivate/{}", urlencoding::encode(&host));
    assert_eq!(s.admin_post(&close, json!({})).await.0, StatusCode::OK);

    for (action, kind, target) in [
        ("force_stop_stream", "stream", &stream.id),
        ("delete_recording", "recording", &recording.id),
        ("deactivate_user", "user", &host),
    ] {
        let written = actions(&s, kind, target).await;
        assert_eq!(written.len(), 1, "{action}: {written:?}");
        assert_eq!(written[0]["action_type"], action);
        assert_eq!(written[0]["operator_id"], "@operator:hs");
        assert!(!written[0]["reason"].as_str().unwrap().is_empty());
    }
    assert_eq!(status_of(&s, &other.id).await, "ended", "a closed account does not go on");
}
