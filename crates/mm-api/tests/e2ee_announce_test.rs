//! An encrypted broadcast keeps its title to itself: no directory-room
//! announcement and no search entry, while a plain one still gets both.
//! Through the real routes and a real Postgres (`just test-db`), with a
//! stub homeserver and SFU.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;
#[path = "support/stub_sfu.rs"]
mod stub_sfu;

use std::time::Duration;

use api_server::{ApiServer, user};
use axum::http::StatusCode;
use mm_core::types::StreamId;
use mm_db::Database;
use serde_json::json;
use stub_sfu::StubSfu;

const DIRECTORY: &str = "!directory:hs";

struct Rig {
    s: ApiServer,
    host: String,
    channel: String,
}

async fn rig() -> Option<Rig> {
    let s = api_server::start_custom(
        |config| {
            config.federation.directory_rooms = vec![DIRECTORY.into()];
            config.e2ee.enabled = true;
        },
        |state| state.sfu = Box::new(StubSfu),
    )
    .await?;
    let host = user("host");
    let (channel, _) = s.room().await;
    s.joins(&host, &[channel.as_str()]);
    // A listed channel: its `kind=room` catalogue row exists.
    let origin = s.state.config().matrix.server_name.clone();
    let room = mm_db::catalog_db::room_entry(&origin, &channel, "A channel");
    mm_db::catalog_db::upsert_entry(&s.pool, &room)
        .await
        .expect("list the channel");
    Some(Rig { s, host, channel })
}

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
    async fn start(&self, e2ee: bool) -> String {
        let request = json!({
            "room_id": self.channel,
            "media_type": "video",
            "title": "A title",
            "e2ee": e2ee,
        });
        let (status, answer) = self
            .s
            .call("POST", "/streams", Some(&self.host), Some(request))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        answer["stream_id"]
            .as_str()
            .expect("a stream id")
            .to_string()
    }

    async fn stored_e2ee(&self, stream: &str) -> bool {
        self.s
            .db
            .get_stream(&StreamId(stream.into()))
            .await
            .expect("read the stream")
            .expect("the stream")
            .e2ee_enabled
    }

    /// The "started" announcements of `stream` in the directory room.
    fn directory_started(&self, stream: &str) -> usize {
        self.s
            .homeserver
            .recorded()
            .iter()
            .filter(|r| r.path.contains(DIRECTORY))
            .filter(|r| {
                r.send_type()
                    .is_some_and(|t| t.ends_with("feed.broadcast.started"))
            })
            .filter(|r| r.body["stream_id"] == stream)
            .count()
    }

    async fn live_in_search(&self, stream: &str) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM mm_public_catalogue \
             WHERE kind = 'live' AND resource_id = $1)",
        )
        .bind(stream)
        .fetch_one(&self.s.pool)
        .await
        .expect("search")
    }

    /// The rows go: other test programs may use the same database.
    async fn done(self) {
        for (sql, bind) in [
            (
                "DELETE FROM mm_participants WHERE stream_id IN \
                 (SELECT id FROM mm_streams WHERE host_user_id = $1)",
                self.host.as_str(),
            ),
            (
                "DELETE FROM mm_public_catalogue WHERE host_user_id = $1",
                self.host.as_str(),
            ),
            (
                "DELETE FROM mm_streams WHERE host_user_id = $1",
                self.host.as_str(),
            ),
            (
                "DELETE FROM mm_public_catalogue WHERE room_id = $1",
                self.channel.as_str(),
            ),
            (
                "DELETE FROM mm_rooms WHERE matrix_room_id = $1",
                self.channel.as_str(),
            ),
        ] {
            sqlx::query(sql)
                .bind(bind)
                .execute(&self.s.pool)
                .await
                .expect("clean up");
        }
    }
}

/// Wait until `done`; false after five seconds.
async fn until(done: impl Fn() -> bool) -> bool {
    for _ in 0..250 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Long enough for an announcement that must not come.
async fn a_moment() {
    tokio::time::sleep(Duration::from_millis(800)).await;
}

#[tokio::test]
async fn e2ee_stream_is_not_announced_or_catalogued() {
    let rig = rig_or_skip!();
    let stream = rig.start(true).await;
    assert!(rig.stored_e2ee(&stream).await, "the broadcast is encrypted");
    a_moment().await;
    assert_eq!(
        rig.directory_started(&stream),
        0,
        "nothing in the directory room"
    );
    assert!(!rig.live_in_search(&stream).await, "no search entry");
    rig.done().await;
}

#[tokio::test]
async fn non_e2ee_stream_is_still_announced() {
    let rig = rig_or_skip!();
    let stream = rig.start(false).await;
    assert!(!rig.stored_e2ee(&stream).await, "the broadcast is plain");
    assert!(
        until(|| rig.directory_started(&stream) == 1).await,
        "announced in the directory room"
    );
    let mut live = false;
    for _ in 0..250 {
        live = rig.live_in_search(&stream).await;
        if live {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(live, "in search");
    rig.done().await;
}
