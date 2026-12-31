//! Recording files are reached only through a link signed for one file name and a limited
//! time, and such a link is handed out only after the viewer's access check. Everything here
//! goes through the real routes and a real Postgres (`just test-db`); the reverse proxy's side
//! is `GET /_mm/internal/v1/recordings/authorize`, which it asks before it sends a file.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use api_server::{ApiServer, user};
use axum::http::StatusCode;
use mm_db::models::Recording;
use mm_db::share_grants_db::ShareType;
use serde_json::{Value, json};

const RECORDINGS: &str = "https://mm.example/_mm/recordings/";

macro_rules! server_or_skip {
    ($edit:expr) => {{
        let Some(server) = api_server::start_with($edit).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        server
    }};
    () => {
        server_or_skip!(|_| {})
    };
}

/// A recording in a fresh room, with an English caption track and a summary.
struct Scene {
    room: String,
    host: String,
    recording: Recording,
}

async fn scene(s: &ApiServer, min_tier: Option<i32>) -> Scene {
    let host = user("host");
    let (room, room_row) = s.room().await;
    s.joins(&host, &[&room]);
    let stream = s.stream(room_row, &host, min_tier).await;
    let recording = s.recording(&stream, min_tier).await;
    sqlx::query(
        "INSERT INTO mm_recording_captions
            (recording_id, lang, kind, status, storage_key, summary_text)
         VALUES ($1, 'en', 'source', 'ready', $2, 'A summary.')",
    )
    .bind(&recording.id)
    .bind(format!("/data/recordings/{}.en.vtt", recording.id))
    .execute(&s.pool)
    .await
    .expect("caption track");
    Scene { room, host, recording }
}

