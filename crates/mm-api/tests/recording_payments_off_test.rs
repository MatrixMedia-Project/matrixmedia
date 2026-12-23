//! Recordings and their captions on a server without payments, which is what a new install is:
//! they are kept, listed, captioned and protected like on any other server.
//! Through the real routes and a real Postgres (`just test-db`), with a stand-in mm-switch.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/recording_switch.rs"]
mod recording_switch;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::Arc;
use std::time::Duration;

use api_server::{ApiServer, start_without_payments, user};
use axum::http::StatusCode;
use mm_api::switch_pool::SwitchPool;
use mm_core::switch_client::switch_source_id;
use mm_db::Database;
use mm_sfu::{
    CreateRoomRequest, EgressInfo, EgressStatus, LocalRecordingRequest, ParticipantInfo,
    ParticipantPermissions, RoomStats, SfuAdapter, SfuError, SfuRoom, SfuToken,
};
use recording_switch::Shared;
use serde_json::{Value, json};

struct StubSfu;

#[async_trait::async_trait]
impl SfuAdapter for StubSfu {
    fn name(&self) -> &str {
        "stub"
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
        Ok(SfuToken { token: "t".into(), url: "ws://stub".into() })
    }
    async fn remove_participant(&self, _: &str, _: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn list_participants(&self, _: &str) -> Result<Vec<ParticipantInfo>, SfuError> {
        Ok(vec![])
    }
    async fn room_stats(&self, id: &str) -> Result<RoomStats, SfuError> {
        Ok(RoomStats {
            sfu_room_id: id.to_string(),
            num_participants: 0,
            num_publishers: 0,
            num_subscribers: 0,
        })
    }
    async fn start_local_recording(&self, req: LocalRecordingRequest) -> Result<EgressInfo, SfuError> {
        Ok(EgressInfo {
            egress_id: format!("EG_{}", uuid::Uuid::new_v4().simple()),
            status: EgressStatus::Active,
            room_name: req.room_name,
            started_at: None,
            output_url: None,
        })
    }
}

/// A host with a stream in a room they have joined.
struct Rig {
    s: ApiServer,
    switch: Shared,
    host: String,
    room: String,
    stream: String,
}

/// `tier`: the stream's own.
async fn rig(tier: Option<i32>) -> Option<Rig> {
    let (switch, client) = recording_switch::spawn(false).await;
    let pool = Arc::new(SwitchPool::new(client));
    let s = start_without_payments(
        |_| {},
        |state| {
            state.sfu = Box::new(StubSfu);
            state.switch_pool = Some(pool);
        },
    )
    .await?;
    let host = user("host");
    let (room, _) = s.room().await;
    s.joins(&host, &[room.as_str()]);
    let mut rig = Rig { s, switch, host, room, stream: String::new() };
    rig.stream = rig.go_live(tier).await;
    Some(rig)
}

macro_rules! rig_or_skip {
    () => {
        rig_or_skip!(None)
    };
    ($tier:expr) => {{
        let Some(rig) = rig($tier).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig
    }};
}

impl Rig {
    async fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, answer) = self.s.call(method, path, Some(&self.host), body).await;
        assert!(status.is_success(), "{method} {path}: {status} {answer}");
        answer
    }

    async fn go_live(&self, tier: Option<i32>) -> String {
        let request = json!({ "room_id": self.room, "media_type": "video", "min_tier_level": tier });
        self.ok("POST", "/streams", Some(request)).await["stream_id"].as_str().unwrap().to_owned()
    }

    async fn on_stream(&self, method: &str, action: &str) -> Value {
        self.ok(method, &format!("/streams/{}/{action}", self.stream), None).await
    }

    /// `part status mp4-status tier`, oldest first.
    async fn rows(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT concat_ws(' ', replace(id, stream_id || '_', ''), status, mp4_status, min_tier_level)
               FROM mm_recordings WHERE stream_id = $1 ORDER BY created_at, id",
        )
        .bind(&self.stream)
        .fetch_all(&self.s.pool)
        .await
        .expect("recordings")
    }

    async fn sql(&self, sql: &str) {
        let sql = sql.replace("{stream}", &self.stream).replace("{host}", &self.host);
        sqlx::raw_sql(&sql).execute(&self.s.pool).await.expect("sql");
    }

    fn recorder(&self) -> Option<&'static str> {
        let source = switch_source_id(&self.stream);
        self.switch.lock().unwrap().recorder(&source).map(|recorder| recorder.state)
    }

    fn consents(&self) -> Vec<bool> {
        std::mem::take(&mut self.switch.lock().unwrap().captions)
    }

    /// The caption job of the first part: its status.
    async fn job(&self) -> Option<String> {
        sqlx::query_scalar("SELECT status FROM mm_recording_captions WHERE recording_id = $1 || '_rec1'")
            .bind(&self.stream)
            .fetch_optional(&self.s.pool)
            .await
            .unwrap()
    }

    /// Takes back the job. The caption worker's tests use the same database, and a job that is
    /// left waiting would be the first they get.
    async fn remove_job(&self) {
        self.sql("DELETE FROM mm_recording_captions WHERE recording_id = '{stream}_rec1'").await;
    }

    /// `recording_id` in the administrator's list.
    async fn listed(&self, recording_id: &str) -> Value {
        let (status, body) = self.s.admin_get("/recordings?limit=500").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let all = body["recordings"].as_array().expect("a list");
        all.iter().find(|r| r["id"] == json!(recording_id)).expect("it is listed").clone()
    }

    /// The recordings that were announced in `room`.
    fn announced(&self, room: &str) -> Vec<String> {
        let recorded = self.s.homeserver.recorded();
        let here = recorded.iter().filter(|r| r.path.contains(room));
        here.filter(|r| r.send_type().is_some_and(|t| t.ends_with("feed.recording.available")))
            .map(|r| r.body["recording_id"].as_str().expect("an id").to_owned())
            .collect()
    }
}

