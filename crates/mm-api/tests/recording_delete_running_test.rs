//! Deleting a recording that is still being made. Its host and an administrator are asked to
//! end the stream first; a moderator's takedown stops the recording and deletes it.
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
use mm_sfu::{
    CreateRoomRequest, EgressInfo, EgressStatus, ParticipantInfo, ParticipantPermissions, RoomStats,
    SfuAdapter, SfuError, SfuRoom, SfuToken,
};
use recording_switch::{Recorder, Shared};
use serde_json::{Value, json};

struct Rig {
    s: ApiServer,
    switch: Shared,
    stream: Stream,
}

/// A LiveKit that refuses to stop an egress, with what it lists: `None` is no answer.
struct Refuses(Option<Vec<EgressStatus>>);

#[async_trait::async_trait]
impl SfuAdapter for Refuses {
    fn name(&self) -> &str {
        "refuses"
    }
    async fn health_check(&self) -> Result<(), SfuError> {
        Ok(())
    }
    async fn create_room(&self, req: CreateRoomRequest) -> Result<SfuRoom, SfuError> {
        Ok(SfuRoom { sfu_room_id: req.name.clone(), name: req.name, num_participants: 0 })
    }
    async fn delete_room(&self, _: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn generate_token(
        &self,
        _: &SfuRoom,
        _: &ParticipantInfo,
        _: ParticipantPermissions,
    ) -> Result<SfuToken, SfuError> {
        Err(SfuError::Internal("not here".into()))
    }
    async fn remove_participant(&self, _: &str, _: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn list_participants(&self, _: &str) -> Result<Vec<ParticipantInfo>, SfuError> {
        Ok(vec![])
    }
    async fn room_stats(&self, _: &str) -> Result<RoomStats, SfuError> {
        Err(SfuError::Internal("not here".into()))
    }
    async fn stop_egress(&self, _: &str) -> Result<(), SfuError> {
        // What the LiveKit client makes of a refusal and of a broken connection alike.
        Err(SfuError::ConnectionFailed("cannot be stopped".into()))
    }
    async fn list_egresses(&self, room_name: &str) -> Result<Vec<EgressInfo>, SfuError> {
        let statuses = self.0.clone().ok_or(SfuError::Timeout(5))?;
        Ok(statuses
            .into_iter()
            .map(|status| EgressInfo {
                egress_id: "EG_x".into(),
                status,
                room_name: room_name.into(),
                started_at: None,
                output_url: None,
            })
            .collect())
    }
}

async fn rig(today: bool) -> Option<Rig> {
    rig_with(today, None).await
}

async fn rig_with(today: bool, livekit: Option<Refuses>) -> Option<Rig> {
    let (switch, client) = recording_switch::spawn(today).await;
    let pool = Arc::new(SwitchPool::new(client));
    let s = api_server::start_custom(
        |config| config.recording.retention_days = 1,
        |state| {
            state.switch_pool = Some(pool);
            if let Some(livekit) = livekit {
                state.sfu = Box::new(livekit);
            }
        },
    )
    .await?;
    let (_, room) = s.room().await;
    let stream = s.stream(room, &user("host"), None).await;
    Some(Rig { s, switch, stream })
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
    fn id(&self, part: &str) -> String {
        format!("{}_{part}", self.stream.id)
    }

    async fn sql(&self, sql: &str) {
        let sql = sql.replace("{stream}", &self.stream.id);
        sqlx::raw_sql(&sql).execute(&self.s.pool).await.expect("sql");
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
        self.switch.lock().unwrap().files.insert(self.id(part));
    }

    fn set_recorder(&self, part: &str, state: &'static str) {
        let recorder = Recorder { id: self.id(part), state };
        self.switch.lock().unwrap().recorders.insert(switch_source_id(&self.stream.id), recorder);
    }

    fn recorder(&self) -> Option<Recorder> {
        self.switch.lock().unwrap().recorder(&switch_source_id(&self.stream.id))
    }

    async fn end_stream(&self) {
        self.sql("UPDATE mm_streams SET status = 'ended' WHERE id = '{stream}'").await;
    }

    async fn press(&self) -> (StatusCode, Value) {
        let path = format!("/streams/{}/record", self.stream.id);
        self.s.call("POST", &path, Some(&self.stream.host_user_id), None).await
    }

    async fn host_deletes(&self, part: &str) -> (StatusCode, Value) {
        let path = format!("/recordings/{}", self.id(part));
        self.s.call("DELETE", &path, Some(&self.stream.host_user_id), None).await
    }

    async fn admin_deletes(&self, part: &str) -> (StatusCode, Value) {
        self.s.admin_delete(&format!("/recordings/{}", self.id(part))).await
    }

    async fn takedown(&self, part: &str) -> (StatusCode, Value) {
        let action = json!({
            "action_type": "delete_recording", "target_type": "recording",
            "target_id": self.id(part), "reason": "test",
        });
        self.s.admin_post("/moderation/actions", action).await
    }

    /// `part status`, by part.
    async fn rows(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT replace(id, stream_id || '_', '') || ' ' || status FROM mm_recordings
             WHERE stream_id = $1 ORDER BY id",
        )
        .bind(&self.stream.id)
        .fetch_all(&self.s.pool)
        .await
        .expect("recordings")
    }

    async fn files_to_delete(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM mm_recording_file_deletions WHERE recording_id LIKE $1 || '%'",
        )
        .bind(&self.stream.id)
        .fetch_one(&self.s.pool)
        .await
        .expect("deletions")
    }

