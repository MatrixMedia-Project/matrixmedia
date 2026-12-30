//! What `SwitchClient` makes of mm-switch's answers about a recorder: "it is being recorded"
//! only when mm-switch says so about this very recording.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use mm_core::switch_client::{RecordStartError, RecordingFile, SwitchClient};
use serde_json::Value;

/// A switch with one answer for everything, which keeps the last request body.
async fn switch(status: u16, answer: &'static str) -> (SwitchClient, Arc<Mutex<String>>) {
    let body = Arc::new(Mutex::new(String::new()));
    let seen = body.clone();
    let app = axum::Router::new().fallback(move |request: String| async move {
        *seen.lock().unwrap() = request;
        (StatusCode::from_u16(status).unwrap(), answer)
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (SwitchClient::new(&url), body)
}

fn over(id: &str, failed: bool, kept: bool) -> RecordStartError {
    RecordStartError::RecorderOver { recording_id: id.into(), failed, kept }
}

#[tokio::test]
async fn a_start_says_what_is_really_recorded() {
    let other = || RecordStartError::OtherRunning { recording_id: "s_rec1".into() };
    use RecordingFile::{H264, WebM};
    let started: [(&str, Result<RecordingFile, RecordStartError>); 14] = [
        (r#"{"recording_id":"s_rec2","state":"recording","path":"/data/recordings/s_rec2.webm"}"#, Ok(WebM)),
        (r#"{"recording_id":"s_rec1","state":"recording","path":"/data/recordings/s_rec1.webm"}"#, Err(other())),
        // The build before the id was in the answer: the file says it.
        (r#"{"state":"recording","path":"/data/recordings/s_rec2.webm"}"#, Ok(WebM)),
        (r#"{"state":"recording","path":"/data/recordings/s_rec1.webm"}"#, Err(other())),
        (r#"{"state":"failed","path":"/data/recordings/s_rec2.webm"}"#, Err(over("s_rec2", true, true))),
        (r#"{"state":"finished","path":"/data/recordings/s_rec2.webm"}"#, Err(over("s_rec2", false, true))),
        (r#"{"state":"failed","path":"/data/recordings/s_rec1.webm"}"#, Err(over("s_rec1", true, true))),
        // Nothing says otherwise.
        (r#"{"state":"recording"}"#, Ok(WebM)),
        (r#"{"recording_id":"","path":""}"#, Ok(WebM)),
        (r#"{}"#, Ok(WebM)),
        ("ok", Ok(WebM)),
        // The file may be one that players cannot open. A build that does not say has WebM only.
        (r#"{"recording_id":"s_rec2","state":"recording","video_codec":"H264"}"#, Ok(H264)),
        (r#"{"recording_id":"s_rec2","state":"recording","video_codec":"VP8"}"#, Ok(WebM)),
        (r#"{"recording_id":"s_rec1","state":"recording","video_codec":"H264"}"#, Err(other())),
    ];
    for (answer, expected) in started {
        let (client, body) = switch(200, answer).await;
        assert_eq!(client.record_start_or_resume("s", "s_rec2", true).await, expected, "{answer}");
        let sent: Value = serde_json::from_str(&body.lock().unwrap()).unwrap();
        assert_eq!(sent, serde_json::json!({ "recording_id": "s_rec2", "captions": true }));
    }
}

#[tokio::test]
async fn a_refused_start_says_why() {
    use RecordStartError::*;
    // Go ends an error answer with a line feed.
    for (status, answer, expected) in [
        (404, "source not found\n", "SourceNotFound"),
        (409, "{\"error\":\"recording_exists\"}\n", "IdTaken"),
        (409, "{\"error\":\"a reason from later\"}\n", "IdTaken"),
        (409, "conflict", "IdTaken"),
        (409, "{\"error\":\"recording_in_use\"}\n", "InUse"),
        (409, "{\"error\":\"recording_id_mismatch\"}\n", "Other"),
        (422, "{\"error\":\"unsupported_codec\"}\n", "UnsupportedCodec"),
        (422, "{\"error\":\"a reason from later\"}\n", "UnsupportedCodec"),
        (422, "{\"error\":\"b_frames\"}\n", "BFrames"),
        (500, "{\"error\":\"could not create the recording\"}\n", "Other"),
    ] {
        let (client, _) = switch(status, answer).await;
        let got = match client.record_start_or_resume("s", "s_rec2", false).await.unwrap_err() {
            SourceNotFound(_) => "SourceNotFound",
            IdTaken(_) => "IdTaken",
            InUse(_) => "InUse",
            UnsupportedCodec(_) => "UnsupportedCodec",
            BFrames(_) => "BFrames",
            Other(_) => "Other",
            e => panic!("{status} {answer}: {e:?}"),
        };
        assert_eq!(got, expected, "{status} {answer}");
    }
    for (answer, expected) in [
        (
            r#"{"error":"recording_id_mismatch","recording_id":"s_rec1"}"#,
            OtherRunning { recording_id: "s_rec1".into() },
        ),
        (r#"{"error":"recording_failed","recording_id":"s_rec2"}"#, over("s_rec2", true, false)),
        (r#"{"error":"recording_failed"}"#, over("s_rec2", true, false)),
    ] {
        let (client, _) = switch(409, answer).await;
        assert_eq!(client.record_start_or_resume("s", "s_rec2", false).await, Err(expected), "{answer}");
    }
    let nobody = SwitchClient::new("http://127.0.0.1:9");
    assert!(matches!(nobody.record_start_or_resume("s", "s_rec2", false).await, Err(NoAnswer(_))));
}

#[tokio::test]
async fn a_finalise_can_name_its_recording() {
    let (client, body) = switch(200, r#"{"state":"failed","recording_id":"s_rec1"}"#).await;
    let closed = client.record_finalise("s", Some("s_rec1")).await.unwrap();
    assert_eq!(closed.failed_id(), Some("s_rec1"));
    assert_eq!(*body.lock().unwrap(), r#"{"recording_id":"s_rec1"}"#);

    // Without a name whatever runs is closed, and an older build names it by its file.
    let (client, body) = switch(200, r#"{"state":"failed","path":"/data/recordings/s_rec1.webm"}"#).await;
    assert_eq!(client.record_finalise("s", None).await.unwrap().failed_id(), Some("s_rec1"));
    assert_eq!(*body.lock().unwrap(), "");

    // Nothing of that recording runs.
    for (status, answer) in [(404, "no active recording\n"), (409, r#"{"error":"recording_id_mismatch"}"#)] {
        let (client, _) = switch(status, answer).await;
        assert_eq!(client.record_finalise("s", Some("s_rec1")).await.unwrap().failed_id(), None);
    }
    let (client, _) = switch(500, "").await;
    assert!(client.record_finalise("s", Some("s_rec1")).await.is_err());
}
