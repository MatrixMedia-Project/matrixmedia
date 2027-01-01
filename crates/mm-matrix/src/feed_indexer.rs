//! Application-Service feed event indexer.
//!
//! For each `com.steegler.matrixmedia.feed.*` timeline event delivered by
//! the homeserver, we write one `mm_feed_items` row per LOCAL joined room
//! member. This is the read accelerator that powers `GET /feed`:
//! `/sync` continues to deliver realtime updates, but the database index
//! lets clients cold-load their feed in a single keyset query instead of
//! paginating Matrix timelines across every joined room.
//!
//! Dispatch rules:
//! - Only the four `FEED_EVENT_TYPES` event types are indexed.
//! - The room must have `mm_enabled = true` in `mm_room_config`
//!   (the per-room MatrixMedia toggle from V019).
//! - Rooms with > 1000 joined members are skipped — fan-out cost is too
//!   high for v1 and no current channels exceed it. Re-evaluate before
//!   shipping the first big channel.
//! - `m.room.redaction` targeting a previously-indexed event flips the
//!   row's `hidden` flag so the API filters it.
//!
//! Engagement counters (V024):
//! - `m.reaction` events with `rel_type = "m.annotation"` increment
//!   `reactions_count` on every fan-out row whose `event_id` matches the
//!   reaction target.
//! - A reaction to the START of a broadcast (the go-live state event, where
//!   the player sends its reactions) counts on the cards of that broadcast.
//! - `m.room.message` events with `rel_type = "m.thread"` increment
//!   `comments_count` on every fan-out row whose `event_id` matches the
//!   thread root.
//! - Both are mirrored to the `mm_feed_engagement_refs` lookup table
//!   (mapping reaction/reply event_id → target feed event_id) so a
//!   subsequent `m.room.redaction` of the reaction/reply can decrement
//!   the matching counter without rescanning the feed table. We picked a
//!   single shared table (kind discriminator) over two tables because the
//!   redaction handler is symmetric — one lookup, then dispatch by `kind`.
//!
//! Public catalogue: feed events never create catalogue rows. They carry no
//! privacy flags (discoverable, E2EE, the room's listing), so remote content
//! reaches search only through catalogue sync; a peer's `broadcast.ended`
//! still removes its live row.
//!
//! Membership and `mm_enabled` lookups are cached in-process so a single
//! `broadcast.started` against a 500-member room performs O(1) DB hits
//! plus the fan-out INSERTs instead of O(N) lookups.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use sqlx::PgPool;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use mm_core::event_namespace::{BUILTIN_READ_NAMESPACES, EventSuffix, is_builtin, match_event_type};
use mm_core::federation::{is_allow_listed, is_deny_listed};

use crate::events::{
    FEED_BROADCAST_ENDED_EVENT_TYPE, FEED_BROADCAST_STARTED_EVENT_TYPE, FEED_POST_EVENT_TYPE,
    FEED_RECORDING_AVAILABLE_EVENT_TYPE, LEGACY_FEED_BROADCAST_ENDED_EVENT_TYPE,
    LEGACY_FEED_BROADCAST_STARTED_EVENT_TYPE, LEGACY_FEED_POST_EVENT_TYPE,
    LEGACY_FEED_RECORDING_AVAILABLE_EVENT_TYPE,
};

/// The four feed suffixes the AS indexer recognises, under any read namespace.
pub const FEED_SUFFIXES: [EventSuffix; 4] = [
    EventSuffix::FeedBroadcastStarted,
    EventSuffix::FeedBroadcastEnded,
    EventSuffix::FeedRecordingAvailable,
    EventSuffix::FeedPost,
];

/// The feed event types under the two names every server reads (current and
/// legacy). `dev.matrixmedia.*` and `com.steegler.matrixmedia.*` both index.
pub const FEED_EVENT_TYPES: &[&str] = &[
    FEED_BROADCAST_STARTED_EVENT_TYPE,
    FEED_BROADCAST_ENDED_EVENT_TYPE,
    FEED_RECORDING_AVAILABLE_EVENT_TYPE,
    FEED_POST_EVENT_TYPE,
    LEGACY_FEED_BROADCAST_STARTED_EVENT_TYPE,
    LEGACY_FEED_BROADCAST_ENDED_EVENT_TYPE,
    LEGACY_FEED_RECORDING_AVAILABLE_EVENT_TYPE,
    LEGACY_FEED_POST_EVENT_TYPE,
];

/// Returns `true` when the event type is a feed event under one of the
/// built-in namespaces.
pub fn is_feed_event_type(event_type: &str) -> bool {
    is_feed_event_type_in(event_type, BUILTIN_READ_NAMESPACES)
}

/// [`is_feed_event_type`] over an explicit namespace list.
pub fn is_feed_event_type_in<I, S>(event_type: &str, namespaces: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    feed_suffix_in(event_type, namespaces).is_some()
}

/// The feed suffix of `event_type` and the namespace it came under.
fn feed_suffix_in<I, S>(event_type: &str, namespaces: I) -> Option<(EventSuffix, String)>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    match_event_type(event_type, namespaces).filter(|(suffix, _)| FEED_SUFFIXES.contains(suffix))
}

/// Member-count cap: skip indexing rooms with more joined members than
/// this. v1 scale guard — see file-level docs.
pub const MAX_FAN_OUT_MEMBERS: usize = 1000;

/// Resolves room joined-member MXIDs. Abstracted so unit tests can inject
/// a deterministic membership list without hitting Synapse.
#[async_trait]
pub trait MemberResolver: Send + Sync {
    /// Return the full list of joined-member MXIDs for `room_id`.
    async fn joined_members(&self, room_id: &str) -> Result<Vec<String>, mm_core::error::MMError>;

    /// The room's power levels and privileged creators, for the sender
    /// check. `Ok(None)` when unknown (the default, for resolvers that do
    /// not read room state).
    async fn room_power(
        &self,
        _room_id: &str,
    ) -> Result<Option<crate::client::RoomPower>, mm_core::error::MMError> {
        Ok(None)
    }
}

/// Sender check for server-written feed events (`matrix.feed_sender_check`,
/// ADR-0011 section 4 rule 5, brief section 3). "Authorised" means the sender
/// is the local bot or has at least the room's `state_default` power (a
/// room-v12 creator always has).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SenderCheck {
    /// No check.
    Off,
    /// Count and log an unauthorised sender; index the event anyway.
    Log,
    /// Drop events from an unauthorised sender.
    Enforce,
}

impl SenderCheck {
    /// From the setting value; anything unknown is the default, `log`.
    pub fn from_setting(v: &str) -> Self {
        match v {
            "off" => SenderCheck::Off,
            "enforce" => SenderCheck::Enforce,
            _ => SenderCheck::Log,
        }
    }
}

/// Whether `sender` has at least the room's `state_default` power. A room
/// v12 creator always has.
pub fn has_state_default_power(power: &crate::client::RoomPower, sender: &str) -> bool {
    power.level_of(sender) >= power.levels.state_default
}

/// Membership cache entry: cached members + the moment we cached them.
#[derive(Clone)]
struct MembersCacheEntry {
    members: Vec<String>,
    cached_at: Instant,
}

/// `mm_enabled` cache entry: cached flag + the moment we cached it.
#[derive(Clone)]
struct MmEnabledCacheEntry {
    enabled: bool,
    cached_at: Instant,
}

/// In-process caches and the wrapped resolver. Cloning is cheap because
/// the maps are `Arc<Mutex<...>>` and the resolver is an `Arc`.
#[derive(Clone)]
pub struct FeedIndexer {
    pool: PgPool,
    resolver: Arc<dyn MemberResolver>,
    /// MM server name — used to filter member MXIDs down to local users.
    local_server_name: String,
    /// Bot MXID — excluded from fan-out (the bot doesn't read its own feed).
    bot_user_id: String,
    members_cache: Arc<Mutex<HashMap<String, MembersCacheEntry>>>,
    mm_enabled_cache: Arc<Mutex<HashMap<String, MmEnabledCacheEntry>>>,
    members_ttl: Duration,
    mm_enabled_ttl: Duration,
    /// Namespaces read (built-in first). See [`Self::set_read_namespaces`].
    read_namespaces: Arc<Vec<String>>,
    /// Sender check for server-written feed events.
    sender_check: SenderCheck,
    /// Federation origin deny list for the catalogue mirror (F2).
    deny_list: Arc<Vec<String>>,
    /// Federation origin allow list for the catalogue mirror (F2);
    /// empty = allow all (subject to deny).
    allow_list: Arc<Vec<String>>,
}

