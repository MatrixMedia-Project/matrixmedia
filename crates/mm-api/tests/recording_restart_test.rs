//! A recording goes on by itself, in its next part, when mm-switch was restarted or its
//! recorder ended while the stream goes on. Driven through the stream sweep, with a real
//! Postgres (`just test-db`) and a stand-in mm-switch.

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
use mm_api::stream_lifecycle::{StreamSweeper, run_stream_sweep};
use mm_api::switch_pool::SwitchPool;
use mm_core::switch_client::switch_source_id;
use mm_db::models::Stream;
use recording_switch::{Recorder, Shared};

/// A sweep looks at every stream in the database, so tests take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Rig {
    s: ApiServer,
    switch: Shared,
    stream: Stream,
    source: String,
    sweeper: StreamSweeper,
    _turn: tokio::sync::MutexGuard<'static, ()>,
}

/// A stream that is live on mm-switch. The rule that ends streams that are not live is off.
async fn rig(today: bool) -> Option<Rig> {
    rig_with(today, true).await
}

async fn rig_with(today: bool, payments: bool) -> Option<Rig> {
    let turn = TURN.lock().await;
    let (switch, client) = recording_switch::spawn(today).await;
    let pool = Arc::new(SwitchPool::new(client));
    let s = api_server::start_custom(
        |config| {
            config.streaming.auto_end_grace_secs = 0;
            config.streaming.max_broadcast_secs = 0;
            config.monetization.enabled = payments;
        },
        |state| {
            state.switch_pool = Some(pool);
            state.payments_on = payments;
        },
    )
    .await?;
    sqlx::query("UPDATE mm_streams SET status = 'ended' WHERE status = 'active'")
        .execute(&s.pool)
        .await
        .unwrap();
    let (_, room) = s.room().await;
    let stream = s.stream(room, &user("host"), None).await;
    let source = switch_source_id(&stream.id);
    switch.lock().unwrap().listed.push(source.clone());
    Some(Rig { s, switch, stream, source, sweeper: StreamSweeper::new(), _turn: turn })
}

macro_rules! rig_or_skip {
    ($today:expr) => {{
        let Some(rig) = rig($today).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig
    }};
}

const BOTH: [bool; 2] = [false, true];

impl Rig {
    async fn sweep(&mut self) {
        run_stream_sweep(&self.s.state, &mut self.sweeper).await;
    }

