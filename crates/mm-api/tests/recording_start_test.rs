//! The record button: whatever mm-switch says about the recorder it has, the rows afterwards
//! say what is really being recorded. Against the new mm-switch and against the one before it.
//! Through the real routes and a real Postgres (`just test-db`), with a stand-in mm-switch.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/recording_switch.rs"]
mod recording_switch;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::Arc;
use std::time::Duration;

use api_server::{ApiServer, user};
use axum::http::StatusCode;
use mm_api::switch_pool::SwitchPool;
use mm_core::switch_client::switch_source_id;
use mm_db::models::Stream;
use recording_switch::{Recorder, Shared};
use serde_json::Value;
use sqlx::ConnectOptions;

/// For a test that changes a table and one that keeps a lock: together they would hold up every
/// other test.
static ALONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Rig {
    s: ApiServer,
    switch: Shared,
    stream: Stream,
    source: String,
}

async fn rig(today: bool, payments: bool) -> Option<Rig> {
    let (switch, client) = recording_switch::spawn(today).await;
    let pool = Arc::new(SwitchPool::new(client));
    let s = api_server::start_custom(
        |config| config.monetization.enabled = payments,
        |state| {
            state.switch_pool = Some(pool);
            state.payments_on = payments;
        },
    )
    .await?;
    let (_, room) = s.room().await;
    let stream = s.stream(room, &user("host"), None).await;
    let source = switch_source_id(&stream.id);
    Some(Rig { s, switch, stream, source })
}

macro_rules! rig_or_skip {
    ($today:expr) => {
        rig_or_skip!($today, true)
    };
    ($today:expr, $payments:expr) => {{
        let Some(rig) = rig($today, $payments).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig
    }};
}

impl Rig {
    async fn call(&self, method: &str, action: &str) -> (StatusCode, Value) {
        let path = format!("/streams/{}/{action}", self.stream.id);
        self.s.call(method, &path, Some(&self.stream.host_user_id), None).await
    }

    async fn press(&self) -> (StatusCode, Value) {
        self.call("POST", "record").await
    }

    /// Press record, and it is recorded: which part?
    #[track_caller]
    fn part_of(&self, (status, body): (StatusCode, Value)) -> String {
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "recording");
        let id = body["recording_id"].as_str().unwrap();
        let part = id.strip_prefix(&format!("{}_", self.stream.id)).unwrap().to_owned();
        assert_eq!(format!("rec{}", body["segment"]), part);
        part
    }

    fn id(&self, part: &str) -> String {
        format!("{}_{part}", self.stream.id)
    }

    /// `part status`, oldest first.
    async fn rows(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT replace(id, stream_id || '_', '') || ' ' || status FROM mm_recordings
             WHERE stream_id = $1 ORDER BY created_at, id",
        )
        .bind(&self.stream.id)
        .fetch_all(&self.s.pool)
        .await
        .expect("recordings")
    }

    async fn sql(&self, sql: &str) {
        let sql = sql.replace("{stream}", &self.stream.id);
        sqlx::raw_sql(&sql).execute(&self.s.pool).await.expect("sql");
    }

    /// One that is not of the small pool that the server and the tests share.
    async fn connection(&self) -> sqlx::PgConnection {
        self.s.pool.connect_options().connect().await.expect("connection")
    }

    async fn row(&self, part: &str, status: &str) {
        self.sql(&format!(
            "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type,
                                        storage_key, egress_id)
             SELECT id || '_{part}', id, room_id, host_user_id, '{status}', 'video',
                    '/data/recordings/' || id || '_{part}.webm', 'mm-switch:stream-' || id
               FROM mm_streams WHERE id = '{{stream}}'"
        ))
        .await;
    }

    fn recorder(&self) -> Option<(String, &'static str)> {
        let recorder = self.switch.lock().unwrap().recorder(&self.source)?;
        Some((recorder.id.replace(&format!("{}_", self.stream.id), ""), recorder.state))
    }

    fn set_recorder(&self, part: &str, state: &'static str) {
        let mut switch = self.switch.lock().unwrap();
        switch.files.insert(self.id(part));
        switch.recorders.insert(self.source.clone(), Recorder { id: self.id(part), state });
    }

    fn finalised(&self) -> Vec<String> {
        self.switch.lock().unwrap().finalised()
    }

    async fn files_to_delete(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT recording_id FROM mm_recording_file_deletions WHERE recording_id LIKE $1 || '%'",
        )
        .bind(&self.stream.id)
        .fetch_all(&self.s.pool)
        .await
        .expect("deletions")
    }
}