impl FeedIndexer {
    /// Build an indexer wired to a Postgres pool and member resolver.
    pub fn new(
        pool: PgPool,
        resolver: Arc<dyn MemberResolver>,
        local_server_name: impl Into<String>,
        bot_user_id: impl Into<String>,
    ) -> Self {
        Self {
            pool,
            resolver,
            local_server_name: local_server_name.into(),
            bot_user_id: bot_user_id.into(),
            members_cache: Arc::new(Mutex::new(HashMap::new())),
            mm_enabled_cache: Arc::new(Mutex::new(HashMap::new())),
            members_ttl: Duration::from_secs(60),
            mm_enabled_ttl: Duration::from_secs(300),
            read_namespaces: Arc::new(
                BUILTIN_READ_NAMESPACES.iter().map(|s| s.to_string()).collect(),
            ),
            sender_check: SenderCheck::Log,
            deny_list: Arc::new(Vec::new()),
            allow_list: Arc::new(Vec::new()),
        }
    }

    /// Set the federation origin allow/deny lists for the catalogue
    /// mirror (F2). Deny always wins; a non-empty allow list means
    /// only those origins are mirrored.
    pub fn set_federation_lists(&mut self, allow: Vec<String>, deny: Vec<String>) {
        self.allow_list = Arc::new(allow);
        self.deny_list = Arc::new(deny);
    }

    /// Set the sender check mode (default [`SenderCheck::Log`]).
    pub fn set_sender_check(&mut self, mode: SenderCheck) {
        self.sender_check = mode;
    }

    /// Is `sender` allowed to send server-written feed events in `room_id`?
    /// `None` when the room's power levels or its create event could not be read.
    async fn sender_authorised(&self, room_id: &str, sender: &str) -> Option<bool> {
        if sender == self.bot_user_id {
            return Some(true);
        }
        match self.resolver.room_power(room_id).await {
            Ok(Some(p)) => Some(has_state_default_power(&p, sender)),
            _ => None,
        }
    }

    /// Read feed events under these namespaces too (the appservice handler
    /// passes the built-in list plus every namespace the server has written).
    /// Under a namespace that is not built in, a server-written type is
    /// indexed only when the bot sent it (ADR-0011 section 4, rule 5); a
    /// client-written type from any sender (brief 8.5).
    pub fn set_read_namespaces(&mut self, namespaces: Arc<Vec<String>>) {
        self.read_namespaces = namespaces;
    }

    /// Process one timeline event. Returns:
    /// - `Ok(true)`  — at least one row was inserted or updated.
    /// - `Ok(false)` — event was skipped (non-MM room, too large, etc).
    /// - `Err(...)`  — unrecoverable DB or homeserver error.
    pub async fn handle_event(
        &self,
        event: &serde_json::Value,
    ) -> Result<bool, mm_core::error::MMError> {
        let event_type = event
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or_default();

        // Redactions are handled regardless of mm_enabled — once an item is
        // indexed it must be hideable even if mm_enabled flipped off later.
        if event_type == "m.room.redaction" {
            return self.handle_redaction(event).await;
        }

        // Reactions targeting a known feed event bump reactions_count.
        if event_type == "m.reaction" {
            return self.handle_reaction(event).await;
        }

        // Threaded m.room.message replies bump comments_count.
        if event_type == "m.room.message" {
            if let Some((root, room)) = extract_thread_root(event) {
                return self.handle_thread_reply(event, &room, &root).await;
            }
            return Ok(false);
        }

        let Some((suffix, namespace)) = feed_suffix_in(event_type, self.read_namespaces.iter())
        else {
            return Ok(false);
        };
        // Rule 5: under a name that is not built in, a server-written type is
        // trusted only from the bot. Every non-built-in name on this list is
        // one this server writes or has written (the appservice handler builds
        // it from the setting and the history), and the announcement tells
        // clients to write `<namespace>.feed.post` there, so client-written
        // types under it are taken from any sender, as under the built-in
        // names (brief 8.5).
        if !is_builtin(&namespace) && suffix.server_written() {
            let sender = event.get("sender").and_then(|s| s.as_str()).unwrap_or_default();
            if sender != self.bot_user_id {
                debug!(event_type, sender, "server-written feed event under an announced namespace not from the bot; skipped");
                return Ok(false);
            }
        }

        let room_id = match event.get("room_id").and_then(|r| r.as_str()) {
            Some(r) => r.to_string(),
            None => {
                warn!("feed event missing room_id; skipping");
                return Ok(false);
            }
        };
        let event_id = match event.get("event_id").and_then(|e| e.as_str()) {
            Some(e) => e.to_string(),
            None => {
                warn!(room_id = %room_id, "feed event missing event_id; skipping");
                return Ok(false);
            }
        };
        let ts = event
            .get("origin_server_ts")
            .and_then(|v| v.as_i64())
            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
        let content = event
            .get("content")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let kind = feed_kind_for_suffix(suffix);

        // Sender check for the events only the server sends (not feed.post).
        if suffix.server_written() && self.sender_check != SenderCheck::Off {
            let sender = event.get("sender").and_then(|s| s.as_str()).unwrap_or_default();
            match self.sender_authorised(&room_id, sender).await {
                Some(true) => {}
                Some(false) => {
                    if self.sender_check == SenderCheck::Enforce {
                        mm_core::metrics_global::FEED_SENDER_CHECK
                            .with_label_values(&["dropped"])
                            .inc();
                        warn!(room_id = %room_id, event_type, sender,
                            "feed event from an unauthorised sender dropped");
                        return Ok(false);
                    }
                    mm_core::metrics_global::FEED_SENDER_CHECK
                        .with_label_values(&["logged"])
                        .inc();
                    warn!(room_id = %room_id, event_type, sender,
                        "feed event from an unauthorised sender (indexed: sender check in log mode)");
                }
                None => {
                    mm_core::metrics_global::FEED_SENDER_CHECK
                        .with_label_values(&["unchecked"])
                        .inc();
                    debug!(room_id = %room_id, event_type, sender,
                        "feed sender check: power levels unreadable; indexed");
                }
            }
        }

        // 1. mm_enabled gate (cached).
        if !self.mm_enabled(&room_id).await {
            debug!(
                room_id = %room_id,
                event_type,
                "feed event skipped: room mm_enabled=false"
            );
            return Ok(false);
        }

        // 2. Joined member list (cached).
        let members = self.joined_members_cached(&room_id).await?;

        // 3. Scale guard.
        if members.len() > MAX_FAN_OUT_MEMBERS {
            warn!(
                room_id = %room_id,
                member_count = members.len(),
                cap = MAX_FAN_OUT_MEMBERS,
                "feed event skipped: room exceeds fan-out cap"
            );
            return Ok(false);
        }

        // 4. Filter to local users; exclude the bot itself.
        let local_suffix = format!(":{}", self.local_server_name);
        let local_members: Vec<&String> = members
            .iter()
            .filter(|m| m.ends_with(&local_suffix) && **m != self.bot_user_id)
            .collect();

        // 5. Fan-out write — ONE statement per chunk, not one per member.
        //
        // This ran a sequential `await`ed INSERT per recipient: up to 1000 round-trips,
        // inside the appservice transaction handler that Synapse is blocked on. At ~1ms
        // each that is a second of held-open transaction for a single message in a single
        // busy room, and a transaction Synapse gives up on is a transaction it retries.
        //
        // Failure semantics are unchanged in the way that matters: the only per-row
        // failure the old loop actually tolerated was a duplicate, and
        // `ON CONFLICT DO NOTHING` still absorbs those. Anything else (dead pool, bad
        // schema) failed for every row anyway — it just failed 1000 times instead of once.
        let ids: Vec<Vec<u8>> = local_members
            .iter()
            .map(|m| mm_db::feed_db::make_item_id(m, &event_id))
            .collect();
        let user_ids: Vec<String> = local_members.iter().map(|m| (*m).clone()).collect();

        // Public catalogue mirror (V070, C2): a peer's `broadcast.ended`
        // removes its live row; nothing else writes. Best-effort like the fan-out.
        let sender = event
            .get("sender")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string();
        self.mirror_catalogue(suffix, &room_id, &content, &sender)
            .await;

        match mm_db::feed_db::insert_feed_items_batch(
            &self.pool,
            &ids,
            &user_ids,
            &room_id,
            &event_id,
            kind,
            ts,
            &self.local_server_name,
            &content,
        )
        .await
        {
            Ok(inserted) => Ok(inserted > 0),
            Err(e) => {
                warn!(
                    room_id = %room_id,
                    event_id = %event_id,
                    recipients = ids.len(),
                    error = %e,
                    "feed fan-out insert failed"
                );
                // Best-effort, as before: a failed fan-out must not fail the appservice
                // transaction, or Synapse will replay the whole batch.
                Ok(false)
            }
        }
    }