    async fn call(&self, method: &str, action: &str) {
        let path = format!("/streams/{}/{action}", self.stream.id);
        let (status, body) = self.s.call(method, &path, Some(&self.stream.host_user_id), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn sql(&self, sql: &str) {
        let sql = sql.replace("{stream}", &self.stream.id);
        sqlx::raw_sql(&sql).execute(&self.s.pool).await.expect("sql");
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

    fn recorder(&self) -> Option<(String, &'static str)> {
        let recorder = self.switch.lock().unwrap().recorder(&self.source)?;
        Some((recorder.id.replace(&format!("{}_", self.stream.id), ""), recorder.state))
    }

    fn set_recorder(&self, part: &str, state: &'static str) {
        let recorder = Recorder { id: self.id(part), state };
        self.switch.lock().unwrap().recorders.insert(self.source.clone(), recorder);
    }

    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.switch.lock().unwrap().calls)
    }
}

#[tokio::test]
async fn a_recording_goes_on_after_a_restart_of_mm_switch() {
    for today in BOTH {
        let mut rig = rig_or_skip!(today);
        rig.call("POST", "record").await;
        rig.sweep().await;
        assert_eq!(rig.rows().await, ["rec1 recording"], "it runs, so nothing changes");

        rig.switch.lock().unwrap().restart();
        rig.sweep().await;
        assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"], "today = {today}");
        assert_eq!(rig.recorder(), Some(("rec2".into(), "recording")));
        rig.sweep().await;
        assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"]);

        // The host's button works on the part that runs now.
        rig.call("DELETE", "record").await;
        assert_eq!(rig.rows().await, ["rec1 ready", "rec2 paused"]);
        assert_eq!(rig.recorder(), Some(("rec2".into(), "paused")));
    }
}

#[tokio::test]
async fn a_recording_goes_on_with_payments_off_as_well() {
    let Some(mut rig) = rig_with(false, false).await else {
        eprintln!("MM_DATABASE_URL not set, skipping");
        return;
    };
    rig.call("POST", "record").await;
    rig.switch.lock().unwrap().restart();
    rig.sweep().await;
    assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"]);
}

/// With the rule for streams that are not live on, the list is read once for both.
#[tokio::test]
async fn the_sweep_reads_the_source_list_once_and_only_when_it_needs_it() {
    let mut rig = rig_or_skip!(false);
    rig.sweep().await;
    assert!(rig.calls().is_empty(), "no recording is open, and nothing else needs the list");

    rig.call("POST", "record").await;
    rig.calls();
    rig.sweep().await;
    assert_eq!(rig.calls(), ["list"]);

    let mut config = (*rig.s.state.config()).clone();
    config.streaming.auto_end_grace_secs = 600;
    rig.s.state.config_handle.store(config);
    rig.sweep().await;
    assert_eq!(rig.calls(), ["list"]);
    rig.switch.lock().unwrap().restart();
    rig.sweep().await;
    assert_eq!(rig.calls(), ["list".to_owned(), format!("start {}", rig.id("rec2"))]);
}

#[tokio::test]
async fn a_recorder_that_ended_is_put_away_and_the_recording_goes_on() {
    for today in BOTH {
        for (state, part) in [("failed", "rec1 failed"), ("finished", "rec1 ready")] {
            let mut rig = rig_or_skip!(today);
            rig.call("POST", "record").await;
            rig.set_recorder("rec1", state);
            rig.sweep().await;
            assert_eq!(rig.rows().await, [part, "rec2 recording"], "today = {today}");
            assert_eq!(rig.recorder(), Some(("rec2".into(), "recording")));
        }
    }
}

/// What the host, a moderator or the stream itself ended is not started again.
#[tokio::test]
async fn only_a_recording_that_should_be_running_goes_on() {
    for why in [
        "paused by the host",
        "deleted",
        "ready",
        "an older part is open",
        "stream paused",
        "stream ended",
        "source held",
        "source not listed",
        "balance",
        "very old mm-switch",
        "LiveKit",
    ] {
        let mut rig = rig_or_skip!(false);
        rig.call("POST", "record").await;
        rig.switch.lock().unwrap().restart();
        match why {
            "paused by the host" => rig.call("DELETE", "record").await,
            "deleted" => rig.sql("UPDATE mm_recordings SET status = 'deleted' WHERE stream_id = '{stream}'").await,
            "ready" => rig.sql("UPDATE mm_recordings SET status = 'ready' WHERE stream_id = '{stream}'").await,
            "an older part is open" => {
                rig.sql(
                    "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type,
                                                storage_key, egress_id, created_at)
                     SELECT id || '_rec2', id, room_id, host_user_id, 'deleted', 'video', 'x',
                            'mm-switch:x', now() + interval '1 second'
                       FROM mm_streams WHERE id = '{stream}'",
                )
                .await
            }
            "stream paused" => rig.sql("UPDATE mm_streams SET paused_since = now() WHERE id = '{stream}'").await,
            "stream ended" => rig.sql("UPDATE mm_streams SET status = 'ended' WHERE id = '{stream}'").await,
            "source held" => {
                let source = rig.source.clone();
                rig.switch.lock().unwrap().held.insert(source);
            }
            "source not listed" => rig.switch.lock().unwrap().listed.clear(),
            "balance" => {
                rig.sql(
                    "INSERT INTO mm_broadcast_demotion
                         (broadcast_id, target_step, applied_step, balance_minor, projected_cost_minor)
                     VALUES ('{stream}', 'end_with_slate', 'end_with_slate', 0, 0)",
                )
                .await
            }
            "very old mm-switch" => rig.switch.lock().unwrap().very_old = true,
            _ => rig.sql("UPDATE mm_recordings SET egress_id = 'EG_x' WHERE stream_id = '{stream}'").await,
        }
        let before = rig.rows().await;
        rig.calls();
        rig.sweep().await;
        assert_eq!(rig.rows().await, before, "{why}");
        let calls = rig.calls();
        assert!(calls.iter().all(|c| c == "list"), "{why}: {calls:?}");
    }
}