#[tokio::test]
async fn a_recording_is_kept_from_the_press_to_its_mp4() {
    let rig = rig_or_skip!();
    let pressed = rig.on_stream("POST", "record").await;
    assert_eq!((&pressed["segment"], &pressed["status"]), (&json!(1), &json!("recording")));
    assert_eq!(rig.rows().await, ["rec1 recording none"]);

    rig.on_stream("DELETE", "record").await;
    assert_eq!(rig.rows().await, ["rec1 paused none"]);
    assert_eq!(rig.recorder(), Some("paused"), "mm-switch is told as well");
    rig.on_stream("POST", "record").await;
    assert_eq!(rig.rows().await, ["rec1 recording none"]);

    // mm-switch was restarted, and the host presses again.
    rig.switch.lock().unwrap().restart();
    assert_eq!(rig.on_stream("POST", "record").await["segment"], 2);
    rig.on_stream("POST", "end").await;
    assert_eq!(rig.rows().await, ["rec1 ready pending", "rec2 ready pending"]);
    assert_eq!(rig.recorder(), None);

    let mut announced = rig.announced(&rig.room);
    announced.sort();
    let parts = [format!("{}_rec1", rig.stream), format!("{}_rec2", rig.stream)];
    assert_eq!(announced, parts);
    let list = rig.ok("GET", &format!("/rooms/{}/recordings", urlencoding::encode(&rig.room)), None).await;
    assert_eq!(list["recordings"].as_array().unwrap().len(), 2, "{list}");

    // What mm-core does after a restart: go on until mm-switch has the MP4.
    rig.switch.lock().unwrap().mp4 = "ready";
    let quick = Duration::from_millis(10);
    let pace = mm_api::mp4_tracker::Pace { every: quick, apart: quick, ..Default::default() };
    let switch = rig.s.state.origin_switch().unwrap();
    let ids = parts.to_vec();
    for id in ids {
        mm_api::mp4_tracker::track_mp4_transcode(rig.s.state.db_pool.clone(), switch.clone(), id, pace).await;
    }
    assert_eq!(rig.rows().await, ["rec1 ready ready", "rec2 ready ready"]);
}

/// A host who publishes through LiveKit.
#[tokio::test]
async fn every_part_of_a_livekit_recording_is_kept() {
    let rig = rig_or_skip!();
    rig.switch.lock().unwrap().gone.insert(switch_source_id(&rig.stream));
    assert_eq!(rig.on_stream("POST", "record").await["segment"], 1);
    assert_eq!(rig.rows().await, ["seg1 recording none"]);
    rig.on_stream("DELETE", "record").await;
    assert_eq!(rig.rows().await, ["seg1 ready none"]);
    // A name of its own, so the file of the first part is not written again.
    assert_eq!(rig.on_stream("POST", "record").await["segment"], 2);
    rig.on_stream("POST", "end").await;
    assert_eq!(rig.rows().await, ["seg1 ready none", "seg2 ready none"]);
}

