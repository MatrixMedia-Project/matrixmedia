//! Taking reported content away: a message goes with its edits, nobody on this server can load its
//! files any more, and where that is not possible the page is told why. Through the real routes
//! and a real Postgres (`just test-db`), with a stub homeserver that answers as Synapse 1.163.0
//! was measured to, also where its answer is not the truth.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use api_server::{ApiServer, start_with, user};
use axum::http::StatusCode;
use serde_json::{Value, json};
use stub_homeserver::chat::{File, Message, Room};
use uuid::Uuid;

async fn server() -> Option<ApiServer> {
    let s = start_with(|config| config.matrix.server_name = "hs".into()).await?;
    s.homeserver.open_chat(s.state.hs_client.bot_user_id());
    Some(s)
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

fn far_user() -> String {
    format!("@far-{}:elsewhere.example", Uuid::new_v4().simple())
}

/// A channel of room version `version`, with the bot at `bot_level` in it (`None`: without it).
fn channel(s: &ApiServer, version: &str, bot_level: Option<i64>) -> String {
    let id = format!("!{}:hs", Uuid::new_v4().simple());
    let room = Room { version: version.into(), bot_level, ..Room::default() };
    s.homeserver.with_chat(|c| c.rooms.insert(id.clone(), room));
    id
}

fn with_bot(s: &ApiServer) -> String {
    channel(s, "12", Some(100))
}

fn post(s: &ApiServer, room: &str, author: &str, kind: &str, content: Value) -> String {
    let id = format!("${}", Uuid::new_v4().simple());
    s.homeserver.with_chat(|c| {
        let sent_at = 1_790_000_000_000 + c.messages.len() as i64;
        c.messages.push(Message {
            id: id.clone(),
            room: room.into(),
            author: author.into(),
            sent_at,
            kind: kind.into(),
            content,
            deleted: false,
        });
    });
    id
}

fn say(s: &ApiServer, room: &str, author: &str, text: &str) -> String {
    post(s, room, author, "m.room.message", json!({ "msgtype": "m.text", "body": text }))
}

fn edit_of(of: &str, new: &Value) -> Value {
    let fallback = format!("* {}", new["body"].as_str().unwrap());
    json!({
        "msgtype": "m.text", "body": fallback, "m.new_content": new,
        "m.relates_to": { "rel_type": "m.replace", "event_id": of },
    })
}

fn edit(s: &ApiServer, room: &str, author: &str, of: &str, new: Value) -> String {
    post(s, room, author, "m.room.message", edit_of(of, &new))
}

/// A file that `by` has uploaded to `server`. It is here.
fn file(s: &ApiServer, server: &str, by: &str) -> String {
    let uri = format!("mxc://{server}/{}", Uuid::new_v4().simple());
    let file = File {
        uploaded_by: (server == "hs").then(|| by.into()),
        name: "holiday.png".into(),
        media_type: "image/png".into(),
        size: 12_420,
        locked: false,
        protected: false,
        hash: uri.clone(),
    };
    s.homeserver.with_chat(|c| c.files.insert(uri.clone(), file));
    uri
}

fn picture(url: &str, preview: &str) -> Value {
    json!({
        "msgtype": "m.image", "body": "holiday.png", "url": url,
        "info": { "mimetype": "image/png", "thumbnail_url": preview },
    })
}

fn is_locked(s: &ApiServer, uri: &str) -> bool {
    s.homeserver.with_chat(|c| c.is_locked(uri))
}

fn is_deleted(s: &ApiServer, message: &str) -> bool {
    s.homeserver.with_chat(|c| c.is_deleted(message))
}

/// Somebody has reported `message`.
async fn report(s: &ApiServer, message: &str, reason: &str) -> String {
    let m = s.homeserver.with_chat(|c| c.messages.iter().find(|m| m.id == message).unwrap().clone());
    let id = mm_db::moderation_db::insert_report(
        &s.pool,
        &mm_db::moderation_db::NewReport {
            source: "matrix",
            target_type: "event",
            target_id: &m.id,
            room_id: Some(&m.room),
            reported_user_id: Some(&m.author),
            reporter_id: Some("@reporter:hs"),
            reason,
            details: None,
            in_synapse: None,
        },
    )
    .await
    .unwrap();
    id.unwrap().to_string()
}

async fn content(s: &ApiServer, report: &str) -> Value {
    let (status, body) = s.admin_get(&format!("/moderation/reports/{report}/content")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn act_because(s: &ApiServer, action: &str, message: &str, report: &str, reason: &str) -> (StatusCode, Value) {
    s.admin_post(
        "/moderation/actions",
        json!({
            "action_type": action, "target_type": "event", "target_id": message,
            "report_id": report, "reason": reason,
        }),
    )
    .await
}

async fn act(s: &ApiServer, action: &str, message: &str, report: &str) -> (StatusCode, Value) {
    act_because(s, action, message, report, "a test").await
}

/// The report as it stands now, and what was done about it, the newest first.
async fn outcome(s: &ApiServer, report: &str) -> (String, Vec<Value>) {
    let (status, body) = s.admin_get(&format!("/moderation/reports/{report}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let actions = body["actions"].as_array().unwrap().clone();
    (body["report"]["status"].as_str().unwrap().to_owned(), actions)
}

async fn kept(s: &ApiServer, message: &str) -> Option<String> {
    sqlx::query_scalar("SELECT event FROM mm_moderation_kept_messages WHERE event_id = $1")
        .bind(message)
        .fetch_optional(&s.pool)
        .await
        .unwrap()
}

// ---- What the page shows -----------------------------------------------------

#[tokio::test]
async fn the_page_is_told_what_was_written_and_what_kind_of_file_it_is() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let (url, preview) = (file(&s, "hs", &ana), file(&s, "hs", &ana));
    let message = post(&s, &room, &ana, "m.room.message", picture(&url, &preview));
    edit(&s, &room, &ana, &message, json!({ "msgtype": "m.text", "body": "something worse" }));
    let shown = content(&s, &report(&s, &message, "Spam").await).await;

    assert_eq!(shown["state"], "shown", "{shown}");
    assert_eq!(shown["versions"], json!([["holiday.png"], ["something worse"]]));
    assert_eq!((&shown["maybe_more"], &shown["more_files"]), (&json!(false), &json!(0)));
    assert_eq!((&shown["can_delete"], &shown["why_not"]), (&json!(true), &Value::Null));
    let files = shown["files"].as_array().unwrap();
    assert_eq!(
        *files.iter().find(|f| f["uri"] == json!(url)).unwrap(),
        json!({
            "uri": url, "name": "holiday.png", "media_type": "image/png", "size": 12420,
            "uploaded_by": ana, "state": "open",
        })
    );
    assert_eq!(files.len(), 2, "with the small preview: {shown}");
}

#[tokio::test]
async fn an_encrypted_message_cannot_be_read_but_deleted() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let secret = json!({ "algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "AwgA" });
    let message = post(&s, &room, &ana, "m.room.encrypted", secret);
    let id = report(&s, &message, "Spam").await;
    let shown = content(&s, &id).await;
    assert_eq!((&shown["state"], &shown["can_delete"]), (&json!("encrypted"), &json!(true)), "{shown}");
    assert_eq!((&shown["versions"], &shown["files"]), (&json!([]), &json!([])));
    assert_eq!(act(&s, "delete_message", &message, &id).await.0, StatusCode::OK);
    assert!(is_deleted(&s, &message));
}

#[tokio::test]
async fn a_message_that_synapse_does_not_know_is_no_error() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let message = say(&s, &room, &ana, "hello");
    let id = report(&s, &message, "Spam").await;
    s.homeserver.with_chat(|c| c.messages.clear());
    let shown = content(&s, &id).await;
    assert_eq!((&shown["state"], &shown["can_delete"]), (&json!("unknown"), &json!(false)), "{shown}");
}

// ---- Deleting a message --------------------------------------------------------

#[tokio::test]
async fn a_message_goes_with_its_edits_and_all_their_files() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let files: Vec<String> = (0..4).map(|_| file(&s, "hs", &ana)).collect();
    let message = post(&s, &room, &ana, "m.room.message", picture(&files[0], &files[1]));
    let first = edit(&s, &room, &ana, &message, picture(&files[2], &files[1]));
    let second = edit(&s, &room, &ana, &message, picture(&files[3], &files[1]));
    let other = say(&s, &room, &ana, "harmless");
    let id = report(&s, &message, "Spam").await;

    let (status, body) = act(&s, "delete_message", &message, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for m in [&message, &first, &second] {
        assert!(is_deleted(&s, m));
    }
    for f in &files {
        assert!(is_locked(&s, f));
    }
    assert!(!is_deleted(&s, &other));

    let (state, done) = outcome(&s, &id).await;
    assert_eq!((state.as_str(), done.len()), ("actioned", 1));
    let noted = &done[0]["metadata"];
    assert_eq!(done[0]["action_type"], "delete_message");
    assert_eq!((&noted["room_id"], &noted["author"]), (&json!(room), &json!(ana)), "{noted}");
    assert_eq!((&noted["versions"], &noted["by"]), (&json!(3), &json!("bot")), "{noted}");
    assert!(noted["unfinished"].is_null());
    assert!(noted["sent_at"].is_i64());
    let mut written: Vec<&str> =
        noted["files"].as_array().unwrap().iter().map(|f| f.as_str().unwrap()).collect();
    written.sort_unstable();
    let mut all: Vec<&str> = files.iter().map(String::as_str).collect();
    all.sort_unstable();
    assert_eq!(written, all);
    assert_eq!(kept(&s, &message).await, None, "only what is about a child is kept");

    // Whoever stops in the middle has locked the file first: a deleted message names no file.
    let calls = s.homeserver.recorded();
    let at = |part: &str| calls.iter().position(|r| r.path.contains(part)).unwrap();
    assert!(at("/media/quarantine/") < at("/redact/"));
    let told = calls.iter().find(|r| r.path.contains("/redact/")).unwrap();
    assert_eq!(told.body, json!({ "reason": "Removed by the operators" }), "everybody can read it");
}

#[tokio::test]
async fn without_the_bot_it_is_deleted_in_the_name_of_its_author() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), channel(&s, "12", None));
    let before = say(&s, &room, &ana, "before");
    let message = say(&s, &room, &ana, "bad");
    let after = say(&s, &room, &ana, "after");
    let id = report(&s, &message, "Spam").await;
    assert_eq!(content(&s, &id).await["can_delete"], true);
    let (status, body) = act(&s, "delete_message", &message, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(is_deleted(&s, &message));
    assert!(!is_deleted(&s, &before) && !is_deleted(&s, &after), "only this one");
    assert_eq!(outcome(&s, &id).await.1[0]["metadata"]["by"], "author");
}

/// The bot may be there and have no rights.
#[tokio::test]
async fn a_bot_without_the_right_is_as_good_as_none() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), channel(&s, "12", Some(0)));
    let message = say(&s, &room, &ana, "bad");
    let id = report(&s, &message, "Spam").await;
    assert_eq!(act(&s, "delete_message", &message, &id).await.0, StatusCode::OK);
    assert!(is_deleted(&s, &message));
}

