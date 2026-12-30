//! Broadcasts of an encoder (OBS): the creator's switch, the recording that starts by itself,
//! and what clients see of an H.264 recording until its MP4 is there. Through the real routes
//! and a real Postgres (`just test-db`), with a stand-in mm-switch.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/recording_switch.rs"]
mod recording_switch;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::Arc;
use std::time::{Duration, Instant};

use api_server::{ApiServer, user};
use axum::http::StatusCode;
use mm_api::switch_pool::SwitchPool;
use mm_core::switch_client::switch_source_id;
use mm_db::ingest_db;
use mm_db::models::Stream;
use recording_switch::Shared;
use serde_json::{Value, json};

const TOKEN: &str = "internal-token";

/// For the tests that look at MP4s: asking for forgotten ones finds those of every test.
static MP4S: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Rig {
    s: ApiServer,
    switch: Shared,
    stream: Stream,
    source: String,
    key: String,
}

/// A creator with a stream key, whose broadcast is live and whose encoder is not here yet.
async fn rig(payments: bool) -> Option<Rig> {
    let (switch, client) = recording_switch::spawn(false).await;
    let pool = Arc::new(SwitchPool::new(client));
    let s = api_server::start_custom(
        |config| {
            config.monetization.enabled = payments;
            config.server.alert_webhook_token = TOKEN.into();
        },
        |state| {
            state.switch_pool = Some(pool);
            state.payments_on = payments;
        },
    )
    .await?;
    let host = user("obs");
    let (room, row) = s.room().await;
    s.joins(&host, &[&room]);
    let stream = s.stream(row, &host, None).await;
    let key = ingest_db::generate_key();
    ingest_db::upsert_key(&s.pool, &host, &key, Some(&room)).await.expect("stream key");
    let source = switch_source_id(&stream.id);
    Some(Rig { s, switch, stream, source, key: key.plaintext })
}

macro_rules! rig_or_skip {
    ($payments:expr) => {{
        let Some(rig) = rig($payments).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig
    }};
}

impl Rig {
    /// Every test removes its rows: on GitHub all test programs share one database, and some
    /// expect no recordings or live streams of others.
    async fn done(self) {
        self.sql(
            "DELETE FROM mm_recordings WHERE stream_id = '{stream}';
             DELETE FROM mm_recording_file_deletions WHERE recording_id LIKE '{stream}%';
             DELETE FROM mm_streams WHERE id = '{stream}';
             DELETE FROM mm_ingest_keys WHERE creator_user_id = '{host}';
             DELETE FROM mm_ingest_recording WHERE creator_user_id = '{host}';
             DELETE FROM mm_creator_defaults WHERE creator_user_id = '{host}';",
        )
        .await;
        sqlx::query("DELETE FROM mm_rooms WHERE id = $1")
            .bind(self.stream.room_id)
            .execute(&self.s.pool)
            .await
            .expect("room");
    }

    async fn setting(&self, method: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.s.call(method, "/creator/me/ingest-recording", Some(&self.stream.host_user_id), body).await
    }

    async fn turn(&self, enabled: bool) {
        let (status, body) = self.setting("PUT", Some(json!({ "enabled": enabled }))).await;
        assert_eq!((status, body), (StatusCode::OK, json!({ "enabled": enabled, "problem": null })));
    }

    async fn problem(&self) -> Value {
        self.setting("GET", None).await.1["problem"]["code"].clone()
    }

    /// mm-switch asks whose key it has. The encoder connects right after the answer.
    async fn asks(&self) {
        let (status, body) =
            self.s.internal_post("/ingest/resolve", TOKEN, json!({ "key": self.key })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["stream_id"], self.stream.id.as_str());
    }

    fn connects(&self, codec: &'static str) {
        self.goes_live(codec);
        self.switch.lock().unwrap().whip.insert(self.source.clone());
    }

