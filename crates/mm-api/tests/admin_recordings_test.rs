//! What a server administrator sees and does with recordings: the list of the Operator Console
//! and running the captions again. Through the real routes and a real Postgres (`just test-db`).

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use api_server::{ApiServer, user};
use axum::http::StatusCode;
use mm_db::Database;
use mm_db::models::Recording;
use serde_json::{Value, json};

macro_rules! server_or_skip {
    () => {{
        let Some(server) = api_server::start().await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        server
    }};
}

async fn recording(s: &ApiServer) -> Recording {
    let (_, room) = s.room().await;
    let stream = s.stream(room, &user("host"), None).await;
    s.recording(&stream, None).await
}

async fn captions(s: &ApiServer, r: &Recording, status: &str, error: Option<&str>) {
    sqlx::query(
        "INSERT INTO mm_recording_captions
             (recording_id, lang, kind, status, storage_key, error, summary_text)
         VALUES ($1, 'en', 'source', $2, $3, $4, 'What it is about.')",
    )
    .bind(&r.id)
    .bind(status)
    .bind(format!("/data/recordings/{}.en.vtt", r.id))
    .bind(error)
    .execute(&s.pool)
    .await
    .unwrap();
}

/// Takes back the job of `r`. The caption worker's tests use the same database, and a job that
/// is left waiting would be the first they get.
async fn remove_captions(s: &ApiServer, r: &Recording) {
    sqlx::query("DELETE FROM mm_recording_captions WHERE recording_id = $1")
        .bind(&r.id)
        .execute(&s.pool)
        .await
        .unwrap();
}

/// `r` in the administrator's list.
async fn listed(s: &ApiServer, r: &Recording) -> Value {
    let (status, body) = s.admin_get("/recordings?limit=500").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let all = body["recordings"].as_array().expect("a list");
    all.iter().find(|x| x["id"] == json!(r.id)).expect("the recording is listed").clone()
}

#[tokio::test]
async fn the_list_shows_how_the_captions_are() {
    let s = server_or_skip!();
    let (none, waiting) = (recording(&s).await, recording(&s).await);
    let (ready, failed) = (recording(&s).await, recording(&s).await);
    captions(&s, &waiting, "pending", None).await;
    captions(&s, &ready, "ready", None).await;
    captions(&s, &failed, "failed", Some("no usable audio")).await;

    let in_line = listed(&s, &waiting).await;
    remove_captions(&s, &waiting).await;
    assert_eq!(in_line["caption_status"], "processing");
    assert_eq!(listed(&s, &none).await["caption_status"], "none");

    let ready = listed(&s, &ready).await;
    assert_eq!(ready["caption_status"], "ready");
    assert!(ready["caption_urls"]["en"].as_str().expect("a link").contains(".en.vtt?exp="));
    assert_eq!(ready["summary"], "What it is about.");
    assert!(ready.get("caption_error").is_none(), "{ready}");

    let failed = listed(&s, &failed).await;
    assert_eq!(failed["caption_status"], "failed");
    assert_eq!(failed["caption_error"], "no usable audio");
    assert!(failed.get("caption_urls").is_none(), "{failed}");
}

/// The files of an end-to-end encrypted stream show nothing without the viewers' key.
#[tokio::test]
async fn the_list_says_which_recordings_are_encrypted() {
    let s = server_or_skip!();
    let (plain, encrypted) = (recording(&s).await, recording(&s).await);
    s.db.set_stream_e2ee_key(&encrypted.stream_id, "k1", 0, "a2V5", "AES-GCM-256").await.unwrap();
    assert_eq!(listed(&s, &plain).await["encrypted"], false);
    assert_eq!(listed(&s, &encrypted).await["encrypted"], true);
}