/// The host switched to an encoder whose video cannot be recorded: what there is is complete,
/// and it is not tried again every minute.
#[tokio::test]
async fn a_codec_that_cannot_be_recorded_ends_the_recording() {
    for today in BOTH {
        let mut rig = rig_or_skip!(today);
        rig.call("POST", "record").await;
        {
            let mut switch = rig.switch.lock().unwrap();
            switch.restart();
            let source = rig.source.clone();
            switch.not_recordable.insert(source);
        }
        rig.sweep().await;
        assert_eq!(rig.rows().await, ["rec1 ready"]);
        rig.calls();
        rig.sweep().await;
        assert!(rig.calls().is_empty());
    }
}

/// A disk that is full fails every new part. After a few in an hour it stays off, and says so.
#[tokio::test]
async fn a_recording_that_fails_again_and_again_is_given_up() {
    for today in BOTH {
        let mut rig = rig_or_skip!(today);
        rig.switch.lock().unwrap().gives_up = true;
        rig.call("POST", "record").await;
        for _ in 0..12 {
            rig.sweep().await;
        }
        let failed: Vec<String> = (1..=5).map(|n| format!("rec{n} failed")).collect();
        assert_eq!(rig.rows().await, failed, "today = {today}");
        assert_eq!(rig.recorder(), None);
        rig.calls();
        rig.sweep().await;
        assert!(rig.calls().is_empty());

        // The host can still try.
        rig.switch.lock().unwrap().gives_up = false;
        rig.call("POST", "record").await;
        assert_eq!(rig.rows().await.last().unwrap(), "rec6 recording");
        assert_eq!(rig.recorder(), Some(("rec6".into(), "recording")));
    }
}

/// The same when mm-switch goes down again and again.
#[tokio::test]
async fn a_recording_that_is_cut_off_again_and_again_is_given_up() {
    let mut rig = rig_or_skip!(false);
    rig.call("POST", "record").await;
    for _ in 0..8 {
        rig.switch.lock().unwrap().restart();
        rig.sweep().await;
    }
    let ready: Vec<String> = (1..=5).map(|n| format!("rec{n} ready")).collect();
    assert_eq!(rig.rows().await, ready);
}

/// A start that fails is tried again after 1, 2, 4 and 8 sweeps, and then no more.
#[tokio::test]
async fn a_start_that_fails_is_tried_a_few_times_with_growing_waits() {
    let mut rig = rig_or_skip!(false);
    rig.call("POST", "record").await;
    {
        let mut switch = rig.switch.lock().unwrap();
        switch.restart();
        switch.disk_full = true;
        switch.calls.clear();
    }
    let mut tried = Vec::new();
    for sweep in 0..30 {
        rig.sweep().await;
        if rig.calls().iter().any(|c| c.starts_with("start")) {
            tried.push(sweep);
        }
        let expected = if sweep < 15 { "rec1 recording" } else { "rec1 ready" };
        assert_eq!(rig.rows().await, [expected], "sweep {sweep}");
    }
    assert_eq!(tried, [0, 1, 3, 7, 15]);

    // In time, it goes on.
    let mut rig = { drop(rig); rig_or_skip!(false) };
    rig.call("POST", "record").await;
    rig.switch.lock().unwrap().restart();
    rig.switch.lock().unwrap().disk_full = true;
    rig.sweep().await;
    rig.switch.lock().unwrap().disk_full = false;
    rig.sweep().await;
    assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"]);
}

/// What happens on the way counts: the pause, the takedown or the end that came first wins.
#[tokio::test]
async fn a_recording_that_is_touched_meanwhile_does_not_go_on() {
    for today in BOTH {
        for (change, row) in [
            ("UPDATE mm_recordings SET status = 'paused' WHERE stream_id = '{stream}'", "rec1 paused"),
            ("UPDATE mm_recordings SET status = 'deleted' WHERE stream_id = '{stream}'", "rec1 deleted"),
            ("UPDATE mm_recordings SET status = 'ready' WHERE stream_id = '{stream}'", "rec1 ready"),
            ("UPDATE mm_streams SET status = 'ended' WHERE id = '{stream}'", "rec1 recording"),
        ] {
            let mut rig = rig_or_skip!(today);
            rig.call("POST", "record").await;
            rig.switch.lock().unwrap().restart();
            let change = change.replace("{stream}", &rig.stream.id);
            rig.switch.lock().unwrap().on_start = Some((rig.s.pool.clone(), change));
            rig.sweep().await;
            assert_eq!(rig.rows().await, [row], "today = {today}");
            assert_eq!(rig.recorder(), None, "{row}, today = {today}");
            assert_eq!(rig.switch.lock().unwrap().finalised(), [rig.id("rec2")]);
        }
    }
}