const BOTH: [bool; 2] = [false, true];

#[tokio::test]
async fn pausing_and_pressing_again_goes_on_in_the_same_recording() {
    for today in BOTH {
        let rig = rig_or_skip!(today);
        assert_eq!(rig.part_of(rig.press().await), "rec1");
        // A second press while it records changes nothing.
        assert_eq!(rig.part_of(rig.press().await), "rec1");
        assert_eq!(rig.rows().await, ["rec1 recording"]);

        assert_eq!(rig.call("DELETE", "record").await.0, StatusCode::OK);
        assert_eq!(rig.rows().await, ["rec1 paused"]);
        assert_eq!(rig.part_of(rig.press().await), "rec1");
        assert_eq!(rig.rows().await, ["rec1 recording"]);
        assert_eq!(rig.recorder(), Some(("rec1".into(), "recording")));
        assert!(rig.finalised().is_empty());
    }
}

#[tokio::test]
async fn a_recorder_that_gave_up_leaves_a_failed_part_and_the_next_one_starts() {
    for today in BOTH {
        for before in ["recording", "paused"] {
            let rig = rig_or_skip!(today);
            rig.row("rec1", before).await;
            rig.set_recorder("rec1", "failed");
            assert_eq!(rig.part_of(rig.press().await), "rec2", "today = {today}");
            assert_eq!(rig.rows().await, ["rec1 failed", "rec2 recording"]);
            assert_eq!(rig.recorder(), Some(("rec2".into(), "recording")));
        }
    }
}

/// The encoder hung up and published again: what it recorded before is complete.
#[tokio::test]
async fn a_recorder_that_was_closed_leaves_a_ready_part_and_the_next_one_starts() {
    for today in BOTH {
        let rig = rig_or_skip!(today);
        rig.row("rec1", "recording").await;
        rig.set_recorder("rec1", "finished");
        assert_eq!(rig.part_of(rig.press().await), "rec2", "today = {today}");
        assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"]);
        assert_eq!(rig.recorder(), Some(("rec2".into(), "recording")));
    }
}

/// A source has one recorder, so whatever else is open has none: also a part that was left open
/// behind a newer one. What LiveKit records is not mm-switch's.
#[tokio::test]
async fn a_new_part_closes_every_part_before_it() {
    for today in BOTH {
        for codec in [false, true] {
            let rig = rig_or_skip!(today);
            for (part, status) in [("rec1", "recording"), ("rec2", "paused"), ("seg3", "recording")] {
                rig.row(part, status).await;
                rig.switch.lock().unwrap().files.insert(rig.id(part));
            }
            rig.sql("UPDATE mm_recordings SET egress_id = 'EG_x' WHERE id = '{stream}_seg3'").await;
            if codec {
                rig.switch.lock().unwrap().not_recordable.insert(rig.source.clone());
                assert_eq!(rig.press().await.0, StatusCode::BAD_REQUEST);
                assert_eq!(rig.rows().await, ["rec1 ready", "rec2 ready", "seg3 recording"]);
            } else {
                assert_eq!(rig.part_of(rig.press().await), "rec3", "today = {today}");
                let rows = ["rec1 ready", "rec2 ready", "seg3 recording", "rec3 recording"];
                assert_eq!(rig.rows().await, rows, "today = {today}");
            }
        }
    }
}