#[tokio::test]
async fn an_administrator_runs_captions_again() {
    let s = server_or_skip!();
    let r = recording(&s).await;
    captions(&s, &r, "failed", Some("the worker was stopped")).await;
    let path = format!("/recordings/{}/captions/rerun", r.id);

    let (status, body) = s.admin_post(&path, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let now = listed(&s, &r).await;
    remove_captions(&s, &r).await;
    assert_eq!(now["caption_status"], "processing");
    assert!(now.get("caption_error").is_none(), "{now}");

    let (status, body) = s.call("POST", &path, Some(&r.host_user_id), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "not for a host: {body}");

    // A deleted recording has no files, so there is nothing to transcribe.
    let (status, body) = s.admin_delete(&format!("/recordings/{}", r.id)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = s.admin_post(&path, json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// Ask for the captions of `r` again on both ports: the answers.
async fn rerun(s: &ApiServer, r: &Recording) -> [(StatusCode, Value); 2] {
    let admin = s.admin_post(&format!("/recordings/{}/captions/rerun", r.id), json!({})).await;
    let url = format!("{}/_mm/client/v1/recordings/{}/captions/rerun", s.root, r.id);
    let answer = reqwest::Client::new()
        .post(url)
        .bearer_auth(api_server::ADMIN_TOKEN)
        .send()
        .await
        .expect("request");
    let status = answer.status();
    [admin, (status, answer.json().await.expect("JSON"))]
}

/// The caption job of `r`: its status and error.
async fn job(s: &ApiServer, r: &Recording) -> Option<(String, Option<String>)> {
    sqlx::query_as("SELECT status, error FROM mm_recording_captions WHERE recording_id = $1")
        .bind(&r.id)
        .fetch_optional(&s.pool)
        .await
        .unwrap()
}

/// The worker reads the finished file on this server's disk, and what an encrypted stream
/// recorded cannot be read by it.
#[tokio::test]
async fn captions_are_made_of_finished_readable_recordings_only() {
    let s = server_or_skip!();
    for (what, change, status, code, says) in [
        ("running", "status = 'recording'", 409, "MM_STREAM_ACTIVE", "not finished"),
        ("paused", "status = 'paused'", 409, "MM_STREAM_ACTIVE", "not finished"),
        ("failed", "status = 'failed'", 400, "MM_INVALID_REQUEST", "failed"),
        ("remote", "storage_backend = 's3'", 400, "MM_INVALID_REQUEST", "stored on this server"),
        ("encrypted", "title = 'x'", 400, "MM_INVALID_REQUEST", "encrypted"),
    ] {
        let r = recording(&s).await;
        captions(&s, &r, "failed", Some("as it was")).await;
        sqlx::query(&format!("UPDATE mm_recordings SET {change} WHERE id = $1"))
            .bind(&r.id)
            .execute(&s.pool)
            .await
            .unwrap();
        if what == "encrypted" {
            s.db.set_stream_e2ee_key(&r.stream_id, "k1", 0, "a2V5", "AES-GCM-256").await.unwrap();
        }
        for (got, body) in rerun(&s, &r).await {
            assert_eq!((got.as_u16(), body["error"].as_str()), (status, Some(code)), "{what}: {body}");
            assert!(body["message"].as_str().unwrap().contains(says), "{what}: {body}");
        }
        assert_eq!(job(&s, &r).await, Some(("failed".into(), Some("as it was".into()))), "{what}");
    }
}

/// The end of a stream queues the captions of the recordings they can be made of.
#[tokio::test]
async fn the_end_of_an_encrypted_stream_queues_no_captions() {
    let s = server_or_skip!();
    let (plain, encrypted) = (recording(&s).await, recording(&s).await);
    s.db.set_stream_e2ee_key(&encrypted.stream_id, "k1", 0, "a2V5", "AES-GCM-256").await.unwrap();
    for r in [&plain, &encrypted] {
        mm_api::caption_tracker::enqueue_caption_jobs(&s.pool, &r.stream_id).await;
    }
    let jobs = (job(&s, &plain).await, job(&s, &encrypted).await);
    remove_captions(&s, &plain).await;
    remove_captions(&s, &encrypted).await;
    assert_eq!(jobs, (Some(("pending".into(), None)), None));
}

/// A server without mm-switch deletes the file itself, and ends the captions in the making too.
#[tokio::test]
async fn deleting_a_recording_ends_its_captions_without_a_media_server() {
    let s = server_or_skip!();
    let r = recording(&s).await;
    captions(&s, &r, "pending", None).await;
    let (status, body) = s.admin_delete(&format!("/recordings/{}", r.id)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(job(&s, &r).await, Some(("failed".into(), Some("recording deleted".into()))));
}
