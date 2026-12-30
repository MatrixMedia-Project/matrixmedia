//! mm-core stops in the middle of an end, after the stream was written as ended: the next start
//! finishes it, and nobody is told twice. Through the sweep and a real Postgres
//! (`just test-db`), with a stand-in mm-switch and a stand-in homeserver.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/ended_broadcast.rs"]
mod ended_broadcast;
#[path = "support/recording_switch.rs"]
mod recording_switch;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use axum::http::StatusCode;
use ended_broadcast::{Caller, EVERYBODY, Rig, rig, until};
use mm_api::stream_lifecycle::{
    EndContext, RecordingRelease, StreamSweeper, end_and_finalise_stream, run_stream_sweep,
};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};

/// The sweep looks at every stream there is, so these tests take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

macro_rules! rig_or_skip {
    () => {{
        let Some(rig) = rig().await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig
    }};
}

impl Rig {
    /// An end by `release`, in the middle of which mm-core stops: at the point `there`.
    async fn stop_during_an_end(&self, release: RecordingRelease, there: impl AsyncFn() -> bool) {
        let (state, stream) = (self.s.state.clone(), self.stream.clone());
        let end = tokio::spawn(async move {
            let cfg = state.config();
            end_and_finalise_stream(&EndContext::from_state(&state, &cfg), &stream, release).await
        });
        until("the point to stop at", there).await;
        end.abort();
        assert!(end.await.unwrap_err().is_cancelled());
    }

    /// The first look of the sweep after a start. The tests run in one process, which has not
    /// been stopped, so the end is moved to before its start.
    async fn start_again(&self) {
        self.start_again_after("2 hours").await;
    }

    async fn start_again_after(&self, time: &str) {
        self.sql(&format!(
            "UPDATE mm_unfinished_ends SET begun_at = now() - interval '{time}'
              WHERE stream_id = '{{stream}}'"
        ))
        .await;
        run_stream_sweep(&self.s.state, &mut StreamSweeper::new()).await;
    }

    /// What Synapse says from now on when it is asked for the marker of the room.
    fn marker_is(&self, status: StatusCode, marker: Value) {
        let place = format!("/rooms/{}/state/{}/", self.room, self.marker());
        self.s.homeserver.answer_get(&place, status, marker);
    }

    fn room_shows(&self, stream: &str, status: &str) {
        self.marker_is(StatusCode::OK, json!({ "stream_id": stream, "status": status }));
    }

    fn homeserver_is_not_up(&self) {
        self.marker_is(StatusCode::BAD_GATEWAY, json!({}));
    }