/// A recorder that failed while no part was open is only in the way.
#[tokio::test]
async fn a_dead_recorder_of_a_closed_part_is_put_away() {
    for today in BOTH {
        let rig = rig_or_skip!(today);
        rig.row("rec1", "ready").await;
        rig.set_recorder("rec1", "failed");
        assert_eq!(rig.part_of(rig.press().await), "rec2", "today = {today}");
        assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"]);
        assert_eq!(rig.recorder(), Some(("rec2".into(), "recording")));
    }
}

/// mm-switch still records a part that is closed here: that recorder is closed, and the press
/// starts a part of its own.
#[tokio::test]
async fn a_recorder_whose_part_is_closed_makes_room_for_the_next_part() {
    for today in BOTH {
        for closed in ["deleted", "ready", "failed"] {
            let rig = rig_or_skip!(today);
            rig.row("rec1", closed).await;
            rig.set_recorder("rec1", "recording");
            assert_eq!(rig.part_of(rig.press().await), "rec2", "{closed}, today = {today}");
            assert_eq!(rig.rows().await, [format!("rec1 {closed}"), "rec2 recording".into()]);
            assert_eq!(rig.recorder(), Some(("rec2".into(), "recording")));
            assert_eq!(rig.finalised(), [rig.id("rec1")], "once, and by name");
        }
    }
}

/// Nobody here knows the recording that runs, so nobody here may end it or write it down.
#[tokio::test]
async fn an_unknown_recording_that_runs_is_left_alone() {
    for today in BOTH {
        for open in [false, true] {
            let rig = rig_or_skip!(today);
            if open {
                rig.row("rec1", "recording").await;
            }
            rig.set_recorder("rec7", "recording");
            let (status, _) = rig.press().await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "today = {today}");
            assert_eq!(rig.rows().await, vec!["rec1 recording"; usize::from(open)]);
            assert_eq!(rig.recorder(), Some(("rec7".into(), "recording")));
            assert!(rig.finalised().is_empty());
        }
    }
}

/// Another press has started it and has not written its row yet.
#[tokio::test]
async fn a_press_waits_for_the_row_of_the_press_before_it() {
    for today in BOTH {
        let rig = rig_or_skip!(today);
        rig.row("rec1", "recording").await;
        rig.set_recorder("rec2", "recording");
        let (pressed, ()) = tokio::join!(rig.press(), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            rig.sql("UPDATE mm_recordings SET status = 'ready' WHERE stream_id = '{stream}'").await;
            rig.row("rec2", "recording").await;
        });
        assert_eq!(rig.part_of(pressed), "rec2", "today = {today}");
        assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"]);
        assert!(rig.finalised().is_empty());
    }
}

#[tokio::test]
async fn two_presses_at_once_make_one_recording() {
    for today in BOTH {
        let rig = rig_or_skip!(today);
        rig.switch.lock().unwrap().slow_start = Duration::from_millis(100);
        let (a, b) = tokio::join!(rig.press(), rig.press());
        assert_eq!((rig.part_of(a), rig.part_of(b)), ("rec1".into(), "rec1".into()));
        assert_eq!(rig.rows().await, ["rec1 recording"]);

        // The same after a restart of mm-switch, where both go on with the next part.
        rig.switch.lock().unwrap().restart();
        let (a, b) = tokio::join!(rig.press(), rig.press());
        assert_eq!((rig.part_of(a), rig.part_of(b)), ("rec2".into(), "rec2".into()));
        assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"], "today = {today}");
        assert_eq!(rig.recorder(), Some(("rec2".into(), "recording")));
        assert!(rig.finalised().is_empty());
    }
}

