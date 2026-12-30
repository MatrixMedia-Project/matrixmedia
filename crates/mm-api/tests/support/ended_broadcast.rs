//! A broadcast that can be ended through the real routes, and what its end leaves behind: in the
//! database, on the stand-in mm-switch and on the stand-in homeserver.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use mm_api::switch_pool::SwitchPool;
use mm_core::event_namespace::EventSuffix;
use mm_core::switch_client::switch_source_id;
use mm_db::models::Stream;
use mm_matrix::events::WriteNames;
use serde_json::{Value, json};

use super::api_server::{self, ApiServer, user};
use super::recording_switch::{self, Recorder, Shared};
use super::stub_homeserver::Recorded;

pub const TOKEN: &str = "internal-token";
pub const DIRECTORY: &str = "!directory:hs";

/// Who asks for the end.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Caller {
    Host,
    Admin,
    /// mm-switch, when the encoder has gone.
    Encoder,
}

pub const EVERYBODY: [Caller; 3] = [Caller::Host, Caller::Admin, Caller::Encoder];

/// A broadcast of an encoder in a listed channel, which is live, found by search, and recorded.
pub struct Rig {
    pub s: ApiServer,
    pub switch: Shared,
    pub stream: Stream,
    pub room: String,
}

pub async fn rig() -> Option<Rig> {
    let (switch, client) = recording_switch::spawn(false).await;
    let pool = Arc::new(SwitchPool::new(client));
    let s = api_server::start_custom(
        |config| {
            config.server.alert_webhook_token = TOKEN.into();
            // The end makes sure that the bot is in the room, which is its first call to Matrix.
            config.matrix.as_token = "as-token".into();
            config.federation.directory_rooms = vec![DIRECTORY.into()];
        },
        |state| state.switch_pool = Some(pool),
    )
    .await?;
    let (room, row) = s.room().await;
    let stream = s.stream(row, &user("host"), None).await;
    let rig = Rig { s, switch, stream, room };

    let origin = rig.s.state.config().matrix.server_name.clone();
    let channel = mm_db::catalog_db::room_entry(&origin, &rig.room, "A channel");
    let live = mm_db::catalog_db::live_entry_for_stream(&origin, &rig.stream, &rig.room, None);
    for entry in [channel, live.expect("a listed broadcast")] {
        mm_db::catalog_db::upsert_entry(&rig.s.pool, &entry).await.expect("catalogue");
    }
    rig.sql(
        "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type,
                                    storage_key, egress_id)
         SELECT id || '_rec1', id, room_id, host_user_id, 'recording', 'video',
                '/data/recordings/' || id || '_rec1.webm', 'mm-switch:stream-' || id
           FROM mm_streams WHERE id = '{stream}'",
    )
    .await;
    let recorder = Recorder { id: format!("{}_rec1", rig.stream.id), state: "recording" };
    rig.switch.lock().unwrap().recorders.insert(rig.source(), recorder);
    let marker = json!({
        "stream_id": rig.stream.id, "status": "active", "source": "whip",
        "host_user_id": rig.stream.host_user_id, "media_type": "video",
    });
    let place = format!("/rooms/{}/state/{}/", rig.room, rig.marker());
    rig.s.homeserver.answer_get(&place, StatusCode::OK, marker);
    Some(rig)
}

/// What an end leaves behind. The messages are counted, so nothing may be missing or twice.
#[derive(Debug, PartialEq)]
pub struct Left {
    pub stream: String,
    pub recording: String,
    pub hidden: bool,
    pub found_by_search: bool,
    pub source_removed: bool,
    pub ended_markers: usize,
    pub ended_messages: usize,
    pub recordings_announced: usize,
    pub told_the_directory: usize,
}

impl Rig {
    /// Every test removes its rows: on GitHub all test programs share one database.
    pub async fn done(self) {
        self.sql(
            "DELETE FROM mm_recordings WHERE stream_id = '{stream}';
             DELETE FROM mm_public_catalogue WHERE host_user_id = '{host}' OR room_id = '{room}';
             DELETE FROM mm_catalogue_tombstones WHERE resource_id LIKE '{stream}%';
             DELETE FROM mm_streams WHERE id = '{stream}';
             DELETE FROM mm_rooms WHERE matrix_room_id = '{room}'",
        )
        .await;
    }

