//! The page of a creator that anybody can open (mm-api's `creator_page`), through the real routes
//! and a real Postgres (`just test-db`).

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use api_server::{ApiServer, start_custom, user};
use axum::http::StatusCode;
use mm_db::catalog_db;
use mm_db::models::{Recording, Stream};
use mm_db::share_grants_db::{ShareType, insert_share_grant, new_share_grant_id, revoke_share_grant};
use serde_json::{Value, json};

const HERE: &str = "hs";

macro_rules! server_or_skip {
    () => {{
        let Some(server) = start_custom(|config| config.matrix.server_name = HERE.into(), |_| {}).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        server
    }};
}

/// `nova-…` of `@nova-…:hs`.
fn name(who: &str) -> &str {
    who[1..].split_once(':').unwrap().0
}

async fn page(s: &ApiServer, who: &str) -> (StatusCode, Value) {
    s.call("GET", &format!("/creators/{}/page", name(who)), None, None).await
}

/// The page, which must be there.
async fn shown(s: &ApiServer, who: &str) -> Value {
    let (status, body) = page(s, who).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn choose(s: &ApiServer, who: &str, change: Value) -> (StatusCode, Value) {
    s.call("PUT", "/me/page", Some(who), Some(change)).await
}

/// A creator whose page is on, also for watching.
async fn on(s: &ApiServer) -> String {
    let nova = user("nova");
    let (status, body) = choose(s, &nova, json!({ "shown": true, "watch_links": true })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    nova
}

/// A channel in the public search, with a broadcast of `host` in it that is there too.
async fn on_air(s: &ApiServer, host: &str, tier: Option<i32>) -> (String, Stream) {
    let (room, row) = s.room().await;
    let channel = catalog_db::room_entry(HERE, &room, "Tromsø nights");
    catalog_db::upsert_entry(&s.pool, &channel).await.unwrap();
    let stream = s.stream(row, host, tier).await;
    let entry = catalog_db::live_entry_for_stream(HERE, &stream, &room, None).unwrap();
    catalog_db::upsert_entry(&s.pool, &entry).await.unwrap();
    (room, stream)
}

/// A recording of a broadcast that is over, in the public search.
async fn recorded(s: &ApiServer, host: &str, tier: Option<i32>) -> Recording {
    let (room, stream) = on_air(s, host, tier).await;
    sql(s, "UPDATE mm_streams SET status = 'ended', ended_at = now() WHERE id = $1", &stream.id).await;
    let recording = s.recording(&stream, tier).await;
    let entry =
        catalog_db::vod_entry(HERE, &stream, &recording.id, recording.title.as_deref(), tier, &room, None, None);
    catalog_db::upsert_entry(&s.pool, &entry.unwrap()).await.unwrap();
    recording
}

async fn sql(s: &ApiServer, statement: &str, id: &str) {
    let done = sqlx::query(statement).bind(id).execute(&s.pool).await.expect(statement);
    assert!(done.rows_affected() > 0, "changed nothing: {statement}");
}

async fn link(s: &ApiServer, kind: &str, id: &str, by: &str, share_type: ShareType) -> String {
    let grant = new_share_grant_id();
    let end = chrono::Utc::now() + chrono::Duration::hours(1);
    insert_share_grant(&s.pool, &grant, kind, id, by, end, share_type).await.unwrap();
    grant
}

#[tokio::test]
async fn a_page_is_there_when_its_creator_says_so() {
    let s = server_or_skip!();
    let nova = user("nova");
    let (_, own) = s.call("GET", "/me/page", Some(&nova), None).await;
    let address = format!("https://mm.example/_mm/viewer/creator/{}", name(&nova));
    assert_eq!(own, json!({ "shown": false, "watch_links": false, "about": "", "address": address }));
    let missing = page(&s, &nova).await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);

    let about = "  Northern lights from my roof.\u{202E}  ";
    let (status, own) = choose(&s, &nova, json!({ "about": about })).await;
    assert_eq!((status, &own["about"]), (StatusCode::OK, &json!("Northern lights from my roof.")));
    assert_eq!(page(&s, &nova).await, missing, "a text alone shows nothing");

    let (_, own) = choose(&s, &nova, json!({ "shown": true })).await;
    assert_eq!((&own["shown"], &own["watch_links"]), (&json!(true), &json!(false)));
    let body = shown(&s, &nova).await;
    assert_eq!(body["user_id"], nova);
    assert_eq!(body["name"], name(&nova), "the Matrix server has no other");
    assert_eq!(body["about"], "Northern lights from my roof.");
    assert_eq!(body["server"], HERE);
    for empty in ["web_page", "picture", "live", "recording"] {
        assert_eq!(body[empty], Value::Null, "{empty}");
    }
    // Its whole Matrix name leads there as well.
    let whole = format!("/creators/{}/page", urlencoding::encode(&nova));
    assert_eq!(s.call("GET", &whole, None, None).await.1["user_id"], nova);

    choose(&s, &nova, json!({ "shown": false })).await;
    assert_eq!(page(&s, &nova).await, missing);
}

#[tokio::test]
async fn nobody_learns_why_there_is_no_page() {
    let s = server_or_skip!();
    let nova = on(&s).await;
    let nobody = page(&s, &user("nobody")).await;
    assert_eq!(nobody.0, StatusCode::NOT_FOUND);

    let suspend = async |on| {
        mm_db::moderation_db::set_user_suspended(&s.pool, &nova, on, "@mod:hs", "test").await.unwrap();
    };
    suspend(true).await;
    assert_eq!(page(&s, &nova).await, nobody, "suspended");
    let picture = format!("/creators/{}/page/picture", name(&nova));
    assert_eq!(s.call("GET", &picture, None, None).await, nobody, "the picture too");
    suspend(false).await;
    shown(&s, &nova).await;
    sql(&s, "INSERT INTO mm_closed_accounts (user_id) VALUES ($1)", &nova).await;
    assert_eq!(page(&s, &nova).await, nobody, "closed");

    // Closed at the Matrix server, where the operator lets nobody look for that.
    let gone = on(&s).await;
    let account = format!("/_synapse/admin/v2/users/{gone}");
    s.homeserver.answer_get(&account, StatusCode::OK, json!({ "deactivated": true }));
    assert_eq!(page(&s, &gone).await, nobody);
    let support = format!("/creators/{}/support", name(&gone));
    assert_eq!(s.call("POST", &support, None, Some(json!({ "amount_cents": 500 }))).await, nobody);
}

#[tokio::test]
async fn a_change_leaves_alone_what_it_does_not_name() {
    let s = server_or_skip!();
    let nova = on(&s).await;
    // Two tabs at the same time, many times: whichever is first, both count.
    for n in 0..20 {
        let words = format!("words {n}");
        let shown = n % 2 == 0;
        tokio::join!(
            choose(&s, &nova, json!({ "about": words })),
            choose(&s, &nova, json!({ "shown": shown })),
            choose(&s, &nova, json!({ "watch_links": !shown })),
        );
        let (_, own) = s.call("GET", "/me/page", Some(&nova), None).await;
        assert_eq!((&own["about"], &own["shown"], &own["watch_links"]), (&json!(words), &json!(shown), &json!(!shown)));
    }
}

/// The page does not wait for a Matrix server that is slow, and does not ask it for every visitor.
#[tokio::test]
async fn a_matrix_server_in_trouble_does_not_hold_up_the_page() {
    let s = server_or_skip!();
    let asked = |part: &str| s.homeserver.recorded().iter().filter(|r| r.path.contains(part)).count();

    // The picture lies on a server that is gone.
    let nova = on(&s).await;
    let profile = json!({ "displayname": "Nova", "avatar_url": "mxc://gone.example/x" });
    s.homeserver.answer_get(&format!("/profile/{nova}"), StatusCode::OK, profile);
    s.homeserver.answer_get("/thumbnail/gone.example/x", StatusCode::BAD_GATEWAY, json!({}));
    for _ in 0..3 {
        let body = shown(&s, &nova).await;
        assert_eq!((&body["name"], &body["picture"]), (&json!("Nova"), &Value::Null));
    }
    assert_eq!((asked("/profile/"), asked("/thumbnail/")), (1, 1));

    // Nothing comes at all.
    let slow = on(&s).await;
    let _never = s.homeserver.hold(&slow);
    let before = std::time::Instant::now();
    assert_eq!(shown(&s, &slow).await["name"], name(&slow));
    assert!(before.elapsed() < std::time::Duration::from_secs(4), "{:?}", before.elapsed());
    let before = std::time::Instant::now();
    shown(&s, &slow).await;
    assert!(before.elapsed() < std::time::Duration::from_secs(1), "the next visitor does not wait");
}

#[tokio::test]
async fn the_choice_is_the_creators_alone() {
    let s = server_or_skip!();
    let nova = on(&s).await;
    for (method, body) in [("GET", None), ("PUT", Some(json!({ "shown": true })))] {
        assert_eq!(s.call(method, "/me/page", None, body).await.0, StatusCode::UNAUTHORIZED);
    }
    let (status, body) = choose(&s, "@nova:other.example", json!({ "shown": true })).await;
    assert_eq!((status, &body["error"]), (StatusCode::FORBIDDEN, &json!("MM_PERMISSION_DENIED")));

    let long = |n: usize| json!({ "about": "ш".repeat(n), "shown": false });
    let (status, _) = choose(&s, &nova, long(301)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(shown(&s, &nova).await["about"], "", "a refused change changes nothing");
    assert_eq!(choose(&s, &nova, long(300)).await.0, StatusCode::OK);
}

#[tokio::test]
async fn it_has_the_name_and_the_picture_of_the_matrix_account() {
    let s = server_or_skip!();
    let nova = on(&s).await;
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
    png.extend(b"IHDR\0\0\0\x60\0\0\0\x60\x08\x02\0\0\0");
    s.homeserver.answer_get(
        &format!("/profile/{nova}"),
        StatusCode::OK,
        json!({ "displayname": "Nova\u{202E} Lindqvist", "avatar_url": "mxc://hs/face" }),
    );
    s.homeserver.answer_file("/thumbnail/hs/face", "text/html", &png);
    let body = shown(&s, &nova).await;
    assert_eq!(body["name"], "Nova Lindqvist");
    let path = body["picture"].as_str().expect("a picture");
    assert_eq!(path, format!("/_mm/client/v1/creators/{}/page/picture", name(&nova)));

    let answer = reqwest::get(format!("{}{path}", s.root)).await.unwrap();
    assert_eq!(answer.headers()["content-type"], "image/png", "not what the Matrix server calls it");
    assert_eq!(answer.headers()["x-content-type-options"], "nosniff");
    assert_eq!(answer.bytes().await.unwrap().as_ref(), &png);

    // Whoever opens the page does not make this server ask each time.
    shown(&s, &nova).await;
    let asked = s.homeserver.recorded().iter().filter(|r| r.path.contains("/profile/")).count();
    assert_eq!(asked, 1);
}

#[tokio::test]
async fn a_picture_that_is_none_is_not_served() {
    let s = server_or_skip!();
    for (n, file) in ["<svg xmlns='http://www.w3.org/2000/svg'/>", "<html><script>1</script>", ""].iter().enumerate() {
        let nova = on(&s).await;
        let profile = json!({ "displayname": "Nova", "avatar_url": format!("mxc://hs/bad{n}") });
        s.homeserver.answer_get(&format!("/profile/{nova}"), StatusCode::OK, profile);
        s.homeserver.answer_file(&format!("/thumbnail/hs/bad{n}"), "image/png", file.as_bytes());
        let body = shown(&s, &nova).await;
        assert_eq!((&body["name"], &body["picture"]), (&json!("Nova"), &Value::Null), "{file}");
        let picture = format!("/creators/{}/page/picture", name(&nova));
        assert_eq!(s.call("GET", &picture, None, None).await.0, StatusCode::NOT_FOUND, "{file}");
    }
}

#[tokio::test]
async fn it_shows_the_broadcast_that_the_public_search_shows() {
    let s = server_or_skip!();
    let nova = on(&s).await;
    let (room, stream) = on_air(&s, &nova, None).await;
    let live = shown(&s, &nova).await["live"].clone();
    assert_eq!((&live["title"], &live["channel"]), (&json!("a stream"), &json!("Tromsø nights")));
    assert_eq!((&live["tier_level"], &live["watch"]), (&Value::Null, &Value::Null));
    assert!(!live.to_string().contains(&stream.id), "no id: {live}");

    for (hide, show) in [
        ("discoverable = false", "discoverable = true"),
        ("e2ee_enabled = true", "e2ee_enabled = false"),
        ("content_rating = 'mature'", "content_rating = 'general'"),
        ("status = 'ended'", "status = 'active'"),
    ] {
        sql(&s, &format!("UPDATE mm_streams SET {hide} WHERE id = $1"), &stream.id).await;
        assert_eq!(shown(&s, &nova).await["live"], Value::Null, "{hide}");
        sql(&s, &format!("UPDATE mm_streams SET {show} WHERE id = $1"), &stream.id).await;
        assert_ne!(shown(&s, &nova).await["live"], Value::Null, "{show}");
    }
    // A channel cannot turn around the words beside its name.
    sql(&s, "UPDATE mm_public_catalogue SET title = 'Troms\u{202E}ø' WHERE kind = 'room' AND resource_id = $1", &room).await;
    assert_eq!(shown(&s, &nova).await["live"]["channel"], "Tromsø");
    // The channel is no public one any more.
    sql(&s, "DELETE FROM mm_public_catalogue WHERE kind = 'room' AND resource_id = $1", &room).await;
    assert_eq!(shown(&s, &nova).await["live"], Value::Null);
}

#[tokio::test]
async fn it_shows_the_last_recording() {
    let s = server_or_skip!();
    let nova = on(&s).await;
    let first = recorded(&s, &nova, None).await;
    let last = recorded(&s, &nova, Some(2)).await;
    let recording = shown(&s, &nova).await["recording"].clone();
    assert_eq!((&recording["tier_level"], &recording["duration_secs"]), (&json!(2), &json!(1)));
    assert_eq!(recording["picture"], Value::Null, "no picture from what needs a tier");

    sql(&s, "UPDATE mm_recordings SET hidden = true WHERE id = $1", &last.id).await;
    let recording = shown(&s, &nova).await["recording"].clone();
    let picture = format!("https://mm.example/_mm/recordings/{}.jpg", first.id);
    assert_eq!((&recording["tier_level"], &recording["picture"]), (&Value::Null, &json!(picture)));

    for (hide, show) in [
        ("discoverable = false", "discoverable = true"),
        ("e2ee_enabled = true", "e2ee_enabled = false"),
        ("content_rating = 'mature'", "content_rating = 'general'"),
    ] {
        sql(&s, &format!("UPDATE mm_streams SET {hide} WHERE id = $1"), &first.stream_id).await;
        assert_eq!(shown(&s, &nova).await["recording"], Value::Null, "{hide}");
        sql(&s, &format!("UPDATE mm_streams SET {show} WHERE id = $1"), &first.stream_id).await;
        assert_ne!(shown(&s, &nova).await["recording"], Value::Null, "{show}");
    }
    sql(&s, "UPDATE mm_recordings SET status = 'deleted' WHERE id = $1", &first.id).await;
    assert_eq!(shown(&s, &nova).await["recording"], Value::Null);
}

#[tokio::test]
async fn what_is_for_people_let_in_is_not_there_at_all() {
    let s = server_or_skip!();
    let nova = on(&s).await;
    on_air(&s, &nova, Some(5)).await;
    recorded(&s, &nova, Some(5)).await;
    let body = shown(&s, &nova).await;
    assert_eq!((&body["live"]["tier_level"], &body["recording"]["tier_level"]), (&json!(5), &json!(5)));

    let tier = json!({ "name": "Family", "tier_level": 5, "price_cents": 0, "needs_approval": true });
    let (status, body) = s.call("POST", "/creator/tiers", Some(&nova), Some(tier)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body = shown(&s, &nova).await;
    assert_eq!((&body["live"], &body["recording"]), (&Value::Null, &Value::Null));
}

#[tokio::test]
async fn a_stranger_watches_only_by_a_link_for_everybody() {
    let s = server_or_skip!();
    for kind in ["stream", "recording"] {
        let nova = on(&s).await;
        let (id, table, part, path) = match kind {
            "stream" => (on_air(&s, &nova, None).await.1.id, "mm_streams", "live", "watch"),
            _ => (recorded(&s, &nova, None).await.id, "mm_recordings", "recording", "recording"),
        };
        let watch = async || shown(&s, &nova).await[part]["watch"].clone();
        let set = async |change: &str| sql(&s, &format!("UPDATE {table} SET {change} WHERE id = $1"), &id).await;
        let to = |grant: &str| json!(format!("/_mm/viewer/{path}/{id}?grant={grant}"));

        set("link_access = 'public'").await;
        link(&s, kind, &id, &nova, ShareType::SingleShareFree).await;
        link(&s, kind, &id, "@else:hs", ShareType::ShareForAllFree).await;
        assert_eq!(watch().await, Value::Null, "{kind}: for one person, or not from the host");

        let grant = link(&s, kind, &id, &nova, ShareType::ShareForAllFree).await;
        assert_eq!(watch().await, to(&grant), "{kind}");
        choose(&s, &nova, json!({ "watch_links": false })).await;
        assert_eq!(watch().await, Value::Null, "{kind}: the creator does not want it");
        choose(&s, &nova, json!({ "watch_links": true })).await;
        set("link_access = 'members'").await;
        assert_eq!(watch().await, Value::Null, "{kind}: links are closed");
        set("link_access = 'public'").await;

        set("paywall_price_sats = 500").await;
        assert_eq!(watch().await, Value::Null, "{kind}: a free link gives nothing away that has a price");
        let paid = link(&s, kind, &id, &nova, ShareType::ShareForAllPaid).await;
        assert_eq!(watch().await, to(&paid), "{kind}: with its price");
        set("paywall_price_sats = NULL").await;
        assert_eq!(watch().await, to(&grant), "{kind}");

        sql(&s, "UPDATE mm_share_grants SET expires_at = now() WHERE id = $1::uuid", &grant).await;
        assert_eq!(watch().await, Value::Null, "{kind}: over");
        let next = link(&s, kind, &id, &nova, ShareType::ShareForAllFree).await;
        assert_eq!(watch().await, to(&next), "{kind}");
        revoke_share_grant(&s.pool, &next).await.unwrap();
        assert_eq!(watch().await, Value::Null, "{kind}: taken back");

        link(&s, kind, &id, &nova, ShareType::ShareForAllFree).await;
        assert_ne!(watch().await, Value::Null);
        sql(&s, "UPDATE mm_public_catalogue SET min_tier_level = 1 WHERE resource_id = $1", &id).await;
        assert_eq!(watch().await, Value::Null, "{kind}: with a tier");
    }
}

/// A creator's default tier for broadcasts stands in a gate, not in the broadcast.
#[tokio::test]
async fn a_default_tier_counts_like_the_broadcasts_own() {
    let s = server_or_skip!();
    let nova = on(&s).await;
    let (_, stream) = on_air(&s, &nova, None).await;
    sql(&s, "UPDATE mm_streams SET link_access = 'public' WHERE id = $1", &stream.id).await;
    link(&s, "stream", &stream.id, &nova, ShareType::ShareForAllFree).await;
    assert_ne!(shown(&s, &nova).await["live"]["watch"], Value::Null);

    let gate = "INSERT INTO mm_content_gates (content_type, content_id, creator_user_id, min_tier_level)
                SELECT 'stream', id, host_user_id, 3 FROM mm_streams WHERE id = $1";
    sql(&s, gate, &stream.id).await;
    let live = shown(&s, &nova).await["live"].clone();
    assert_eq!((&live["tier_level"], &live["watch"]), (&json!(3), &Value::Null), "{live}");
}

#[tokio::test]
async fn the_web_page_of_a_creator_is_no_page_of_this_server() {
    let s = server_or_skip!();
    let nova = on(&s).await;
    let enter = async |url: &str| s.call("PUT", "/me/web-page", Some(&nova), Some(json!({ "url": url }))).await.0;
    assert_eq!(enter(&format!("https://mm.example/_mm/viewer/creator/{}", name(&nova))).await, StatusCode::BAD_REQUEST);
    assert_eq!(enter("https://nova.example").await, StatusCode::OK);
    assert_eq!(shown(&s, &nova).await["web_page"], json!({ "url": "https://nova.example/", "site": "nova.example" }));
}

// ---------------------------------------------------------------------------
// Signing in on the page
// ---------------------------------------------------------------------------

/// `POST /auth/password` from the address `visitor`.
async fn sign_in(s: &ApiServer, name: &str, password: &str, visitor: &str) -> (StatusCode, Value) {
    let answer = reqwest::Client::new()
        .post(format!("{}/_mm/client/v1/auth/password", s.root))
        .header("X-Forwarded-For", visitor)
        .json(&json!({ "name": name, "password": password }))
        .send()
        .await
        .unwrap();
    (answer.status(), answer.json().await.unwrap_or(Value::Null))
}

/// What the Matrix server was asked with a password: `(who, password)`.
fn passwords(s: &ApiServer) -> Vec<(String, String)> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let logins = s.homeserver.recorded().into_iter().filter(|r| r.path.ends_with("/v3/login"));
    logins.map(|r| (text(&r.body["identifier"]["user"]), text(&r.body["password"]))).collect()
}

fn knows(s: &ApiServer, who: &str) {
    let answer = json!({ "access_token": "matrix-session", "user_id": who });
    s.homeserver.answer_post("/v3/login", StatusCode::OK, answer);
}

#[tokio::test]
async fn somebody_signs_in_with_the_password_of_their_matrix_account() {
    let s = server_or_skip!();
    let tom = user("tom");
    knows(&s, &tom);
    let (status, key) = sign_in(&s, name(&tom), "right", "203.0.113.1").await;
    assert_eq!((status, &key["user_id"]), (StatusCode::OK, &json!(tom)), "{key}");
    assert_eq!(passwords(&s), [(tom.clone(), "right".to_owned())]);
    // The Matrix session was only there to see that the password is right.
    let paths: Vec<_> = s.homeserver.recorded().into_iter().map(|r| r.path).collect();
    assert!(paths.last().unwrap().ends_with("/v3/logout"), "{paths:?}");
    assert!(!key.to_string().contains("matrix-session"));

    // It opens what is Tom's …
    let token = key["mm_token"].as_str().unwrap();
    let get = async |url: String| reqwest::Client::new().get(url).bearer_auth(token).send().await.unwrap().status();
    assert_eq!(get(format!("{}/_mm/client/v1/me/page", s.root)).await, StatusCode::OK);
    // … and nothing of the console.
    for path in ["streams", "users", "config", "settings", "health", "creators"] {
        let status = get(s.admin_url(path)).await;
        assert!(matches!(status.as_u16(), 401 | 403 | 404), "{path}: {status}");
    }
    assert_eq!(get(s.admin_url("streams")).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_wrong_password_gives_nothing() {
    let s = server_or_skip!();
    let no = json!({ "errcode": "M_FORBIDDEN", "error": "Invalid username or password" });
    s.homeserver.answer_post("/v3/login", StatusCode::FORBIDDEN, no);
    let (status, body) = sign_in(&s, "tom", "wrong", "203.0.113.2").await;
    assert_eq!((status, &body["message"]), (StatusCode::UNAUTHORIZED, &json!("Invalid username or password")));
    assert_eq!(body.get("mm_token"), None);

    // It is not the password when the Matrix server has a problem.
    for (theirs, ours) in [(429, StatusCode::TOO_MANY_REQUESTS), (502, StatusCode::SERVICE_UNAVAILABLE)] {
        let answer = json!({ "error": "Later" });
        s.homeserver.answer_post("/v3/login", StatusCode::from_u16(theirs).unwrap(), answer);
        assert_eq!(sign_in(&s, "tom", "right", "203.0.113.2").await.0, ours, "{theirs}");
    }
}

#[tokio::test]
async fn a_password_for_another_server_is_sent_nowhere() {
    let s = server_or_skip!();
    knows(&s, "@tom:hs");
    for name in ["@tom:other.example", "tom:other.example", "@tom", ""] {
        assert_eq!(sign_in(&s, name, "secret", "203.0.113.3").await.0, StatusCode::BAD_REQUEST, "{name}");
    }
    assert_eq!(sign_in(&s, "tom", "", "203.0.113.3").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(sign_in(&s, "tom", &"a".repeat(513), "203.0.113.3").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(passwords(&s), []);
}

#[tokio::test]
async fn nobody_can_try_password_after_password() {
    use mm_api::password_sign_in::{TRIES_PER_NAME, TRIES_PER_VISITOR};
    let s = server_or_skip!();
    let no = json!({ "errcode": "M_FORBIDDEN", "error": "Invalid username or password" });
    s.homeserver.answer_post("/v3/login", StatusCode::FORBIDDEN, no);
    // One visitor, many names.
    for n in 0..TRIES_PER_VISITOR {
        assert_eq!(sign_in(&s, &format!("a{n}"), "x", "203.0.113.4").await.0, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(sign_in(&s, "b", "x", "203.0.113.4").await.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(sign_in(&s, "b", "x", "203.0.113.5").await.0, StatusCode::UNAUTHORIZED, "somebody else can");
    // Many visitors, one name.
    for n in 0..TRIES_PER_NAME {
        assert_eq!(sign_in(&s, "tom", "x", &format!("198.51.100.{n}")).await.0, StatusCode::UNAUTHORIZED);
    }
    let asked = passwords(&s).len();
    for same in ["@tom:hs", "Tom", "tOM"] {
        assert_eq!(sign_in(&s, same, "x", "198.51.100.200").await.0, StatusCode::TOO_MANY_REQUESTS, "{same}");
    }
    assert_eq!(passwords(&s).len(), asked, "the Matrix server hears nothing of it");
}