/// Nothing is done, and the reason says what to do instead.
async fn cannot_be_deleted(s: &ApiServer, message: &str, why: &str) {
    let id = report(s, message, "Spam").await;
    let shown = content(s, &id).await;
    assert_eq!(shown["can_delete"], false, "{shown}");
    assert!(shown["why_not"].as_str().unwrap().contains(why), "{shown}");
    let (status, body) = act(s, "delete_message", message, &id).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["message"].as_str().unwrap().contains(why), "{body}");
    let (state, done) = outcome(s, &id).await;
    assert_eq!((state.as_str(), done.len()), ("open", 0));
    assert!(s.homeserver.with_chat(|c| c.messages.iter().all(|m| !m.deleted)), "nothing was deleted");
    assert!(s.homeserver.with_chat(|c| c.files.values().all(|f| !f.locked)), "nothing was locked");
}

#[tokio::test]
async fn without_the_bot_a_message_from_another_server_stays() {
    let s = server_or_skip!();
    let (far, room) = (far_user(), channel(&s, "12", None));
    let (url, preview) = (file(&s, "elsewhere.example", &far), file(&s, "elsewhere.example", &far));
    let message = post(&s, &room, &far, "m.room.message", picture(&url, &preview));
    cannot_be_deleted(&s, &message, "another Matrix server").await;

    // The files can go all the same.
    let id = report(&s, &message, "Spam").await;
    assert_eq!(act(&s, "lock_files", &message, &id).await.0, StatusCode::OK);
    assert!(is_locked(&s, &url) && is_locked(&s, &preview));
    assert_eq!(outcome(&s, &id).await.0, "actioned");
}