/// Both change mm-switch first and the row afterwards. Whichever comes second counts.
#[tokio::test]
async fn a_press_and_a_pause_take_turns() {
    const WAIT: &str = "SELECT pg_sleep(0.2)";
    for today in BOTH {
        // The pause comes while the press is on its way: a new recording, one that is running
        // already, and one that goes on in its next part.
        for before in ["nothing", "recording", "restart"] {
            let rig = rig_or_skip!(today);
            if before != "nothing" {
                rig.press().await;
            }
            if before == "restart" {
                rig.switch.lock().unwrap().restart();
            }
            rig.switch.lock().unwrap().on_start = Some((rig.s.pool.clone(), WAIT.into()));
            let (pressed, (paused, body)) = tokio::join!(rig.press(), async {
                tokio::time::sleep(Duration::from_millis(80)).await;
                rig.call("DELETE", "record").await
            });
            let part = rig.part_of(pressed);
            assert_eq!(paused, StatusCode::OK, "{body}");
            let rows = rig.rows().await;
            assert_eq!(rows.last(), Some(&format!("{part} paused")), "{before}, today = {today}");
            assert_eq!(rig.recorder(), Some((part, "paused")), "{before}, today = {today}");
        }

        // The press comes while the pause is on its way.
        let rig = rig_or_skip!(today);
        rig.press().await;
        rig.switch.lock().unwrap().on_pause = Some((rig.s.pool.clone(), WAIT.into()));
        let ((paused, body), pressed) = tokio::join!(rig.call("DELETE", "record"), async {
            tokio::time::sleep(Duration::from_millis(80)).await;
            rig.press().await
        });
        assert_eq!(paused, StatusCode::OK, "{body}");
        assert_eq!(rig.part_of(pressed), "rec1");
        assert_eq!(rig.rows().await, ["rec1 recording"], "today = {today}");
        assert_eq!(rig.recorder(), Some(("rec1".into(), "recording")));
    }
}

