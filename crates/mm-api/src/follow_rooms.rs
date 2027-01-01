//! Go-live follow rooms (Twitch parity #3, V065) — the Matrix path.
//!
//! One hidden, read-only personal Matrix room per (follower, creator)
//! pair. The user never sees the room: follow = the bot invites them in,
//! unfollow = the bot kicks them (leave), and the streamer (via the bot)
//! can remove or block a follower. Only the bot posts, reusing the
//! existing `feed.*` timeline events, so the newsfeed indexer and
//! `GET /feed` pick follow-room updates up with no client changes: the
//! app merges the rooms into one Following feed.
//!
//! Tiered delivery is a write-time decision: an update whose audience is
//! Tier k is posted only into the rooms of followers whose active
//! subscription tier for that creator is >= k (higher tiers include
//! lower-tier updates). Non-qualifying followers never receive the event
//! (and therefore no push) at all.
//!
//! Every homeserver touch here is best-effort: a failed room create or
//! post is logged and never fails a follow, a stream start, or a
//! recording finalisation. Fan-out runs on spawned tasks. They end with the server: followers
//! who were not told by then are not told later.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use mm_core::error::{ErrorCode, MMError};
use mm_core::types::StreamId;
use mm_db::Database;
use mm_matrix::client::HomeserverClient;
use mm_matrix::events;
use tokio::sync::{OwnedMutexGuard, Semaphore, SemaphorePermit};

use crate::state::SharedState;
use crate::stream_lifecycle::MarkerContext;

/// Room type stamped into `creation_content` for follow rooms. MM
/// clients hide rooms of this type; clients that do not support the
/// feature never get invited (follow is an MM-app API action).
pub const FOLLOW_ROOM_TYPE: &str = "dev.matrixmedia.follow";

/// Whether a follower at `follower_tier` qualifies for an update whose
/// audience starts at `min_tier` (0 = everyone). Higher tiers include
/// lower-tier updates.
pub fn tier_allows(follower_tier: i32, min_tier: i32) -> bool {
    follower_tier >= min_tier
}

/// The follower's highest active subscription tier level for a creator
/// (0 = no active subscription). Creator-scoped tiers count, and so do
/// platform-default tiers (`creator_user_id = None` on the tier).
pub(crate) async fn follower_tier_level(
    db: &dyn Database,
    follower_user_id: &str,
    creator_user_id: &str,
) -> Result<i32, MMError> {
    let subs = db.get_user_subscriptions(follower_user_id).await?;
    let mut level = 0;
    for sub in subs {
        if sub.creator_user_id != creator_user_id || sub.status != "active" {
            continue;
        }
        if let Some(tier) = db.get_tier(sub.tier_id).await?
            && tier.is_active
            && tier
                .creator_user_id
                .as_deref()
                .is_none_or(|c| c == creator_user_id)
        {
            level = level.max(tier.tier_level);
        }
    }
    Ok(level)
}

/// The createRoom body for a follow room, made by the bot. Everyone else needs PL 50 to
/// send, invite, kick or ban: followers are read-only. `users` is left out on purpose.
/// The homeserver's generated map gives the creator (the bot) 100 before room version 12.
/// From version 12 (MSC4289) the creator outranks every level and must not be listed:
/// Synapse answers 400 "Creator user ... must not appear in content.users", and an
/// override `users` key replaces the generated map whole.
/// History visibility comes from the streamer's preference: `shared`
/// (new followers can read past notices, the default) or `joined`.
fn follow_room_body(follower_user_id: &str, history_visible: bool) -> serde_json::Value {
    serde_json::json!({
        "visibility": "private",
        "preset": "private_chat",
        "name": "MatrixMedia updates",
        "creation_content": { "type": FOLLOW_ROOM_TYPE },
        "invite": [follower_user_id],
        "initial_state": [
            {
                "type": "m.room.guest_access",
                "state_key": "",
                "content": { "guest_access": "forbidden" }
            },
            {
                "type": "m.room.history_visibility",
                "state_key": "",
                "content": {
                    "history_visibility": if history_visible { "shared" } else { "joined" }
                }
            }
        ],
        "power_level_content_override": {
            "ban": 50,
            "kick": 50,
            "invite": 50,
            "redact": 50,
            "events_default": 50,
            "state_default": 50,
            "users_default": 0
        }
    })
}

