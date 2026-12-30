//! The end of a broadcast runs to its end, also when whoever asked for it hangs up: the host
//! (Stop), an administrator, or mm-switch for an encoder such as OBS, which waits five seconds
//! and does not ask again. Through the real routes and a real Postgres (`just test-db`), with a
//! stand-in mm-switch and a stand-in homeserver.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/ended_broadcast.rs"]
mod ended_broadcast;
#[path = "support/recording_switch.rs"]
mod recording_switch;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::time::Duration;

use api_server::user;
use axum::http::StatusCode;
use ended_broadcast::{Caller, EVERYBODY, TOKEN, rig};
use serde_json::json;

macro_rules! rig_or_skip {
    () => {{
        let Some(rig) = rig().await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig
    }};
}

/// mm-switch takes its time to close the recording. The stream is not written as ended yet.
#[tokio::test]
async fn an_end_goes_on_when_its_caller_hangs_up_while_the_recording_is_closed() {
    for caller in EVERYBODY {
        let rig = rig_or_skip!();
        rig.switch.lock().unwrap().slow_finalise = Duration::from_millis(700);
        rig.hang_up(caller, async || rig.closes_the_recording()).await;
        assert_eq!(rig.left().await.stream, "active", "{caller:?}: hung up before that was written");
        rig.is_over(caller).await;
        rig.done().await;
    }
}

/// The homeserver is slow. The stream is written as ended, and nobody has been told.
#[tokio::test]
async fn an_end_goes_on_when_its_caller_hangs_up_before_anybody_was_told() {
    for caller in EVERYBODY {
        let rig = rig_or_skip!();
        let release = rig.s.homeserver.hold(&rig.first_call_to_matrix());
        rig.hang_up(caller, async || rig.calls_matrix()).await;
        let left = rig.left().await;
        assert_eq!((left.stream.as_str(), left.ended_markers), ("ended", 0), "{caller:?}");
        // Time enough for the server to see that the caller has gone.
        tokio::time::sleep(Duration::from_millis(300)).await;
        release.send(true).unwrap();
        rig.is_over(caller).await;
        rig.done().await;
    }
}

/// Before an encoder's broadcast is ended, the homeserver is asked whether it is an encoder's.
#[tokio::test]
async fn the_end_of_an_encoder_goes_on_when_its_caller_hangs_up_before_it_began() {
    let rig = rig_or_skip!();
    let place = format!("/rooms/{}/state/{}", rig.room, rig.marker());
    let release = rig.s.homeserver.hold(&place);
    let asked = async || rig.s.homeserver.recorded().iter().any(|r| r.path.contains(&place));
    rig.hang_up(Caller::Encoder, asked).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!rig.closes_the_recording());
    release.send(true).unwrap();
    rig.is_over(Caller::Encoder).await;
    rig.done().await;
}

/// Whoever stays on the line has the same answers as ever.
#[tokio::test]
async fn a_caller_who_waits_has_the_answer() {
    for caller in EVERYBODY {
        let rig = rig_or_skip!();
        let recording = format!("{}_rec1", rig.stream.id);
        let (first, again) = match caller {
            Caller::Host => (json!({ "ok": true }), json!({ "ok": true })),
            Caller::Admin => (
                json!({ "ok": true, "withheld_recordings": [recording] }),
                json!({ "ok": true, "withheld_recordings": [] }),
            ),
            Caller::Encoder => (json!({ "ended": true }), json!({ "ended": false })),
        };
        assert_eq!(rig.end(caller).await, (StatusCode::OK, first), "{caller:?}");
        rig.is_over(caller).await;
        assert_eq!(rig.end(caller).await, (StatusCode::OK, again), "{caller:?}, again");
        rig.done().await;
    }
}

#[tokio::test]
async fn who_may_not_end_a_broadcast_is_told_so() {
    let rig = rig_or_skip!();
    let path = format!("/streams/{}/end", rig.stream.id);
    let stranger = user("stranger");
    let (status, body) = rig.s.call("POST", &path, Some(&stranger), None).await;
    assert_eq!((status, &body["error"]), (StatusCode::UNAUTHORIZED, &json!("MM_FORBIDDEN")), "{body}");
    assert_eq!(rig.s.call("POST", &path, None, None).await.0, StatusCode::UNAUTHORIZED);
    let unknown = json!({ "stream_id": "nothing" });
    assert_eq!(rig.s.internal_post("/ingest/end", "wrong", unknown.clone()).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(rig.s.internal_post("/ingest/end", TOKEN, unknown).await.0, StatusCode::NOT_FOUND);
    let host = rig.stream.host_user_id.as_str();
    assert_eq!(rig.s.call("POST", "/streams/nothing/end", Some(host), None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(rig.s.admin_delete("/streams/nothing").await.0, StatusCode::NOT_FOUND);
    let left = rig.left().await;
    assert_eq!((left.stream.as_str(), left.recording.as_str()), ("active", "recording"));
    rig.done().await;
}

/// The host stops OBS, and presses Stop in the app too.
#[tokio::test]
async fn two_ends_at_once_end_the_broadcast_once() {
    for _ in 0..5 {
        let rig = rig_or_skip!();
        rig.switch.lock().unwrap().slow_finalise = Duration::from_millis(30);
        let (encoder, host) = tokio::join!(rig.end(Caller::Encoder), rig.end(Caller::Host));
        assert_eq!((encoder.0, host.0), (StatusCode::OK, StatusCode::OK), "{encoder:?} {host:?}");
        rig.is_over(Caller::Host).await;
        rig.done().await;
    }
}

/// The app gives up on a slow Stop, and the host presses it again while the first still runs.
#[tokio::test]
async fn an_end_that_is_asked_for_again_after_a_hang_up_happens_once() {
    let rig = rig_or_skip!();
    let release = rig.s.homeserver.hold(&rig.first_call_to_matrix());
    rig.hang_up(Caller::Encoder, async || rig.calls_matrix()).await;
    let (status, body) = rig.end(Caller::Host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    release.send(true).unwrap();
    rig.is_over(Caller::Host).await;
    rig.done().await;
}