/// The pause goes on without the host's connection, up to the row.
#[tokio::test]
async fn a_host_who_hangs_up_during_the_pause_has_paused_all_the_same() {
    let rig = rig_or_skip!(false);
    rig.press().await;
    rig.switch.lock().unwrap().on_pause = Some((rig.s.pool.clone(), "SELECT pg_sleep(0.4)".into()));
    let pause = rig.call("DELETE", "record");
    assert!(tokio::time::timeout(Duration::from_millis(150), pause).await.is_err());
    assert_eq!(rig.recorder(), Some(("rec1".into(), "paused")));
    for _ in 0..50 {
        if rig.rows().await == ["rec1 paused"] {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{:?}", rig.rows().await);
}

/// The row of the first press takes its time. The second press waits for it.
#[tokio::test]
async fn a_press_waits_for_a_slow_press_before_it() {
    let _alone = ALONE.lock().await;
    for today in BOTH {
        let rig = rig_or_skip!(today);
        rig.press().await;
        rig.switch.lock().unwrap().restart();
        let mut busy = rig.connection().await;
        let lock = format!("BEGIN; SELECT 1 FROM mm_streams WHERE id = '{}' FOR UPDATE", rig.stream.id);
        sqlx::raw_sql(&lock).execute(&mut busy).await.unwrap();
        let later = Duration::from_millis(100);
        let (a, b, ()) = tokio::join!(
            rig.press(),
            async {
                tokio::time::sleep(later).await;
                rig.press().await
            },
            async {
                tokio::time::sleep(Duration::from_millis(1800)).await;
                sqlx::raw_sql("ROLLBACK").execute(&mut busy).await.unwrap();
            }
        );
        assert_eq!((rig.part_of(a), rig.part_of(b)), ("rec2".into(), "rec2".into()));
        assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"], "today = {today}");
    }
}

/// The end of the stream and a takedown do not wait for a press that takes long.
#[tokio::test]
async fn a_slow_press_does_not_hold_up_the_end_or_a_takedown() {
    for end in [true, false] {
        let rig = rig_or_skip!(false);
        rig.press().await;
        rig.switch.lock().unwrap().restart();
        rig.switch.lock().unwrap().slow_start = Duration::from_secs(2);
        let ((pressed, _), took) = tokio::join!(rig.press(), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let started = std::time::Instant::now();
            let (status, body) = if end {
                rig.call("POST", "end").await
            } else {
                let takedown = serde_json::json!({
                    "action_type": "delete_recording", "target_type": "recording",
                    "target_id": rig.id("rec1"), "reason": "test",
                });
                rig.s.admin_post("/moderation/actions", takedown).await
            };
            assert_eq!(status, StatusCode::OK, "{body}");
            started.elapsed()
        });
        assert!(took < Duration::from_millis(1500), "{took:?}");
        let running = rig.recorder().filter(|(_, state)| *state == "recording");
        if end {
            assert_eq!(pressed, StatusCode::BAD_REQUEST);
            assert_eq!(rig.rows().await, ["rec1 ready"]);
            assert_eq!(running, None);
        } else {
            assert_eq!(pressed, StatusCode::OK);
            assert_eq!(rig.rows().await, ["rec1 deleted", "rec2 recording"]);
            assert_eq!(running, Some(("rec2".into(), "recording")));
        }
    }
}

/// The stream ends between the start on mm-switch and the row.
#[tokio::test]
async fn nothing_is_recorded_for_a_stream_that_has_ended() {
    for today in BOTH {
        let rig = rig_or_skip!(today);
        let end = format!("UPDATE mm_streams SET status = 'ended' WHERE id = '{}'", rig.stream.id);
        rig.switch.lock().unwrap().on_start = Some((rig.s.pool.clone(), end));
        let (status, body) = rig.press().await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(rig.rows().await.is_empty());
        assert_eq!(rig.recorder(), None);
        assert_eq!(rig.finalised(), [rig.id("rec1")]);
        // No row names this file, so it is not left for ever.
        assert_eq!(rig.files_to_delete().await, [rig.id("rec1")]);
    }
}

/// The end of the stream is being written while the press writes its row. The row waits to see
/// how that comes out: the end has looked for open recordings and will not see this one.
#[tokio::test]
async fn a_row_is_not_written_past_the_end_of_the_stream() {
    let _alone = ALONE.lock().await;
    for today in BOTH {
        let rig = rig_or_skip!(today);
        let mut end = rig.connection().await;
        let ends = format!("BEGIN; UPDATE mm_streams SET status = 'ended' WHERE id = '{}'", rig.stream.id);
        sqlx::raw_sql(&ends).execute(&mut end).await.unwrap();
        let ((status, body), ()) = tokio::join!(rig.press(), async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            sqlx::raw_sql("COMMIT").execute(&mut end).await.unwrap();
        });
        assert_eq!(status, StatusCode::BAD_REQUEST, "today = {today}: {body}");
        assert!(rig.rows().await.is_empty());
        assert_eq!(rig.recorder(), None);
    }
}

/// The host ends the stream while the press is on its way: whichever is first, no recording
/// stays open and no recorder goes on.
#[tokio::test]
async fn a_press_and_the_end_of_the_stream_at_once_leave_nothing_running() {
    for today in BOTH {
        for wait in [0, 5, 10, 20, 40] {
            let rig = rig_or_skip!(today);
            rig.switch.lock().unwrap().slow_start = Duration::from_millis(20);
            let (_, (ended, _)) = tokio::join!(rig.press(), async {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                rig.call("POST", "end").await
            });
            assert_eq!(ended, StatusCode::OK);
            let rows = rig.rows().await;
            assert!(rows.is_empty() || rows == ["rec1 ready"], "{rows:?} after {wait} ms");
            let open = rig.recorder().filter(|(_, state)| *state == "recording");
            assert_eq!(open, None, "after {wait} ms, today = {today}");
        }
    }
}