/// How long one invite or message may take: many followers may be waiting behind it. A new room
/// has the longer limit of the HTTP client, because one that is given up may exist without
/// anybody knowing its id.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// Ensure the (follower, creator) follow room exists and the follower is
/// invited into it. Returns the room id. Blocked followers are refused —
/// this is also the follow-time block enforcement point.
///
/// The follow itself and the notices of a creator may get here at the same time and each make a
/// room. The one that is stored first counts for all of them, and the follower is taken out of
/// the other.
pub async fn ensure_follow_room(
    db: &dyn Database,
    hs: &HomeserverClient,
    follower_user_id: &str,
    creator_user_id: &str,
) -> Result<String, MMError> {
    if db.is_blocked_by(creator_user_id, follower_user_id).await? {
        return Err(MMError::api(ErrorCode::Forbidden, "blocked by creator"));
    }
    if let Some(room) = db
        .get_follow_room(follower_user_id, creator_user_id)
        .await?
    {
        // Re-invite (e.g. after a kick): an invite to an already-joined
        // user errors on the homeserver, which is fine to ignore here.
        let invite = hs.invite_user(&room.room_id, follower_user_id);
        let _ = tokio::time::timeout(ANSWER_WITHIN, invite).await;
        return Ok(room.room_id);
    }
    let history_visible = db
        .get_notify_history_visible(creator_user_id)
        .await
        .unwrap_or(true);
    let room_id = hs
        .create_room(&follow_room_body(follower_user_id, history_visible))
        .await?;
    let kept = db
        .keep_follow_room(follower_user_id, creator_user_id, &room_id)
        .await?
        .room_id;
    if kept != room_id {
        let kick = hs.kick_user(&room_id, follower_user_id, Some("another room is used"));
        let left = tokio::time::timeout(ANSWER_WITHIN, kick).await.is_ok_and(|kicked| kicked.is_ok());
        tracing::info!(follower = %follower_user_id, creator = %creator_user_id, room_id = %room_id, kept = %kept, left, "follow room made twice, the first one is kept");
    }
    Ok(kept)
}

/// How a membership teardown should leave the follower in the room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveMode {
    /// Follower left (unfollow) or the owner removed them: kick.
    Kick,
    /// Owner blocked them: ban (prevents rejoin until unbanned).
    Ban,
}

/// Tear down a follower's membership as the bot. The room and its
/// mapping are kept, so a later re-follow (or unblock + re-follow)
/// re-invites into the same room. Best-effort: membership may already
/// be gone (never invited, already left), which is not an error here.
pub async fn teardown_follow_membership(
    db: &dyn Database,
    hs: &HomeserverClient,
    follower_user_id: &str,
    creator_user_id: &str,
    mode: LeaveMode,
) {
    let room = match db.get_follow_room(follower_user_id, creator_user_id).await {
        Ok(Some(room)) => room,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(
                follower = %follower_user_id,
                creator = %creator_user_id,
                error = %e,
                "follow room lookup failed during membership teardown"
            );
            return;
        }
    };
    let result = match mode {
        LeaveMode::Kick => {
            hs.kick_user(&room.room_id, follower_user_id, Some("unfollowed"))
                .await
        }
        LeaveMode::Ban => {
            hs.ban_user(&room.room_id, follower_user_id, Some("blocked by creator"))
                .await
        }
    };
    if let Err(e) = result {
        tracing::warn!(
            follower = %follower_user_id,
            creator = %creator_user_id,
            room_id = %room.room_id,
            error = %e,
            "follow room membership teardown failed (continuing)"
        );
    }
}

