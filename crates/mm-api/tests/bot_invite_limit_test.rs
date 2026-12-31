//! The homeserver takes only so many invitations of the bot. Channels that have the bot need
//! none; the first broadcast of a new one starts at once and is announced when the bot may come.
//! Through the real routes and a real Postgres (`just test-db`), with a stub homeserver that
//! keeps its doors like Synapse, and a stub SFU.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::time::Duration;

use api_server::{ApiServer, user};
use axum::http::StatusCode;
use mm_api::stream_lifecycle::{MarkerContext, finalize_stream_marker};
use mm_core::types::StreamId;
use mm_db::models::Stream;
use mm_db::{Database, ingest_db};
use mm_sfu::{
    CreateRoomRequest, ParticipantInfo, ParticipantPermissions, RoomStats, SfuAdapter, SfuError,
    SfuRoom, SfuToken,
};
use serde_json::{Value, json};

const BOT: &str = "@bot:example.org";
const TOKEN: &str = "internal-token";
const LEGACY: &str = "com.matrixmedia.stream";
const CURRENT: &str = "dev.matrixmedia.stream";
const STARTED: &str = "feed.broadcast.started";
const ENDED: &str = "feed.broadcast.ended";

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
}

/// A creator in a channel without the bot, and a homeserver that takes no invitation of it now.
struct Rig {
    s: ApiServer,
    host: String,
    channel: String,
    channel_row: i64,
}