#[tokio::test]
async fn without_the_bot_a_poll_stays() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), channel(&s, "12", None));
    let poll = json!({ "org.matrix.msc3381.poll.start": { "question": { "body": "bad?" } } });
    let message = post(&s, &room, &ana, "org.matrix.msc3381.poll.start", poll);
    cannot_be_deleted(&s, &message, "poll").await;
    let shown = content(&s, &report(&s, &message, "Spam").await).await;
    assert_eq!(shown["versions"], json!([["bad?"]]), "{shown}");
}

#[tokio::test]
async fn in_an_old_channel_the_message_of_a_suspended_account_stays() {
    let s = server_or_skip!();
    let ana = user("ana");
    s.homeserver.with_chat(|c| c.suspended.insert(ana.clone()));
    let old = say(&s, &channel(&s, "10", None), &ana, "bad");
    cannot_be_deleted(&s, &old, "suspended").await;
    for room in [channel(&s, "12", None), channel(&s, "10", Some(100))] {
        let message = say(&s, &room, &ana, "bad");
        let id = report(&s, &message, "Spam").await;
        assert_eq!(act(&s, "delete_message", &message, &id).await.0, StatusCode::OK);
        assert!(is_deleted(&s, &message));
    }
}

/// It would not limit the deletion to this message: up to 1000 would go.
#[tokio::test]
async fn an_older_synapse_is_not_asked_to_delete() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), channel(&s, "12", None));
    let message = say(&s, &room, &ana, "bad");
    say(&s, &room, &ana, "harmless");
    for old in ["1.156.0", "1.99.0rc1", "what?"] {
        s.homeserver.with_chat(|c| c.synapse = old.into());
        cannot_be_deleted(&s, &message, "1.157").await;
    }
    s.homeserver.with_chat(|c| c.synapse = "1.157.0rc1 (b=release)".into());
    let id = report(&s, &message, "Spam").await;
    assert_eq!(act(&s, "delete_message", &message, &id).await.0, StatusCode::OK);
}

/// For Synapse the time 0 is no time, and then all messages would go.
#[tokio::test]
async fn a_message_without_a_time_is_not_deleted_by_its_time() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), channel(&s, "12", None));
    let message = say(&s, &room, &ana, "bad");
    say(&s, &room, &ana, "harmless");
    s.homeserver.with_chat(|c| c.messages[0].sent_at = 0);
    cannot_be_deleted(&s, &message, "time").await;
}

#[tokio::test]
async fn an_edit_without_a_time_takes_nothing_else_along() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), channel(&s, "12", None));
    let message = say(&s, &room, &ana, "bad");
    let harmless = say(&s, &room, &ana, "harmless");
    edit(&s, &room, &ana, &message, json!({ "msgtype": "m.text", "body": "worse" }));
    s.homeserver.with_chat(|c| c.messages[2].sent_at = 0);
    let id = report(&s, &message, "Spam").await;
    assert!(act(&s, "delete_message", &message, &id).await.0.is_server_error());
    assert!(!is_deleted(&s, &harmless));
    assert_eq!(outcome(&s, &id).await.0, "open");
}

#[tokio::test]
async fn what_the_author_has_deleted_before_still_gives_its_files() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let url = file(&s, "hs", &ana);
    let message = post(&s, &room, &ana, "m.room.message", picture(&url, &url));
    s.homeserver.with_chat(|c| c.messages[0].deleted = true);
    let id = report(&s, &message, "Spam").await;
    let shown = content(&s, &id).await;
    assert_eq!((&shown["state"], &shown["can_delete"]), (&json!("deleted"), &json!(false)), "{shown}");
    assert_eq!(shown["files"][0]["state"], "open");
    assert_eq!(act(&s, "lock_files", &message, &id).await.0, StatusCode::OK);
    assert!(is_locked(&s, &url));
}

// ---- Synapse's yes is not the truth ----------------------------------------------

#[tokio::test]
async fn a_file_that_stays_open_is_named_and_the_report_stays_open() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let (url, preview) = (file(&s, "hs", &ana), file(&s, "hs", &ana));
    s.homeserver.with_chat(|c| c.files.get_mut(&url).unwrap().protected = true);
    let message = post(&s, &room, &ana, "m.room.message", picture(&url, &preview));
    let id = report(&s, &message, "Spam").await;
    let (status, body) = act(&s, "delete_message", &message, &id).await;
    assert!(status.is_server_error(), "{status} {body}");
    assert!(body["message"].as_str().unwrap().contains("protected"), "{body}");
    assert!(is_deleted(&s, &message) && is_locked(&s, &preview), "what is possible was done");
    let (state, done) = outcome(&s, &id).await;
    assert_eq!((state.as_str(), done.len()), ("open", 1));
    assert_eq!(done[0]["metadata"]["files"], json!([preview]));
    assert_eq!(done[0]["metadata"]["files_not_locked"], json!([url]));
}