/// One update to fan out. Borrows its content so callers keep owning the
/// payload they already built for the channel room.
enum FollowUpdate<'a> {
    GoLive(&'a events::FeedBroadcastStartedContent),
    NewVideo(&'a events::FeedRecordingAvailableContent),
}

/// Telling many followers takes minutes. After this many it is looked at again whether there
/// still is something to tell, and which tier it needs.
const LOOK_AGAIN_AFTER: usize = 25;

/// Post one update into every qualifying follower's room. Delivery is
/// filtered per follower: blocked users are not followers (follow-time
/// enforcement), and the tier gate is `follower_tier >= min_tier`.
async fn fan_out(
    state: &SharedState,
    creator_user_id: &str,
    mut min_tier: i32,
    update: &FollowUpdate<'_>,
) {
    let cfg = state.config();
    let ctx = &MarkerContext::from_state(state, &cfg);
    let followers = match ctx.db.get_creator_followers(creator_user_id).await {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(creator = %creator_user_id, error = %e, "follow fan-out: follower lookup failed");
            return;
        }
    };
    for (done, follow) in followers.into_iter().enumerate() {
        if done > 0 && done % LOOK_AGAIN_AFTER == 0 {
            match tier_now(state, update).await {
                Ok(Some(tier)) => min_tier = tier,
                Ok(None) => {
                    tracing::info!(creator = %creator_user_id, done, "follow fan-out: ended or withheld meanwhile, the rest is not told");
                    return;
                }
                Err(e) => {
                    tracing::warn!(creator = %creator_user_id, done, error = %e, "follow fan-out: lookup failed, the rest is not told");
                    return;
                }
            }
        }
        let follower = follow.user_id.as_str();
        let tier = match follower_tier_level(ctx.db, follower, creator_user_id).await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(follower = %follower, creator = %creator_user_id, error = %e, "follow fan-out: tier lookup failed, skipping");
                continue;
            }
        };
        if !tier_allows(tier, min_tier) {
            continue;
        }
        let room_id = match ensure_follow_room(ctx.db, ctx.hs_client, follower, creator_user_id)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(follower = %follower, creator = %creator_user_id, error = %e, "follow fan-out: room ensure failed, skipping");
                continue;
            }
        };
        let post = async {
            match update {
                FollowUpdate::GoLive(content) => {
                    crate::matrix_writes::emit_feed_broadcast_started(ctx, &room_id, content).await
                }
                FollowUpdate::NewVideo(content) => {
                    crate::matrix_writes::emit_feed_recording_available(ctx, &room_id, content)
                        .await
                }
            }
        };
        let posted = tokio::time::timeout(ANSWER_WITHIN, post)
            .await
            .unwrap_or_else(|_| Err(MMError::Homeserver("no answer in time".into())));
        if let Err(e) = posted {
            tracing::warn!(follower = %follower, creator = %creator_user_id, room_id = %room_id, error = %e, "follow fan-out: post failed");
        }
    }
}

/// The tier that nobody has.
const NOBODY: i32 = i32::MAX;

/// Without subscriptions everybody may watch, whatever tier is stored, so everybody is told. Not
/// of what is only for people whom the creator has let in: nobody may watch that then.
fn tier_without_subscriptions(only_let_in: bool) -> i32 {
    if only_let_in { NOBODY } else { 0 }
}

/// The tier a follower needs for a recording, as stored now; `None` when it was hidden or
/// deleted. Its own tier is the whole answer, it includes the stream's from the start.
async fn tier_of_video(state: &SharedState, recording_id: &str) -> Result<Option<i32>, MMError> {
    match state.db.get_recording(recording_id).await?.filter(|r| r.status == "ready") {
        None => Ok(None),
        Some(r) if state.entitlement_service.is_some() => Ok(Some(r.min_tier_level.unwrap_or(0))),
        Some(r) => {
            mm_db::monetization_db::only_let_in(&state.db_pool, &r.host_user_id, r.min_tier_level)
                .await
                .map(|closed| Some(tier_without_subscriptions(closed)))
        }
    }
}

/// The tier a follower needs for a stream, as stored now.
async fn tier_of_stream(state: &SharedState, stream_id: &str) -> Result<i32, MMError> {
    if state.entitlement_service.is_some() {
        return Ok(crate::client::tier_to_watch(state, stream_id).await?.unwrap_or(0));
    }
    let closed = mm_db::monetization_db::stream_only_let_in(&state.db_pool, stream_id).await?;
    Ok(tier_without_subscriptions(closed))
}

/// The tier a follower needs now for what `update` tells; `None` when the stream has ended, or
/// the recording was hidden or deleted.
async fn tier_now(state: &SharedState, update: &FollowUpdate<'_>) -> Result<Option<i32>, MMError> {
    match update {
        FollowUpdate::GoLive(content) => {
            let id = StreamId(content.stream_id.clone());
            let live = state.db.get_stream(&id).await?.is_some_and(|s| s.status == "active");
            if live { tier_of_stream(state, &id.0).await.map(Some) } else { Ok(None) }
        }
        FollowUpdate::NewVideo(content) => tier_of_video(state, &content.recording_id).await,
    }
}

/// Fan a go-live update out to those of the creator's followers who may watch the stream.
async fn notify_go_live(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    title: Option<&str>,
    min_tier: i32,
) {
    let content = events::build_feed_broadcast_started(
        &stream.id,
        &stream.host_user_id,
        title,
        stream.started_at.timestamp_millis(),
    );
    fan_out(
        state,
        &stream.host_user_id,
        min_tier,
        &FollowUpdate::GoLive(&content),
    )
    .await;
}