    /// Mirror one feed event into the public catalogue (V070, C2): only a peer's
    /// `broadcast.ended` acts, by tombstoning that peer's live row. Feed events
    /// carry no privacy flags (discoverable, E2EE, the room's listing), so they
    /// cannot be trusted to create rows: `broadcast.started` and
    /// `recording.available` write nothing, and remote content reaches search
    /// only through catalogue sync, where the origin decides (the cross-server
    /// goal will design feed ingestion). Our own events are skipped too: the
    /// local writers own local rows, and the stream-end path tombstones them.
    /// Origin is the host MXID's server; anything unparseable is skipped.
    /// Failures are logged only — the per-member fan-out above is the
    /// load-bearing write.
    async fn mirror_catalogue(
        &self,
        suffix: EventSuffix,
        room_id: &str,
        content: &serde_json::Value,
        sender: &str,
    ) {
        let host = content.get("host").and_then(|h| h.as_str()).unwrap_or_default();
        // The server is all that follows the first colon: it may have a port of its own.
        let Some(origin) = host.split_once(':').map(|(_, s)| s.to_string()) else {
            return;
        };
        if origin == self.local_server_name {
            debug!(
                room_id,
                "catalogue mirror skipped: local origin (local writers own these rows)"
            );
            return;
        }
        if suffix != EventSuffix::FeedBroadcastEnded {
            debug!(
                room_id,
                origin, "catalogue mirror: feed events create no rows"
            );
            return;
        }
        // Trust (F2): deny always wins; a non-empty allow list gates
        // everything else. For server-written events the announcer must
        // be from the origin server itself (its bot), never a third
        // party claiming someone else's stream.
        if is_deny_listed(&origin, &self.deny_list) {
            debug!(origin, "catalogue mirror skipped: origin deny-listed");
            return;
        }
        if !self.allow_list.is_empty() && !is_allow_listed(&origin, &self.allow_list) {
            debug!(origin, "catalogue mirror skipped: origin not allow-listed");
            return;
        }
        if suffix.server_written() {
            let sender_domain = sender.split_once(':').map(|(_, s)| s);
            if sender_domain != Some(origin.as_str()) && sender != self.bot_user_id {
                warn!(room_id, sender, origin, "catalogue mirror skipped: announcer is not the origin server");
                return;
            }
        }
        let Some(stream_id) = content.get("stream_id").and_then(|s| s.as_str()) else {
            return;
        };
        if let Err(e) = mm_db::catalog_db::tombstone(&self.pool, &origin, "live", stream_id).await {
            warn!(room_id, error = %e, "catalogue mirror failed");
        }
    }

    /// Set `hidden = TRUE` on every feed item that points at the target
    /// event_id of a redaction. Best-effort — we still report the write
    /// count for tests.
    ///
    /// Two-stage: first we check whether the redaction targets a tracked
    /// engagement ref (reaction or thread reply) and decrement the right
    /// counter; then we fall through to the legacy `mark_hidden_by_event`
    /// path so a redaction of the feed event itself still hides the row.
    async fn handle_redaction(
        &self,
        event: &serde_json::Value,
    ) -> Result<bool, mm_core::error::MMError> {
        let target = event
            .get("redacts")
            .and_then(|r| r.as_str())
            .or_else(|| {
                event
                    .get("content")
                    .and_then(|c| c.get("redacts"))
                    .and_then(|r| r.as_str())
            });
        let Some(target) = target else {
            return Ok(false);
        };

        // Stage 1: is the redaction target a tracked reaction or reply?
        let engagement = mm_db::feed_db::lookup_engagement_ref(&self.pool, target)
            .await
            .map_err(|e| mm_core::error::MMError::Database(e.to_string()))?;
        if let Some(eng) = engagement {
            match eng.kind.as_str() {
                "reaction" => {
                    let updated = mm_db::feed_db::decrement_reactions_count(
                        &self.pool,
                        &eng.room_id,
                        &eng.target_event_id,
                    )
                    .await
                    .map_err(|e| mm_core::error::MMError::Database(e.to_string()))?;
                    debug!(
                        target_event_id = %eng.target_event_id,
                        rows = updated,
                        "decremented reactions_count for redacted reaction"
                    );
                }
                mm_db::feed_db::STREAM_REACTION => {
                    let updated = mm_db::feed_db::uncount_stream_reaction(
                        &self.pool,
                        &eng.room_id,
                        &eng.target_event_id,
                    )
                    .await
                    .map_err(|e| mm_core::error::MMError::Database(e.to_string()))?;
                    debug!(
                        target_event_id = %eng.target_event_id,
                        rows = updated,
                        "decremented reactions_count for a redacted reaction to a broadcast"
                    );
                }
                "thread_reply" => {
                    let updated = mm_db::feed_db::decrement_comments_count(
                        &self.pool,
                        &eng.room_id,
                        &eng.target_event_id,
                    )
                    .await
                    .map_err(|e| mm_core::error::MMError::Database(e.to_string()))?;
                    debug!(
                        target_event_id = %eng.target_event_id,
                        rows = updated,
                        "decremented comments_count for redacted thread reply"
                    );
                }
                other => {
                    warn!(kind = other, "unknown engagement ref kind; ignoring");
                }
            }
            // Drop the ref so the row doesn't grow unboundedly.
            let _ = mm_db::feed_db::delete_engagement_ref(&self.pool, target).await;
            return Ok(true);
        }

        // Stage 2: legacy path — hide the feed item if the target IS a feed event.
        let updated = mm_db::feed_db::mark_hidden_by_event(&self.pool, target)
            .await
            .map_err(|e| mm_core::error::MMError::Database(e.to_string()))?;
        Ok(updated > 0)
    }

    /// Increment `reactions_count` on every fan-out row whose `event_id`
    /// matches the reaction target, or on the cards of the broadcast whose
    /// start it is. No-op (and no error) when the target is neither —
    /// reactions in non-MM rooms or against non-feed messages are common and
    /// silent.
    async fn handle_reaction(
        &self,
        event: &serde_json::Value,
    ) -> Result<bool, mm_core::error::MMError> {
        let content = match event.get("content") {
            Some(c) => c,
            None => return Ok(false),
        };
        let relates_to = match content.get("m.relates_to") {
            Some(r) => r,
            None => return Ok(false),
        };
        let rel_type = relates_to.get("rel_type").and_then(|v| v.as_str());
        if rel_type != Some("m.annotation") {
            return Ok(false);
        }
        let target_event_id = match relates_to.get("event_id").and_then(|v| v.as_str()) {
            Some(t) => t,
            None => return Ok(false),
        };
        let room_id = match event.get("room_id").and_then(|r| r.as_str()) {
            Some(r) => r,
            None => return Ok(false),
        };
        let reaction_event_id = match event.get("event_id").and_then(|e| e.as_str()) {
            Some(e) => e,
            None => return Ok(false),
        };

        let updated = mm_db::feed_db::increment_reactions_count(
            &self.pool, room_id, target_event_id,
        )
        .await
        .map_err(|e| mm_core::error::MMError::Database(e.to_string()))?;

        if updated == 0 {
            let on_broadcast = mm_db::feed_db::count_stream_reaction(
                &self.pool,
                room_id,
                reaction_event_id,
                target_event_id,
            )
            .await
            .map_err(|e| mm_core::error::MMError::Database(e.to_string()))?;
            debug!(
                target_event_id,
                room_id,
                rows = on_broadcast,
                "reaction targets no feed event; counted where it is the start of a broadcast"
            );
            return Ok(on_broadcast > 0);
        }

        // Persist a rev-lookup so a future redaction can decrement.
        mm_db::feed_db::insert_engagement_ref(
            &self.pool,
            reaction_event_id,
            target_event_id,
            room_id,
            "reaction",
        )
        .await
        .map_err(|e| mm_core::error::MMError::Database(e.to_string()))?;

        debug!(
            target_event_id,
            reaction_event_id,
            rows = updated,
            "incremented reactions_count"
        );
        Ok(true)
    }

    /// Increment `comments_count` for a threaded reply targeting a known
    /// feed event. Silent no-op when the thread root isn't a feed item.
    async fn handle_thread_reply(
        &self,
        event: &serde_json::Value,
        room_id: &str,
        root_event_id: &str,
    ) -> Result<bool, mm_core::error::MMError> {
        let reply_event_id = match event.get("event_id").and_then(|e| e.as_str()) {
            Some(e) => e,
            None => return Ok(false),
        };

        let updated = mm_db::feed_db::increment_comments_count(
            &self.pool, room_id, root_event_id,
        )
        .await
        .map_err(|e| mm_core::error::MMError::Database(e.to_string()))?;

        if updated == 0 {
            debug!(
                root_event_id,
                room_id, "thread reply targets unknown feed event; no-op"
            );
            return Ok(false);
        }

        mm_db::feed_db::insert_engagement_ref(
            &self.pool,
            reply_event_id,
            root_event_id,
            room_id,
            "thread_reply",
        )
        .await
        .map_err(|e| mm_core::error::MMError::Database(e.to_string()))?;

        debug!(
            root_event_id,
            reply_event_id,
            rows = updated,
            "incremented comments_count"
        );
        Ok(true)
    }