/// The list of actions must not look as if it had worked, and the next try does the rest.
#[tokio::test]
async fn a_message_that_stays_is_named_and_can_be_tried_again() {
    let s = server_or_skip!();
    let ana = user("ana");
    for room in [with_bot(&s), channel(&s, "12", None)] {
        let url = file(&s, "hs", &ana);
        let message = post(&s, &room, &ana, "m.room.message", picture(&url, &url));
        let worse = edit(&s, &room, &ana, &message, json!({ "msgtype": "m.text", "body": "worse" }));
        let id = report(&s, &message, "Spam").await;
        for (stays, goes) in [(&worse, &message), (&message, &worse)] {
            s.homeserver.with_chat(|c| {
                c.stays = [stays.clone()].into();
                c.messages.iter_mut().filter(|m| [&message, &worse].contains(&&m.id)).for_each(|m| m.deleted = false);
            });
            let (status, body) = act(&s, "delete_message", &message, &id).await;
            assert!(status.is_server_error(), "{status} {body}");
            assert!(body["message"].as_str().unwrap().contains("still there"), "{body}");
            assert!(is_deleted(&s, goes), "one that stays does not keep the other");
            let (state, done) = outcome(&s, &id).await;
            assert_eq!(state, "open");
            assert!(done[0]["metadata"]["unfinished"][0].as_str().unwrap().contains("still there"), "{done:?}");
        }
        s.homeserver.with_chat(|c| c.stays.clear());
        assert_eq!(act(&s, "delete_message", &message, &id).await.0, StatusCode::OK);
        assert!(is_deleted(&s, &message) && is_deleted(&s, &worse));
        assert_eq!(outcome(&s, &id).await.0, "actioned");
        // Locked with the first try, and still known after the others.
        assert_eq!(act(&s, "unlock_files", &message, &id).await.0, StatusCode::OK);
        assert!(!is_locked(&s, &url));
    }
}

#[tokio::test]
async fn a_file_that_may_be_locked_can_be_unlocked() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let url = file(&s, "hs", &ana);
    let message = post(&s, &room, &ana, "m.room.message", picture(&url, &url));
    let id = report(&s, &message, "Spam").await;
    s.homeserver.with_chat(|c| c.broken = Some("media/quarantine".into()));
    let (status, body) = act(&s, "delete_message", &message, &id).await;
    assert!(status.is_server_error() && body["message"].as_str().unwrap().contains("may not be locked"), "{body}");
    assert!(is_deleted(&s, &message), "the message goes all the same");
    assert_eq!(outcome(&s, &id).await.1[0]["metadata"]["files_unclear"], json!([url]));
    s.homeserver.with_chat(|c| {
        c.broken = None;
        c.files.get_mut(&url).unwrap().locked = true;
    });
    assert_eq!(act(&s, "unlock_files", &message, &id).await.0, StatusCode::OK);
    assert!(!is_locked(&s, &url));
}

// ---- An author who works against it -------------------------------------------------

/// Synapse names no edit of a message that is deleted.
#[tokio::test]
async fn an_edit_does_not_hide_behind_a_deleted_message() {
    let s = server_or_skip!();
    let ana = user("ana");
    for room in [with_bot(&s), channel(&s, "12", None)] {
        let (bad, worse) = (file(&s, "hs", &ana), file(&s, "hs", &ana));
        let message = say(&s, &room, &ana, "harmless");
        let gone = edit(&s, &room, &ana, &message, picture(&worse, &worse));
        say(&s, &room, &ana, "something else");
        say(&s, &room, &ana, "and more");
        let there = edit(&s, &room, &ana, &message, picture(&bad, &bad));
        s.homeserver.with_chat(|c| {
            c.messages.iter_mut().filter(|m| [&message, &gone].contains(&&m.id)).for_each(|m| m.deleted = true);
        });
        let id = report(&s, &message, "Spam").await;
        let shown = content(&s, &id).await;
        assert_eq!((&shown["state"], &shown["can_delete"]), (&json!("deleted"), &json!(true)), "{shown}");
        assert_eq!(shown["files"].as_array().unwrap().len(), 2, "{shown}");
        let (status, body) = act(&s, "delete_message", &message, &id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(is_deleted(&s, &there) && is_locked(&s, &bad) && is_locked(&s, &worse));
    }
}

/// What people see now is never missed, however much the author has written. What may be missing is
/// said, and then the report is not closed.
#[tokio::test]
async fn nothing_hides_behind_very_many_messages() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let url = file(&s, "hs", &ana);
    let message = say(&s, &room, &ana, "harmless");
    for _ in 0..30 {
        say(&s, &room, &ana, "one of many");
    }
    let bad = edit(&s, &room, &ana, &message, picture(&url, &url));
    let id = report(&s, &message, "Spam").await;
    let shown = content(&s, &id).await;
    assert_eq!((&shown["maybe_more"], &shown["versions"][1]), (&json!(true), &json!(["holiday.png"])), "{shown}");
    for action in ["lock_files", "delete_message"] {
        let (status, body) = act(&s, action, &message, &id).await;
        assert!(status.is_server_error() && body["message"].as_str().unwrap().contains("Not all messages"), "{body}");
        assert!(is_locked(&s, &url));
        assert_eq!(outcome(&s, &id).await.0, "open");
    }
    assert!(is_deleted(&s, &message) && is_deleted(&s, &bad));
}