/// Spawn the go-live fan-out without blocking stream creation.
pub fn spawn_notify_go_live(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    title: Option<String>,
) {
    let state = state.clone();
    let stream = stream.clone();
    tokio::spawn(async move {
        let min_tier = match tier_of_stream(&state, &stream.id).await {
            Ok(tier) => tier,
            // Not "free": the title of a paid stream is for those who pay for it.
            Err(e) => {
                tracing::warn!(stream_id = %stream.id, error = %e, "follow fan-out: no go-live update, its tier is unknown");
                return;
            }
        };
        notify_go_live(&state, &stream, title.as_deref(), min_tier).await;
    });
}

/// Who may tell their followers now. The announcements of one creator come one after the other,
/// and only so many creators are served at the same time.
struct Turns {
    places: Semaphore,
    /// A lock for every creator who has announcements under way or waiting.
    creators: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl Turns {
    fn new(places: usize) -> Self {
        Self { places: Semaphore::new(places), creators: Mutex::default() }
    }

    /// Wait for the creator's own earlier announcements, and only then for a place, so that a
    /// creator with several of them takes no more than one.
    async fn wait(&self, creator_user_id: &str) -> (OwnedMutexGuard<()>, SemaphorePermit<'_>) {
        let own = self.lock_of(creator_user_id).lock_owned().await;
        (own, self.places.acquire().await.expect("the places are never closed"))
    }

    fn lock_of(&self, creator_user_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut creators = self.creators.lock().expect("nothing panics with this lock");
        creators.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = creators.get(creator_user_id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::default();
        creators.insert(creator_user_id.to_string(), Arc::downgrade(&lock));
        lock
    }
}

/// New recordings are announced for at most four creators at the same time.
static NEW_VIDEOS: LazyLock<Turns> = LazyLock::new(|| Turns::new(4));

/// Tell the followers of `creator_user_id` about recordings that are ready, without making the
/// end of the stream wait for it.
pub(crate) fn spawn_notify_new_videos(
    state: &SharedState,
    creator_user_id: &str,
    videos: Vec<events::FeedRecordingAvailableContent>,
) {
    if videos.is_empty() {
        return;
    }
    let state = state.clone();
    let creator = creator_user_id.to_string();
    tokio::spawn(async move {
        let _turn = NEW_VIDEOS.wait(&creator).await;
        for content in &videos {
            // Read now: it may have been hidden, deleted or put behind a tier while it waited.
            let min_tier = match tier_of_video(&state, &content.recording_id).await {
                Ok(Some(tier)) => tier,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!(recording_id = %content.recording_id, error = %e, "follow fan-out: recording lookup failed, skipping");
                    continue;
                }
            };
            fan_out(&state, &creator, min_tier, &FollowUpdate::NewVideo(content)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{Turns, follow_room_body, tier_allows};
    use serde_json::json;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn creators_take_turns() {
        let turns = Turns::new(2);
        let soon =
            async |who: &str| tokio::time::timeout(Duration::from_secs(1), turns.wait(who)).await;
        let first = soon("@a:x").await.expect("a free place");
        let mut second = std::pin::pin!(turns.wait("@a:x"));
        tokio::select! {
            _ = &mut second => panic!("two announcements of one creator at the same time"),
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        // The one that waits takes no place, so there is one for somebody else, and one only.
        let other = soon("@b:x").await.expect("the second place");
        assert!(soon("@c:x").await.is_err(), "both places are taken");
        drop(first);
        let second = second.await;
        assert!(soon("@c:x").await.is_err(), "both places are taken again");
        drop(other);
        assert!(soon("@c:x").await.is_ok());

        // Nobody is remembered who has nothing to announce.
        for n in 0..50 {
            drop(soon(&format!("@{n}:x")).await);
        }
        let known = turns.creators.lock().unwrap().len();
        assert!(known <= 2, "{known} creators are remembered");
        drop(second);
    }

    #[test]
    fn everyone_reaches_everyone() {
        assert!(tier_allows(0, 0));
        assert!(tier_allows(3, 0));
    }

    #[test]
    fn higher_tiers_include_lower_tier_updates() {
        assert!(tier_allows(3, 1));
        assert!(tier_allows(2, 2));
        assert!(!tier_allows(1, 2));
        assert!(!tier_allows(0, 1));
    }

    #[test]
    fn the_follow_room_body_leaves_users_to_the_homeserver() {
        let body = follow_room_body("@fan:x", true);
        let over = &body["power_level_content_override"];
        assert_eq!(
            *over,
            json!({
                "ban": 50, "kick": 50, "invite": 50, "redact": 50,
                "events_default": 50, "state_default": 50, "users_default": 0
            })
        );
        // The override's `users` would replace the homeserver's generated map, and from
        // room version 12 a listed creator is rejected.
        assert!(over.get("users").is_none());
        assert_eq!(body["invite"], json!(["@fan:x"]));
    }
}