/// The same with a recorder that had failed: its part is failed in any case.
#[tokio::test]
async fn a_failed_recording_that_is_paused_meanwhile_does_not_go_on() {
    for today in BOTH {
        let mut rig = rig_or_skip!(today);
        rig.call("POST", "record").await;
        rig.set_recorder("rec1", "failed");
        let pause = format!("UPDATE mm_recordings SET status = 'paused' WHERE id = '{}'", rig.id("rec1"));
        rig.switch.lock().unwrap().on_start = Some((rig.s.pool.clone(), pause));
        rig.sweep().await;
        assert_eq!(rig.rows().await, ["rec1 failed"], "today = {today}");
        assert_eq!(rig.recorder(), None);

    }
}

/// The recorder gave up, and so does the next start: a full disk does both. It is tried again
/// like after a restart, and the part stays a failed one, whatever happens until then.
#[tokio::test]
async fn a_failed_recording_whose_next_part_does_not_start_at_once_is_not_given_up() {
    for today in BOTH {
        for (then, rows) in [
            ("sweep", ["rec1 failed", "rec2 recording"].as_slice()),
            ("press", ["rec1 failed", "rec2 recording"].as_slice()),
            ("pause and press", ["rec1 failed", "rec2 recording"].as_slice()),
            ("end", ["rec1 failed"].as_slice()),
        ] {
            let mut rig = rig_or_skip!(today);
            rig.call("POST", "record").await;
            rig.set_recorder("rec1", "failed");
            rig.switch.lock().unwrap().disk_full = true;
            rig.sweep().await;
            assert_eq!(rig.rows().await, ["rec1 recording"], "it is to go on, today = {today}");
            rig.switch.lock().unwrap().disk_full = false;
            match then {
                "sweep" => rig.sweep().await,
                "end" => rig.call("POST", "end").await,
                _ => {
                    if then == "pause and press" {
                        rig.call("DELETE", "record").await;
                    }
                    rig.call("POST", "record").await;
                }
            }
            assert_eq!(rig.rows().await, rows, "{then}, today = {today}");
        }
    }
}

/// mm-switch forgets a recorder that it closes, so what its answer would have said is lost
/// with the answer. The source list had said it before.
#[tokio::test]
async fn a_failed_part_stays_failed_when_the_answer_about_it_is_lost() {
    for today in BOTH {
        let mut rig = rig_or_skip!(today);
        rig.call("POST", "record").await;
        rig.set_recorder("rec1", "failed");
        rig.switch.lock().unwrap().lose_finalise = true;
        rig.sweep().await;
        assert_eq!(rig.recorder(), None);
        rig.sweep().await;
        assert_eq!(rig.rows().await, ["rec1 failed", "rec2 recording"], "today = {today}");
    }
}