/// Another server can say of an edit that it is older than its message.
#[tokio::test]
async fn an_edit_is_found_also_before_its_message() {
    let s = server_or_skip!();
    let (far, room) = (far_user(), with_bot(&s));
    let message = format!("${}", Uuid::new_v4().simple());
    let bad = edit(&s, &room, &far, &message, json!({ "msgtype": "m.text", "body": "bad" }));
    s.homeserver.with_chat(|c| {
        let (id, kind) = (message.clone(), "m.room.message".to_owned());
        let content = json!({ "msgtype": "m.text", "body": "harmless" });
        let (room, author) = (room.clone(), far.clone());
        c.messages.push(Message { id, room, author, sent_at: 1_790_000_000_001, kind, content, deleted: true });
    });
    let id = report(&s, &message, "Spam").await;
    assert_eq!(act(&s, "delete_message", &message, &id).await.0, StatusCode::OK);
    assert!(is_deleted(&s, &bad));
}

#[tokio::test]
async fn an_edit_that_is_made_meanwhile_goes_too() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let url = file(&s, "hs", &ana);
    let message = say(&s, &room, &ana, "bad");
    let late = |n: usize, new: Value| Message {
        id: format!("${}-late-{n}", message.trim_start_matches('$')),
        room: room.clone(),
        author: ana.clone(),
        sent_at: 1_800_000_000_000 + n as i64,
        kind: "m.room.message".into(),
        content: edit_of(&message, &new),
        deleted: false,
    };
    s.homeserver.with_chat(|c| c.sent_meanwhile = vec![late(0, picture(&url, &url))]);
    let id = report(&s, &message, "Spam").await;
    let (status, body) = act(&s, "delete_message", &message, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(is_locked(&s, &url));
    assert!(s.homeserver.with_chat(|c| c.messages.iter().all(|m| m.deleted)));

    // It ends also with somebody who never stops, and then it says so.
    let text = |n| late(n, json!({ "msgtype": "m.text", "body": "again" }));
    s.homeserver.with_chat(|c| {
        c.messages[0].deleted = false;
        c.sent_meanwhile = (1..20).map(text).collect();
    });
    let (status, body) = act(&s, "delete_message", &message, &id).await;
    assert!(status.is_server_error() && body["message"].as_str().unwrap().contains("being changed"), "{body}");
}

#[tokio::test]
async fn nobody_gets_the_files_of_others_locked_where_no_app_shows_them() {
    let s = server_or_skip!();
    let (ana, room, bystander) = (user("ana"), with_bot(&s), user("bystander"));
    let theirs = file(&s, "hs", &bystander);
    let hidden = [
        json!({ "msgtype": "m.text", "body": theirs, "url": theirs, "info": { "thumbnail_url": theirs } }),
        json!({ "msgtype": "m.text", "body": "x", "media": [{ "mxc": theirs }], "thumbnail": { "mxc": theirs } }),
        json!({ "msgtype": "m.text", "body": "x", "m.new_content": picture(&theirs, &theirs) }),
        json!({ "msgtype": "m.text", "body": "x", "formatted_body": format!("<img src=\"{theirs}\">") }),
        json!({
            "msgtype": "m.text", "body": "x", "format": "org.matrix.custom.html",
            "formatted_body": format!("{theirs} <code>&lt;img src=\"{theirs}\"&gt;</code>"),
        }),
        json!({ "msgtype": "m.image", "body": "x", "url": "https://elsewhere.example/x", "example.hidden": theirs }),
        // An answer quotes what it answers, for apps that cannot show answers.
        json!({
            "msgtype": "m.text", "body": "x", "format": "org.matrix.custom.html",
            "formatted_body": format!("<mx-reply><blockquote><img src='{theirs}'></blockquote></mx-reply>x"),
            "m.relates_to": { "m.in_reply_to": { "event_id": "$other" } },
        }),
    ];
    for content_of in hidden {
        let message = post(&s, &room, &ana, "m.room.message", content_of);
        let id = report(&s, &message, "Spam").await;
        assert_eq!(act(&s, "delete_message", &message, &id).await.0, StatusCode::OK);
        assert!(!is_locked(&s, &theirs));
    }
}

/// Apps put an address into their link as it is, and Synapse understands more than one spelling.
#[tokio::test]
async fn another_spelling_does_not_save_a_file() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let (one, two) = (file(&s, "hs", &ana), file(&s, "hs", &ana));
    let first = format!("{}?x=1", one.replace("mxc://hs/", "mxc://%68s/"));
    let second = json!({
        "msgtype": "m.text", "body": "x", "format": "org.matrix.custom.html",
        "formatted_body": format!("<img src=\"{}/name.png\">", two.replace("mxc:", "mxc&colon;")),
    });
    for shown in [picture(&first, &first), second] {
        let message = post(&s, &room, &ana, "m.room.message", shown);
        let id = report(&s, &message, "Spam").await;
        assert_eq!(act(&s, "delete_message", &message, &id).await.0, StatusCode::OK);
    }
    assert!(is_locked(&s, &one) && is_locked(&s, &two));

    // What cannot be read is said, and the report stays open.
    let message = post(&s, &room, &ana, "m.room.message", picture("mxc://hs/a%2Fb", "mxc://hs/a%2Fb"));
    let id = report(&s, &message, "Spam").await;
    assert_eq!(content(&s, &id).await["odd_files"], 1);
    let (status, body) = act(&s, "delete_message", &message, &id).await;
    assert!(status.is_server_error() && body["message"].as_str().unwrap().contains("cannot be read"), "{body}");
    assert!(is_deleted(&s, &message));
    assert_eq!(outcome(&s, &id).await.0, "open");
}

/// Every wrong address costs a look at Synapse.
#[tokio::test]
async fn a_message_with_very_many_files_can_be_opened() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let html: String = (0..500).map(|n| format!("<img src=\"mxc://a/{n}\">")).collect();
    let many = json!({
        "msgtype": "m.text", "body": "x", "format": "org.matrix.custom.html", "formatted_body": html,
    });
    let message = post(&s, &room, &ana, "m.room.message", many);
    let shown = content(&s, &report(&s, &message, "Spam").await).await;
    assert_eq!(shown["files"].as_array().unwrap().len(), 30);
    assert_eq!((&shown["more_files"], &shown["can_delete"]), (&json!(470), &json!(true)));
}