    /// Cached lookup of `mm_room_config.mm_enabled`. Defaults to `true`
    /// when no row exists (mirrors the column default in V019).
    async fn mm_enabled(&self, room_id: &str) -> bool {
        {
            let cache = self.mm_enabled_cache.lock().await;
            if let Some(entry) = cache.get(room_id)
                && entry.cached_at.elapsed() < self.mm_enabled_ttl
            {
                return entry.enabled;
            }
        }
        let enabled = sqlx::query_scalar::<_, bool>(
            "SELECT mm_enabled FROM mm_room_config WHERE matrix_room_id = $1",
        )
        .bind(room_id)
        .fetch_optional(&self.pool)
        .await
        .unwrap_or(None)
        .unwrap_or(true);
        let mut cache = self.mm_enabled_cache.lock().await;
        cache.insert(
            room_id.to_string(),
            MmEnabledCacheEntry {
                enabled,
                cached_at: Instant::now(),
            },
        );
        enabled
    }

    /// Cached lookup of joined-member MXIDs.
    async fn joined_members_cached(
        &self,
        room_id: &str,
    ) -> Result<Vec<String>, mm_core::error::MMError> {
        {
            let cache = self.members_cache.lock().await;
            if let Some(entry) = cache.get(room_id)
                && entry.cached_at.elapsed() < self.members_ttl
            {
                return Ok(entry.members.clone());
            }
        }
        let members = self.resolver.joined_members(room_id).await?;
        let mut cache = self.members_cache.lock().await;
        cache.insert(
            room_id.to_string(),
            MembersCacheEntry {
                members: members.clone(),
                cached_at: Instant::now(),
            },
        );
        Ok(members)
    }
}

/// Pull the `(thread_root_event_id, room_id)` pair out of an
/// `m.room.message` event iff `content."m.relates_to".rel_type == "m.thread"`.
/// Returns `None` for any other relation type or shape.
fn extract_thread_root(event: &serde_json::Value) -> Option<(String, String)> {
    let content = event.get("content")?;
    let relates_to = content.get("m.relates_to")?;
    let rel_type = relates_to.get("rel_type").and_then(|v| v.as_str())?;
    if rel_type != "m.thread" {
        return None;
    }
    let root = relates_to.get("event_id").and_then(|v| v.as_str())?;
    let room_id = event.get("room_id").and_then(|r| r.as_str())?;
    Some((root.to_string(), room_id.to_string()))
}

/// Map an event type (under a built-in namespace) to the short `kind` stored
/// in `mm_feed_items.kind`. Old and new names map to the same kind.
#[cfg(test)]
fn feed_kind_for_type(t: &str) -> &'static str {
    match feed_suffix_in(t, BUILTIN_READ_NAMESPACES) {
        Some((suffix, _)) => feed_kind_for_suffix(suffix),
        None => "unknown",
    }
}

/// The short kind for a feed suffix — the values `GET /feed` returns.
fn feed_kind_for_suffix(suffix: EventSuffix) -> &'static str {
    match suffix {
        EventSuffix::FeedBroadcastStarted => "broadcast.started",
        EventSuffix::FeedBroadcastEnded => "broadcast.ended",
        EventSuffix::FeedRecordingAvailable => "recording.available",
        EventSuffix::FeedPost => "post",
        _ => "unknown",
    }
}

/// Adapter that delegates to a [`crate::client::HomeserverClient`]. Used
/// in production wiring; tests use a deterministic resolver instead.
pub struct HomeserverMemberResolver {
    client: crate::client::HomeserverClient,
}

impl HomeserverMemberResolver {
    pub fn new(client: crate::client::HomeserverClient) -> Self {
        Self { client }
    }
}

#[async_trait]
impl MemberResolver for HomeserverMemberResolver {
    async fn joined_members(&self, room_id: &str) -> Result<Vec<String>, mm_core::error::MMError> {
        self.client.get_joined_members(room_id).await
    }