/// What the operator's log says as an error while `work` goes on.
async fn errors_during(work: impl Future<Output = ()>) -> Vec<String> {
    #[derive(Clone, Default)]
    struct Log(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .with_writer(move || writer.clone())
        .finish();
    // Of this thread, which runs all of the test.
    let guard = tracing::subscriber::set_default(subscriber);
    work.await;
    drop(guard);
    let log = log.0.lock().unwrap();
    String::from_utf8_lossy(&log).lines().map(str::to_owned).collect()
}

/// A recording that nobody goes on with while the stream does: the operator reads it once.
#[tokio::test]
async fn a_recording_that_stops_for_good_is_an_error_in_the_log() {
    for (why, last) in [
        ("failed, and a full disk", "rec1 failed"),
        ("cut off, and a full disk", "rec1 ready"),
        ("fails every time", "rec5 failed"),
        ("codec", "rec1 ready"),
    ] {
        let mut rig = rig_or_skip!(false);
        rig.call("POST", "record").await;
        {
            let source = rig.source.clone();
            let mut switch = rig.switch.lock().unwrap();
            match why {
                "failed, and a full disk" => {
                    switch.disk_full = true;
                    switch.recorders.get_mut(&source).unwrap().state = "failed";
                }
                "fails every time" => {
                    switch.gives_up = true;
                    switch.recorders.get_mut(&source).unwrap().state = "failed";
                }
                "codec" => {
                    switch.restart();
                    switch.not_recordable.insert(source);
                }
                _ => {
                    switch.disk_full = true;
                    switch.restart();
                }
            }
        }
        let errors = errors_during(async {
            for _ in 0..20 {
                rig.sweep().await;
            }
        })
        .await;
        assert_eq!(rig.rows().await.last().unwrap(), last, "{why}");
        let said = "a recording has stopped while its stream goes on";
        assert!(errors.len() == 1 && errors[0].contains(said), "{why}: {errors:?}");
        assert!(errors[0].contains(&rig.stream.id), "{errors:?}");
    }
}

/// The host presses record in the same moment.
#[tokio::test]
async fn a_press_and_a_sweep_at_once_make_one_part() {
    for today in BOTH {
        for wait in [0, 2, 5, 10, 20, 40] {
            let mut rig = rig_or_skip!(today);
            rig.call("POST", "record").await;
            {
                let mut switch = rig.switch.lock().unwrap();
                switch.restart();
                switch.slow_start = Duration::from_millis(15);
            }
            let path = format!("/streams/{}/record", rig.stream.id);
            let ((status, body), _) = tokio::join!(
                rig.s.call("POST", &path, Some(&rig.stream.host_user_id), None),
                async {
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    run_stream_sweep(&rig.s.state, &mut rig.sweeper).await
                }
            );
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"], "{wait} ms, today = {today}");
            assert_eq!(rig.recorder(), Some(("rec2".into(), "recording")));
        }
    }
}

/// The next part starts late: the publisher is not back yet. Meanwhile the host presses record
/// and pauses again.
#[tokio::test]
async fn a_recording_that_its_host_paused_during_the_sweep_stays_paused() {
    for today in BOTH {
        let mut rig = rig_or_skip!(today);
        rig.call("POST", "record").await;
        rig.switch.lock().unwrap().restart();
        rig.switch.lock().unwrap().gone.insert(rig.source.clone());
        let state = rig.s.state.clone();
        let mut sweeper = std::mem::take(&mut rig.sweeper);
        let sweep = tokio::spawn(async move { run_stream_sweep(&state, &mut sweeper).await });
        tokio::time::sleep(Duration::from_millis(120)).await;
        rig.switch.lock().unwrap().gone.clear();
        rig.call("POST", "record").await;
        rig.call("DELETE", "record").await;
        sweep.await.unwrap();
        assert_eq!(rig.rows().await, ["rec1 ready", "rec2 paused"], "today = {today}");
        assert_eq!(rig.recorder(), Some(("rec2".into(), "paused")));
    }
}

/// The answer to a pause or to a press was lost, and the row and the recorder say different
/// things. The host does not see that, so the second sweep that finds it makes both say `paused`.
#[tokio::test]
async fn a_recorder_and_a_row_that_disagree_are_both_paused() {
    for today in BOTH {
        let mut rig = rig_or_skip!(today);
        rig.call("POST", "record").await;
        rig.switch.lock().unwrap().lose_pause = true;
        let path = format!("/streams/{}/record", rig.stream.id);
        let (status, _) = rig.s.call("DELETE", &path, Some(&rig.stream.host_user_id), None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(rig.recorder(), Some(("rec1".into(), "paused")));
        rig.sweep().await;
        assert_eq!(rig.rows().await, ["rec1 recording"], "not at first sight");
        rig.sweep().await;
        assert_eq!(rig.rows().await, ["rec1 paused"], "today = {today}");
        assert_eq!(rig.recorder(), Some(("rec1".into(), "paused")));

        rig.set_recorder("rec1", "recording");
        rig.sweep().await;
        rig.sweep().await;
        assert_eq!(rig.rows().await, ["rec1 paused"]);
        assert_eq!(rig.recorder(), Some(("rec1".into(), "paused")), "today = {today}");

        // And then it is left alone.
        rig.calls();
        rig.sweep().await;
        assert_eq!(rig.calls(), ["list"]);
    }
}

/// mm-switch itself pauses a recorder while the publisher is away, and goes on a moment after it
/// is back; the list is older than the turn; and the host may be at it.
#[tokio::test]
async fn a_recording_is_paused_by_the_sweep_only_when_that_is_still_so() {
    for why in ["publisher is back", "resumed meanwhile", "paused meanwhile", "stream paused", "another recording"] {
        let mut rig = rig_or_skip!(false);
        rig.call("POST", "record").await;
        rig.set_recorder("rec1", "paused");
        let source = rig.source.clone();
        let running = Recorder { id: rig.id("rec1"), state: "recording" };
        let mut left = ("rec1 recording", Some(("rec1".to_owned(), "recording")));
        match why {
            "publisher is back" => {
                rig.sweep().await;
                rig.set_recorder("rec1", "recording");
                rig.sweep().await;
                // The next time it is seen for the first time again.
                rig.set_recorder("rec1", "paused");
                left.1 = Some(("rec1".into(), "paused"));
            }
            "resumed meanwhile" => {
                rig.sweep().await;
                rig.switch.lock().unwrap().after_list = Some((source, running));
            }
            "paused meanwhile" => {
                rig.sql("UPDATE mm_recordings SET status = 'paused' WHERE stream_id = '{stream}'").await;
                rig.set_recorder("rec1", "recording");
                rig.sweep().await;
                let paused = Recorder { state: "paused", ..running };
                rig.switch.lock().unwrap().after_list = Some((source, paused));
                left = ("rec1 paused", Some(("rec1".into(), "paused")));
            }
            "stream paused" => {
                rig.sql("UPDATE mm_streams SET paused_since = now() WHERE id = '{stream}'").await;
                rig.sweep().await;
                left.1 = Some(("rec1".into(), "paused"));
            }
            _ => {
                rig.set_recorder("rec7", "paused");
                rig.sweep().await;
                left.1 = Some(("rec7".into(), "paused"));
            }
        }
        rig.calls();
        rig.sweep().await;
        assert_eq!(rig.rows().await, [left.0], "{why}");
        assert_eq!(rig.recorder(), left.1, "{why}");
        let calls = rig.calls();
        assert!(calls.iter().all(|c| c == "list"), "{why}: {calls:?}");
    }
}

/// One host whose press takes long does not hold up the recordings of the others.
#[tokio::test]
async fn the_sweep_does_not_wait_for_a_press() {
    let mut rig = rig_or_skip!(false);
    rig.call("POST", "record").await;
    rig.switch.lock().unwrap().restart();
    let wait = "SELECT pg_sleep(1.5)".to_owned();
    rig.switch.lock().unwrap().on_start = Some((rig.s.pool.clone(), wait));
    let path = format!("/streams/{}/record", rig.stream.id);
    let ((status, body), took) = tokio::join!(
        rig.s.call("POST", &path, Some(&rig.stream.host_user_id), None),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            rig.switch.lock().unwrap().restart();
            let started = std::time::Instant::now();
            run_stream_sweep(&rig.s.state, &mut rig.sweeper).await;
            started.elapsed()
        }
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(took < Duration::from_millis(1000), "{took:?}");
    assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"]);
}

/// A takedown stops the recorder first. The sweep sees that it is gone, and must not go on.
#[tokio::test]
async fn a_recording_that_is_being_taken_down_does_not_go_on() {
    for today in BOTH {
        let mut rig = rig_or_skip!(today);
        rig.call("POST", "record").await;
        rig.switch.lock().unwrap().slow_finalise = Duration::from_millis(150);
        let takedown = serde_json::json!({
            "action_type": "delete_recording", "target_type": "recording",
            "target_id": rig.id("rec1"), "reason": "test",
        });
        let ((status, body), _) = tokio::join!(
            rig.s.admin_post("/moderation/actions", takedown),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                run_stream_sweep(&rig.s.state, &mut rig.sweeper).await
            }
        );
        assert_eq!(status, StatusCode::OK, "{body}");
        let calls = rig.calls();
        assert!(calls.contains(&format!("start {}", rig.id("rec2"))), "not at once: {calls:?}");
        assert_eq!(rig.rows().await, ["rec1 deleted"], "today = {today}");
        assert_eq!(rig.recorder(), None);
    }
}

/// Somebody else is closing the recorder, and will say what became of the recording.
#[tokio::test]
async fn a_recorder_that_is_being_closed_is_left_to_whoever_closes_it() {
    let mut rig = rig_or_skip!(false);
    rig.call("POST", "record").await;
    rig.set_recorder("rec1", "finished");
    // It is listed as finished, and gone when the sweep asks.
    rig.switch.lock().unwrap().finalise_finds_nothing = true;
    rig.sweep().await;
    assert_eq!(rig.rows().await, ["rec1 recording"]);
    assert!(rig.switch.lock().unwrap().starts() == [rig.id("rec1")]);
}

/// A moderator hid the recording: its next part is hidden as well.
#[tokio::test]
async fn the_next_part_of_a_hidden_recording_is_hidden() {
    let mut rig = rig_or_skip!(false);
    rig.call("POST", "record").await;
    rig.sql("UPDATE mm_recordings SET hidden = true, hidden_at = now() WHERE stream_id = '{stream}'").await;
    rig.switch.lock().unwrap().restart();
    rig.sweep().await;
    assert_eq!(rig.rows().await, ["rec1 ready", "rec2 recording"]);
    let hidden: Vec<(bool, bool)> = sqlx::query_as(
        "SELECT hidden, hidden_at IS NOT NULL FROM mm_recordings WHERE stream_id = $1 AND status = 'recording'",
    )
    .bind(&rig.stream.id)
    .fetch_all(&rig.s.pool)
    .await
    .unwrap();
    assert_eq!(hidden, [(true, true)]);
}

/// An administrator or a moderator stops the stream: every part of what was recorded is
/// withheld, also one that was closed before because mm-switch was restarted.
#[tokio::test]
async fn a_force_stop_withholds_every_part_of_the_recording() {
    for restarts in 0..3 {
        let mut rig = rig_or_skip!(false);
        rig.call("POST", "record").await;
        for restart in 0..restarts {
            match restart {
                0 => rig.switch.lock().unwrap().restart(),
                _ => rig.set_recorder("rec2", "failed"),
            }
            rig.sweep().await;
        }
        // What was public before this broadcast stays as it is.
        let (_, room) = rig.s.room().await;
        let before = rig.s.stream(room, &rig.stream.host_user_id, None).await;
        let before = rig.s.recording(&before, None).await.id;
        rig.sql(&format!("UPDATE mm_recordings SET egress_id = 'mm-switch:x' WHERE id = '{before}'")).await;

        let (status, body) = rig.s.admin_delete(&format!("/streams/{}", rig.stream.id)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut withheld: Vec<&str> =
            body["withheld_recordings"].as_array().unwrap().iter().map(|id| id.as_str().unwrap()).collect();
        withheld.sort();
        let parts: Vec<String> = (1..=restarts + 1).map(|n| rig.id(&format!("rec{n}"))).collect();
        assert_eq!(withheld, parts, "{restarts} restarts");
        let host = Some(rig.stream.host_user_id.as_str());
        for part in &parts {
            let answer = rig.s.call("GET", &format!("/recordings/{part}"), host, None).await.0;
            assert_eq!(answer, StatusCode::NOT_FOUND, "{part}, {restarts} restarts");
        }
        let answer = rig.s.call("GET", &format!("/recordings/{before}"), host, None).await.0;
        assert_eq!(answer, StatusCode::OK);
    }
}

/// The stream had ended before, and its recording is public: stopping it again hides nothing.
#[tokio::test]
async fn a_force_stop_of_an_ended_stream_leaves_its_recording() {
    let mut rig = rig_or_skip!(false);
    rig.call("POST", "record").await;
    rig.switch.lock().unwrap().restart();
    rig.sweep().await;
    rig.call("POST", "end").await;
    let (status, body) = rig.s.admin_delete(&format!("/streams/{}", rig.stream.id)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["withheld_recordings"], serde_json::json!([]));
    for part in ["rec1", "rec2"] {
        let path = format!("/recordings/{}", rig.id(part));
        let answer = rig.s.call("GET", &path, Some(&rig.stream.host_user_id), None).await.0;
        assert_eq!(answer, StatusCode::OK, "{part}");
    }
}