/// The end closes the recorder, which takes a moment, and a press starts the next part in that
/// moment: its recorder is closed as well, not only its row.
#[tokio::test]
async fn a_part_that_starts_while_the_end_closes_the_recorder_is_closed_with_it() {
    for today in BOTH {
        let rig = rig_or_skip!(today);
        rig.press().await;
        rig.switch.lock().unwrap().slow_finalise = Duration::from_millis(300);
        let ((status, body), pressed) = tokio::join!(rig.call("POST", "end"), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            rig.press().await
        });
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(rig.part_of(pressed), "rec2");
        assert_eq!(rig.rows().await, ["rec1 ready", "rec2 ready"]);
        assert_eq!(rig.recorder(), None, "today = {today}");
    }
}

/// The last moment for a press: the end has closed the recordings, and the stream is still
/// active. The end looks again once the stream is over.
#[tokio::test]
async fn a_part_that_starts_during_the_end_of_the_stream_is_closed_with_it() {
    let _alone = ALONE.lock().await;
    for today in BOTH {
        let rig = rig_or_skip!(today);
        rig.press().await;
        rig.switch.lock().unwrap().after_finalise =
            Some(Recorder { id: rig.id("rec2"), state: "recording" });
        // The row of the new part is committed just before the stream's status changes.
        let name = format!("late_part_{}", rig.stream.id.replace('-', "_"));
        rig.sql(&format!(
            "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
                 INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status,
                                            media_type, storage_key, egress_id)
                 VALUES (NEW.id || '_rec2', NEW.id, NEW.room_id, NEW.host_user_id, 'recording',
                         'video', 'x', 'mm-switch:stream-' || NEW.id);
                 RETURN NEW;
             END $$;
             CREATE TRIGGER {name} BEFORE UPDATE ON mm_streams FOR EACH ROW
                 WHEN (NEW.id = '{{stream}}' AND NEW.status = 'ended') EXECUTE FUNCTION {name}()"
        ))
        .await;
        let (status, body) = rig.call("POST", "end").await;
        rig.sql(&format!("DROP TRIGGER {name} ON mm_streams; DROP FUNCTION {name}()")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(rig.rows().await, ["rec1 ready", "rec2 ready"]);
        assert_eq!(rig.recorder(), None, "today = {today}");
    }
}

/// A row that is closed stays closed, also when the press had seen it open. The recorder is
/// closed too, and after a takedown nothing of the recording comes back.
#[tokio::test]
async fn a_recording_that_is_closed_meanwhile_is_not_opened_again() {
    for today in BOTH {
        for (before, closed) in [
            ("paused", "deleted"),
            ("recording", "deleted"),
            ("paused", "ready"),
            ("paused", "failed"),
        ] {
            for lost in [false, true] {
                let case = format!("{before}, {closed}, answer lost: {lost}, today = {today}");
                let rig = rig_or_skip!(today);
                rig.row("rec1", before).await;
                rig.set_recorder("rec1", before);
                let close =
                    format!("UPDATE mm_recordings SET status = '{closed}' WHERE id = '{}'", rig.id("rec1"));
                {
                    let mut switch = rig.switch.lock().unwrap();
                    switch.on_start = Some((rig.s.pool.clone(), close));
                    switch.lose_start = lost;
                }
                let (status, body) = rig.press().await;
                let expected = if lost { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::BAD_REQUEST };
                assert_eq!(status, expected, "{case}: {body}");
                assert_eq!(rig.rows().await, [format!("rec1 {closed}")], "{case}");
                assert_eq!(rig.recorder(), None, "{case}");
                assert_eq!(rig.finalised(), [rig.id("rec1")], "{case}");
                let files = if closed == "deleted" { vec![rig.id("rec1")] } else { vec![] };
                assert_eq!(rig.files_to_delete().await, files, "{case}");
            }
        }
    }
}