    /// From an app.
    fn goes_live(&self, codec: &'static str) {
        let mut switch = self.switch.lock().unwrap();
        switch.listed.push(self.source.clone());
        switch.codec.insert(self.source.clone(), codec);
    }

    /// `part status mime tier`, oldest first.
    async fn rows(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT concat_ws(' ', replace(id, stream_id || '_', ''), status, mime_type, min_tier_level)
               FROM mm_recordings WHERE stream_id = $1 ORDER BY created_at, id",
        )
        .bind(&self.stream.id)
        .fetch_all(&self.s.pool)
        .await
        .expect("recordings")
    }

    async fn sql(&self, sql: &str) {
        let sql = sql.replace("{stream}", &self.stream.id).replace("{host}", &self.stream.host_user_id);
        sqlx::raw_sql(&sql).execute(&self.s.pool).await.expect("sql");
    }

    async fn call(&self, method: &str, path: &str) -> (StatusCode, Value) {
        self.s.call(method, path, Some(&self.stream.host_user_id), None).await
    }

    fn lists(&self) -> usize {
        self.switch.lock().unwrap().calls.iter().filter(|c| *c == "list").count()
    }

    /// The watch has had `n` more looks at the source list.
    async fn after_looks(&self, n: usize) {
        let before = self.lists();
        until("the encoder to be looked for", async || self.lists() >= before + n).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

async fn until(what: &str, done: impl AsyncFn() -> bool) {
    let started = Instant::now();
    while !done().await {
        assert!(started.elapsed() < Duration::from_secs(15), "waited too long for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn the_switch_is_off_at_first_and_is_the_creators_own() {
    for payments in [true, false] {
        let rig = rig_or_skip!(payments);
        let off = json!({ "enabled": false, "problem": null });
        assert_eq!(rig.setting("GET", None).await, (StatusCode::OK, off.clone()));
        rig.turn(true).await;
        assert_eq!(rig.setting("GET", None).await.1["enabled"], true);

        let other = user("other");
        let theirs = rig.s.call("GET", "/creator/me/ingest-recording", Some(&other), None).await;
        assert_eq!(theirs, (StatusCode::OK, off));
        let nobody = rig.s.call("GET", "/creator/me/ingest-recording", None, None).await;
        assert_eq!(nobody.0, StatusCode::UNAUTHORIZED);
        for bad in [json!({}), json!({ "enabled": "yes" })] {
            assert!(rig.setting("PUT", Some(bad)).await.0.is_client_error());
        }
        assert_eq!(rig.setting("GET", None).await.1["enabled"], true);
        rig.turn(false).await;
        rig.done().await;
    }
}

#[tokio::test]
async fn an_encoder_is_recorded_when_its_creator_wants_that() {
    for payments in [true, false] {
        let rig = rig_or_skip!(payments);
        rig.sql("INSERT INTO mm_creator_defaults (creator_user_id, default_recording_min_tier) VALUES ('{host}', 2)").await;
        rig.turn(true).await;
        rig.asks().await;
        // Nothing before it is here, and nothing is reported either.
        rig.after_looks(2).await;
        assert!(rig.rows().await.is_empty());
        rig.connects("H264");
        until("the recording", async || !rig.rows().await.is_empty()).await;
        assert_eq!(rig.rows().await, ["rec1 recording video/x-matroska 2"]);
        assert_eq!(rig.switch.lock().unwrap().starts(), [format!("{}_rec1", rig.stream.id)]);

        // The host pauses it. That the encoder asks again, as OBS does after a short
        // interruption, does not undo that.
        assert_eq!(rig.call("DELETE", &format!("/streams/{}/record", rig.stream.id)).await.0, StatusCode::OK);
        rig.asks().await;
        rig.after_looks(2).await;
        assert_eq!(rig.rows().await, ["rec1 paused video/x-matroska 2"]);
        assert_eq!(rig.problem().await, Value::Null);
        rig.done().await;
    }
}

#[tokio::test]
async fn an_encoder_is_not_recorded_unasked() {
    let rig = rig_or_skip!(true);
    rig.connects("H264");
    rig.asks().await;
    rig.turn(true).await;
    rig.turn(false).await;
    rig.asks().await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(rig.rows().await.is_empty());
    assert!(rig.switch.lock().unwrap().calls.is_empty());
    rig.done().await;
}

/// The creator is live from the phone, and their encoder knocks. mm-switch refuses it, but the
/// broadcast that is live is not the encoder's.
#[tokio::test]
async fn a_broadcast_from_an_app_is_not_recorded_because_an_encoder_asked() {
    let rig = rig_or_skip!(true);
    rig.turn(true).await;
    rig.goes_live("VP8");
    rig.asks().await;
    rig.after_looks(4).await;
    assert!(rig.rows().await.is_empty());
    assert!(rig.switch.lock().unwrap().starts().is_empty());
    rig.done().await;
}

/// Nobody pressed anything, so the reason has to wait for the creator.
#[tokio::test]
async fn the_creator_learns_why_an_encoder_was_not_recorded() {
    let rig = rig_or_skip!(true);
    rig.turn(true).await;
    rig.connects("H264");
    rig.switch.lock().unwrap().b_frames.insert(rig.source.clone());
    rig.asks().await;
    until("the reason", async || rig.problem().await == "b_frames").await;
    assert!(rig.rows().await.is_empty());

    // They repaired it, and this one is recorded, although its first starts fail.
    tokio::time::sleep(Duration::from_millis(500)).await;
    {
        let mut switch = rig.switch.lock().unwrap();
        switch.b_frames.clear();
        switch.disk_full = true;
    }
    rig.asks().await;
    rig.after_looks(3).await;
    assert!(rig.rows().await.is_empty());
    rig.switch.lock().unwrap().disk_full = false;
    until("the recording", async || !rig.rows().await.is_empty()).await;
    until("the reason to go", async || rig.problem().await == Value::Null).await;
    rig.done().await;
}

/// B-frames that appear only after the start: the part has failed, the next one is refused, and
/// that is the end of it.
#[tokio::test]
async fn b_frames_found_later_end_the_recording_with_a_reason() {
    let rig = rig_or_skip!(true);
    rig.turn(true).await;
    rig.connects("H264");
    let press = format!("/streams/{}/record", rig.stream.id);
    assert_eq!(rig.call("POST", &press).await.0, StatusCode::OK);
    {
        let mut switch = rig.switch.lock().unwrap();
        switch.recorders.get_mut(&rig.source).unwrap().state = "failed";
        switch.b_frames.insert(rig.source.clone());
    }
    let (status, body) = rig.call("POST", &press).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("Set B-frames to 0"), "{body}");
    assert_eq!(rig.rows().await, ["rec1 failed video/x-matroska"]);
    assert_eq!(rig.problem().await, "b_frames");
    rig.done().await;
}

/// iPhones and Safari cannot open the file that mm-switch writes, so nobody gets a link to it.
#[tokio::test]
async fn an_h264_recording_is_in_work_until_its_mp4_is_there() {
    let _turn = MP4S.lock().await;
    let rig = rig_or_skip!(true);
    let id = format!("{}_rec1", rig.stream.id);
    for (codec, mime) in [("H264", "video/x-matroska"), ("VP8", "video/webm")] {
        rig.sql("DELETE FROM mm_recordings WHERE stream_id = '{stream}'").await;
        {
            let mut switch = rig.switch.lock().unwrap();
            switch.recorders.clear();
            switch.files.clear();
            switch.codec.insert(rig.source.clone(), codec);
        }
        assert_eq!(rig.call("POST", &format!("/streams/{}/record", rig.stream.id)).await.0, StatusCode::OK);
        assert_eq!(rig.rows().await, [format!("rec1 recording {mime}")]);
        let h264 = codec == "H264";
        for (row, mp4, shown) in [
            ("recording", "none", "recording"),
            ("ready", "none", if h264 { "processing" } else { "ready" }),
            ("ready", "pending", if h264 { "processing" } else { "ready" }),
            ("ready", "ready", "ready"),
            ("ready", "failed", if h264 { "failed" } else { "ready" }),
            ("failed", "none", "failed"),
        ] {
            rig.sql(&format!(
                "UPDATE mm_recordings SET status = '{row}', mp4_status = '{mp4}' WHERE id = '{id}'"
            ))
            .await;
            let what = format!("{codec}, {row}, MP4 {mp4}");
            let (_, one) = rig.call("GET", &format!("/recordings/{id}")).await;
            let room: String = sqlx::query_scalar("SELECT matrix_room_id FROM mm_rooms WHERE id = $1")
                .bind(rig.stream.room_id)
                .fetch_one(&rig.s.pool)
                .await
                .unwrap();
            let (_, list) = rig.call("GET", &format!("/rooms/{room}/recordings")).await;
            let (_, admin) = rig.s.admin_get("/recordings?limit=200").await;
            let find = |list: &Value| {
                let all = list["recordings"].as_array().expect("recordings").clone();
                all.into_iter().find(|r| r["id"] == id.as_str())
            };
            for (whom, r) in [("GET", Some(one)), ("list", find(&list)), ("admin", find(&admin))] {
                let Some(r) = r else {
                    assert_ne!(whom, "GET");
                    continue;
                };
                assert_eq!(r["status"], shown, "{what}, {whom}");
                let file = |field: &str| {
                    let link = r[field].as_str()?;
                    let (path, query) = link.split_once('?').expect("a signed link");
                    assert!(query.starts_with("exp="), "{link}");
                    Some(path.rsplit('/').next().unwrap().replace(&id, ""))
                };
                let mp4_there = (row, mp4) == ("ready", "ready");
                assert_eq!(file("mp4_url"), mp4_there.then(|| ".mp4".to_owned()), "{what}, {whom}");
                let playback = match (h264, row) {
                    (false, "ready") => Some(".webm".to_owned()),
                    (true, _) if mp4_there => Some(".mp4".to_owned()),
                    _ => None,
                };
                assert_eq!(file("playback_url"), playback, "{what}, {whom}");
            }
        }
    }
    rig.done().await;
}

/// mm-core stopped between closing the recording and asking for its MP4, or making it failed, on a
/// full disk for example. Without one there would never be anything to play.
#[tokio::test]
async fn a_missing_mp4_is_asked_for_after_a_restart() {
    let _turn = MP4S.lock().await;
    let rig = rig_or_skip!(true);
    rig.sql(
        "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type, storage_key,
                                    egress_id, mime_type, mp4_status)
         SELECT id || '_' || part, id, room_id, host_user_id, 'ready', 'video',
                '/data/recordings/' || id || '_' || part || '.webm', 'mm-switch:stream-' || id, mime, mp4
           FROM mm_streams, (VALUES ('rec1', 'video/x-matroska', 'none'), ('rec2', 'video/webm', 'none'),
                                    ('rec3', 'video/x-matroska', 'failed'), ('rec4', 'video/webm', 'failed')) v(part, mime, mp4)
          WHERE id = '{stream}'",
    )
    .await;
    rig.switch.lock().unwrap().mp4 = "ready";
    let pace = mm_api::mp4_tracker::Pace {
        every: Duration::from_millis(5),
        apart: Duration::ZERO,
        ..Default::default()
    };
    let switch = rig.s.state.origin_switch().unwrap();
    mm_api::mp4_tracker::resume_pending(rig.s.pool.clone(), switch, pace).await;
    let state = async || -> Vec<String> {
        sqlx::query_scalar("SELECT mp4_status FROM mm_recordings WHERE stream_id = $1 ORDER BY id")
            .bind(&rig.stream.id)
            .fetch_all(&rig.s.pool)
            .await
            .unwrap()
    };
    let expected = ["ready", "none", "ready", "failed"];
    until("the MP4s", async || state().await == expected).await;
    rig.done().await;
}