async fn rig() -> Option<Rig> {
    let s = api_server::start_custom(
        |config| {
            config.matrix.server_name = "example.org".into();
            config.matrix.bot_localpart = "bot".into();
            config.matrix.as_token = "as".into();
            config.server.alert_webhook_token = TOKEN.into();
            config.e2ee.enabled = true;
        },
        |state| state.sfu = Box::new(StubSfu),
    )
    .await?;
    s.homeserver.close_doors(BOT, 0, 300);
    let host = user("host");
    let (channel, channel_row) = s.room().await;
    s.joins(&host, &[channel.as_str()]);
    Some(Rig { s, host, channel, channel_row })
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
    async fn start(&self, more: Value) -> Value {
        let mut request =
            json!({ "room_id": self.channel, "media_type": "video", "title": "Before" });
        request.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let (status, answer) =
            self.s.call("POST", "/streams", Some(&self.host), Some(request)).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        answer
    }

    async fn end(&self, stream: &str) {
        let path = format!("/streams/{stream}/end");
        let (status, body) = self.s.call("POST", &path, Some(&self.host), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn stored(&self, stream: &str) -> Stream {
        self.s.db.get_stream(&StreamId(stream.into())).await.unwrap().expect("the stream")
    }

    /// What the channel was sent and took, in order: `marker type status` or the feed message.
    fn channel_heard(&self) -> Vec<String> {
        let writes = self.s.homeserver.writes();
        let taken = writes.iter().filter(|r| r.path.contains(&self.channel) && r.event_id.is_some());
        taken
            .filter_map(|r| match r.state_target() {
                Some((name, _)) if [LEGACY, CURRENT].contains(&name.as_str()) => {
                    Some(format!("{name} {}", r.body["status"].as_str().unwrap_or("?")))
                }
                Some(_) => None,
                None => r.send_type().map(|t| t.rsplit_once("matrixmedia.").unwrap().1.to_string()),
            })
            .collect()
    }

    fn heard(&self, what: &str) -> bool {
        self.channel_heard().iter().any(|w| w == what)
    }

    /// Tries of the bot to write into the channel, refused or not.
    fn tries(&self) -> usize {
        let writes = self.s.homeserver.writes();
        writes
            .iter()
            .filter(|r| r.path.contains(&self.channel) && r.as_user().as_deref() == Some(BOT))
            .count()
    }

    fn marker(&self, name: &str) -> Value {
        let puts = self.s.homeserver.state_puts(name);
        puts.into_iter().rfind(|r| r.path.contains(&self.channel)).expect("a marker").body
    }

    /// The rows go: other test programs may use the same database.
    async fn done(self) {
        let host = self.host.as_str();
        for sql in [
            "DELETE FROM mm_participants WHERE stream_id IN (SELECT id FROM mm_streams WHERE host_user_id = $1)",
            "DELETE FROM mm_streams WHERE host_user_id = $1",
            "DELETE FROM mm_ingest_keys WHERE creator_user_id = $1",
        ] {
            sqlx::query(sql).bind(host).execute(&self.s.pool).await.expect("clean up");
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

/// Longer than the announcement waits here before it tries again: for what must not come.
async fn past_the_next_try() {
    tokio::time::sleep(Duration::from_millis(1600)).await;
}

#[tokio::test]
async fn a_channel_that_has_the_bot_needs_no_invitation() {
    let rig = rig_or_skip!();
    rig.s.homeserver.put_bot_into(&rig.channel);
    for _ in 0..2 {
        let started = rig.start(json!({})).await;
        assert_ne!(started["state_event_id"], "");
        rig.end(started["stream_id"].as_str().unwrap()).await;
    }
    assert_eq!(rig.s.homeserver.invites_into(&rig.channel), 0);
    let one = ["com.matrixmedia.stream active", "dev.matrixmedia.stream active", STARTED,
        "com.matrixmedia.stream ended", "dev.matrixmedia.stream ended", ENDED];
    assert_eq!(rig.channel_heard(), [one, one].concat());
    rig.done().await;
}

#[tokio::test]
async fn a_first_broadcast_is_announced_as_soon_as_the_bot_may_come() {
    let rig = rig_or_skip!();
    let follower = user("follower");
    let theirs = format!("!follow-{}:hs", uuid::Uuid::new_v4().simple());
    rig.s.homeserver.put_bot_into(&theirs);
    rig.s.db.follow_creator(&follower, &rig.host).await.unwrap();
    rig.s.db.upsert_follow_room(&follower, &rig.host, &theirs).await.unwrap();

    let started = rig.start(json!({})).await;
    let stream = started["stream_id"].as_str().unwrap();
    assert_eq!(started["state_event_id"], "", "not announced yet");
    let sent = |room: &str| rig.s.homeserver.writes().iter().any(|r| r.path.contains(room));
    assert!(until(|| sent(&theirs)).await, "followers have rooms of their own: told at once");
    assert!(until(|| rig.s.homeserver.invites_into(&rig.channel) >= 2).await, "it tries again");
    assert_eq!(rig.tries(), 0, "nothing is sent while the bot is outside");

    rig.s.homeserver.take_invites(1);
    assert!(until(|| rig.heard(STARTED)).await, "announced");
    assert_eq!(
        rig.channel_heard(),
        ["com.matrixmedia.stream active", "dev.matrixmedia.stream active", STARTED]
    );
    assert_eq!(rig.s.homeserver.state_puts("dev.matrixmedia.room_config").len(), 1);
    let marker = rig.marker(LEGACY);
    assert_eq!((&marker["stream_id"], &marker["title"]), (&json!(stream), &json!("Before")));
    assert_eq!(marker["source"], Value::Null);
    let failed = &rig.s.state.metrics.matrix_current_name_write_failures_total;
    assert_eq!(failed.with_label_values(&[CURRENT]).get(), 0, "no alert for a thing that waits");
    assert!(mm_core::metrics_global::BOT_INVITES_REFUSED.get() >= 2);
    let mut row = rig.stored(stream).await;
    for _ in 0..50 {
        if row.feed_started_event_id.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        row = rig.stored(stream).await;
    }
    assert!(row.state_event_id.is_some() && row.feed_started_event_id.is_some(), "{row:?}");
    rig.done().await;
}

/// What was changed while the announcement waited is in it.
#[tokio::test]
async fn a_late_announcement_says_what_is_true_by_then() {
    let rig = rig_or_skip!();
    let started = rig.start(json!({})).await;
    let path = format!("/streams/{}", started["stream_id"].as_str().unwrap());
    let edit = json!({ "title": "After" });
    let (status, body) = rig.s.call("PATCH", &path, Some(&rig.host), Some(edit)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    rig.s.homeserver.take_invites(1);
    assert!(until(|| rig.heard(STARTED)).await);
    assert_eq!(rig.marker(CURRENT)["title"], "After");
    rig.done().await;
}

/// Without the key nobody can watch an encrypted broadcast.
#[tokio::test]
async fn the_key_of_an_encrypted_broadcast_comes_with_the_late_announcement() {
    let rig = rig_or_skip!();
    let started = rig.start(json!({ "e2ee": true })).await;
    assert_eq!(rig.tries(), 0);
    rig.s.homeserver.take_invites(1);
    let keys = || rig.s.homeserver.state_puts("dev.matrixmedia.stream.e2ee_key");
    assert!(until(|| !keys().is_empty()).await);
    assert_eq!(keys()[0].body["key_b64"], started["e2ee"]["key_b64"]);
    assert_eq!(rig.marker(CURRENT)["e2ee_key_id"], started["e2ee"]["key_id"]);
    rig.done().await;
}

#[tokio::test]
async fn a_broadcast_that_ended_meanwhile_is_not_announced() {
    let rig = rig_or_skip!();
    let started = rig.start(json!({})).await;
    // It answers while the bot is still refused: the end does not wait for it.
    rig.end(started["stream_id"].as_str().unwrap()).await;
    assert_eq!(
        rig.s.state.metrics.stream_terminal_event_failures_total.get(),
        0,
        "nothing in the channel says live, so nothing is wrong there"
    );
    rig.s.homeserver.take_invites(10);
    past_the_next_try().await;
    assert_eq!(rig.channel_heard(), [""; 0]);
    rig.done().await;
}

/// After a restart of mm-core nobody knows any more that an announcement waited. What is stored
/// says that there was none.
#[tokio::test]
async fn the_end_of_a_broadcast_without_announcement_is_no_failure() {
    let rig = rig_or_skip!();
    let failures = &rig.s.state.metrics.stream_terminal_event_failures_total;
    let stream = rig.s.stream(rig.channel_row, &rig.host, None).await;
    let cfg = rig.s.state.config();
    let ctx = MarkerContext::from_state(&rig.s.state, &cfg);
    assert_eq!(finalize_stream_marker(&ctx, &stream, &rig.channel).await, None);
    assert_eq!((rig.tries(), failures.get()), (0, 0), "nothing to take back");

    // With an announcement the channel says live for ever: tried, and counted as failed.
    let id = StreamId(stream.id.clone());
    rig.s.db.set_stream_state_event_id(&id, "$start:hs").await.unwrap();
    assert_eq!(finalize_stream_marker(&ctx, &stream, &rig.channel).await, None);
    assert_eq!(failures.get(), 1);
    rig.done().await;
}

/// The host stops while the announcement is being sent. The channel must not say live for ever.
#[tokio::test]
async fn an_end_during_the_late_announcement_comes_after_it() {
    let rig = rig_or_skip!();
    let started = rig.start(json!({})).await;
    let stream = started["stream_id"].as_str().unwrap();
    let release = rig.s.homeserver.hold(&format!("{}/state/{LEGACY}", rig.channel));
    rig.s.homeserver.take_invites(10);
    assert!(until(|| rig.heard("com.matrixmedia.stream active")).await);
    let let_go = async {
        while rig.stored(stream).await.status == "active" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        release.send(true).unwrap();
    };
    tokio::join!(rig.end(stream), let_go);
    assert_eq!(
        rig.channel_heard(),
        ["com.matrixmedia.stream active", "dev.matrixmedia.stream active", STARTED,
            "com.matrixmedia.stream ended", "dev.matrixmedia.stream ended", ENDED]
    );
    rig.done().await;
}

#[tokio::test]
async fn into_a_public_channel_the_bot_goes_without_an_invitation() {
    let rig = rig_or_skip!();
    rig.s.homeserver.make_public(&rig.channel);
    let started = rig.start(json!({})).await;
    assert_ne!(started["state_event_id"], "", "announced at once");
    rig.done().await;
}

/// Whether a broadcast is an encoder's stands in the announcement only. mm-switch asks for its
/// end once.
#[tokio::test]
async fn an_encoders_broadcast_ends_also_before_it_was_announced() {
    let rig = rig_or_skip!();
    let key = ingest_db::generate_key();
    ingest_db::upsert_key(&rig.s.pool, &rig.host, &key, Some(&rig.channel)).await.unwrap();
    let encoder_starts = async || {
        let ask = json!({ "key": key.plaintext });
        let (status, body) = rig.s.internal_post("/ingest/resolve", TOKEN, ask).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        json!({ "stream_id": body["stream_id"] })
    };
    let stream = encoder_starts().await;
    let ended = rig.s.internal_post("/ingest/end", TOKEN, stream).await;
    assert_eq!(ended, (StatusCode::OK, json!({ "ended": true })));

    // One from an app does not end that way, announced or not.
    let app = rig.start(json!({})).await;
    let ask = json!({ "stream_id": app["stream_id"] });
    assert_eq!(rig.s.internal_post("/ingest/end", TOKEN, ask).await.0, StatusCode::FORBIDDEN);
    rig.end(app["stream_id"].as_str().unwrap()).await;

    encoder_starts().await;
    rig.s.homeserver.take_invites(1);
    assert!(until(|| rig.heard(STARTED)).await);
    assert_eq!(rig.marker(CURRENT)["source"], "whip");
    rig.done().await;
}

#[tokio::test]
async fn switching_matrixmedia_on_in_a_channel_says_when_to_try_again() {
    let rig = rig_or_skip!();
    let path = format!("/rooms/{}/enable-mm", urlencoding::encode(&rig.channel));
    let (status, body) = rig.s.call("POST", &path, Some(&rig.host), None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!((&body["error"], &body["retry_after_ms"]), (&json!("MM_RATE_LIMITED"), &json!(300)));
    rig.s.homeserver.take_invites(1);
    assert_eq!(rig.s.call("POST", &path, Some(&rig.host), None).await.0, StatusCode::OK);
    rig.done().await;
}