#[tokio::test]
async fn a_recording_whose_row_cannot_be_written_is_stopped() {
    let _alone = ALONE.lock().await;
    for today in BOTH {
        let rig = rig_or_skip!(today);
        let name = format!("refuse_{}", rig.stream.id.replace('-', "_"));
        rig.sql(&format!(
            "ALTER TABLE mm_recordings ADD CONSTRAINT {name} CHECK (stream_id <> '{{stream}}') NOT VALID"
        ))
        .await;
        let (status, _) = rig.press().await;
        rig.sql(&format!("ALTER TABLE mm_recordings DROP CONSTRAINT {name}")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(rig.rows().await.is_empty());
        assert_eq!(rig.recorder(), None, "today = {today}");
        assert_eq!(rig.finalised(), [rig.id("rec1")]);
    }
}

/// The press goes on without the host's connection, up to the row.
#[tokio::test]
async fn a_host_who_hangs_up_during_the_press_is_recorded_all_the_same() {
    let rig = rig_or_skip!(false);
    rig.switch.lock().unwrap().slow_start = Duration::from_millis(400);
    assert!(tokio::time::timeout(Duration::from_millis(150), rig.press()).await.is_err());
    assert_eq!(rig.recorder(), Some(("rec1".into(), "recording")));
    for _ in 0..100 {
        if !rig.rows().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(rig.rows().await, ["rec1 recording"]);
}

/// A press that could not start anything leaves the rows as they were.
#[tokio::test]
async fn a_press_that_fails_changes_nothing() {
    for today in BOTH {
        for fault in ["disk", "in use", "down"] {
            let rig = rig_or_skip!(today);
            rig.row("rec1", "paused").await;
            {
                let mut switch = rig.switch.lock().unwrap();
                switch.files.insert(rig.id("rec1"));
                switch.disk_full = fault == "disk";
                switch.down = fault == "down";
                if fault == "in use" {
                    switch.deleting.insert(rig.id("rec2"));
                    if today {
                        continue; // the same answer as for a file that exists
                    }
                }
            }
            let (status, _) = rig.press().await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{fault}, today = {today}");
            assert_eq!(rig.rows().await, ["rec1 paused"], "{fault}, today = {today}");
            assert_eq!(rig.recorder(), None);
        }
    }
}

/// The host goes on with an encoder whose video cannot be recorded: the part is complete.
#[tokio::test]
async fn a_codec_that_cannot_be_recorded_closes_the_part_before_it() {
    let rig = rig_or_skip!(false);
    rig.row("rec1", "recording").await;
    {
        let mut switch = rig.switch.lock().unwrap();
        switch.files.insert(rig.id("rec1"));
        switch.not_recordable.insert(rig.source.clone());
    }
    let (status, body) = rig.press().await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("Recording needs H.264"), "{body}");
    assert_eq!(rig.rows().await, ["rec1 ready"]);
}

/// The rows do not depend on payments.
#[tokio::test]
async fn with_payments_off_the_rows_follow_mm_switch_as_well() {
    for today in BOTH {
        let rig = rig_or_skip!(today, false);
        assert_eq!(rig.part_of(rig.press().await), "rec1");
        assert_eq!(rig.call("DELETE", "record").await.0, StatusCode::OK);
        assert_eq!(rig.rows().await, ["rec1 paused"]);
        assert_eq!(rig.recorder(), Some(("rec1".into(), "paused")));
        rig.set_recorder("rec1", "failed");
        assert_eq!(rig.part_of(rig.press().await), "rec2", "today = {today}");
        assert_eq!(rig.rows().await, ["rec1 failed", "rec2 recording"]);
        assert_eq!(rig.recorder(), Some(("rec2".into(), "recording")));
    }
}

/// Without an answer nobody knows whether it still records, so the host is not told that it is
/// paused.
#[tokio::test]
async fn a_pause_that_mm_switch_does_not_confirm_is_an_error() {
    for today in BOTH {
        let rig = rig_or_skip!(today);
        rig.press().await;
        rig.switch.lock().unwrap().down = true;
        let (status, body) = rig.call("DELETE", "record").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["error"], "MM_SFU_UNAVAILABLE");
        assert_eq!(rig.rows().await, ["rec1 recording"], "today = {today}");
        assert_eq!(rig.recorder(), Some(("rec1".into(), "recording")));

        // The next try works, also when there is nothing left to pause.
        rig.switch.lock().unwrap().down = false;
        if today {
            rig.switch.lock().unwrap().restart();
        }
        let (status, body) = rig.call("DELETE", "record").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(rig.rows().await, ["rec1 paused"]);
    }
}