impl Scene {
    /// This recording as `who` sees it in the room's list; `None` when it is not listed.
    async fn listed(&self, s: &ApiServer, who: &str) -> Option<Value> {
        let path = format!("/rooms/{}/recordings", self.room);
        let (status, body) = s.call("GET", &path, Some(who), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        row_of(&body, &self.recording.id)
    }

    async fn single(&self, s: &ApiServer, who: &str) -> (StatusCode, Value) {
        s.call("GET", &format!("/recordings/{}", self.recording.id), Some(who), None).await
    }

    /// The recording through a share link of `kind`, as a guest without a login.
    async fn shared(&self, s: &ApiServer, kind: ShareType, paid: bool) -> (StatusCode, Value) {
        sqlx::query("UPDATE mm_recordings SET link_access = 'public' WHERE id = $1")
            .bind(&self.recording.id)
            .execute(&s.pool)
            .await
            .expect("open the share link");
        let grant = mm_db::share_grants_db::new_share_grant_id();
        mm_db::share_grants_db::insert_share_grant(
            &s.pool,
            &grant,
            "recording",
            &self.recording.id,
            &self.host,
            chrono::Utc::now() + chrono::Duration::hours(1),
            kind,
        )
        .await
        .expect("share grant");
        let mut body = json!({ "grant_id": grant });
        if paid {
            body["access_token"] = json!(self.settle(s, &grant).await);
        }
        let path = format!("/recordings/{}/public-view", self.recording.id);
        s.call("POST", &path, None, Some(body)).await
    }

    /// Pays the share link's price; returns the guest's proof of payment.
    async fn settle(&self, s: &ApiServer, grant: &str) -> String {
        use mm_db::paywall_db::*;
        let claim = new_claim_id();
        let payment_hash = hash_access_token(&claim);
        insert_claim(
            &s.pool,
            &NewClaim {
                id: &claim,
                share_grant_id: grant,
                kind: "recording",
                target_id: &self.recording.id,
                recipient_user_id: &self.host,
                amount_sats: 100,
                bolt11: "lnbc-test-invoice",
                payment_hash: &payment_hash,
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
                is_mock: true,
                access_token_hash: None,
                verify_url: None,
            },
        )
        .await
        .expect("claim");
        let token = new_access_token();
        let settled =
            settle_claim_with_token(&s.pool, &claim, &payment_hash, &hash_access_token(&token))
                .await
                .expect("settle");
        assert_eq!(settled, 1);
        token
    }

    async fn price(&self, s: &ApiServer, sats: i64) {
        sqlx::query("UPDATE mm_recordings SET paywall_price_sats = $2 WHERE id = $1")
            .bind(&self.recording.id)
            .bind(sats)
            .execute(&s.pool)
            .await
            .expect("price");
    }
}

fn row_of(list: &Value, id: &str) -> Option<Value> {
    let rows = list["recordings"].as_array().expect("a list of recordings");
    rows.iter().find(|r| r["id"] == id).cloned()
}

/// Splits a signed link into file name, `exp` and `sig`.
#[track_caller]
fn parts(link: &Value) -> (String, String, String) {
    let link = link.as_str().unwrap_or_else(|| panic!("no link: {link}"));
    let rest = link.strip_prefix(RECORDINGS).unwrap_or_else(|| panic!("not a local file: {link}"));
    let (file, query) = rest.split_once('?').unwrap_or_else(|| panic!("not signed: {link}"));
    let (exp, sig) = query
        .strip_prefix("exp=")
        .and_then(|q| q.split_once("&sig="))
        .unwrap_or_else(|| panic!("not signed: {link}"));
    (file.into(), exp.into(), sig.into())
}

/// What mm-core answers when the reverse proxy asks about a file.
async fn authorize(s: &ApiServer, file: Option<&str>, exp: Option<&str>, sig: Option<&str>) -> u16 {
    let url = format!("{}/_mm/internal/v1/recordings/authorize", s.root);
    let mut req = reqwest::Client::new().get(url).header("x-forwarded-for", "203.0.113.9");
    for (name, value) in [
        ("x-mm-recording-file", file),
        ("x-mm-recording-exp", exp),
        ("x-mm-recording-sig", sig),
    ] {
        if let Some(value) = value {
            req = req.header(name, value);
        }
    }
    req.send().await.expect("authorize").status().as_u16()
}

/// Every file of the recording has a link that opens exactly that file; the preview picture's
/// link stays plain.
async fn assert_playable(s: &ApiServer, answer: &Value, id: &str) {
    for (link, file) in [
        (&answer["playback_url"], format!("{id}.webm")),
        (&answer["mp4_url"], format!("{id}.mp4")),
    ] {
        let (name, exp, sig) = parts(link);
        assert_eq!(name, file);
        assert_eq!(authorize(s, Some(&name), Some(&exp), Some(&sig)).await, 204, "{link}");
    }
    assert_eq!(answer["thumbnail_url"], format!("{RECORDINGS}{id}.jpg"));
}

async fn assert_captions(s: &ApiServer, answer: &Value, id: &str) {
    let (name, exp, sig) = parts(&answer["caption_urls"]["en"]);
    assert_eq!(name, format!("{id}.en.vtt"));
    assert_eq!(authorize(s, Some(&name), Some(&exp), Some(&sig)).await, 204);
}

/// Nothing in the answer leads to the video, its captions or its summary.
#[track_caller]
fn assert_no_link(answer: &Value) {
    for field in ["playback_url", "mxc_url", "mp4_url", "caption_urls", "summaries", "summary"] {
        assert!(answer.get(field).is_none_or(Value::is_null), "{field} in {answer}");
    }
    let text = answer.to_string();
    for ending in [".webm", ".mp4", ".vtt", "sig="] {
        assert!(!text.contains(ending), "{ending} in {answer}");
    }
}

#[tokio::test]
async fn every_answer_carries_links_the_check_accepts() {
    let s = server_or_skip!();
    let v = scene(&s, None).await;
    let id = &v.recording.id;
    let member = user("member");
    s.joins(&member, &[&v.room]);

    let listed = v.listed(&s, &member).await.expect("listed");
    assert_playable(&s, &listed, id).await;
    assert_captions(&s, &listed, id).await;

    let (status, single) = v.single(&s, &member).await;
    assert_eq!(status, StatusCode::OK);
    assert_playable(&s, &single, id).await;
    assert_captions(&s, &single, id).await;

    let (status, shared) = v.shared(&s, ShareType::ShareForAllFree, false).await;
    assert_eq!(status, StatusCode::OK, "{shared}");
    assert_playable(&s, &shared, id).await;
    assert_captions(&s, &shared, id).await;

    let (status, all) = s.admin_get("/recordings?limit=500").await;
    assert_eq!(status, StatusCode::OK);
    assert_playable(&s, &row_of(&all, id).expect("in the operator's list"), id).await;
}

#[tokio::test]
async fn the_check_answers_204_or_403_and_nothing_else() {
    let s = server_or_skip!();
    let v = scene(&s, None).await;
    let (_, answer) = v.single(&s, &v.host).await;
    let (file, exp, sig) = parts(&answer["playback_url"]);
    let (f, e, g) = (Some(file.as_str()), Some(exp.as_str()), Some(sig.as_str()));
    assert_eq!(authorize(&s, f, e, g).await, 204);

    let later = (exp.parse::<u64>().unwrap() + 3600).to_string();
    let flipped = format!("{}{}", if sig.starts_with('0') { '1' } else { '0' }, &sig[1..]);
    for (why, file, exp, sig) in [
        ("another recording", Some("other_rec1.webm"), e, g),
        ("another file of the same recording", Some(&*file.replace(".webm", ".mp4")), e, g),
        ("a later end", f, Some(&*later), g),
        ("a changed signature", f, e, Some(&*flipped)),
        ("half a signature", f, e, Some(&sig[..32])),
        ("a signature that is not hex", f, e, Some("zz")),
        ("an end that is not a number", f, Some("soon"), g),
        ("a negative end", f, Some("-1"), g),
        ("an end too large to hold", f, Some("99999999999999999999999"), g),
        ("empty values", Some(""), Some(""), Some("")),
        ("no file", None, e, g),
        ("no end", f, None, g),
        ("no signature", f, e, None),
        ("nothing", None, None, None),
    ] {
        assert_eq!(authorize(&s, file, exp, sig).await, 403, "{why}");
    }
}

/// The matrix of who gets a link to a recording that needs tier 2.
#[tokio::test]
async fn only_the_host_and_a_subscriber_get_a_link_to_a_paid_recording() {
    let s = server_or_skip!();
    let v = scene(&s, Some(2)).await;
    let id = &v.recording.id;

    let subscriber = user("subscriber");
    s.joins(&subscriber, &[&v.room]);
    s.subscribe(&subscriber, &v.host, &v.room, 2).await;
    for who in [&v.host, &subscriber] {
        assert_playable(&s, &v.listed(&s, who).await.expect("listed"), id).await;
        let (status, single) = v.single(&s, who).await;
        assert_eq!(status, StatusCode::OK, "{who}: {single}");
        assert_playable(&s, &single, id).await;
    }

    // In the room without a subscription, or with one below the recording's tier: the row
    // stays as a paywall tile, the video does not.
    let unsubscribed = user("unsubscribed");
    s.joins(&unsubscribed, &[&v.room]);
    let lower = user("lower");
    s.joins(&lower, &[&v.room]);
    s.subscribe(&lower, &v.host, &v.room, 1).await;
    for who in [&unsubscribed, &lower] {
        assert_no_link(&v.listed(&s, who).await.expect("listed"));
        let (status, single) = v.single(&s, who).await;
        assert!(status.is_client_error(), "{who}: {status}");
        assert_no_link(&single);
    }

    // Outside the room, never joined or left again. A paid subscription does not replace
    // membership.
    let outsider = user("outsider");
    s.joins(&outsider, &[]);
    let former = user("former");
    s.subscribe(&former, &v.host, &v.room, 2).await;
    s.joins(&former, &[]);
    for who in [&outsider, &former] {
        assert_eq!(v.listed(&s, who).await, None, "{who}");
        let (status, single) = v.single(&s, who).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{who}");
        assert_no_link(&single);
    }

    // A share link does not go around the subscription.
    let (status, shared) = v.shared(&s, ShareType::ShareForAllFree, false).await;
    assert!(status.is_client_error(), "{status}");
    assert_no_link(&shared);
}

#[tokio::test]
async fn a_guest_gets_a_link_to_a_priced_recording_only_after_paying() {
    let s = server_or_skip!();
    let v = scene(&s, None).await;
    v.price(&s, 100).await;

    let (status, unpaid) = v.shared(&s, ShareType::ShareForAllPaid, false).await;
    assert_eq!(status, StatusCode::OK, "{unpaid}");
    assert_eq!(unpaid["paywall_price_sats"], 100);
    assert_no_link(&unpaid);

    let (status, paid) = v.shared(&s, ShareType::ShareForAllPaid, true).await;
    assert_eq!(status, StatusCode::OK, "{paid}");
    assert_playable(&s, &paid, &v.recording.id).await;
    assert_captions(&s, &paid, &v.recording.id).await;
}

/// Without a usable key nothing can be signed. The links are left out rather than sent
/// unsigned, and the check refuses every request.
#[tokio::test]
async fn without_a_usable_key_there_is_no_link() {
    for key in ["", "too-short"] {
        let s = server_or_skip!(|c| c.jwt_signing_key = key.into());
        let v = scene(&s, None).await;
        let (status, single) = v.single(&s, &v.host).await;
        assert_eq!(status, StatusCode::OK, "{single}");
        for field in ["playback_url", "mp4_url", "caption_urls"] {
            assert!(single.get(field).is_none_or(Value::is_null), "{field} in {single}");
        }
        assert_eq!(single["title"], "a broadcast");
        assert_eq!(single["summary"], "A summary.");

        let file = format!("{}.webm", v.recording.id);
        let exp = (chrono::Utc::now().timestamp() + 3600).to_string();
        let sig = "0".repeat(64);
        assert_eq!(authorize(&s, Some(&file), Some(&exp), Some(&sig)).await, 403);
    }
}

/// A recording kept elsewhere has a link of its own, which mm-core passes on unchanged.
#[tokio::test]
async fn a_link_to_another_store_is_passed_on_unchanged() {
    let s = server_or_skip!();
    let v = scene(&s, None).await;
    let elsewhere = "https://cdn.example/r.mp4?token=abc";
    sqlx::query("UPDATE mm_recordings SET cdn_url = $2, storage_backend = 's3' WHERE id = $1")
        .bind(&v.recording.id)
        .bind(elsewhere)
        .execute(&s.pool)
        .await
        .expect("move the recording");
    let (_, single) = v.single(&s, &v.host).await;
    assert_eq!(single["playback_url"], elsewhere);
    assert!(single["mp4_url"].is_null());
    assert!(single.get("caption_urls").is_none());
}