    async fn room_power(
        &self,
        room_id: &str,
    ) -> Result<Option<crate::client::RoomPower>, mm_core::error::MMError> {
        self.client.get_room_power(room_id).await.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;
    use tokio::sync::Mutex as TokioMutex;

    use mm_db::test_support::require_or_try_pool as try_pool;

    async fn ensure_migrations(pool: &PgPool) {
        static MIGRATIONS: OnceLock<TokioMutex<bool>> = OnceLock::new();
        let cell = MIGRATIONS.get_or_init(|| TokioMutex::new(false));
        let mut applied = cell.lock().await;
        if !*applied {
            mm_db::run_pg_migrations(pool)
                .await
                .expect("migrations should apply cleanly");
            *applied = true;
        }
    }

    async fn truncate(pool: &PgPool) {
        let _ = sqlx::query("DELETE FROM mm_feed_items").execute(pool).await;
        let _ = sqlx::query("DELETE FROM mm_room_config").execute(pool).await;
        let _ = sqlx::query("DELETE FROM mm_feed_engagement_refs")
            .execute(pool)
            .await;
    }

    fn appservice_lock() -> &'static TokioMutex<()> {
        static LOCK: OnceLock<TokioMutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| TokioMutex::new(()))
    }

    /// A trivial resolver that returns a canned member list.
    struct StaticResolver(Vec<String>);

    #[async_trait]
    impl MemberResolver for StaticResolver {
        async fn joined_members(
            &self,
            _room_id: &str,
        ) -> Result<Vec<String>, mm_core::error::MMError> {
            Ok(self.0.clone())
        }
    }

    async fn set_mm_enabled(pool: &PgPool, room_id: &str, enabled: bool) {
        sqlx::query(
            "INSERT INTO mm_room_config (matrix_room_id, mm_enabled, updated_by) \
             VALUES ($1, $2, $3) \
             ON CONFLICT (matrix_room_id) DO UPDATE SET mm_enabled = EXCLUDED.mm_enabled",
        )
        .bind(room_id)
        .bind(enabled)
        .bind("@admin:localhost")
        .execute(pool)
        .await
        .expect("upsert mm_room_config");
    }

    /// Legacy wire contract (ADR-0011 section 5): the four legacy feed names
    /// are indexed, and each maps to the short kind `GET /feed` returns. The
    /// apps in the stores read those kinds; they must never change.
    #[test]
    fn legacy_feed_names_are_indexed_under_the_frozen_short_kinds() {
        let pinned = [
            ("com.steegler.matrixmedia.feed.broadcast.started", "broadcast.started"),
            ("com.steegler.matrixmedia.feed.broadcast.ended", "broadcast.ended"),
            ("com.steegler.matrixmedia.feed.recording.available", "recording.available"),
            ("com.steegler.matrixmedia.feed.post", "post"),
        ];
        for (event_type, kind) in pinned {
            assert!(is_feed_event_type(event_type), "{event_type} must be indexed");
            assert_eq!(feed_kind_for_type(event_type), kind, "{event_type}");
        }
        assert!(!is_feed_event_type("com.steegler.matrixmedia.feed"));
        assert!(!is_feed_event_type("com.steegler.matrixmedia.feed.unknown"));
        assert!(!is_feed_event_type("m.room.message"));
    }

    /// ADR-0011: every feed name under every built-in namespace maps to the
    /// same kind; old and new names of one suffix index identically.
    #[test]
    fn every_builtin_name_of_a_feed_suffix_maps_to_one_kind() {
        for suffix in FEED_SUFFIXES {
            let kinds: Vec<&str> = BUILTIN_READ_NAMESPACES
                .iter()
                .map(|ns| feed_kind_for_type(&mm_core::event_namespace::event_type(ns, suffix)))
                .collect();
            assert!(kinds.iter().all(|k| *k == kinds[0] && *k != "unknown"), "{suffix:?}: {kinds:?}");
        }
        assert_eq!(feed_kind_for_type(FEED_POST_EVENT_TYPE), "post");
        assert_eq!(feed_kind_for_type(LEGACY_FEED_POST_EVENT_TYPE), "post");
        assert!(is_feed_event_type("dev.matrixmedia.feed.broadcast.started"));
        assert!(!is_feed_event_type("dev.matrixmedia.stream"), "not a feed type");
        assert!(!is_feed_event_type("org.example.feed.post"), "not on the list");
        assert!(is_feed_event_type_in("org.example.feed.post", ["org.example"]));
    }

    fn lazy_pool() -> PgPool {
        // Never connects: the paths under test return before touching the database.
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:9/unused")
            .expect("lazy pool")
    }

    fn indexer_reading(extra: &[&str]) -> FeedIndexer {
        let mut indexer = FeedIndexer::new(
            lazy_pool(),
            Arc::new(StaticResolver(Vec::new())),
            "localhost",
            "@mmbot:localhost",
        );
        let mut list: Vec<String> = BUILTIN_READ_NAMESPACES.iter().map(|s| s.to_string()).collect();
        list.extend(extra.iter().map(|s| s.to_string()));
        indexer.set_read_namespaces(Arc::new(list));
        indexer
    }

    /// Rule 5: under a namespace that is not built in, only the bot's
    /// server-written feed events count. Returns before any database access.
    #[tokio::test]
    async fn an_announced_namespace_is_honoured_only_from_the_bot() {
        let indexer = indexer_reading(&["org.example.media"]);
        let from = |sender: &str, t: &str| {
            serde_json::json!({
                "type": t, "room_id": "!r:localhost", "event_id": "$e", "sender": sender,
                "content": { "version": 1, "body": "x", "msgtype": "m.notice" }
            })
        };
        // A member posing as the bot under the announced name: skipped.
        let ev = from("@mallory:localhost", "org.example.media.feed.broadcast.started");
        assert!(!indexer.handle_event(&ev).await.unwrap());
        // A namespace not on the list at all: not a feed event.
        let ev = from("@mmbot:localhost", "org.other.feed.broadcast.started");
        assert!(!indexer.handle_event(&ev).await.unwrap());
    }

    /// Brief 8.5: a client-written `feed.post` under the server's own
    /// (announced) namespace is indexed from any sender. The resolver being
    /// asked for members shows the event got past the namespace rule; the
    /// database is never reachable here, so nothing is inserted.
    #[tokio::test]
    async fn a_client_post_under_the_servers_own_namespace_is_accepted_from_a_member() {
        struct Seen(std::sync::atomic::AtomicBool);
        #[async_trait]
        impl MemberResolver for Seen {
            async fn joined_members(&self, _: &str) -> Result<Vec<String>, mm_core::error::MMError> {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(Vec::new())
            }
        }
        let seen = Arc::new(Seen(std::sync::atomic::AtomicBool::new(false)));
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://unused@127.0.0.1:9/unused")
            .expect("lazy pool");
        let mut indexer = FeedIndexer::new(pool, seen.clone(), "localhost", "@mmbot:localhost");
        let mut list: Vec<String> = BUILTIN_READ_NAMESPACES.iter().map(|s| s.to_string()).collect();
        list.push("org.example.media".to_string());
        indexer.set_read_namespaces(Arc::new(list));
        let ev = serde_json::json!({
            "type": "org.example.media.feed.post", "room_id": "!r:localhost", "event_id": "$p",
            "sender": "@alice:localhost",
            "content": { "version": 1, "body": "x", "msgtype": "m.notice", "post_id": "p",
                         "author": "@alice:localhost", "text": "hi" }
        });
        let _ = indexer.handle_event(&ev).await;
        assert!(seen.0.load(std::sync::atomic::Ordering::SeqCst), "the post was taken past rule 5");
    }

    /// A resolver that answers power levels too.
    struct PowerResolver(crate::client::RoomPower);

    /// Build a `RoomPower` from raw power-levels content plus creators.
    fn power(v: serde_json::Value, creators: &[&str]) -> crate::client::RoomPower {
        crate::client::RoomPower {
            levels: serde_json::from_value(v).unwrap(),
            privileged_creators: creators.iter().map(|c| c.to_string()).collect(),
        }
    }

    #[async_trait]
    impl MemberResolver for PowerResolver {
        async fn joined_members(&self, _: &str) -> Result<Vec<String>, mm_core::error::MMError> {
            Ok(Vec::new())
        }
        async fn room_power(
            &self,
            _: &str,
        ) -> Result<Option<crate::client::RoomPower>, mm_core::error::MMError> {
            Ok(Some(self.0.clone()))
        }
    }

    #[test]
    fn state_default_power_is_the_authorisation_bar() {
        let pl = power(
            serde_json::json!({ "users": { "@mod:l": 50, "@member:l": 0 }, "state_default": 50 }),
            &[],
        );
        assert!(has_state_default_power(&pl, "@mod:l"));
        assert!(!has_state_default_power(&pl, "@member:l"));
        assert!(!has_state_default_power(&pl, "@stranger:l"));
        assert!(has_state_default_power(&power(serde_json::json!({ "users_default": 50 }), &[]), "@x:l"));
        assert_eq!(SenderCheck::from_setting("enforce"), SenderCheck::Enforce);
        assert_eq!(SenderCheck::from_setting("off"), SenderCheck::Off);
        assert_eq!(SenderCheck::from_setting("log"), SenderCheck::Log);
        assert_eq!(SenderCheck::from_setting("bogus"), SenderCheck::Log);
    }

    #[test]
    fn a_v12_creator_has_state_default_power() {
        let pl = power(
            serde_json::json!({ "users": { "@mmbot:l": 100 }, "state_default": 50 }),
            &["@owner:l"],
        );
        assert!(has_state_default_power(&pl, "@owner:l"));
        assert!(!has_state_default_power(&pl, "@member:l"));
    }

    #[tokio::test]
    async fn the_sender_check_authorises_a_v12_creator() {
        let indexer = FeedIndexer::new(
            lazy_pool(),
            Arc::new(PowerResolver(power(
                serde_json::json!({ "users": {} }),
                &["@owner:localhost"],
            ))),
            "localhost",
            "@mmbot:localhost",
        );
        assert_eq!(indexer.sender_authorised("!r:localhost", "@owner:localhost").await, Some(true));
        assert_eq!(
            indexer.sender_authorised("!r:localhost", "@member:localhost").await,
            Some(false)
        );
    }

    /// In enforce mode a server-written feed event from a plain member is
    /// dropped before any database access (lazy pool never connects).
    #[tokio::test]
    async fn enforce_drops_a_server_written_feed_event_from_an_unauthorised_sender() {
        let pl = power(
            serde_json::json!({ "users": { "@mmbot:localhost": 100 }, "state_default": 50 }),
            &[],
        );
        let mut indexer = FeedIndexer::new(
            lazy_pool(),
            Arc::new(PowerResolver(pl)),
            "localhost",
            "@mmbot:localhost",
        );
        indexer.set_sender_check(SenderCheck::Enforce);
        let before = mm_core::metrics_global::FEED_SENDER_CHECK.with_label_values(&["dropped"]).get();
        let mut ev = make_broadcast_started_event("!r:localhost", "$e1");
        ev["sender"] = serde_json::json!("@member:localhost");
        assert!(!indexer.handle_event(&ev).await.unwrap());
        let after = mm_core::metrics_global::FEED_SENDER_CHECK.with_label_values(&["dropped"]).get();
        assert!(after > before);
    }

    fn make_broadcast_started_event(room_id: &str, event_id: &str) -> serde_json::Value {
        make_feed_event(LEGACY_FEED_BROADCAST_STARTED_EVENT_TYPE, room_id, event_id)
    }

    fn make_feed_event(event_type: &str, room_id: &str, event_id: &str) -> serde_json::Value {
        serde_json::json!({
            "type": event_type,
            "room_id": room_id,
            "event_id": event_id,
            "sender": "@mmbot:localhost",
            "origin_server_ts": 1_700_000_000_000u64,
            "content": {
                "version": 1,
                "body": "live!",
                "msgtype": "m.notice",
                "stream_id": "stream-001",
                "host": "@alice:localhost",
                "started_at": 1_700_000_000_000i64,
            }
        })
    }

    #[tokio::test]
    async fn test_feed_event_dispatch_calls_insert_for_local_members() {
        let Some(pool) = try_pool().await else {
            eprintln!(
                "MM_DATABASE_URL not set — \
                 skipping test_feed_event_dispatch_calls_insert_for_local_members"
            );
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let room_id = "!feed-dispatch:localhost";
        set_mm_enabled(&pool, room_id, true).await;
        let members = vec![
            "@alice:localhost".to_string(),
            "@bob:localhost".to_string(),
            "@carol:remote-server.example".to_string(), // remote — filtered out
            "@mmbot:localhost".to_string(),             // bot itself — filtered out
        ];
        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(members)),
            "localhost",
            "@mmbot:localhost",
        );

        let event = make_broadcast_started_event(room_id, "$evt-dispatch-1");
        let inserted = indexer.handle_event(&event).await.expect("handle_event");
        assert!(inserted, "must report at least one insert");

        // Expect exactly 2 rows: alice + bob.
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM mm_feed_items WHERE room_id = $1")
                .bind(room_id)
                .fetch_one(&pool)
                .await
                .expect("count");
        assert_eq!(count.0, 2, "expected one row per LOCAL non-bot member");
    }

    /// ADR-0011 2.11: a new-name event is indexed, a legacy event is still
    /// indexed, both under the same kind, and redelivery indexes neither twice.
    #[tokio::test]
    async fn new_and_legacy_feed_names_both_index_once() {
        let Some(pool) = try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping new_and_legacy_feed_names_both_index_once");
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let room_id = "!feed-both-names:localhost";
        set_mm_enabled(&pool, room_id, true).await;
        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(vec!["@alice:localhost".to_string()])),
            "localhost",
            "@mmbot:localhost",
        );
        let new_name = make_feed_event(FEED_BROADCAST_STARTED_EVENT_TYPE, room_id, "$new-1");
        let legacy = make_feed_event(LEGACY_FEED_BROADCAST_STARTED_EVENT_TYPE, room_id, "$legacy-1");
        assert!(indexer.handle_event(&new_name).await.unwrap());
        assert!(indexer.handle_event(&legacy).await.unwrap());
        // Synapse redelivers a transaction: nothing new.
        indexer.handle_event(&new_name).await.unwrap();
        indexer.handle_event(&legacy).await.unwrap();

        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT event_id, kind FROM mm_feed_items WHERE room_id = $1 ORDER BY event_id",
        )
        .bind(room_id)
        .fetch_all(&pool)
        .await
        .expect("rows");
        assert_eq!(
            rows,
            vec![
                ("$legacy-1".to_string(), "broadcast.started".to_string()),
                ("$new-1".to_string(), "broadcast.started".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn test_fan_out_crosses_the_insert_chunk_boundary() {
        let Some(pool) = try_pool().await else {
            eprintln!(
                "MM_DATABASE_URL not set — skipping test_fan_out_crosses_the_insert_chunk_boundary"
            );
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        // 600 recipients spans two chunks (FEED_INSERT_CHUNK = 500). A batched insert that
        // silently dropped the tail — or double-counted the overlap — would show up here
        // and nowhere else, since every other fan-out test fits in a single chunk.
        let room_id = "!feed-chunked:localhost";
        set_mm_enabled(&pool, room_id, true).await;

        const RECIPIENTS: usize = 600;
        assert!(
            RECIPIENTS > mm_db::feed_db::FEED_INSERT_CHUNK,
            "the test is pointless unless it actually crosses a chunk boundary"
        );
        let members: Vec<String> = (0..RECIPIENTS)
            .map(|i| format!("@user{i}:localhost"))
            .collect();

        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(members)),
            "localhost",
            "@mmbot:localhost",
        );

        let event = make_broadcast_started_event(room_id, "$evt-chunked-1");
        assert!(
            indexer.handle_event(&event).await.expect("handle_event"),
            "must report an insert"
        );

        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM mm_feed_items WHERE room_id = $1")
                .bind(room_id)
                .fetch_one(&pool)
                .await
                .expect("count");
        assert_eq!(
            count.0, RECIPIENTS as i64,
            "every recipient across both chunks must get exactly one row"
        );

        // Replaying the same event must be a no-op: ON CONFLICT DO NOTHING is what makes
        // the fan-out safe against Synapse retrying an appservice transaction.
        indexer.handle_event(&event).await.expect("replay");
        let after: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM mm_feed_items WHERE room_id = $1")
                .bind(room_id)
                .fetch_one(&pool)
                .await
                .expect("count after replay");
        assert_eq!(
            after.0, RECIPIENTS as i64,
            "a replayed appservice transaction must not duplicate feed rows"
        );
    }

    #[tokio::test]
    async fn test_redaction_sets_hidden() {
        let Some(pool) = try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping test_redaction_sets_hidden");
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let room_id = "!feed-redact:localhost";
        set_mm_enabled(&pool, room_id, true).await;
        let members = vec!["@alice:localhost".to_string()];
        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(members)),
            "localhost",
            "@mmbot:localhost",
        );

        let target_event_id = "$evt-redact-target";
        let evt = make_broadcast_started_event(room_id, target_event_id);
        indexer.handle_event(&evt).await.expect("insert");

        // Redaction targeting the feed event id.
        let redaction = serde_json::json!({
            "type": "m.room.redaction",
            "room_id": room_id,
            "event_id": "$evt-redact-self",
            "sender": "@alice:localhost",
            "redacts": target_event_id,
            "content": {}
        });
        let updated = indexer
            .handle_event(&redaction)
            .await
            .expect("redaction handle_event");
        assert!(updated, "redaction should report at least one row updated");

        let hidden: (bool,) =
            sqlx::query_as("SELECT hidden FROM mm_feed_items WHERE event_id = $1")
                .bind(target_event_id)
                .fetch_one(&pool)
                .await
                .expect("select hidden");
        assert!(hidden.0, "redacted row must be hidden");
    }

    #[tokio::test]
    async fn test_non_mm_room_skipped() {
        let Some(pool) = try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping test_non_mm_room_skipped");
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let room_id = "!feed-disabled:localhost";
        set_mm_enabled(&pool, room_id, false).await;
        let members = vec!["@alice:localhost".to_string(), "@bob:localhost".to_string()];
        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(members)),
            "localhost",
            "@mmbot:localhost",
        );

        let evt = make_broadcast_started_event(room_id, "$evt-disabled-1");
        let inserted = indexer.handle_event(&evt).await.expect("handle_event");
        assert!(!inserted, "no rows must be inserted for mm_enabled=false");

        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM mm_feed_items WHERE room_id = $1")
                .bind(room_id)
                .fetch_one(&pool)
                .await
                .expect("count");
        assert_eq!(count.0, 0);
    }

    #[tokio::test]
    async fn test_high_membership_room_skipped() {
        let Some(pool) = try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping test_high_membership_room_skipped");
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let room_id = "!feed-huge:localhost";
        set_mm_enabled(&pool, room_id, true).await;
        // 1001 members exceeds MAX_FAN_OUT_MEMBERS (1000) → skip + warn.
        let members: Vec<String> = (0..(MAX_FAN_OUT_MEMBERS + 1))
            .map(|i| format!("@user{i}:localhost"))
            .collect();
        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(members)),
            "localhost",
            "@mmbot:localhost",
        );

        let evt = make_broadcast_started_event(room_id, "$evt-huge-1");
        let inserted = indexer.handle_event(&evt).await.expect("handle_event");
        assert!(!inserted, "no rows must be inserted past the fan-out cap");

        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM mm_feed_items WHERE room_id = $1")
                .bind(room_id)
                .fetch_one(&pool)
                .await
                .expect("count");
        assert_eq!(count.0, 0);
    }

    // ---------------------------------------------------------------
    // V024 — engagement counter tests (reactions + thread replies).
    // ---------------------------------------------------------------

    fn make_reaction_event(
        room_id: &str,
        reaction_event_id: &str,
        target_event_id: &str,
        key: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "type": "m.reaction",
            "room_id": room_id,
            "event_id": reaction_event_id,
            "sender": "@alice:localhost",
            "content": {
                "m.relates_to": {
                    "rel_type": "m.annotation",
                    "event_id": target_event_id,
                    "key": key
                }
            }
        })
    }

    fn make_thread_reply_event(
        room_id: &str,
        reply_event_id: &str,
        root_event_id: &str,
        body: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "type": "m.room.message",
            "room_id": room_id,
            "event_id": reply_event_id,
            "sender": "@alice:localhost",
            "content": {
                "msgtype": "m.text",
                "body": body,
                "m.relates_to": {
                    "rel_type": "m.thread",
                    "event_id": root_event_id
                }
            }
        })
    }

    fn make_redaction_event(
        room_id: &str,
        redaction_event_id: &str,
        target_event_id: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "type": "m.room.redaction",
            "room_id": room_id,
            "event_id": redaction_event_id,
            "sender": "@alice:localhost",
            "redacts": target_event_id,
            "content": {}
        })
    }

    async fn seed_feed_event(pool: &PgPool, room_id: &str, members: Vec<String>, event_id: &str) {
        set_mm_enabled(pool, room_id, true).await;
        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(members)),
            "localhost",
            "@mmbot:localhost",
        );
        let evt = make_broadcast_started_event(room_id, event_id);
        indexer.handle_event(&evt).await.expect("seed insert");
    }

    /// The player sends its reactions to the go-live state event.
    #[tokio::test]
    async fn a_reaction_from_the_player_counts_on_the_card_and_is_taken_back() {
        use mm_db::Database;
        let Some(pool) = try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping a_reaction_from_the_player_counts_on_the_card_and_is_taken_back");
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let tag = uuid::Uuid::new_v4().simple().to_string();
        let room_id = format!("!player-{tag}:localhost");
        let db = mm_db::PgDatabase::from_pool(pool.clone());
        let room = db
            .get_or_create_room(&mm_core::types::RoomId(room_id.clone()))
            .await
            .expect("room");
        let host = mm_core::types::UserId("@alice:localhost".to_string());
        let stream = db
            .create_stream(room.id, &host, Some("live"), "video", None, None, "core")
            .await
            .expect("stream");
        let start = format!("$start-{tag}");
        db.set_stream_state_event_id(&mm_core::types::StreamId(stream.id.clone()), &start).await.expect("start id");

        set_mm_enabled(&pool, &room_id, true).await;
        let members = vec!["@alice:localhost".to_string(), "@bob:localhost".to_string()];
        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(members)),
            "localhost",
            "@mmbot:localhost",
        );
        let card = format!("$card-{tag}");
        let mut event = make_broadcast_started_event(&room_id, &card);
        event["content"]["stream_id"] = serde_json::json!(stream.id);
        assert!(indexer.handle_event(&event).await.expect("card"));

        let counts = || async {
            sqlx::query_scalar::<_, i32>("SELECT reactions_count FROM mm_feed_items WHERE event_id = $1 ORDER BY user_id")
                .bind(&card)
                .fetch_all(&pool)
                .await
                .expect("counts")
        };
        let (on_player, on_card) = (format!("$r1-{tag}"), format!("$r2-{tag}"));
        let from_player = make_reaction_event(&room_id, &on_player, &start, "🔥");
        assert!(indexer.handle_event(&from_player).await.expect("reaction"));
        assert!(!indexer.handle_event(&from_player).await.expect("delivered twice"));
        assert_eq!(counts().await, [1, 1]);
        // Beside it one on the card itself, as before.
        let from_feed = make_reaction_event(&room_id, &on_card, &card, "❤️");
        assert!(indexer.handle_event(&from_feed).await.expect("reaction"));
        assert_eq!(counts().await, [2, 2]);

        let taken_back = make_redaction_event(&room_id, &format!("$x-{tag}"), &on_player);
        assert!(indexer.handle_event(&taken_back).await.expect("redaction"));
        assert_eq!(counts().await, [1, 1]);
        // It is known no more, so nothing is taken twice.
        assert!(!indexer.handle_event(&taken_back).await.expect("redaction again"));
        assert_eq!(counts().await, [1, 1]);
    }

    #[tokio::test]
    async fn test_reaction_event_increments_target_counter() {
        let Some(pool) = try_pool().await else {
            eprintln!(
                "MM_DATABASE_URL not set — skipping test_reaction_event_increments_target_counter"
            );
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let room_id = "!feed-react:localhost";
        let target_event_id = "$evt-react-target";
        seed_feed_event(
            &pool,
            room_id,
            vec!["@alice:localhost".to_string(), "@bob:localhost".to_string()],
            target_event_id,
        )
        .await;

        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(vec!["@alice:localhost".to_string()])),
            "localhost",
            "@mmbot:localhost",
        );
        let reaction =
            make_reaction_event(room_id, "$evt-react-1", target_event_id, "\u{2764}\u{fe0f}");
        let bumped = indexer
            .handle_event(&reaction)
            .await
            .expect("handle reaction");
        assert!(bumped, "reaction should report at least one row updated");

        // Both per-user rows for the same target_event_id share the count.
        let counts: Vec<(i32,)> = sqlx::query_as(
            "SELECT reactions_count FROM mm_feed_items WHERE event_id = $1 ORDER BY user_id",
        )
        .bind(target_event_id)
        .fetch_all(&pool)
        .await
        .expect("read counts");
        assert_eq!(counts.len(), 2, "two fan-out rows expected");
        for (c,) in &counts {
            assert_eq!(*c, 1, "every fan-out row should show 1");
        }
    }

    #[tokio::test]
    async fn test_reaction_to_unknown_event_is_noop() {
        let Some(pool) = try_pool().await else {
            eprintln!(
                "MM_DATABASE_URL not set — skipping test_reaction_to_unknown_event_is_noop"
            );
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let room_id = "!feed-react-noop:localhost";
        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(vec!["@alice:localhost".to_string()])),
            "localhost",
            "@mmbot:localhost",
        );
        // No seed — the target event is unknown.
        let reaction = make_reaction_event(room_id, "$evt-react-noop", "$ghost", "\u{1f525}");
        let bumped = indexer
            .handle_event(&reaction)
            .await
            .expect("handle reaction");
        assert!(!bumped, "reaction to unknown event should report no update");

        // And no engagement ref should have been written.
        let refs: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM mm_feed_engagement_refs WHERE event_id = $1")
                .bind("$evt-react-noop")
                .fetch_one(&pool)
                .await
                .expect("count refs");
        assert_eq!(refs.0, 0);
    }

    #[tokio::test]
    async fn test_redaction_of_known_reaction_decrements() {
        let Some(pool) = try_pool().await else {
            eprintln!(
                "MM_DATABASE_URL not set — skipping test_redaction_of_known_reaction_decrements"
            );
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let room_id = "!feed-react-redact:localhost";
        let target_event_id = "$evt-react-redact-target";
        seed_feed_event(
            &pool,
            room_id,
            vec!["@alice:localhost".to_string()],
            target_event_id,
        )
        .await;
        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(vec!["@alice:localhost".to_string()])),
            "localhost",
            "@mmbot:localhost",
        );

        let reaction_event_id = "$evt-react-redact-r";
        let reaction = make_reaction_event(
            room_id,
            reaction_event_id,
            target_event_id,
            "\u{2764}\u{fe0f}",
        );
        indexer.handle_event(&reaction).await.expect("react");

        // Redact the reaction itself.
        let redaction = make_redaction_event(room_id, "$evt-redact-r", reaction_event_id);
        let processed = indexer
            .handle_event(&redaction)
            .await
            .expect("handle redaction");
        assert!(processed, "redaction of tracked reaction should be processed");

        let count: (i32,) = sqlx::query_as(
            "SELECT reactions_count FROM mm_feed_items WHERE event_id = $1",
        )
        .bind(target_event_id)
        .fetch_one(&pool)
        .await
        .expect("read count");
        assert_eq!(count.0, 0, "decrement should land");

        // And the ref should have been GC'd.
        let refs: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM mm_feed_engagement_refs WHERE event_id = $1")
                .bind(reaction_event_id)
                .fetch_one(&pool)
                .await
                .expect("count refs");
        assert_eq!(refs.0, 0, "ref must be deleted after decrement");
    }

    #[tokio::test]
    async fn test_thread_reply_increments_comments_counter() {
        let Some(pool) = try_pool().await else {
            eprintln!(
                "MM_DATABASE_URL not set — skipping test_thread_reply_increments_comments_counter"
            );
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let room_id = "!feed-thread:localhost";
        let root_event_id = "$evt-thread-root";
        seed_feed_event(
            &pool,
            room_id,
            vec!["@alice:localhost".to_string(), "@bob:localhost".to_string()],
            root_event_id,
        )
        .await;

        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(vec!["@alice:localhost".to_string()])),
            "localhost",
            "@mmbot:localhost",
        );
        let reply = make_thread_reply_event(room_id, "$evt-thread-reply", root_event_id, "great!");
        let bumped = indexer.handle_event(&reply).await.expect("handle thread");
        assert!(bumped, "thread reply should report at least one row updated");

        let counts: Vec<(i32,)> = sqlx::query_as(
            "SELECT comments_count FROM mm_feed_items WHERE event_id = $1 ORDER BY user_id",
        )
        .bind(root_event_id)
        .fetch_all(&pool)
        .await
        .expect("read counts");
        assert_eq!(counts.len(), 2);
        for (c,) in &counts {
            assert_eq!(*c, 1);
        }
    }

    #[tokio::test]
    async fn test_non_thread_message_is_noop() {
        let Some(pool) = try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping test_non_thread_message_is_noop");
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let room_id = "!feed-thread-noop:localhost";
        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(vec!["@alice:localhost".to_string()])),
            "localhost",
            "@mmbot:localhost",
        );
        // A regular m.room.message with NO relates_to → not a thread reply.
        let msg = serde_json::json!({
            "type": "m.room.message",
            "room_id": room_id,
            "event_id": "$evt-plain-msg",
            "sender": "@alice:localhost",
            "content": {"msgtype": "m.text", "body": "hi"}
        });
        let bumped = indexer.handle_event(&msg).await.expect("handle msg");
        assert!(!bumped, "plain m.room.message must not bump counters");

        // m.replace is also not a thread reply.
        let edit = serde_json::json!({
            "type": "m.room.message",
            "room_id": room_id,
            "event_id": "$evt-edit-msg",
            "sender": "@alice:localhost",
            "content": {
                "msgtype": "m.text",
                "body": "edited",
                "m.relates_to": {"rel_type": "m.replace", "event_id": "$evt-other"}
            }
        });
        let bumped = indexer.handle_event(&edit).await.expect("handle edit");
        assert!(!bumped, "m.replace must not bump counters");
    }

    #[tokio::test]
    async fn test_redaction_of_thread_reply_decrements() {
        let Some(pool) = try_pool().await else {
            eprintln!(
                "MM_DATABASE_URL not set — skipping test_redaction_of_thread_reply_decrements"
            );
            return;
        };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;

        let room_id = "!feed-thread-redact:localhost";
        let root_event_id = "$evt-thread-redact-root";
        seed_feed_event(
            &pool,
            room_id,
            vec!["@alice:localhost".to_string()],
            root_event_id,
        )
        .await;
        let indexer = FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(vec!["@alice:localhost".to_string()])),
            "localhost",
            "@mmbot:localhost",
        );

        let reply_event_id = "$evt-thread-redact-reply";
        let reply = make_thread_reply_event(room_id, reply_event_id, root_event_id, "drop me");
        indexer.handle_event(&reply).await.expect("reply");

        let redaction = make_redaction_event(room_id, "$evt-redact-thr", reply_event_id);
        let processed = indexer
            .handle_event(&redaction)
            .await
            .expect("handle redaction");
        assert!(processed, "redaction of tracked thread reply should be processed");

        let count: (i32,) =
            sqlx::query_as("SELECT comments_count FROM mm_feed_items WHERE event_id = $1")
                .bind(root_event_id)
                .fetch_one(&pool)
                .await
                .expect("read count");
        assert_eq!(count.0, 0);
    }

    // ---- public catalogue mirror ----------------------------------------

    /// `broadcast.started` (or `.ended`) for `@alice:<origin>`, sent by `origin`'s bot.
    fn broadcast_from(
        event_type: &str,
        origin: &str,
        room_id: &str,
        event_id: &str,
        stream_id: &str,
        title: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "type": event_type,
            "room_id": room_id,
            "event_id": event_id,
            "sender": format!("@mmbot:{origin}"),
            "origin_server_ts": 1_700_000_000_000u64,
            "content": {
                "version": 1,
                "body": "live!",
                "msgtype": "m.notice",
                "stream_id": stream_id,
                "host": format!("@alice:{origin}"),
                "title": title,
                "started_at": 1_700_000_000_000i64,
            }
        })
    }

    fn mirror_indexer(pool: &PgPool) -> FeedIndexer {
        FeedIndexer::new(
            pool.clone(),
            Arc::new(StaticResolver(vec!["@alice:localhost".to_string()])),
            "localhost",
            "@mmbot:localhost",
        )
    }

    async fn has_row(pool: &PgPool, origin: &str, kind: &str, id: &str) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM mm_public_catalogue
                            WHERE origin_server = $1 AND kind = $2 AND resource_id = $3)",
        )
        .bind(origin)
        .bind(kind)
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("catalogue row")
    }

    async fn drop_origin(pool: &PgPool, origin: &str) {
        for table in ["mm_public_catalogue", "mm_catalogue_tombstones"] {
            sqlx::query(&format!("DELETE FROM {table} WHERE origin_server = $1"))
                .bind(origin)
                .execute(pool)
                .await
                .expect("cleanup");
        }
    }

    /// Our own events never reach the catalogue through the mirror, even in a listed
    /// channel: the gated local writers own local rows, and the stream-end path
    /// tombstones them.
    #[tokio::test]
    async fn the_mirror_writes_no_row_for_our_own_events() {
        let Some(pool) = try_pool().await else { return };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let room = format!("!mirror_local_{tag}:localhost");
        let channel = mm_db::catalog_db::room_entry("localhost", &room, "Our channel");
        mm_db::catalog_db::upsert_entry(&pool, &channel)
            .await
            .expect("channel row");
        let indexer = mirror_indexer(&pool);

        let stream = format!("local-{tag}");
        let started = broadcast_from(
            LEGACY_FEED_BROADCAST_STARTED_EVENT_TYPE,
            "localhost",
            &room,
            &format!("$start-{tag}"),
            &stream,
            "Ours",
        );
        indexer
            .handle_event(&started)
            .await
            .expect("handle started");
        assert!(!has_row(&pool, "localhost", "live", &stream).await);

        // A local writer's live row survives our own broadcast.ended event too.
        let mut live = channel.clone();
        live.kind = "live".to_string();
        live.resource_id = stream.clone();
        mm_db::catalog_db::upsert_entry(&pool, &live)
            .await
            .expect("local live row");
        let ended = broadcast_from(
            LEGACY_FEED_BROADCAST_ENDED_EVENT_TYPE,
            "localhost",
            &room,
            &format!("$end-{tag}"),
            &stream,
            "Ours",
        );
        indexer.handle_event(&ended).await.expect("handle ended");
        assert!(has_row(&pool, "localhost", "live", &stream).await);

        sqlx::query("DELETE FROM mm_public_catalogue WHERE resource_id LIKE $1")
            .bind(format!("%{tag}%"))
            .execute(&pool)
            .await
            .expect("cleanup");
    }

    /// A peer's `broadcast.started` and `recording.available` write no row, even in a
    /// room the peer lists as a channel: feed events carry no privacy flags.
    #[tokio::test]
    async fn the_mirror_writes_no_row_for_a_peers_events() {
        let Some(pool) = try_pool().await else { return };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let origin = format!("peer-{tag}.test");
        let room = format!("!mirror_{tag}:{origin}");
        let channel = mm_db::catalog_db::room_entry(&origin, &room, "Peer channel");
        mm_db::catalog_db::upsert_entry(&pool, &channel)
            .await
            .expect("peer channel row");
        let indexer = mirror_indexer(&pool);

        let stream = format!("s-{tag}");
        let started = broadcast_from(
            LEGACY_FEED_BROADCAST_STARTED_EVENT_TYPE,
            &origin,
            &room,
            &format!("$start-{tag}"),
            &stream,
            "Peer stream",
        );
        // Indexed (fanned out to the local member), so it went past the mirror.
        assert!(
            indexer
                .handle_event(&started)
                .await
                .expect("handle started")
        );
        assert!(!has_row(&pool, &origin, "live", &stream).await);

        let recording = format!("r-{tag}");
        let mut available = broadcast_from(
            LEGACY_FEED_RECORDING_AVAILABLE_EVENT_TYPE,
            &origin,
            &room,
            &format!("$rec-{tag}"),
            &stream,
            "Peer recording",
        );
        available["content"]["recording_id"] = serde_json::json!(recording);
        assert!(
            indexer
                .handle_event(&available)
                .await
                .expect("handle recording")
        );
        assert!(!has_row(&pool, &origin, "vod", &recording).await);

        drop_origin(&pool, &origin).await;
    }

    /// A peer's `broadcast.ended` still removes that peer's live row.
    #[tokio::test]
    async fn a_peers_broadcast_ended_still_removes_its_row() {
        let Some(pool) = try_pool().await else { return };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let origin = format!("peer-{tag}.test");
        let room = format!("!mirror_{tag}:{origin}");
        let stream = format!("s-{tag}");
        // What catalogue sync stores for the peer's live stream.
        let synced = mm_db::models::CatalogueEntry {
            kind: "live".to_string(),
            resource_id: stream.clone(),
            host_user_id: Some(format!("@alice:{origin}")),
            status: "live".to_string(),
            ..mm_db::catalog_db::room_entry(&origin, &room, "Peer stream")
        };
        mm_db::catalog_db::upsert_entry(&pool, &synced)
            .await
            .expect("synced row");

        let ended = broadcast_from(
            LEGACY_FEED_BROADCAST_ENDED_EVENT_TYPE,
            &origin,
            &room,
            &format!("$end-{tag}"),
            &stream,
            "Peer stream",
        );
        mirror_indexer(&pool)
            .handle_event(&ended)
            .await
            .expect("handle ended");
        assert!(!has_row(&pool, &origin, "live", &stream).await);

        drop_origin(&pool, &origin).await;
    }

    /// Stores a live row of `origin`, handles `origin`'s `broadcast.ended` for it with `deny`
    /// as deny list, and says whether the row is still there.
    async fn row_survives_its_end(pool: &PgPool, origin: &str, deny: &[String]) -> bool {
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let room = format!("!mirror_{tag}:{origin}");
        let stream = format!("s-{tag}");
        let synced = mm_db::models::CatalogueEntry {
            kind: "live".to_string(),
            resource_id: stream.clone(),
            host_user_id: Some(format!("@alice:{origin}")),
            status: "live".to_string(),
            ..mm_db::catalog_db::room_entry(origin, &room, "Peer stream")
        };
        mm_db::catalog_db::upsert_entry(pool, &synced)
            .await
            .expect("synced row");
        let ended = broadcast_from(
            LEGACY_FEED_BROADCAST_ENDED_EVENT_TYPE,
            origin,
            &room,
            &format!("$end-{tag}"),
            &stream,
            "Peer stream",
        );
        let mut indexer = mirror_indexer(pool);
        indexer.set_federation_lists(Vec::new(), deny.to_vec());
        indexer.handle_event(&ended).await.expect("handle ended");
        let left = has_row(pool, origin, "live", &stream).await;
        drop_origin(pool, origin).await;
        left
    }

    /// The server of a user id is everything after the first colon, its port included.
    #[tokio::test]
    async fn the_mirror_reads_a_server_name_with_a_port() {
        let Some(pool) = try_pool().await else { return };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let origin = format!("peer-{tag}.test:8448");
        assert!(!row_survives_its_end(&pool, &origin, &[]).await);
    }

    #[tokio::test]
    async fn the_mirror_skips_a_denied_server_however_its_name_is_written() {
        let Some(pool) = try_pool().await else { return };
        ensure_migrations(&pool).await;
        let _guard = appservice_lock().lock().await;
        truncate(&pool).await;
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let host = format!("peer-{tag}.test");
        for (origin, entry) in [
            (host.clone(), host.to_uppercase()),
            (host.to_uppercase(), host.clone()),
            (host.clone(), format!("{host}:8448")),
            (format!("{host}:8448"), host.clone()),
        ] {
            let deny = [entry.clone()];
            assert!(
                row_survives_its_end(&pool, &origin, &deny).await,
                "{origin} with {entry} on the list"
            );
        }
    }
}
