//! What followers are told in their own rooms: that a stream has started, to those who may
//! watch it, and that a recording is there, to those who may watch that one. The end of a
//! stream does not wait for it.
//! Through the real routes and a real Postgres (`just test-db`), with a stub homeserver and SFU.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::time::Duration;

use api_server::{ApiServer, user};
use axum::http::StatusCode;
use mm_db::Database;
use mm_db::models::Stream;
use mm_sfu::{
    CreateRoomRequest, ParticipantInfo, ParticipantPermissions, RoomStats, SfuAdapter, SfuError,
    SfuRoom, SfuToken,
};
use serde_json::json;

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

/// A creator with a channel and followers.
struct Rig {
    s: ApiServer,
    host: String,
    channel: String,
    channel_row: i64,
}

async fn rig(subscriptions: bool) -> Option<Rig> {
    let s = api_server::start_custom(
        |_| {},
        |state| {
            state.sfu = Box::new(StubSfu);
            if !subscriptions {
                state.entitlement_service = None;
            }
        },
    )
    .await?;
    let host = user("host");
    let (channel, channel_row) = s.room().await;
    s.joins(&host, &[channel.as_str()]);
    Some(Rig { s, host, channel, channel_row })
}

macro_rules! rig_or_skip {
    () => {
        rig_or_skip!(true)
    };
    ($subscriptions:expr) => {{
        let Some(rig) = rig($subscriptions).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig
    }};
}

impl Rig {
    /// A follower with a subscription of `level` (0: none). Returns the room they are told in.
    async fn follower(&self, level: i32) -> String {
        let who = user("follower");
        let room = format!("!follow-{}:hs", uuid::Uuid::new_v4().simple());
        self.s.db.follow_creator(&who, &self.host).await.expect("follow");
        self.s.db.upsert_follow_room(&who, &self.host, &room).await.expect("follow room");
        if level > 0 {
            self.s.subscribe(&who, &self.host, &self.channel, level).await;
        }
        room
    }

    /// Followers without a subscription, in the order in which they are told.
    async fn many_followers(&self, count: usize) -> Vec<String> {
        let mut rooms = Vec::new();
        for _ in 0..count {
            rooms.push(self.follower(0).await);
        }
        rooms
    }

    async fn stream(&self, tier: Option<i32>) -> Stream {
        self.s.stream(self.channel_row, &self.host, tier).await
    }

    async fn end(&self, stream: &Stream) {
        let path = format!("/streams/{}/end", stream.id);
        let ended = self.s.call("POST", &path, Some(&self.host), None);
        let (status, body) =
            tokio::time::timeout(Duration::from_secs(10), ended).await.expect("the end answers");
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// The messages of the kind `suffix` in `room`: the recording's or the stream's id.
    fn told(&self, room: &str, suffix: &str) -> Vec<String> {
        self.s
            .homeserver
            .recorded()
            .iter()
            .filter(|r| r.path.contains(room))
            .filter(|r| r.send_type().is_some_and(|t| t.ends_with(suffix)))
            .map(|r| {
                let id = r.body.get("recording_id").or(r.body.get("stream_id"));
                id.and_then(|id| id.as_str()).expect("an id").to_string()
            })
            .collect()
    }

    fn videos(&self, room: &str) -> Vec<String> {
        self.told(room, "feed.recording.available")
    }

    fn starts(&self, room: &str) -> Vec<String> {
        self.told(room, "feed.broadcast.started")
    }

    async fn hide(&self, recording_id: &str) {
        sqlx::query("UPDATE mm_recordings SET hidden = true, hidden_at = now() WHERE id = $1")
            .bind(recording_id)
            .execute(&self.s.pool)
            .await
            .expect("hide");
    }

    async fn set_tier(&self, recording_id: &str, level: i32) {
        sqlx::query("UPDATE mm_recordings SET min_tier_level = $2 WHERE id = $1")
            .bind(recording_id)
            .bind(level)
            .execute(&self.s.pool)
            .await
            .expect("set the tier");
    }

    async fn is_live_in_search(&self, stream: &Stream) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM mm_public_catalogue WHERE kind = 'live' AND resource_id = $1)",
        )
        .bind(&stream.id)
        .fetch_one(&self.s.pool)
        .await
        .expect("search")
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

/// Long enough for a message that must not come.
async fn a_moment() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