    /// The messages of this end that are noted as sent; `None` when nothing is left to do.
    async fn unfinished(&self) -> Option<Vec<String>> {
        sqlx::query_scalar("SELECT sent FROM mm_unfinished_ends WHERE stream_id = $1")
            .bind(&self.stream.id)
            .fetch_optional(&self.s.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn an_end_that_a_restart_cut_off_is_finished() {
    let _turn = TURN.lock().await;
    for (release, like) in
        [(RecordingRelease::Publish, Caller::Encoder), (RecordingRelease::Withhold, Caller::Admin)]
    {
        let rig = rig_or_skip!();
        let release_matrix = rig.s.homeserver.hold(&rig.first_call_to_matrix());
        rig.stop_during_an_end(release, async || rig.calls_matrix()).await;
        release_matrix.send(true).unwrap();
        let left = rig.left().await;
        assert_eq!((left.stream.as_str(), left.ended_markers, left.ended_messages), ("ended", 0, 0));
        // As if it had been stopped a little earlier, before the media was cut.
        rig.switch.lock().unwrap().gone.clear();

        // An end that can still be running is left alone.
        run_stream_sweep(&rig.s.state, &mut StreamSweeper::new()).await;
        assert_eq!(rig.unfinished().await, Some(vec![]));
        // After a restart of everything Synapse may take longer than mm-core.
        rig.homeserver_is_not_up();
        rig.start_again().await;
        assert_eq!(rig.unfinished().await, Some(vec![]), "it waits for the homeserver");
        assert_eq!(rig.left().await.ended_messages, 0);

        rig.room_shows(&rig.stream.id, "active");
        rig.start_again().await;
        rig.is_over(like).await;
        assert_eq!(rig.unfinished().await, None);
        rig.start_again().await;
        rig.is_over(like).await;
        rig.done().await;
    }
}

/// Everybody has been told, and mm-core stops before the broadcast is out of the search.
#[tokio::test]
async fn what_was_sent_before_a_restart_is_not_sent_again() {
    let _turn = TURN.lock().await;
    let rig = rig_or_skip!();
    // Not from the pool: it has two connections, one for the end and one to look with.
    let mut own = PgConnection::connect(&std::env::var("MM_DATABASE_URL").unwrap()).await.unwrap();
    let mut busy = own.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM mm_public_catalogue WHERE kind = 'live' AND resource_id = $1 FOR UPDATE")
        .bind(&rig.stream.id)
        .execute(&mut *busy)
        .await
        .unwrap();
    let sent = vec!["ended".to_string(), format!("{}_rec1", rig.stream.id)];
    rig.stop_during_an_end(RecordingRelease::Publish, async || {
        rig.unfinished().await.as_ref() == Some(&sent)
    })
    .await;
    assert!(rig.left().await.found_by_search);
    busy.rollback().await.unwrap();

    rig.room_shows(&rig.stream.id, "ended");
    rig.start_again().await;
    rig.is_over(Caller::Encoder).await;
    assert_eq!(rig.unfinished().await, None);
    rig.done().await;
}

/// The host is live again by the time the old end is finished.
#[tokio::test]
async fn an_end_that_is_finished_late_leaves_a_newer_broadcast_live() {
    let _turn = TURN.lock().await;
    let rig = rig_or_skip!();
    let release_matrix = rig.s.homeserver.hold(&rig.first_call_to_matrix());
    rig.stop_during_an_end(RecordingRelease::Publish, async || rig.calls_matrix()).await;
    release_matrix.send(true).unwrap();
    rig.room_shows("a-newer-one", "active");
    rig.start_again().await;
    let left = rig.left().await;
    assert_eq!((left.ended_markers, left.ended_messages, left.recordings_announced), (0, 1, 1));
    assert_eq!(rig.unfinished().await, None);
    rig.done().await;
}

/// A room that never answers does not keep an end for ever.
#[tokio::test]
async fn an_end_waits_one_day_for_its_room() {
    let _turn = TURN.lock().await;
    let rig = rig_or_skip!();
    let release_matrix = rig.s.homeserver.hold(&rig.first_call_to_matrix());
    rig.stop_during_an_end(RecordingRelease::Publish, async || rig.calls_matrix()).await;
    release_matrix.send(true).unwrap();
    rig.homeserver_is_not_up();
    rig.start_again_after("23 hours").await;
    assert_eq!(rig.unfinished().await, Some(vec![]));
    rig.start_again_after("25 hours").await;
    assert_eq!(rig.unfinished().await, None);
    let left = rig.left().await;
    assert_eq!((left.ended_markers, left.ended_messages, left.recordings_announced), (0, 1, 1));
    rig.done().await;
}

/// An end that nobody cuts off leaves nothing to do.
#[tokio::test]
async fn an_end_that_ran_through_is_not_looked_at_again() {
    let _turn = TURN.lock().await;
    for caller in EVERYBODY {
        let rig = rig_or_skip!();
        assert_eq!(rig.end(caller).await.0, StatusCode::OK);
        rig.is_over(caller).await;
        assert_eq!(rig.unfinished().await, None);
        rig.start_again().await;
        rig.is_over(caller).await;
        rig.done().await;
    }
}