/// The useless addresses come first in the alphabet.
#[tokio::test]
async fn a_file_does_not_hide_behind_useless_addresses() {
    let s = server_or_skip!();
    let (ana, room, bystander) = (user("ana"), channel(&s, "12", None), user("bystander"));
    let (theirs, locked) = (file(&s, "hs", &bystander), file(&s, "hs", &ana));
    let own: Vec<String> = (0..5).map(|_| file(&s, "hs", &ana)).collect();
    s.homeserver.with_chat(|c| c.files.get_mut(&locked).unwrap().locked = true);
    let mut html: String = (0..100).map(|n| format!("<img src=mxc://0/{n}>")).collect();
    for uri in own.iter().chain([&theirs, &locked]) {
        html.push_str(&format!("<img src={uri}>"));
    }
    let many = json!({
        "msgtype": "m.text", "body": "x", "format": "org.matrix.custom.html", "formatted_body": html,
    });
    let message = post(&s, &room, &ana, "m.room.message", many);
    let shown = content(&s, &report(&s, &message, "Spam").await).await;
    let first: Vec<&Value> = shown["files"].as_array().unwrap().iter().take(7).map(|f| &f["uri"]).collect();
    assert_eq!((first[0], first[6]), (&json!(theirs), &json!(locked)), "{shown}");
    assert!(own.iter().all(|uri| first[1..6].contains(&&json!(uri))), "{shown}");
}

/// Then the page still has its buttons.
#[tokio::test]
async fn a_file_that_synapse_says_nothing_about_does_not_keep_the_message() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let url = file(&s, "hs", &ana);
    let message = post(&s, &room, &ana, "m.room.message", picture(&url, &url));
    s.homeserver.with_chat(|c| c.broken = Some("v1/media/".into()));
    let shown = content(&s, &report(&s, &message, "Spam").await).await;
    assert_eq!((&shown["files"][0]["state"], &shown["can_delete"]), (&json!("unknown"), &json!(true)), "{shown}");
}

#[tokio::test]
async fn a_synapse_that_cannot_show_deleted_messages_is_good_enough() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    s.homeserver.with_chat(|c| c.knows_fetch_event = false);
    let message = say(&s, &room, &ana, "bad");
    let id = report(&s, &message, "Spam").await;
    assert_eq!(content(&s, &id).await["versions"], json!([["bad"]]));
    assert_eq!(act(&s, "delete_message", &message, &id).await.0, StatusCode::OK);
}

/// A file of another server that nobody here has loaded. Without the message nobody finds it.
#[tokio::test]
async fn a_file_that_is_not_here_is_no_reason_to_keep_the_report_open() {
    let s = server_or_skip!();
    let (far, room) = (far_user(), with_bot(&s));
    let gone = "mxc://elsewhere.example/neverLoadedHere";
    let message = post(&s, &room, &far, "m.room.message", picture(gone, gone));
    let id = report(&s, &message, "Spam").await;
    assert_eq!(content(&s, &id).await["files"][0]["state"], "not_here");

    let (status, body) = act(&s, "lock_files", &message, &id).await;
    assert!(status.is_server_error(), "with the message there, people can still load it: {body}");
    assert_eq!(outcome(&s, &id).await.0, "open");

    let (status, body) = act(&s, "delete_message", &message, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["note"].as_str().unwrap().contains("another server"), "{body}");
    assert_eq!(outcome(&s, &id).await.0, "actioned");
}

// ---- Which files ------------------------------------------------------------------

#[tokio::test]
async fn every_file_that_an_app_shows_is_locked() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let new = || file(&s, "hs", &ana);
    let (sealed, preview, inline, posted, sticker, one_of_many) = (new(), new(), new(), new(), new(), new());
    for (kind, shown) in [
        ("m.room.message", json!({
            "msgtype": "m.video", "body": "x", "file": { "url": sealed },
            "info": { "thumbnail_file": { "url": preview } },
        })),
        ("m.room.message", json!({
            "msgtype": "m.text", "body": "x", "format": "org.matrix.custom.html",
            // No answer, so this part is shown like the rest.
            "formatted_body": format!("<mx-reply><b>x</b><IMG alt='>' SRC={inline}></mx-reply>"),
        })),
        ("com.steegler.matrixmedia.feed.post", json!({ "text": "x", "media": [{ "kind": "image", "mxc": posted }] })),
        ("m.sticker", json!({ "body": "x", "url": sticker, "info": {} })),
        ("m.room.message", json!({
            "msgtype": "dm.filament.gallery", "body": "x", "itemtypes": [{ "itemtype": "m.image", "url": one_of_many }],
        })),
    ] {
        let message = post(&s, &room, &ana, kind, shown);
        let id = report(&s, &message, "Spam").await;
        assert_eq!(act(&s, "delete_message", &message, &id).await.0, StatusCode::OK);
    }
    for uri in [&sealed, &preview, &inline, &posted, &sticker, &one_of_many] {
        assert!(is_locked(&s, uri), "{uri}");
    }
}