    async fn files_gone(&self, part: &str) {
        for _ in 0..100 {
            if !self.switch.lock().unwrap().files.contains(&self.id(part)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the files of {part} are still there");
    }
}

#[tokio::test]
async fn a_running_recording_is_not_deleted_by_its_host_or_an_administrator() {
    for status in ["recording", "paused"] {
        let rig = rig_or_skip!(false);
        rig.row("rec1", status).await;
        rig.set_recorder("rec1", status);
        for (answer, body) in [rig.host_deletes("rec1").await, rig.admin_deletes("rec1").await] {
            assert_eq!(answer, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"], "MM_STREAM_ACTIVE");
            assert!(body["message"].as_str().unwrap().contains("End the stream first"), "{body}");
        }
        assert_eq!(rig.rows().await, [format!("rec1 {status}")]);
        assert_eq!(rig.recorder().unwrap().state, status);
        assert_eq!(rig.files_to_delete().await, 0);
        assert!(rig.switch.lock().unwrap().calls.is_empty());

        rig.end_stream().await;
        let (answer, body) = rig.host_deletes("rec1").await;
        assert_eq!(answer, StatusCode::OK, "a row left open by an ended stream: {body}");
        assert_eq!(rig.rows().await, ["rec1 deleted"]);
        assert_eq!(rig.host_deletes("rec1").await.0, StatusCode::NOT_FOUND);
        assert_eq!(rig.admin_deletes("rec1").await.0, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn a_finished_part_can_be_deleted_while_the_next_one_runs() {
    let rig = rig_or_skip!(false);
    rig.row("rec1", "ready").await;
    rig.row("rec2", "recording").await;
    rig.set_recorder("rec2", "recording");
    assert_eq!(rig.host_deletes("rec1").await.0, StatusCode::OK);
    rig.files_gone("rec1").await;
    assert_eq!(rig.rows().await, ["rec1 deleted", "rec2 recording"]);
    assert_eq!(rig.recorder().unwrap().state, "recording");
}

#[tokio::test]
async fn the_retention_cleanup_leaves_a_running_recording() {
    let rig = rig_or_skip!(false);
    rig.row("rec1", "ready").await;
    rig.row("rec2", "recording").await;
    rig.sql("UPDATE mm_recordings SET created_at = now() - interval '2 days' WHERE stream_id = '{stream}'")
        .await;
    let (status, body) = rig.s.admin_post("/recordings/cleanup", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(rig.rows().await, ["rec1 deleted", "rec2 recording"]);
}

#[tokio::test]
async fn a_takedown_stops_the_recording_and_deletes_it() {
    for today in BOTH {
        for state in ["recording", "paused"] {
            let rig = rig_or_skip!(today);
            assert_eq!(rig.press().await.0, StatusCode::OK);
            rig.set_recorder("rec1", state);
            rig.sql(&format!("UPDATE mm_recordings SET status = '{state}' WHERE stream_id = '{{stream}}'"))
                .await;
            let (status, body) = rig.takedown("rec1").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(rig.rows().await, ["rec1 deleted"]);
            assert_eq!(rig.recorder(), None);
            assert_eq!(rig.switch.lock().unwrap().finalised(), [rig.id("rec1")]);
            rig.files_gone("rec1").await;

            // The stream goes on, and what is recorded from now on has its own file.
            let (status, body) = rig.press().await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["recording_id"], rig.id("rec2"));
            assert_eq!(rig.rows().await, ["rec1 deleted", "rec2 recording"]);
            assert!(rig.switch.lock().unwrap().files.contains(&rig.id("rec2")));
        }
    }
}

/// Also one whose row was left open, and on an mm-switch that closes whatever runs.
#[tokio::test]
async fn a_takedown_of_an_older_part_does_not_touch_the_one_that_runs() {
    for today in BOTH {
        for older in ["ready", "failed", "recording"] {
            let rig = rig_or_skip!(today);
            rig.row("rec1", older).await;
            rig.row("rec2", "recording").await;
            rig.set_recorder("rec2", "recording");
            let (status, body) = rig.takedown("rec1").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            rig.files_gone("rec1").await;
            assert_eq!(rig.rows().await, ["rec1 deleted", "rec2 recording"]);
            assert_eq!(rig.recorder().unwrap().state, "recording", "{older}, today = {today}");
        }
    }
}

#[tokio::test]
async fn a_takedown_needs_the_answer_that_the_recording_has_stopped() {
    for today in BOTH {
        let rig = rig_or_skip!(today);
        rig.row("rec1", "recording").await;
        rig.set_recorder("rec1", "recording");
        rig.switch.lock().unwrap().down = true;
        let (status, body) = rig.takedown("rec1").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(body["message"].as_str().unwrap().contains("Nothing was deleted"), "{body}");
        assert_eq!(rig.rows().await, ["rec1 recording"]);
        assert_eq!(rig.files_to_delete().await, 0);

        // Nothing runs any more once the stream has ended, so no answer is needed.
        rig.end_stream().await;
        let (status, body) = rig.takedown("rec1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(rig.rows().await, ["rec1 deleted"]);
        assert_eq!(rig.files_to_delete().await, 1, "deleted when mm-switch is back");
    }
}

/// The same for what LiveKit records: that it is over already is an answer, silence is not.
#[tokio::test]
async fn a_takedown_needs_to_know_that_livekit_has_stopped() {
    for (listed, deleted) in [
        (None, false),
        (Some(vec![EgressStatus::Active]), false),
        (Some(vec![EgressStatus::Complete]), true),
        (Some(vec![EgressStatus::Failed("aborted".into())]), true),
        (Some(vec![]), true),
    ] {
        let case = format!("{listed:?}");
        let Some(rig) = rig_with(false, Some(Refuses(listed))).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig.row("seg1", "recording").await;
        rig.sql("UPDATE mm_recordings SET egress_id = 'EG_x' WHERE stream_id = '{stream}'").await;
        let (status, body) = rig.takedown("seg1").await;
        if deleted {
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            assert_eq!(rig.rows().await, ["seg1 deleted"], "{case}");
        } else {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{case}: {body}");
            assert_eq!(rig.rows().await, ["seg1 recording"], "{case}");
        }
    }
}

/// The media server has stopped the recording, and then the database fails once: the recording
/// is deleted all the same, and nothing goes on with it.
#[tokio::test]
async fn a_takedown_outlives_one_failure_of_the_database() {
    for failures in [1, 2] {
        let rig = rig_or_skip!(false);
        rig.row("rec1", "recording").await;
        rig.set_recorder("rec1", "recording");
        let name = format!("fails_{}", rig.stream.id.replace('-', "_"));
        // A sequence counts on when the transaction is rolled back.
        rig.sql(&format!(
            "CREATE SEQUENCE {name};
             CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
                 IF nextval('{name}') <= {failures} THEN RAISE EXCEPTION 'the test says no'; END IF;
                 RETURN NEW;
             END $$;
             CREATE TRIGGER {name} BEFORE UPDATE ON mm_recordings FOR EACH ROW
                 WHEN (NEW.stream_id = '{{stream}}') EXECUTE FUNCTION {name}()"
        ))
        .await;
        let (status, body) = rig.takedown("rec1").await;
        rig.sql(&format!(
            "DROP TRIGGER {name} ON mm_recordings; DROP FUNCTION {name}(); DROP SEQUENCE {name}"
        ))
        .await;
        assert_eq!(rig.recorder(), None);
        if failures == 1 {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(rig.rows().await, ["rec1 deleted"]);
            rig.files_gone("rec1").await;
        } else {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
            assert_eq!(rig.rows().await, ["rec1 recording"]);
        }
    }
}

/// A moderator's connection breaks while the action is under way: it is carried out and noted
/// all the same. Half-way the recorder is stopped and the row does not say so.
#[tokio::test]
async fn a_takedown_is_carried_out_when_the_moderator_hangs_up() {
    let rig = rig_or_skip!(false);
    rig.row("rec1", "recording").await;
    rig.set_recorder("rec1", "recording");
    let mut busy = rig.s.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM mm_recordings WHERE id = $1 FOR UPDATE")
        .bind(rig.id("rec1"))
        .execute(&mut *busy)
        .await
        .unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(300), rig.takedown("rec1")).await.is_err());
    busy.rollback().await.unwrap();

    let noted = "SELECT count(*) FROM mm_moderation_actions WHERE target_id = $1";
    for _ in 0..100 {
        let noted: i64 =
            sqlx::query_scalar(noted).bind(rig.id("rec1")).fetch_one(&rig.s.pool).await.unwrap();
        if noted == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(rig.rows().await, ["rec1 deleted"]);
    assert!(rig.recorder().is_none_or(|r| r.state != "recording"));
}

/// The host goes on with a paused recording while it is being taken down.
#[tokio::test]
async fn a_takedown_and_a_press_at_once_leave_the_recording_deleted() {
    for today in BOTH {
        for wait in [0, 1, 2, 4, 8, 16] {
            let rig = rig_or_skip!(today);
            rig.row("rec1", "paused").await;
            rig.set_recorder("rec1", "paused");
            let (_, (status, body)) = tokio::join!(rig.press(), async {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                rig.takedown("rec1").await
            });
            assert_eq!(status, StatusCode::OK, "{body}");
            // Whatever is recorded now has a row that says so.
            let rows = rig.rows().await;
            assert_eq!(rows[0], "rec1 deleted", "{rows:?}");
            let running = rig.recorder().filter(|r| r.state == "recording").map(|r| r.id);
            let open = rows.iter().any(|r| r == "rec2 recording").then(|| rig.id("rec2"));
            assert_eq!(running, open, "{rows:?} after {wait} ms, today = {today}");
        }
    }
}