    pub async fn sql(&self, sql: &str) {
        let sql = sql
            .replace("{stream}", &self.stream.id)
            .replace("{host}", &self.stream.host_user_id)
            .replace("{room}", &self.room);
        sqlx::raw_sql(&sql).execute(&self.s.pool).await.expect("sql");
    }

    pub fn source(&self) -> String {
        switch_source_id(&self.stream.id)
    }

    pub fn names(&self) -> WriteNames {
        WriteNames::from_config(&self.s.state.config().matrix)
    }

    /// The type of the room's marker of a broadcast.
    pub fn marker(&self) -> String {
        self.names().current(EventSuffix::Stream)
    }

    /// The messages of one kind that were sent.
    pub fn sent(&self, kind: EventSuffix) -> Vec<Recorded> {
        self.s.homeserver.sends(&self.names().timeline_name(kind))
    }

    pub async fn end(&self, caller: Caller) -> (StatusCode, Value) {
        let id = &self.stream.id;
        match caller {
            Caller::Host => {
                let host = Some(self.stream.host_user_id.as_str());
                self.s.call("POST", &format!("/streams/{id}/end"), host, None).await
            }
            Caller::Admin => self.s.admin_delete(&format!("/streams/{id}")).await,
            Caller::Encoder => {
                self.s.internal_post("/ingest/end", TOKEN, json!({ "stream_id": id })).await
            }
        }
    }

    /// Asks for the end, and hangs up as soon as the work has come to the point `there`.
    pub async fn hang_up(&self, caller: Caller, there: impl AsyncFn() -> bool) {
        tokio::select! {
            answer = self.end(caller) => panic!("{caller:?} had the answer already: {answer:?}"),
            () = until("the point to hang up at", there) => {}
        }
    }

    pub fn closes_the_recording(&self) -> bool {
        !self.switch.lock().unwrap().finalised().is_empty()
    }

    /// The first call of the end to Matrix, which comes after the stream was written as ended.
    pub fn first_call_to_matrix(&self) -> String {
        format!("/users/{}/login", self.stream.host_user_id)
    }

    pub fn calls_matrix(&self) -> bool {
        self.s.homeserver.recorded().iter().any(|r| r.path.contains(&self.first_call_to_matrix()))
    }

    pub async fn left(&self) -> Left {
        let (stream,): (String,) = sqlx::query_as("SELECT status FROM mm_streams WHERE id = $1")
            .bind(&self.stream.id)
            .fetch_one(&self.s.pool)
            .await
            .unwrap();
        let (recording, hidden): (String, bool) =
            sqlx::query_as("SELECT status, hidden FROM mm_recordings WHERE stream_id = $1")
                .bind(&self.stream.id)
                .fetch_one(&self.s.pool)
                .await
                .unwrap();
        let found_by_search: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM mm_public_catalogue WHERE kind = 'live' AND resource_id = $1)",
        )
        .bind(&self.stream.id)
        .fetch_one(&self.s.pool)
        .await
        .unwrap();
        let ended = self.sent(EventSuffix::FeedBroadcastEnded);
        let (told, rest): (Vec<_>, Vec<_>) = ended.iter().partition(|r| r.path.contains(DIRECTORY));
        Left {
            stream,
            recording,
            hidden,
            found_by_search,
            source_removed: self.switch.lock().unwrap().gone.contains(&self.source()),
            ended_markers: self
                .s
                .homeserver
                .state_puts(&self.marker())
                .iter()
                .filter(|r| r.body["status"] == "ended")
                .count(),
            ended_messages: rest.len(),
            recordings_announced: self.sent(EventSuffix::FeedRecordingAvailable).len(),
            told_the_directory: told.len(),
        }
    }

    /// All of an end is there, once.
    pub async fn is_over(&self, caller: Caller) {
        let whole = Left {
            stream: "ended".into(),
            recording: "ready".into(),
            hidden: caller == Caller::Admin,
            found_by_search: false,
            source_removed: true,
            ended_markers: 1,
            ended_messages: 1,
            recordings_announced: usize::from(caller != Caller::Admin),
            // As before: only the host's own Stop tells the directory rooms.
            told_the_directory: usize::from(caller == Caller::Host),
        };
        let started = Instant::now();
        while self.left().await != whole && started.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // What is sent too much may come a little later.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(self.left().await, whole, "{caller:?}");
    }
}

pub async fn until(what: &str, done: impl AsyncFn() -> bool) {
    let started = Instant::now();
    while !done().await {
        assert!(started.elapsed() < Duration::from_secs(15), "waited too long for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