/// Synapse unlocks the same file everywhere.
#[tokio::test]
async fn unlocking_does_not_open_what_others_have_locked() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let twice = || {
        let (one, two) = (file(&s, "hs", &ana), file(&s, "hs", &ana));
        s.homeserver.with_chat(|c| c.files.get_mut(&two).unwrap().hash = one.clone());
        (one, two)
    };
    let send = |url: &str| post(&s, &room, &ana, "m.room.message", picture(url, url));

    // Locked before, for something else: this message has nothing to unlock.
    let (one, two) = twice();
    s.homeserver.with_chat(|c| c.files.values_mut().for_each(|f| f.locked = true));
    let message = send(&two);
    let id = report(&s, &message, "Spam").await;
    act(&s, "delete_message", &message, &id).await;
    assert_eq!(outcome(&s, &id).await.1[0]["metadata"]["files_locked_before"], json!([two]));
    assert_eq!(act(&s, "unlock_files", &message, &id).await.0, StatusCode::BAD_REQUEST);
    assert!(is_locked(&s, &one));

    // Locked here first, and later the same file was reported for the safety of a child.
    let (one, two) = twice();
    let (spam, abuse) = (send(&one), send(&two));
    let (first, second) = (report(&s, &spam, "Spam").await, report(&s, &abuse, "CSAM").await);
    act(&s, "delete_message", &spam, &first).await;
    act(&s, "delete_message", &abuse, &second).await;
    let (status, body) = act(&s, "unlock_files", &spam, &first).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["message"].as_str().unwrap().contains("safety of a child"), "{body}");
    assert!(is_locked(&s, &one) && is_locked(&s, &two));

    // And when Synapse did not say whether it has locked it then.
    let (one, two) = twice();
    let (spam, abuse) = (send(&one), send(&two));
    let (first, second) = (report(&s, &spam, "Spam").await, report(&s, &abuse, "CSAM").await);
    act(&s, "delete_message", &spam, &first).await;
    s.homeserver.with_chat(|c| {
        c.files.values_mut().for_each(|f| f.locked = false);
        c.broken = Some("media/quarantine".into());
    });
    act(&s, "delete_message", &abuse, &second).await;
    s.homeserver.with_chat(|c| {
        c.broken = None;
        c.files.values_mut().for_each(|f| f.locked = true);
    });
    assert_eq!(act(&s, "unlock_files", &spam, &first).await.0, StatusCode::BAD_REQUEST);

    // Later all files of its owner were locked.
    let url = file(&s, "hs", &ana);
    let message = send(&url);
    let id = report(&s, &message, "Spam").await;
    act(&s, "delete_message", &message, &id).await;
    let all = json!({
        "action_type": "lock_user_files", "target_type": "user", "target_id": ana, "reason": "a test",
    });
    s.admin_post("/moderation/actions", all).await;
    assert_eq!(act(&s, "unlock_files", &message, &id).await.0, StatusCode::BAD_REQUEST);
    assert!(is_locked(&s, &url));
}

#[tokio::test]
async fn files_are_unlocked_again_also_when_the_message_is_gone() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let url = file(&s, "hs", &ana);
    let message = post(&s, &room, &ana, "m.room.message", picture(&url, &url));
    let id = report(&s, &message, "Spam").await;
    let (status, body) = act(&s, "unlock_files", &message, &id).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "nothing was locked: {body}");
    act(&s, "delete_message", &message, &id).await;
    // After seven days Synapse has forgotten what was in the message.
    s.homeserver.with_chat(|c| c.messages[0].content = json!({}));
    assert_eq!(content(&s, &id).await["files"][0]["state"], "locked");
    let (status, body) = act(&s, "unlock_files", &message, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!is_locked(&s, &url));
    assert_eq!(outcome(&s, &id).await.1[0]["metadata"]["files_unlocked"], json!([url]));
}

/// Neither says that the report is dealt with.
#[tokio::test]
async fn unlocking_and_locking_all_files_leave_the_report_of_a_message_open() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let url = file(&s, "hs", &ana);
    let message = post(&s, &room, &ana, "m.room.message", picture(&url, &url));
    let id = report(&s, &message, "Spam").await;
    act(&s, "lock_files", &message, &id).await;
    sqlx::query("UPDATE mm_moderation_reports SET status = 'open' WHERE target_id = $1")
        .bind(&message)
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(act(&s, "unlock_files", &message, &id).await.0, StatusCode::OK);
    assert_eq!(outcome(&s, &id).await.0, "open");
    let all = json!({
        "action_type": "lock_user_files", "target_type": "user", "target_id": ana,
        "report_id": id, "reason": "a test",
    });
    assert_eq!(s.admin_post("/moderation/actions", all).await.0, StatusCode::OK);
    assert!(is_locked(&s, &url));
    assert_eq!(outcome(&s, &id).await.0, "open", "the message is still there");
}

#[tokio::test]
async fn all_files_of_a_person_are_locked_when_they_are_from_here() {
    let s = server_or_skip!();
    let (ana, other, far) = (user("ana"), user("other"), far_user());
    let (one, two, others) = (file(&s, "hs", &ana), file(&s, "hs", &ana), file(&s, "hs", &other));
    let lock = |who: String| {
        let body = json!({
            "action_type": "lock_user_files", "target_type": "user", "target_id": who, "reason": "a test",
        });
        s.admin_post("/moderation/actions", body)
    };
    let (status, body) = lock(ana.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["note"].as_str().unwrap().contains('2'), "{body}");
    assert!(is_locked(&s, &one) && is_locked(&s, &two) && !is_locked(&s, &others));
    let (status, body) = lock(far).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let path = format!("/moderation/audit?target_type=user&target_id={}", urlencoding::encode(&ana));
    let (_, audit) = s.admin_get(&path).await;
    assert_eq!(audit["actions"][0]["metadata"]["files"], 2, "{audit}");

    // Synapse says nothing of one that it has passed over.
    let (_, kept_open) = (file(&s, "hs", &ana), file(&s, "hs", &ana));
    s.homeserver.with_chat(|c| c.files.get_mut(&kept_open).unwrap().protected = true);
    let (status, body) = lock(ana.clone()).await;
    assert!(status.is_server_error() && body["message"].as_str().unwrap().contains("1 of their files"), "{body}");
    // And whatever it does not answer is written down: it may have begun.
    s.homeserver.with_chat(|c| c.broken = Some("media/quarantine".into()));
    assert!(lock(ana.clone()).await.0.is_server_error());
    let (_, audit) = s.admin_get(&path).await;
    assert_eq!(audit["actions"].as_array().unwrap().len(), 3, "{audit}");
}

// ---- What is kept -------------------------------------------------------------------