/// The host is told that it did not work, so a recording that was paused is paused again.
#[tokio::test]
async fn a_paused_recording_stays_paused_when_the_press_fails_half_way() {
    let _alone = ALONE.lock().await;
    for today in BOTH {
        for fault in ["the answer is lost", "the row cannot be written"] {
            let rig = rig_or_skip!(today);
            rig.press().await;
            rig.call("DELETE", "record").await;
            let name = format!("refuse_{}", rig.stream.id.replace('-', "_"));
            if fault == "the answer is lost" {
                rig.switch.lock().unwrap().lose_start = true;
            } else {
                rig.sql(&format!(
                    "ALTER TABLE mm_recordings ADD CONSTRAINT {name}
                         CHECK (stream_id <> '{{stream}}' OR status <> 'recording') NOT VALID"
                ))
                .await;
            }
            let (status, _) = rig.press().await;
            rig.sql(&format!("ALTER TABLE mm_recordings DROP CONSTRAINT IF EXISTS {name}")).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{fault}, today = {today}");
            assert_eq!(rig.rows().await, ["rec1 paused"]);
            assert_eq!(rig.recorder(), Some(("rec1".into(), "paused")), "{fault}, today = {today}");

            // One that runs goes on: nobody asked for a pause.
            rig.press().await;
            rig.switch.lock().unwrap().lose_start = true;
            assert_eq!(rig.press().await.0, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(rig.rows().await, ["rec1 recording"]);
            assert_eq!(rig.recorder(), Some(("rec1".into(), "recording")));
        }
    }
}

/// The recording is deleted, or ends, while its pause is on the way.
#[tokio::test]
async fn a_pause_never_reopens_a_recording_that_is_closed() {
    for closed in ["deleted", "ready", "failed"] {
        let rig = rig_or_skip!(false);
        rig.press().await;
        let close = format!("UPDATE mm_recordings SET status = '{closed}' WHERE id = '{}'", rig.id("rec1"));
        rig.switch.lock().unwrap().on_pause = Some((rig.s.pool.clone(), close));
        assert_eq!(rig.call("DELETE", "record").await.0, StatusCode::OK);
        assert_eq!(rig.rows().await, [format!("rec1 {closed}")]);
    }
}

/// The recording goes on in its next part while its pause is on the way.
#[tokio::test]
async fn a_pause_is_for_the_part_that_runs() {
    let rig = rig_or_skip!(false);
    rig.row("rec1", "recording").await;
    rig.set_recorder("rec2", "recording");
    let next = format!(
        "UPDATE mm_recordings SET status = 'ready' WHERE id = '{0}_rec1';
         INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type,
                                    storage_key, egress_id)
         SELECT id || '_rec2', id, room_id, host_user_id, 'recording', 'video', 'x', 'mm-switch:x'
           FROM mm_streams WHERE id = '{0}'",
        rig.stream.id
    );
    rig.switch.lock().unwrap().on_pause = Some((rig.s.pool.clone(), next));
    assert_eq!(rig.call("DELETE", "record").await.0, StatusCode::OK);
    assert_eq!(rig.rows().await, ["rec1 ready", "rec2 paused"]);
    assert_eq!(rig.recorder(), Some(("rec2".into(), "paused")));
}