/// The server had payments, and the host's balance and tiers are still in its database. The
/// balance stops nothing. The tier is kept with the recording: it is what a member of the room
/// gets by the same rule as a recording from before, what a share link does not open, and what
/// counts again when payments are turned on again.
#[tokio::test]
async fn what_payments_left_neither_stops_a_recording_nor_opens_one() {
    let rig = rig_or_skip!(Some(1));
    rig.sql(
        "INSERT INTO mm_broadcast_demotion
             (broadcast_id, target_step, applied_step, balance_minor, projected_cost_minor)
         VALUES ('{stream}', 'end_with_slate', 'end_with_slate', -5000, 0);
         INSERT INTO mm_content_gates (content_type, content_id, creator_user_id, min_tier_level)
         VALUES ('stream', '{stream}', '{host}', 2);
         INSERT INTO mm_creator_defaults (creator_user_id, default_recording_min_tier)
         VALUES ('{host}', 3)",
    )
    .await;
    // The same database with payments on.
    let paid = api_server::start().await.expect("a server with payments");
    let press = format!("/streams/{}/record", rig.stream);
    let (status, body) = paid.call("POST", &press, Some(&rig.host), None).await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
    assert_eq!(body["error"], "MM_BALANCE_TOO_LOW", "{body}");

    rig.on_stream("POST", "record").await;
    assert_eq!(rig.rows().await, ["rec1 recording none 3"]);
    rig.on_stream("POST", "end").await;
    rig.sql("DELETE FROM mm_broadcast_demotion WHERE broadcast_id = '{stream}'").await;
    let new = format!("{}_rec1", rig.stream);

    // From before.
    let stream = rig.s.db.get_stream(&mm_core::types::StreamId(rig.stream.clone())).await.unwrap().unwrap();
    let old = rig.s.stream(stream.room_id, &rig.host, Some(3)).await;
    let old = rig.s.recording(&old, Some(3)).await.id;

    let member = user("member");
    rig.s.joins(&member, &[rig.room.as_str()]);
    let watch = |s: &'static str, id: &str| (s, format!("/recordings/{id}"));
    for (what, path) in [watch("old", &old), watch("new", &new)] {
        let (status, body) = rig.s.call("GET", &path, Some(&member), None).await;
        assert_eq!(status, StatusCode::OK, "{what}: {body}");
        assert!(body["playback_url"].is_string(), "{what}: {body}");
        let (status, body) = rig.s.call("GET", &path, Some(&user("stranger")), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{what}: {body}");

        let public = json!({ "link_access": "public" });
        let link = rig.ok("POST", &format!("{path}/share-grants"), Some(public)).await;
        let guest = json!({ "grant_id": link["grant_id"] });
        let (status, body) = rig.s.call("POST", &format!("{path}/public-view"), None, Some(guest)).await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{what}: {body}");
        assert_eq!(body["error"], "MM_CONTENT_GATED", "{what}: {body}");
    }

    paid.joins(&member, &[rig.room.as_str()]);
    for (what, path) in [watch("old", &old), watch("new", &new)] {
        let (status, body) = paid.call("GET", &path, Some(&member), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{what}: {body}");
    }
}

/// The default a creator set for their streams while payments were on: the live stream is open
/// for the room without payments, but its recording keeps the tier.
#[tokio::test]
async fn the_recording_of_a_stream_keeps_the_creators_default_tier() {
    let mut rig = rig_or_skip!();
    rig.on_stream("POST", "end").await;
    rig.sql("INSERT INTO mm_creator_defaults (creator_user_id, default_stream_min_tier) VALUES ('{host}', 3)")
        .await;
    rig.stream = rig.go_live(None).await;

    let member = user("member");
    rig.s.joins(&member, &[rig.room.as_str()]);
    let join = format!("/streams/{}/join", rig.stream);
    let (status, body) = rig.s.call("POST", &join, Some(&member), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    rig.on_stream("POST", "record").await;
    rig.on_stream("POST", "end").await;
    assert_eq!(rig.rows().await, ["rec1 ready pending 3"]);

    let path = format!("/recordings/{}_rec1", rig.stream);
    let (status, body) = rig.s.call("GET", &path, Some(&member), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The same database with payments on.
    let paid = api_server::start().await.expect("a server with payments");
    paid.joins(&member, &[rig.room.as_str()]);
    let (status, body) = paid.call("GET", &path, Some(&member), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

/// Without payments the whole room may watch a recording, whatever tier is stored with it, so
/// every follower is told.
#[tokio::test]
async fn followers_are_told_of_every_recording() {
    for tier in [None, Some(2)] {
        let rig = rig_or_skip!(tier);
        let (follower, room) = (user("follower"), format!("!follow-{}:hs", uuid::Uuid::new_v4().simple()));
        rig.s.db.follow_creator(&follower, &rig.host).await.unwrap();
        rig.s.db.upsert_follow_room(&follower, &rig.host, &room).await.unwrap();
        rig.on_stream("POST", "record").await;
        rig.on_stream("POST", "end").await;
        // In the background.
        for _ in 0..500 {
            if !rig.announced(&room).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(rig.announced(&room).len(), 1, "tier {tier:?}");
    }
}

#[tokio::test]
async fn a_host_who_wants_captions_gets_them() {
    let mut rig = rig_or_skip!();
    assert_eq!(rig.consents(), [false; 0], "nobody asked for captions");
    rig.on_stream("POST", "record").await;
    assert_eq!(rig.consents(), [false]);
    rig.on_stream("POST", "end").await;
    assert_eq!(rig.job().await, None);

    // For every stream of theirs: mm-switch hears of it at the start.
    let default = rig.ok("PUT", "/creator/me/captions", Some(json!({ "default_opt_in": true }))).await;
    assert_eq!(default["default_opt_in"], true);
    assert_eq!(rig.ok("GET", "/creator/me/captions", None).await, default);
    rig.stream = rig.go_live(None).await;
    rig.on_stream("POST", "record").await;
    assert_eq!(rig.consents(), [true, true], "at the start, and with the record button");
    rig.on_stream("POST", "end").await;
    let (job, listed) = (rig.job().await, rig.listed(&format!("{}_rec1", rig.stream)).await);
    rig.remove_job().await;
    assert_eq!(job.as_deref(), Some("pending"));
    assert_eq!(listed["caption_status"], "processing", "{listed}");

    // But not for this one.
    rig.stream = rig.go_live(None).await;
    let path = format!("/streams/{}/captions", rig.stream);
    let stored = rig.ok("PUT", &path, Some(json!({ "opt_in": "off" }))).await;
    assert_eq!(stored, json!({ "opt_in": "off", "default_opt_in": true, "wants_captions": false }));
    assert_eq!(rig.ok("GET", &path, None).await, stored);
    rig.on_stream("POST", "record").await;
    assert_eq!(rig.consents(), [true, false, false]);
    rig.on_stream("POST", "end").await;
    assert_eq!(rig.job().await, None);
}

#[tokio::test]
async fn an_administrator_sees_encryption_and_captions_and_runs_them_again() {
    let mut rig = rig_or_skip!();
    rig.on_stream("POST", "record").await;
    rig.on_stream("POST", "end").await;
    rig.sql(
        "INSERT INTO mm_recording_captions (recording_id, lang, kind, status, storage_key, error)
         VALUES ('{stream}_rec1', 'en', 'source', 'failed', 'x', 'the worker was stopped')",
    )
    .await;
    let id = format!("{}_rec1", rig.stream);
    let listed = rig.listed(&id).await;
    assert_eq!(listed["encrypted"], false);
    assert_eq!(listed["caption_status"], "failed");
    assert_eq!(listed["caption_error"], "the worker was stopped");

    let path = format!("/recordings/{id}/captions/rerun");
    let (status, body) = rig.s.admin_post(&path, json!({})).await;
    let job = rig.job().await;
    rig.remove_job().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(job.as_deref(), Some("pending"));

    rig.stream = rig.go_live(None).await;
    rig.on_stream("POST", "record").await;
    rig.s.db.set_stream_e2ee_key(&rig.stream, "k1", 0, "a2V5", "AES-GCM-256").await.unwrap();
    rig.on_stream("POST", "end").await;
    let id = format!("{}_rec1", rig.stream);
    assert_eq!(rig.listed(&id).await["encrypted"], true);
    let (status, body) = rig.s.admin_post(&format!("/recordings/{id}/captions/rerun"), json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}