#[tokio::test]
async fn what_is_about_a_child_is_kept_before_it_is_deleted() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    // By the report, by an earlier report of the same message, and by what the moderator writes.
    for (reasons, because) in [
        (vec!["Child safety / CSAE"], "a test"),
        (vec!["CSAM", "Spam"], "a test"),
        (vec!["Spam"], "looks underage to me"),
    ] {
        let message = say(&s, &room, &ana, "the words \u{0} of it");
        let worse = edit(&s, &room, &ana, &message, json!({ "msgtype": "m.text", "body": "worse" }));
        let mut id = String::new();
        for reason in reasons {
            id = report(&s, &message, reason).await;
        }
        let (status, body) = act_because(&s, "delete_message", &message, &id, because).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let copy: Value = serde_json::from_str(&kept(&s, &message).await.expect("a copy")).unwrap();
        assert_eq!(copy["content"]["body"], "the words \u{0} of it");
        assert_eq!(copy["sender"], json!(ana));
        assert!(kept(&s, &worse).await.unwrap().contains("worse"));
        let noted = &outcome(&s, &id).await.1[0]["metadata"];
        assert_eq!(noted["kept_copy"], true);
        assert!(!noted.to_string().contains("the words"), "the list of actions never has the text");
    }
}

/// Synapse forgets it a week after the author has deleted it.
#[tokio::test]
async fn what_the_author_has_deleted_is_kept_with_its_files() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let url = file(&s, "hs", &ana);
    let message = post(&s, &room, &ana, "m.room.message", picture(&url, &url));
    s.homeserver.with_chat(|c| c.messages[0].deleted = true);
    let id = report(&s, &message, "CSAM").await;
    assert_eq!(act(&s, "lock_files", &message, &id).await.0, StatusCode::OK);
    assert!(kept(&s, &message).await.unwrap().contains("holiday.png"));
    assert_eq!(outcome(&s, &id).await.1[0]["metadata"]["kept_copy"], true);
}

/// An empty copy must not pass for one, and it must not take the place of a real one.
#[tokio::test]
async fn what_is_forgotten_is_not_called_a_copy() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let url = file(&s, "hs", &ana);
    let message = post(&s, &room, &ana, "m.room.message", picture(&url, &url));
    edit(&s, &room, &ana, &message, json!({ "msgtype": "m.text", "body": "worse" }));
    s.homeserver.with_chat(|c| c.messages[0].deleted = true);
    let id = report(&s, &message, "CSAM").await;

    // Synapse does not answer just now: try again, and nothing is lost.
    s.homeserver.with_chat(|c| c.broken = Some("fetch_event".into()));
    assert!(act(&s, "delete_message", &message, &id).await.0.is_server_error());
    assert_eq!(kept(&s, &message).await, None);
    s.homeserver.with_chat(|c| c.broken = None);

    // It has forgotten what was in it.
    s.homeserver.with_chat(|c| c.messages.iter_mut().for_each(|m| m.deleted = true));
    s.homeserver.with_chat(|c| c.knows_fetch_event = false);
    let shown = content(&s, &id).await;
    assert_eq!((&shown["versions"], &shown["files"]), (&json!([]), &json!([])), "{shown}");
    s.homeserver.with_chat(|c| c.messages[1].deleted = false);
    s.homeserver.with_chat(|c| c.messages[1].content["m.new_content"]["body"] = json!("still there"));
    assert_eq!(act(&s, "delete_message", &message, &id).await.0, StatusCode::OK);
    assert_eq!(kept(&s, &message).await, None, "the original is forgotten");
    assert_eq!(outcome(&s, &id).await.1[0]["metadata"]["kept_copy"], true, "of the edit");
}

#[tokio::test]
async fn without_the_copy_nothing_is_deleted() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let message = say(&s, &room, &ana, "refuse this copy");
    let id = report(&s, &message, "CSAM").await;
    sqlx::raw_sql(
        "ALTER TABLE mm_moderation_kept_messages
         ADD CONSTRAINT refuse_for_a_test CHECK (event NOT LIKE '%refuse this copy%')",
    )
    .execute(&s.pool)
    .await
    .unwrap();
    let (status, _) = act(&s, "delete_message", &message, &id).await;
    sqlx::raw_sql("ALTER TABLE mm_moderation_kept_messages DROP CONSTRAINT refuse_for_a_test")
        .execute(&s.pool)
        .await
        .unwrap();
    assert!(status.is_server_error());
    assert!(!is_deleted(&s, &message));
    assert_eq!(outcome(&s, &id).await.0, "open");
}

// ---- The rest of the queue -----------------------------------------------------------

#[tokio::test]
async fn done_is_written_down_like_dismiss() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let message = say(&s, &room, &ana, "hello");
    for (status, action) in [("actioned", "resolve_report"), ("dismissed", "dismiss_report")] {
        let id = report(&s, &message, "Spam").await;
        let body = json!({ "status": status, "reason": "told the team of the channel" });
        let (code, body) = s.admin_put(&format!("/moderation/reports/{id}/status"), body).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let (state, done) = outcome(&s, &id).await;
        assert_eq!((state.as_str(), done.len()), (status, 1));
        assert_eq!(done[0]["action_type"], action);
        assert_eq!(done[0]["reason"], "told the team of the channel");
    }
}

#[tokio::test]
async fn only_what_was_reported_can_be_deleted() {
    let s = server_or_skip!();
    let (ana, room) = (user("ana"), with_bot(&s));
    let (message, other) = (say(&s, &room, &ana, "bad"), say(&s, &room, &ana, "harmless"));
    let id = report(&s, &message, "Spam").await;
    for report in [json!(id), Value::Null] {
        let body = json!({
            "action_type": "delete_message", "target_type": "event", "target_id": other,
            "report_id": report, "reason": "a test",
        });
        let (status, body) = s.admin_post("/moderation/actions", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert!(!is_deleted(&s, &other));
}