#[tokio::test]
async fn the_end_of_a_stream_does_not_wait_for_the_followers() {
    let rig = rig_or_skip!();
    let follower = rig.follower(0).await;
    let stream = rig.stream(None).await;
    let recording = rig.s.recording(&stream, None).await;
    let origin = rig.s.state.config().matrix.server_name.clone();
    let row = mm_db::catalog_db::live_entry_for_stream(&origin, &stream, &rig.channel, None);
    mm_db::catalog_db::upsert_entry(&rig.s.pool, &row.expect("a listed stream")).await.unwrap();

    let release = rig.s.homeserver.hold(&format!("{follower}/send"));
    rig.end(&stream).await;
    assert!(!rig.is_live_in_search(&stream).await, "search no longer shows it as live");
    assert_eq!(rig.videos(&rig.channel), [recording.id.clone()], "the channel knows already");

    assert!(until(|| rig.videos(&follower) == [recording.id.clone()]).await, "the follower too");
    release.send(true).unwrap();
}

/// Somebody follows while the followers are being told: both find no room of the follower yet,
/// and both make one. The follower is told in one room, and stays in no other.
#[tokio::test]
async fn a_follower_has_one_room_also_when_two_are_made_at_the_same_time() {
    let rig = rig_or_skip!();
    let who = user("follower");
    rig.s.db.follow_creator(&who, &rig.host).await.expect("follow");
    let stream = rig.stream(None).await;
    let recording = rig.s.recording(&stream, None).await;
    let sent = |what: &str| -> Vec<String> {
        let recorded = rig.s.homeserver.recorded();
        recorded.into_iter().filter(|r| r.path.ends_with(what)).map(|r| r.path).collect()
    };

    let release = rig.s.homeserver.hold("/createRoom");
    rig.end(&stream).await;
    assert!(until(|| sent("/createRoom").len() == 1).await, "to tell the follower");
    let follow = format!("/discover/follow/{}", urlencoding::encode(&rig.host));
    let (status, body) = rig.s.call("POST", &follow, Some(&who), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(until(|| sent("/createRoom").len() == 2).await, "for the follow");
    release.send(true).unwrap();

    assert!(until(|| rig.videos("").len() == 2).await, "told in the channel and to the follower");
    a_moment().await;
    assert_eq!(rig.videos("").len(), 2, "and not once more");
    let kept = rig.s.db.get_follow_room(&who, &rig.host).await.unwrap().expect("a room").room_id;
    assert_eq!(rig.videos(&kept), [recording.id.clone()], "the follower in the room that is kept");
    assert!(until(|| sent("/kick").len() == 1).await, "and taken out of one");
    assert!(!sent("/kick")[0].contains(&kept), "which is the other");
}

/// The recording's own tier decides. It is stored with the strictest one when it starts, and
/// the host may change it, so it can be above and below the stream's.
#[tokio::test]
async fn a_recording_is_announced_to_those_who_may_watch_it() {
    for (subscriptions, stream_tier, recording_tier, told) in [
        (true, None, Some(2), [false, false, true]),
        (true, Some(2), None, [true, true, true]),
        (true, Some(3), Some(1), [false, true, true]),
        // Without subscriptions nobody is asked for a tier.
        (false, Some(3), Some(2), [true, true, true]),
    ] {
        let rig = rig_or_skip!(subscriptions);
        let rooms = [rig.follower(0).await, rig.follower(1).await, rig.follower(2).await];
        let stream = rig.stream(stream_tier).await;
        let recording = rig.s.recording(&stream, recording_tier).await;
        rig.end(&stream).await;
        assert!(until(|| !rig.videos(&rooms[2]).is_empty()).await, "the one with the highest tier");
        a_moment().await;
        let got = rooms.each_ref().map(|room| rig.videos(room) == [recording.id.clone()]);
        assert_eq!(
            got, told,
            "subscriptions {subscriptions}, stream {stream_tier:?}, recording {recording_tier:?}"
        );
    }
}

/// Announcements of one creator come one after the other. What a moderator withheld in the
/// meantime, and what became a paid recording, is looked at again when its turn comes.
/// Without subscriptions everybody may watch what is for sale elsewhere, and nobody what is only
/// for people the creator let in. So nobody is told of it.
#[tokio::test]
async fn nobody_is_told_of_what_is_for_people_let_in_while_there_are_no_subscriptions() {
    let rig = rig_or_skip!(false);
    sqlx::query(
        "INSERT INTO mm_subscription_tiers (creator_user_id, tier_level, name, price_cents, needs_approval)
         VALUES ($1, 3, 'Family', 0, true)",
    )
    .bind(&rig.host)
    .execute(&rig.s.pool)
    .await
    .expect("a tier people are let into");
    let follower = rig.follower(0).await;
    let (family, gold) = (rig.stream(Some(3)).await, rig.stream(Some(2)).await);
    for stream in [&family, &gold] {
        mm_api::follow_rooms::spawn_notify_go_live(&rig.s.state, stream, Some("t".into()));
        rig.s.recording(stream, stream.min_tier_level).await;
        rig.end(stream).await;
    }
    assert!(until(|| !rig.videos(&follower).is_empty()).await);
    assert_eq!(rig.videos(&follower), [format!("{}_rec1", gold.id)]);
    assert!(!rig.starts(&follower).contains(&family.id));
}

#[tokio::test]
async fn two_ends_of_one_creator_are_announced_one_after_the_other() {
    let rig = rig_or_skip!();
    let follower = rig.follower(0).await;
    let first = rig.stream(None).await;
    let first_recording = rig.s.recording(&first, None).await;
    let release = rig.s.homeserver.hold(&format!("{follower}/send"));
    rig.end(&first).await;
    assert!(until(|| rig.videos(&follower).len() == 1).await, "the first one is told");

    let mut later = Vec::new();
    for _ in 0..3 {
        let stream = rig.stream(None).await;
        later.push(rig.s.recording(&stream, None).await);
        rig.end(&stream).await;
    }
    a_moment().await;
    assert_eq!(rig.videos(&follower).len(), 1, "the others wait");
    rig.hide(&later[0].id).await;
    rig.set_tier(&later[1].id, 1).await;

    release.send(true).unwrap();
    let expected = [first_recording.id.clone(), later[2].id.clone()];
    assert!(until(|| rig.videos(&follower).len() >= 2).await);
    a_moment().await;
    assert_eq!(rig.videos(&follower), expected);
}

#[tokio::test]
async fn a_recording_that_was_withheld_is_not_announced() {
    let rig = rig_or_skip!();
    let follower = rig.follower(0).await;
    let stream = rig.stream(None).await;
    let recording = rig.s.recording(&stream, None).await;
    rig.hide(&recording.id).await;
    rig.end(&stream).await;

    // An administrator's stop withholds what was still being made.
    let stopped = rig.stream(None).await;
    let open = rig.s.recording(&stopped, None).await;
    sqlx::query("UPDATE mm_recordings SET status = 'recording' WHERE id = $1")
        .bind(&open.id)
        .execute(&rig.s.pool)
        .await
        .unwrap();
    let (status, body) =
        rig.s.admin_delete(&format!("/streams/{}", stopped.id)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    a_moment().await;
    assert_eq!(rig.videos(&follower), [""; 0]);
    assert_eq!(rig.videos(&rig.channel), [""; 0]);
}

/// A creator's default tier is stored as a gate on the stream, not on the stream itself.
#[tokio::test]
async fn a_start_is_announced_to_those_who_may_watch() {
    // The creator's default, the tier in the request, a gate of its own in the request.
    for (subscriptions, default, body, told) in [
        (true, 0, json!({}), [true, true, true]),
        (true, 2, json!({}), [false, false, true]),
        (true, 2, json!({ "min_tier_level": 1 }), [false, false, true]),
        (true, 0, json!({ "min_tier_level": 2, "min_tier": 1 }), [false, false, true]),
        (true, 2, json!({ "min_tier": 0 }), [true, true, true]),
        // Without subscriptions everybody may watch, whatever the gate and the stream say.
        (false, 2, json!({}), [true, true, true]),
        (false, 0, json!({ "min_tier_level": 2 }), [true, true, true]),
    ] {
        let rig = rig_or_skip!(subscriptions);
        let rooms = [rig.follower(0).await, rig.follower(1).await, rig.follower(2).await];
        sqlx::query(
            "INSERT INTO mm_creator_defaults (creator_user_id, default_stream_min_tier) VALUES ($1, $2)",
        )
        .bind(&rig.host)
        .bind(default)
        .execute(&rig.s.pool)
        .await
        .unwrap();
        let mut request = json!({ "room_id": rig.channel, "media_type": "video", "title": "x" });
        request.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
        let (status, answer) =
            rig.s.call("POST", "/streams", Some(&rig.host), Some(request)).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        let stream = answer["stream_id"].as_str().unwrap().to_string();
        assert!(until(|| !rig.starts(&rooms[2]).is_empty()).await, "the one with the highest tier");
        a_moment().await;
        let got = rooms.each_ref().map(|room| rig.starts(room) == [stream.clone()]);
        assert_eq!(got, told, "subscriptions {subscriptions}, default {default}, {body}");
    }
}

/// Telling many followers takes minutes. The followers of all other creators do not wait for it.
#[tokio::test]
async fn one_creator_does_not_hold_up_the_others() {
    let mut rig = rig_or_skip!();
    let slow = rig.follower(0).await;
    let stream = rig.stream(None).await;
    rig.s.recording(&stream, None).await;
    let release = rig.s.homeserver.hold(&format!("{slow}/send"));
    rig.end(&stream).await;
    assert!(until(|| rig.videos(&slow).len() == 1).await, "the first creator is telling theirs");
    for n in 1..=12 {
        rig.host = user("host");
        let follower = rig.follower(0).await;
        let stream = rig.stream(None).await;
        rig.s.recording(&stream, None).await;
        rig.end(&stream).await;
        assert!(until(|| rig.videos(&follower).len() == 1).await, "another creator, number {n}");
    }
    release.send(true).unwrap();
}

/// The homeserver answers neither the invite nor the message for one follower. The next one is
/// told all the same, after ten seconds for each of the two.
#[tokio::test]
async fn a_call_without_an_answer_holds_up_the_next_followers_only_shortly() {
    let rig = rig_or_skip!();
    let (stuck, next) = (rig.follower(0).await, rig.follower(0).await);
    let stream = rig.stream(None).await;
    rig.s.recording(&stream, None).await;
    let _never = rig.s.homeserver.hold(&format!("{stuck}/"));
    rig.end(&stream).await;
    let invite = format!("{stuck}/invite");
    let invited = || rig.s.homeserver.recorded().iter().any(|r| r.path.ends_with(&invite));
    assert!(until(invited).await);
    ten_seconds_later().await;
    assert!(until(|| rig.videos(&stuck).len() == 1).await, "the message after the invite");
    ten_seconds_later().await;
    assert!(until(|| rig.videos(&next).len() == 1).await, "the next follower");
}

/// Moves the clock of this test forward.
async fn ten_seconds_later() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
}

/// Telling many followers takes minutes, and what they are told of can end, be withheld or get
/// a price meanwhile. It is looked at again after every 25 followers. The last one here has a
/// subscription.
#[tokio::test]
async fn the_rest_is_told_what_is_true_of_a_recording_by_then() {
    for (subscriptions, tier, change, told) in [
        (true, None, "", 27),
        (true, None, "deleted", 25),
        (true, None, "hidden", 25),
        (true, None, "a paid recording", 26),
        // The tier means nothing here, so it has not changed either.
        (false, Some(2), "", 27),
    ] {
        let rig = rig_or_skip!(subscriptions);
        let mut rooms = rig.many_followers(26).await;
        rooms.push(rig.follower(1).await);
        let stream = rig.stream(None).await;
        let recording = rig.s.recording(&stream, tier).await;
        let release = rig.s.homeserver.hold(&format!("{}/send", rooms[0]));
        rig.end(&stream).await;
        assert!(until(|| rig.videos(&rooms[0]).len() == 1).await, "the first one is told");
        match change {
            "deleted" => {
                let path = format!("/recordings/{}", recording.id);
                let (status, body) = rig.s.admin_delete(&path).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            "hidden" => rig.hide(&recording.id).await,
            "a paid recording" => rig.set_tier(&recording.id, 1).await,
            _ => {}
        }
        release.send(true).unwrap();
        let count = || rooms.iter().filter(|room| rig.videos(room).len() == 1).count();
        assert!(until(|| count() >= told).await, "{change}: only {} were told", count());
        a_moment().await;
        assert_eq!(count(), told, "{change}");
    }
}

#[tokio::test]
async fn the_rest_is_told_what_is_true_of_a_stream_by_then() {
    for (change, told) in [("", 27), ("ends", 25), ("gets a price", 26)] {
        let rig = rig_or_skip!();
        let mut rooms = rig.many_followers(26).await;
        rooms.push(rig.follower(1).await);
        let release = rig.s.homeserver.hold(&format!("{}/send", rooms[0]));
        let request = json!({ "room_id": rig.channel, "media_type": "video", "title": "x" });
        let (status, answer) =
            rig.s.call("POST", "/streams", Some(&rig.host), Some(request)).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        assert!(until(|| rig.starts(&rooms[0]).len() == 1).await, "the first one is told");
        let id = answer["stream_id"].as_str().unwrap();
        match change {
            "ends" => {
                let path = format!("/streams/{id}/end");
                let (status, body) = rig.s.call("POST", &path, Some(&rig.host), None).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            "gets a price" => {
                rig.s.db.create_content_gate("stream", id, &rig.host, 1, 120).await.expect("a gate");
            }
            _ => {}
        }
        release.send(true).unwrap();
        let count = || rooms.iter().filter(|room| rig.starts(room).len() == 1).count();
        assert!(until(|| count() >= told).await, "{change}: only {} were told", count());
        a_moment().await;
        assert_eq!(count(), told, "{change}");
    }
}
