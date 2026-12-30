//! What mm-core does with mm-switch's answers about a recording: a file that exists already
//! starts the next part, a codec that cannot be recorded is refused with a reason, and a
//! recorder that failed never leaves a `ready` recording.
//! Through the real routes and a real Postgres (`just test-db`), with a stand-in mm-switch.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use api_server::{ApiServer, user};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use mm_api::switch_pool::SwitchPool;
use mm_core::switch_client::SwitchClient;
use mm_db::models::Stream;
use serde_json::{Value, json};

/// The recording side of mm-switch, for one source.
#[derive(Default)]
struct Switch {
    files: HashSet<String>,
    recorder: Option<String>,
    refuse_codec: bool,
    fails: bool,
    asked: Vec<String>,
}

type Shared = Arc<Mutex<Switch>>;

async fn record(State(switch): State<Shared>, body: axum::Json<Value>) -> Response {
    let mut switch = switch.lock().unwrap();
    if switch.recorder.is_some() {
        return axum::Json(json!({ "state": "recording" })).into_response();
    }
    let id = body["recording_id"].as_str().unwrap().to_owned();
    switch.asked.push(id.clone());
    if switch.refuse_codec {
        return (StatusCode::UNPROCESSABLE_ENTITY, r#"{"error":"unsupported_codec"}"#).into_response();
    }
    if !switch.files.insert(id.clone()) {
        return (StatusCode::CONFLICT, r#"{"error":"recording_exists"}"#).into_response();
    }
    switch.recorder = Some(id);
    axum::Json(json!({ "state": "recording" })).into_response()
}

async fn finalise(State(switch): State<Shared>) -> Response {
    let mut switch = switch.lock().unwrap();
    let Some(id) = switch.recorder.take() else {
        return (StatusCode::NOT_FOUND, "no active recording").into_response();
    };
    let state = if switch.fails { "failed" } else { "finished" };
    axum::Json(json!({ "state": state, "path": format!("/data/recordings/{id}.webm") })).into_response()
}

async fn server() -> Option<(ApiServer, Shared)> {
    let switch = Shared::default();
    let ok = || async { axum::Json(json!({ "ok": "true" })) };
    let app = axum::Router::new()
        .route("/api/sources/{id}/record", post(record).delete(ok))
        .route("/api/sources/{id}/record/finalise", post(finalise))
        .route("/api/sources/{id}", delete(ok))
        .route("/api/recordings/{id}/mp4", get(|| async { axum::Json(json!({ "status": "pending" })) }))
        .with_state(switch.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let pool = Arc::new(SwitchPool::new(Arc::new(SwitchClient::new(&url))));
    let server = api_server::start_custom(|_| {}, |state| state.switch_pool = Some(pool)).await?;
    Some((server, switch))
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

async fn live_stream(s: &ApiServer) -> Stream {
    let (_, room) = s.room().await;
    s.stream(room, &user("host"), None).await
}

async fn call(s: &ApiServer, method: &str, stream: &Stream, action: &str) -> (StatusCode, Value) {
    s.call(method, &format!("/streams/{}/{action}", stream.id), Some(&stream.host_user_id), None).await
}

/// `(part, status, mp4_status)` of every recording of the stream, oldest part first.
async fn parts(s: &ApiServer, stream: &Stream) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT replace(id, stream_id || '_', ''), status, mp4_status FROM mm_recordings
         WHERE stream_id = $1 ORDER BY id",
    )
    .bind(&stream.id)
    .fetch_all(&s.pool)
    .await
    .expect("recordings")
}

fn part(name: &str, status: &str, mp4: &str) -> (String, String, String) {
    (name.into(), status.into(), mp4.into())
}

#[tokio::test]
async fn after_a_restart_of_mm_switch_the_recording_goes_on_as_the_next_part() {
    let (s, switch) = server_or_skip!();
    let stream = live_stream(&s).await;
    let (status, first) = call(&s, "POST", &stream, "record").await;
    assert_eq!((status, &first["segment"]), (StatusCode::OK, &json!(1)), "{first}");

    // The files stay, the recorder is gone.
    switch.lock().unwrap().recorder = None;
    let (status, second) = call(&s, "POST", &stream, "record").await;
    assert_eq!((status, &second["segment"]), (StatusCode::OK, &json!(2)), "{second}");
    assert_eq!(second["recording_id"], format!("{}_rec2", stream.id));
    assert_eq!(
        parts(&s, &stream).await,
        [part("rec1", "ready", "pending"), part("rec2", "recording", "none")]
    );

    // Pausing and going on touch the second part only.
    assert_eq!(call(&s, "DELETE", &stream, "record").await.0, StatusCode::OK);
    assert_eq!(
        parts(&s, &stream).await,
        [part("rec1", "ready", "pending"), part("rec2", "paused", "none")]
    );
    let (_, again) = call(&s, "POST", &stream, "record").await;
    assert_eq!(again["recording_id"], second["recording_id"]);
    assert_eq!(parts(&s, &stream).await.len(), 2);
}

#[tokio::test]
async fn a_file_nobody_knows_about_is_left_alone() {
    let (s, switch) = server_or_skip!();
    let stream = live_stream(&s).await;
    switch.lock().unwrap().files.insert(format!("{}_rec1", stream.id));
    let (status, body) = call(&s, "POST", &stream, "record").await;
    assert_eq!((status, &body["segment"]), (StatusCode::OK, &json!(2)), "{body}");
    assert_eq!(parts(&s, &stream).await, [part("rec2", "recording", "none")]);
}

#[tokio::test]
async fn a_recording_that_was_closed_early_is_not_written_over() {
    let (s, switch) = server_or_skip!();
    let stream = live_stream(&s).await;
    call(&s, "POST", &stream, "record").await;
    sqlx::query("UPDATE mm_recordings SET status = 'ready' WHERE stream_id = $1")
        .bind(&stream.id)
        .execute(&s.pool)
        .await
        .unwrap();
    switch.lock().unwrap().recorder = None;
    call(&s, "POST", &stream, "record").await;
    // The next number at once: an older mm-switch would have emptied the first file.
    assert_eq!(
        switch.lock().unwrap().asked,
        [format!("{}_rec1", stream.id), format!("{}_rec2", stream.id)]
    );
}

#[tokio::test]
async fn it_stops_looking_for_a_free_part_after_a_few() {
    let (s, switch) = server_or_skip!();
    let stream = live_stream(&s).await;
    switch.lock().unwrap().files.extend((1..50).map(|n| format!("{}_rec{n}", stream.id)));
    let (status, _) = call(&s, "POST", &stream, "record").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(switch.lock().unwrap().asked.len(), 6);
    assert!(parts(&s, &stream).await.is_empty());
}

#[tokio::test]
async fn a_codec_that_cannot_be_recorded_is_refused_with_the_reason() {
    let (s, switch) = server_or_skip!();
    let stream = live_stream(&s).await;
    switch.lock().unwrap().refuse_codec = true;
    let (status, body) = call(&s, "POST", &stream, "record").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("Recording needs H.264"), "{body}");
    assert!(parts(&s, &stream).await.is_empty(), "no row, and nothing asked of LiveKit");
    assert_eq!(switch.lock().unwrap().asked.len(), 1, "asked once");
}

#[tokio::test]
async fn only_a_recording_that_worked_becomes_ready() {
    for (fails, status, mp4) in [(false, "ready", "pending"), (true, "failed", "none")] {
        let (s, switch) = server_or_skip!();
        let stream = live_stream(&s).await;
        switch.lock().unwrap().fails = fails;
        call(&s, "POST", &stream, "record").await;
        let (answer, body) = call(&s, "POST", &stream, "end").await;
        assert_eq!(answer, StatusCode::OK, "{body}");
        assert_eq!(parts(&s, &stream).await, [part("rec1", status, mp4)]);
    }
}
