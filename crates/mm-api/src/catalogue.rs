//! Public catalogue writers (V070, task C1 / TWITCH-41).
//!
//! Thin best-effort helpers over `mm_db::catalog_db`: every failure is
//! logged, never propagated — discovery must not break stream create,
//! end, or recording finalisation.

use crate::state::SharedState;
use mm_core::http::SendTimed;

/// Resolve a category id to its stable slug (for the catalogue row).
pub async fn category_slug(state: &SharedState, category_id: uuid::Uuid) -> Option<String> {
    match state.db.get_categories().await {
        Ok(categories) => categories
            .into_iter()
            .find(|c| c.id == category_id)
            .and_then(|c| c.slug),
        Err(e) => {
            tracing::warn!(error = %e, "catalogue: category lookup failed");
            None
        }
    }
}

/// The MXID localpart (`@ana:x` -> `ana`).
pub(crate) fn localpart(user_id: &str) -> &str {
    let rest = user_id.strip_prefix('@').unwrap_or(user_id);
    rest.split(':').next().unwrap_or(rest)
}

/// The creator profile name, unless it is blank or only repeats the user's own id.
/// Onboarding stores the MXID (client-sent on the Stripe path) or the localpart
/// (the Lightning path default) when the user gave no name; such a placeholder must
/// not hide the homeserver display name the user did choose. Dropping it costs
/// nothing when there is no homeserver name: the title falls back to the localpart.
fn usable_profile_name<'a>(profile_name: Option<&'a str>, user_id: &str) -> Option<&'a str> {
    profile_name.filter(|n| {
        let n = n.trim();
        !n.is_empty() && n != user_id && n != localpart(user_id)
    })
}

/// Title for a creator row: the profile name if usable (see
/// [`usable_profile_name`]), else the non-empty trimmed homeserver name, else the
/// MXID localpart (`@ana:x` -> `ana`).
pub fn creator_title(
    profile_name: Option<&str>,
    homeserver_name: Option<&str>,
    user_id: &str,
) -> String {
    [usable_profile_name(profile_name, user_id), homeserver_name]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|n| !n.is_empty())
        .unwrap_or_else(|| localpart(user_id))
        .to_string()
}

/// The user's homeserver display name. `Err` = the lookup failed (request error,
/// timeout, or a status other than 404); `Ok(None)` = no display name (404, or
/// absent/blank); `Ok(Some)` = a name. Callers must not treat `Err` as "no name":
/// that would overwrite a stored title with the MXID localpart.
async fn display_name_from_homeserver(
    homeserver_url: &str,
    user_id: &str,
) -> Result<Option<String>, mm_core::error::MMError> {
    use mm_core::error::MMError;
    let url = format!(
        "{}/_matrix/client/v3/profile/{}/displayname",
        homeserver_url.trim_end_matches('/'),
        urlencoding::encode(user_id)
    );
    let resp = mm_core::http::shared()
        .get(&url)
        .timeout(std::time::Duration::from_secs(5))
        .send_timed(mm_core::http::DEP_SYNAPSE)
        .await
        .map_err(|e| MMError::Homeserver(format!("displayname lookup: {e}")))?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(MMError::Homeserver(format!("displayname lookup: HTTP {status}")));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| MMError::Homeserver(format!("displayname lookup body: {e}")))?;
    Ok(body
        .get("displayname")
        .and_then(|v| v.as_str())
        .filter(|n| !n.trim().is_empty())
        .map(str::to_string))
}

/// May what `host` streams in `matrix_room_id` be catalogued now? Only when the
/// room is a listed channel of `origin` (its `kind=room` row exists: public
/// directory, public join rule, not encrypted, MatrixMedia on) and the host is
/// not suspended. Fails closed: a failed lookup counts as "no".
pub(crate) async fn stream_catalogable(
    pool: &sqlx::PgPool,
    origin: &str,
    matrix_room_id: &str,
    host: &str,
) -> bool {
    match mm_db::catalog_db::local_room_listed(pool, origin, matrix_room_id).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::debug!(
                room_id = matrix_room_id,
                "catalogue: room is not a listed channel, skipped"
            );
            return false;
        }
        Err(e) => {
            tracing::warn!(room_id = matrix_room_id, error = %e, "catalogue: channel lookup failed, skipped");
            return false;
        }
    }
    match mm_db::moderation_db::is_user_suspended(pool, host).await {
        Ok(false) => true,
        Ok(true) => {
            tracing::debug!(user_id = host, "catalogue: host is suspended, skipped");
            false
        }
        Err(e) => {
            tracing::warn!(user_id = host, error = %e, "catalogue: suspension lookup failed, skipped");
            false
        }
    }
}

/// The live row (and the host's creator row) for a stream that just started:
/// only for a discoverable, non-E2EE stream in a listed channel whose host is
/// not suspended. Called, spawned, from the stream-start path. Best-effort:
/// every failure is logged and swallowed.
pub async fn on_stream_started(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    matrix_room_id: &str,
) {
    let pool = crate::guards::catalogue_pool(state);
    let origin = state.config().matrix.server_name.clone();
    if !stream_catalogable(pool, &origin, matrix_room_id, &stream.host_user_id).await {
        return;
    }
    let category_slug = match stream.category_id {
        Some(cid) => category_slug(state, cid).await,
        None => None,
    };
    if let Some(mut entry) =
        mm_db::catalog_db::live_entry_for_stream(&origin, stream, matrix_room_id, category_slug)
    {
        entry.min_tier_level = match crate::client::tier_to_watch(state, &stream.id).await {
            Ok(tier) => tier,
            Err(e) => {
                tracing::warn!(stream_id = %stream.id, error = %e, "catalogue: tier lookup failed, no live row");
                return;
            }
        };
        if let Err(e) = mm_db::catalog_db::upsert_entry(pool, &entry).await {
            tracing::warn!(stream_id = %stream.id, error = %e, "catalogue live upsert failed");
        }
        // A gate saved after the tier was read found no row to change.
        on_gate_changed(state, &stream.id).await;
        // Same condition as the live row: unlisted and E2EE streams
        // never create a creator row. The room and host gates ran above.
        upsert_creator(state, &stream.host_user_id).await;
    }
}

/// The live row `stream_id` should have now, read from the stream as stored (not a
/// caller's copy, which an edit or end that landed since may have outdated): `None`
/// when the stream is gone, ended, unlisted, E2EE, outside a listed channel, or its
/// host is suspended. A failed stream or tier lookup counts as `None` (fail closed).
async fn current_live_entry(
    state: &SharedState,
    pool: &sqlx::PgPool,
    origin: &str,
    stream_id: &str,
    matrix_room_id: &str,
) -> Option<mm_db::models::CatalogueEntry> {
    let stream = match state
        .db
        .get_stream(&mm_core::types::StreamId(stream_id.to_string()))
        .await
    {
        Ok(Some(s)) => s,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!(stream_id, error = %e, "catalogue: stream lookup failed, live row removed");
            return None;
        }
    };
    if stream.status == "ended"
        || !stream_catalogable(pool, origin, matrix_room_id, &stream.host_user_id).await
    {
        return None;
    }
    let category_slug = match stream.category_id {
        Some(cid) => category_slug(state, cid).await,
        None => None,
    };
    let mut entry =
        mm_db::catalog_db::live_entry_for_stream(origin, &stream, matrix_room_id, category_slug)?;
    entry.min_tier_level = match crate::client::tier_to_watch(state, stream_id).await {
        Ok(tier) => tier,
        Err(e) => {
            tracing::warn!(stream_id, error = %e, "catalogue: tier lookup failed, live row removed");
            return None;
        }
    };
    Some(entry)
}

/// Drop trending's cached list (5 minutes), so its next read sees the catalogue as
/// it is now: after an unlist or relist, a moderation action, a stream end, a real
/// full reconcile. `None` (no engine: payments off) does nothing.
pub async fn invalidate_trending(engine: Option<&mm_recommendations::trending::TrendingEngine>) {
    if let Some(engine) = engine {
        engine.invalidate_cache().await;
    }
}

/// Remove the live row of `stream_id` (with a tombstone, so peers drop it too).
async fn remove_live_row(pool: &sqlx::PgPool, origin: &str, stream_id: &str) {
    if let Err(e) = mm_db::catalog_db::tombstone(pool, origin, "live", stream_id).await {
        tracing::warn!(stream_id, error = %e, "catalogue: live tombstone failed");
    }
}

/// Bring search in line with an edit of `stream` (`PATCH /streams/{id}`); called
/// after every successful edit. Only the id and host of `stream` are used: every
/// decision reads the stream as stored, so a caller's outdated copy (overlapping
/// edits, an end landing meanwhile) cannot undo a later write. Best-effort: every
/// failure is logged and swallowed.
///
/// - The live row is rewritten with the current title, category, tags, language and
///   rating while the stream is not ended and may be catalogued (see
///   [`current_live_entry`]), and removed otherwise. An end or unlist that lands
///   while this runs may remove the row before the write, so the stream is read
///   again after it and the row removed if it no longer qualifies.
/// - `switch` is not [`SwitchEdit::Absent`] (the edit carried `discoverable`,
///   changed or not): the host is reconciled ([`ReconcileScope::User`]), which
///   recomputes their `vod` rows and their creator row from the database.
///   Unlisting removes the stream's recordings and, unless something else keeps it
///   (a profile, another listed stream), the creator row; relisting, live or ended,
///   restores them. A repeat of the stored value still reconciles, so it repairs a
///   cleanup an overlapping edit skipped.
/// - [`SwitchEdit::Changed`] only: trending's cache is dropped. Apps resend the
///   whole form, so dropping it on every repeat would defeat the cache.
pub async fn on_stream_changed(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    matrix_room_id: &str,
    switch: SwitchEdit,
) {
    let pool = crate::guards::catalogue_pool(state);
    let origin = state.config().matrix.server_name.clone();
    match current_live_entry(state, pool, &origin, &stream.id, matrix_room_id).await {
        Some(entry) => {
            if let Err(e) = mm_db::catalog_db::upsert_entry_if_changed(pool, &entry).await {
                tracing::warn!(stream_id = %stream.id, error = %e, "catalogue: live row update failed");
            }
            // A gate may have been saved after the tier was read.
            on_gate_changed(state, &stream.id).await;
            let still_listed = match state
                .db
                .get_stream(&mm_core::types::StreamId(stream.id.clone()))
                .await
            {
                Ok(Some(s)) => s.status != "ended" && s.discoverable && !s.e2ee_enabled,
                _ => false,
            };
            if !still_listed {
                remove_live_row(pool, &origin, &stream.id).await;
            }
        }
        None => remove_live_row(pool, &origin, &stream.id).await,
    }

    if switch != SwitchEdit::Absent
        && let Err(e) = reconcile(
            state,
            ReconcileScope::User(stream.host_user_id.clone()),
            false,
        )
        .await
    {
        tracing::warn!(stream_id = %stream.id, error = %e, "catalogue: host reconcile failed");
    }
    if switch == SwitchEdit::Changed {
        invalidate_trending(state.trending_engine.as_deref()).await;
    }
}

/// What an edit did to a stream's discoverability switch (for [`on_stream_changed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchEdit {
    /// The edit did not carry `discoverable`.
    Absent,
    /// It carried the value already stored.
    Unchanged,
    /// It changed the stored value.
    Changed,
}

/// Make sure the streamer has a `kind=creator` catalogue row and refresh its
/// title, when `matrix_room_id` (the room they stream in) is a listed channel
/// and they are not suspended. Runs on every discoverable stream start.
/// Best-effort.
pub async fn ensure_creator(state: &SharedState, user_id: &str, matrix_room_id: &str) {
    let pool = crate::guards::catalogue_pool(state);
    let origin = state.config().matrix.server_name.clone();
    if stream_catalogable(pool, &origin, matrix_room_id, user_id).await {
        upsert_creator(state, user_id).await;
    }
}

/// The creator-row write behind `ensure_creator`, without its gates.
async fn upsert_creator(state: &SharedState, user_id: &str) {
    let cfg = state.config();
    let profile_name = match state.db.get_creator_profile(user_id).await {
        Ok(p) => p.map(|p| p.display_name),
        Err(e) => {
            tracing::warn!(user_id, error = %e, "catalogue: creator profile lookup failed");
            None
        }
    };
    let has_profile_name = usable_profile_name(profile_name.as_deref(), user_id).is_some();
    let homeserver_name = if has_profile_name {
        None
    } else {
        match display_name_from_homeserver(&cfg.matrix.homeserver_url, user_id).await {
            Ok(n) => n,
            Err(e) => {
                // Not "no name": keep whatever title is stored.
                tracing::warn!(user_id, error = %e, "catalogue: creator name lookup failed, row left as is");
                return;
            }
        }
    };
    let title = creator_title(profile_name.as_deref(), homeserver_name.as_deref(), user_id);
    let entry = mm_db::catalog_db::creator_entry(&cfg.matrix.server_name, user_id, &title);
    if let Err(e) =
        mm_db::catalog_db::upsert_entry_if_changed(crate::guards::catalogue_pool(state), &entry)
            .await
    {
        tracing::warn!(user_id, error = %e, "catalogue: creator upsert failed");
    }
}

/// Per-kind outcome of a catalogue sync.
#[derive(Debug, Default, serde::Serialize)]
pub struct KindCounts {
    pub eligible: u64,
    pub written: u64,
    pub unchanged: u64,
    pub removed: u64,
}

/// `(room_id, title)` of the listed rooms that may become search results:
/// MatrixMedia rooms only, MatrixMedia on, not encrypted, public join rule.
pub fn eligible_channels(
    listed: &[mm_matrix::client::PublicRoom],
    mm_rooms: &std::collections::HashSet<String>,
    disabled: &std::collections::HashSet<String>,
    encrypted: &std::collections::HashSet<String>,
) -> Vec<(String, String)> {
    listed
        .iter()
        .filter(|r| {
            mm_rooms.contains(&r.room_id)
                && !disabled.contains(&r.room_id)
                && !encrypted.contains(&r.room_id)
                && matches!(r.join_rule.as_deref(), None | Some("public"))
        })
        .map(|r| {
            let title = [r.name.as_deref(), r.canonical_alias.as_deref()]
                .into_iter()
                .flatten()
                .find(|n| !n.trim().is_empty())
                .unwrap_or(&r.room_id)
                .to_string();
            (r.room_id.clone(), title)
        })
        .collect()
}

const DIRECTORY_PAGE_LIMIT: u32 = 100;
const DIRECTORY_MAX_PAGES: usize = 50;

/// Whether a listed room is encrypted, also when the bot is not in it.
///
/// The bot's own read of the room's current state (`check_room_encrypted`) decides
/// whenever it answers. It answers 403 in a room the bot has not joined, so a public,
/// unencrypted channel without the bot was never catalogued; when the bot's read fails
/// and the Synapse admin token is set, the admin Room Details API, which answers for any
/// room on this homeserver, decides instead. `Err` means neither could tell; the caller
/// fails closed. Without the token this is the bot's read alone, as before.
async fn channel_encrypted(
    state: &SharedState,
    cfg: &mm_core::config::Config,
    room_id: &str,
) -> Result<bool, mm_core::error::MMError> {
    let bot_err = match state.hs_client.check_room_encrypted(room_id).await {
        Ok(encrypted) => return Ok(encrypted),
        Err(e) => e,
    };
    let token = cfg.matrix.synapse_admin_token.as_str();
    if token.is_empty() {
        return Err(bot_err);
    }
    encrypted_per_room_details(&cfg.matrix.homeserver_url, token, room_id)
        .await
        .map_err(|admin_err| mm_core::error::MMError::Homeserver(format!("{bot_err}; {admin_err}")))
}

/// `encryption` from the Synapse admin Room Details API
/// (`GET /_synapse/admin/v1/rooms/{room_id}`): the algorithm, or `null` for an
/// unencrypted room. Any other answer (request error, non-2xx including 404, a body
/// without the field) is `Err`, never "not encrypted".
async fn encrypted_per_room_details(
    homeserver_url: &str,
    token: &str,
    room_id: &str,
) -> Result<bool, mm_core::error::MMError> {
    use mm_core::error::MMError;
    let url = format!(
        "{}/_synapse/admin/v1/rooms/{}",
        homeserver_url.trim_end_matches('/'),
        urlencoding::encode(room_id)
    );
    let resp = mm_core::http::shared()
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .timeout(std::time::Duration::from_secs(5))
        .send_timed(mm_core::http::DEP_SYNAPSE)
        .await
        .map_err(|e| MMError::Homeserver(format!("room details lookup: {e}")))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(MMError::Homeserver(format!(
            "room details lookup: HTTP {status}"
        )));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| MMError::Homeserver(format!("room details lookup body: {e}")))?;
    encryption_in_room_details(&body)
        .ok_or_else(|| MMError::Homeserver("room details lookup: no encryption field".into()))
}

/// Room Details' `encryption`: `null` → not encrypted; any other value → encrypted
/// (an unexpected shape is never read as "not encrypted"); missing → `None`.
///
/// Synapse fills Room Details from its room stats tables. As a guard against a room
/// whose stats are missing (its state fields would read `null`), `null` is trusted only
/// when `join_rules`, which every room has, came back too; otherwise `None`.
fn encryption_in_room_details(body: &serde_json::Value) -> Option<bool> {
    body.get("join_rules")?.as_str()?;
    match body.get("encryption")? {
        serde_json::Value::Null => Some(false),
        _ => Some(true),
    }
}

/// Make this server's public MatrixMedia channels the `kind=room` rows of the
/// catalogue: write the eligible ones, tombstone the rest. With `dry_run`
/// nothing is written or tombstoned; `written` and `unchanged` stay 0 and
/// `removed` is what a real run would remove.
///
/// `Err` only when the directory or the database cannot be read at all;
/// per-room problems are logged and skipped.
pub async fn sync_local_channels(
    state: &SharedState,
    dry_run: bool,
) -> Result<KindCounts, mm_core::error::MMError> {
    sync_local_channels_with_cap(state, dry_run, DIRECTORY_MAX_PAGES).await
}

/// `sync_local_channels` with an explicit page cap. When the cap is reached
/// with more pages left, the read is incomplete: eligible rooms found are
/// still written, but nothing is removed this round.
pub async fn sync_local_channels_with_cap(
    state: &SharedState,
    dry_run: bool,
    max_pages: usize,
) -> Result<KindCounts, mm_core::error::MMError> {
    let pool = crate::guards::catalogue_pool(state);
    let origin = state.config().matrix.server_name.clone();

    let mut listed = Vec::new();
    let mut since: Option<String> = None;
    let mut truncated = false;
    for page_no in 1..=max_pages {
        let page = state
            .hs_client
            .public_rooms(since.as_deref(), DIRECTORY_PAGE_LIMIT)
            .await?;
        let empty = page.chunk.is_empty();
        listed.extend(page.chunk);
        match page.next_batch {
            Some(next) if !empty => {
                if page_no == max_pages {
                    truncated = true;
                    tracing::warn!(
                        pages = page_no,
                        "catalogue: room directory read truncated, skipping channel removals this round"
                    );
                }
                since = Some(next);
            }
            _ => break,
        }
    }

    let mm_rooms = mm_db::catalog_db::local_matrix_room_ids(pool).await?;
    let disabled = mm_db::catalog_db::mm_disabled_room_ids(pool).await?;
    let cfg = state.config();
    let mut encrypted = std::collections::HashSet::new();
    for room in listed.iter().filter(|r| mm_rooms.contains(&r.room_id)) {
        match channel_encrypted(state, &cfg, &room.room_id).await {
            Ok(false) => {}
            Ok(true) => {
                encrypted.insert(room.room_id.clone());
            }
            Err(e) => {
                // Fail closed: a room whose encryption we cannot read is left out this round.
                tracing::warn!(room_id = %room.room_id, error = %e, "catalogue: encryption check failed, skipping room");
                encrypted.insert(room.room_id.clone());
            }
        }
    }

    let eligible = eligible_channels(&listed, &mm_rooms, &disabled, &encrypted);
    let mut counts = KindCounts { eligible: eligible.len() as u64, ..Default::default() };
    let eligible_ids: std::collections::HashSet<&str> =
        eligible.iter().map(|(id, _)| id.as_str()).collect();

    if !dry_run {
        for (room_id, title) in &eligible {
            let entry = mm_db::catalog_db::room_entry(&origin, room_id, title);
            match mm_db::catalog_db::upsert_entry_if_changed(pool, &entry).await {
                Ok(true) => counts.written += 1,
                Ok(false) => counts.unchanged += 1,
                Err(e) => tracing::warn!(room_id, error = %e, "catalogue: channel upsert failed"),
            }
        }
    }

    if truncated {
        return Ok(counts);
    }
    let existing = mm_db::catalog_db::local_ids(pool, &origin, "room").await?;
    for id in existing.iter().filter(|id| !eligible_ids.contains(id.as_str())) {
        if dry_run {
            counts.removed += 1;
        } else {
            match mm_db::catalog_db::tombstone(pool, &origin, "room", id).await {
                Ok(()) => counts.removed += 1,
                Err(e) => {
                    tracing::warn!(room_id = %id, error = %e, "catalogue: channel tombstone failed")
                }
            }
        }
    }
    // A removed channel takes its live streams out of trending (the room gate): the
    // cached list must not keep them.
    if !dry_run && counts.removed > 0 {
        invalidate_trending(state.trending_engine.as_deref()).await;
    }
    Ok(counts)
}

/// Make this server's categories the `kind=category` rows of the catalogue:
/// one row per category that has a slug, and a tombstone for every local
/// category row whose slug is gone. Categories are local-only; they are never
/// exported to peers. With `dry_run` nothing is written or tombstoned;
/// `written` and `unchanged` stay 0 and `removed` is what a real run would remove.
///
/// `Err` only when the category list or the database cannot be read.
pub async fn sync_categories(
    state: &SharedState,
    dry_run: bool,
) -> Result<KindCounts, mm_core::error::MMError> {
    let pool = crate::guards::catalogue_pool(state);
    let origin = state.config().matrix.server_name.clone();

    let categories = state.db.get_categories().await?;
    let eligible: Vec<(String, String)> = categories
        .into_iter()
        .filter_map(|c| c.slug.filter(|s| !s.trim().is_empty()).map(|s| (s, c.name)))
        .collect();
    let mut counts = KindCounts { eligible: eligible.len() as u64, ..Default::default() };
    let eligible_slugs: std::collections::HashSet<&str> =
        eligible.iter().map(|(s, _)| s.as_str()).collect();

    if !dry_run {
        for (slug, name) in &eligible {
            let entry = mm_db::catalog_db::category_entry(&origin, slug, name);
            match mm_db::catalog_db::upsert_entry_if_changed(pool, &entry).await {
                Ok(true) => counts.written += 1,
                Ok(false) => counts.unchanged += 1,
                Err(e) => tracing::warn!(slug, error = %e, "catalogue: category upsert failed"),
            }
        }
    }

    let existing = mm_db::catalog_db::local_ids(pool, &origin, "category").await?;
    for slug in existing.iter().filter(|s| !eligible_slugs.contains(s.as_str())) {
        if dry_run {
            counts.removed += 1;
        } else {
            match mm_db::catalog_db::tombstone(pool, &origin, "category", slug).await {
                Ok(()) => counts.removed += 1,
                Err(e) => {
                    tracing::warn!(slug, error = %e, "catalogue: category tombstone failed")
                }
            }
        }
    }
    Ok(counts)
}

/// What a reconcile covers.
#[derive(Debug, Clone)]
pub enum ReconcileScope {
    /// Everything: recordings, creators, stale live rows, channels, categories.
    All,
    /// One user's recordings and creator row.
    User(String),
    /// One recording.
    Recording(String),
}

/// What a reconcile found and, on a real run, did.
#[derive(Debug, Default, serde::Serialize)]
pub struct ReconcileReport {
    pub dry_run: bool,
    pub creators: KindCounts,
    pub recordings: KindCounts,
    pub live_removed: u64,
    pub channels: KindCounts,
    pub categories: KindCounts,
    /// Local users Synapse reports deactivated that this run suspended (a dry run:
    /// would suspend). See [`suspend_deactivated`].
    #[serde(default)]
    pub deactivated_suspended: u64,
}

/// Add a counted outcome of one upsert.
fn count_upsert(counts: &mut KindCounts, res: Result<bool, mm_core::error::MMError>, what: &str, id: &str) {
    match res {
        Ok(true) => counts.written += 1,
        Ok(false) => counts.unchanged += 1,
        Err(e) => tracing::warn!(id, error = %e, "catalogue: {what} upsert failed"),
    }
}

/// Tombstone (or, in a dry run, count) the `existing` ids that are not `keep`.
async fn remove_stale(
    pool: &sqlx::PgPool,
    origin: &str,
    kind: &str,
    existing: impl IntoIterator<Item = String>,
    keep: &std::collections::HashSet<String>,
    dry_run: bool,
) -> u64 {
    let mut removed = 0;
    for id in existing.into_iter().filter(|i| !keep.contains(i)) {
        if dry_run {
            removed += 1;
        } else {
            match mm_db::catalog_db::tombstone(pool, origin, kind, &id).await {
                Ok(()) => removed += 1,
                Err(e) => tracing::warn!(id, kind, error = %e, "catalogue: tombstone failed"),
            }
        }
    }
    removed
}

/// The server part of an MXID (`@ana:example.org:8448` -> `example.org:8448`).
pub(crate) fn server_part(user_id: &str) -> Option<&str> {
    user_id.strip_prefix('@')?.split_once(':').map(|(_, server)| server)
}

/// How many Synapse admin lookups a reconcile runs at once.
const DEACTIVATION_LOOKUP_CONCURRENCY: usize = 8;

/// After this many failed lookups in a row, a reconcile stops asking Synapse: a hung
/// Synapse would otherwise hold the run (the admin back-fill request included) for
/// N/8 × the 5 s timeout.
const DEACTIVATION_LOOKUP_MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// Set once the missing-admin-token warning was logged (once per process).
static NO_ADMIN_TOKEN_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// `true` the first time it is called on `flag`, `false` after.
fn first_time(flag: &std::sync::atomic::AtomicBool) -> bool {
    !flag.swap(true, std::sync::atomic::Ordering::Relaxed)
}

/// Whether Synapse reports the account `user_id` deactivated, read through the admin API
/// (`GET /_synapse/admin/v2/users/{id}` with the admin token, as
/// `admin::check_synapse_admin` does). `Ok(false)`: not deactivated, or unknown to
/// Synapse (404). `Err`: the lookup failed (request error, timeout, any other non-2xx,
/// unreadable body). Only `deactivated` is read; the answer also carries the account's
/// contact details, so it is never logged.
pub(crate) async fn deactivated_in_synapse(
    homeserver_url: &str,
    token: &str,
    user_id: &str,
) -> Result<bool, mm_core::error::MMError> {
    use mm_core::error::MMError;
    let url = format!(
        "{}/_synapse/admin/v2/users/{}",
        homeserver_url.trim_end_matches('/'),
        urlencoding::encode(user_id)
    );
    let resp = mm_core::http::shared()
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .timeout(std::time::Duration::from_secs(5))
        .send_timed(mm_core::http::DEP_SYNAPSE)
        .await
        .map_err(|e| MMError::Homeserver(format!("deactivation lookup: {e}")))?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(false);
    }
    if !status.is_success() {
        return Err(MMError::Homeserver(format!("deactivation lookup: HTTP {status}")));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| MMError::Homeserver(format!("deactivation lookup body: {e}")))?;
    // Older Synapse releases answer 0/1 instead of a boolean.
    Ok(match body.get("deactivated") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_i64().is_some_and(|n| n != 0),
        _ => false,
    })
}

/// The local users whose rows a reconcile of `scope` may add back: for `All`, every
/// eligible creator and the hosts of the eligible recordings; for `User(u)`, `u` unless
/// already suspended; for `Recording(r)`, its host when the recording is eligible. The
/// eligibility queries leave suspended users out already, so a moderator's suspension
/// is never overwritten. Users of other servers are dropped: the local Synapse cannot
/// speak for them.
async fn deactivation_candidates(
    state: &SharedState,
    origin: &str,
    scope: &ReconcileScope,
    filter: mm_db::catalog_db::RowFilter<'_>,
) -> Result<std::collections::BTreeSet<String>, mm_core::error::MMError> {
    use mm_db::catalog_db;
    let pool = crate::guards::catalogue_pool(state);
    let mut users = std::collections::BTreeSet::new();
    match scope {
        ReconcileScope::User(u) => {
            let suspended = mm_db::moderation_db::is_user_suspended(&state.db_pool, u)
                .await
                .map_err(|e| {
                    mm_core::error::MMError::Internal(format!("suspension lookup: {e}"))
                })?;
            if !suspended {
                users.insert(u.clone());
            }
        }
        ReconcileScope::All | ReconcileScope::Recording(_) => {
            users.extend(
                catalog_db::eligible_creators(pool, origin, filter)
                    .await?
                    .into_iter()
                    .map(|(u, _)| u),
            );
            users.extend(
                catalog_db::eligible_recordings(pool, origin, filter)
                    .await?
                    .into_iter()
                    .map(|r| r.stream.host_user_id),
            );
        }
    }
    users.retain(|u| server_part(u) == Some(origin));
    Ok(users)
}

/// The deactivation check of `reconcile`. Only MatrixMedia's own deactivate paths flag
/// a user in `mm_user_moderation`; an account deactivated straight in Synapse (its
/// admin API, synadm) stays eligible, so the passes would add its rows back. This asks
/// Synapse about each candidate (see [`deactivation_candidates`]) and, on a real run,
/// suspends every deactivated one (`system`, "deactivated in Synapse"), so every
/// suspension gate leaves them out, and removes their rows with tombstones, as the
/// `deactivate_user` moderation action does. Synapse's own suspend is not called: the
/// account is deactivated already. A dry run asks and counts, and writes nothing.
///
/// Fails open, never failing the reconcile:
/// - without an admin token the check is skipped (one `warn` per process, then a
///   `debug` per run);
/// - a failed lookup keeps that user; after
///   [`DEACTIVATION_LOOKUP_MAX_CONSECUTIVE_FAILURES`] failures in a row the lookups
///   stop and the users left are not checked (they keep their rows too); one `warn`
///   gives both counts;
/// - a failed candidate read skips the check.
///
/// `cfg` is the run's one config snapshot. Returns how many users were (or, in a dry
/// run, would be) suspended.
async fn suspend_deactivated(
    state: &SharedState,
    cfg: &mm_core::config::Config,
    scope: &ReconcileScope,
    filter: mm_db::catalog_db::RowFilter<'_>,
    dry_run: bool,
) -> u64 {
    use futures::StreamExt;
    let token = cfg.matrix.synapse_admin_token.as_str();
    if token.is_empty() {
        // Once per process: scoped reconciles run on every PATCH, unhide and unsuspend.
        if first_time(&NO_ADMIN_TOKEN_WARNED) {
            tracing::warn!(
                "catalogue: MM_SYNAPSE_ADMIN_TOKEN not configured; reconciles skip the check for users deactivated in Synapse"
            );
        } else {
            tracing::debug!("catalogue: no Synapse admin token, deactivation check skipped");
        }
        return 0;
    }
    let origin = cfg.matrix.server_name.as_str();
    let homeserver_url = cfg.matrix.homeserver_url.as_str();
    let users = match deactivation_candidates(state, origin, scope, filter).await {
        Ok(users) => users,
        Err(e) => {
            tracing::warn!(error = %e, "catalogue: deactivation check skipped, candidate read failed");
            return 0;
        }
    };
    let candidates = users.len();
    let mut lookups = futures::stream::iter(users)
        .map(|user| async move {
            let res = deactivated_in_synapse(homeserver_url, token, &user).await;
            (user, res)
        })
        .buffer_unordered(DEACTIVATION_LOOKUP_CONCURRENCY);
    let mut answered = 0usize;
    let mut lookup_failures = 0u64;
    let mut failures_in_a_row = 0u32;
    let mut deactivated = Vec::new();
    while let Some((user_id, res)) = lookups.next().await {
        answered += 1;
        match res {
            Ok(is_deactivated) => {
                failures_in_a_row = 0;
                if is_deactivated {
                    deactivated.push(user_id);
                }
            }
            Err(e) => {
                lookup_failures += 1;
                failures_in_a_row += 1;
                tracing::debug!(user_id, error = %e, "catalogue: deactivation lookup failed");
                if failures_in_a_row >= DEACTIVATION_LOOKUP_MAX_CONSECUTIVE_FAILURES {
                    break;
                }
            }
        }
    }
    // Dropping the stream cancels the lookups still in flight.
    drop(lookups);
    let not_checked = candidates - answered;
    if not_checked > 0 {
        tracing::warn!(
            lookup_failures,
            not_checked,
            "catalogue: Synapse deactivation lookups stopped after repeated failures; those users keep their rows"
        );
    } else if lookup_failures > 0 {
        tracing::warn!(
            lookup_failures,
            "catalogue: reconcile kept users whose Synapse deactivation lookup failed"
        );
    }

    let pool = crate::guards::catalogue_pool(state);
    let mut suspended = 0u64;
    for user_id in deactivated {
        if dry_run {
            suspended += 1;
            tracing::info!(
                user_id,
                "catalogue: user deactivated in Synapse would be suspended (dry run)"
            );
            continue;
        }
        if let Err(e) = mm_db::moderation_db::set_user_suspended(
            &state.db_pool,
            &user_id,
            true,
            "system",
            "deactivated in Synapse",
        )
        .await
        {
            tracing::warn!(user_id, error = %e, "catalogue: suspending a user deactivated in Synapse failed");
            continue;
        }
        suspended += 1;
        tracing::info!(
            user_id,
            "catalogue: user deactivated in Synapse suspended and removed from search"
        );
        if let Err(e) = mm_db::catalog_db::tombstone_host(pool, origin, &user_id).await {
            tracing::warn!(user_id, error = %e, "catalogue: deactivated user tombstone failed");
        }
    }
    suspended
}

/// The recordings pass of `reconcile`: snapshot the `vod` rows in scope, read
/// the eligible recordings, write them, remove the snapshot rows that are not
/// eligible.
async fn reconcile_recordings(
    pool: &sqlx::PgPool,
    origin: &str,
    scope: &ReconcileScope,
    filter: mm_db::catalog_db::RowFilter<'_>,
    slugs: &std::collections::HashMap<uuid::Uuid, String>,
    dry_run: bool,
) -> Result<KindCounts, mm_core::error::MMError> {
    use mm_db::catalog_db;
    let mut counts = KindCounts::default();
    let existing_vod: Vec<String> = match scope {
        ReconcileScope::All => catalog_db::local_ids(pool, origin, "vod")
            .await?
            .into_iter()
            .collect(),
        ReconcileScope::User(u) => catalog_db::local_vod_ids_of_host(pool, origin, u)
            .await?
            .into_iter()
            .collect(),
        ReconcileScope::Recording(r) => {
            if catalog_db::local_ids(pool, origin, "vod")
                .await?
                .contains(r)
            {
                vec![r.clone()]
            } else {
                Vec::new()
            }
        }
    };
    let recordings = catalog_db::eligible_recordings(pool, origin, filter).await?;
    let mut keep_vod = std::collections::HashSet::new();
    for rec in &recordings {
        let slug = rec.stream.category_id.and_then(|c| slugs.get(&c).cloned());
        let Some(entry) = catalog_db::vod_entry(
            origin,
            &rec.stream,
            &rec.recording_id,
            rec.recording_title.as_deref(),
            rec.recording_min_tier_level,
            &rec.matrix_room_id,
            slug,
            None,
        ) else {
            continue;
        };
        keep_vod.insert(rec.recording_id.clone());
        counts.eligible += 1;
        if !dry_run {
            let res = catalog_db::upsert_entry_if_changed(pool, &entry).await;
            // Its tier was read before the first of these writes: a gate may have been saved since.
            // (`false`: the gate of a recording is in its row.)
            if let Ok(true) = res
                && let Err(e) =
                    catalog_db::sync_tiers(pool, origin, &rec.recording_id, false).await
            {
                tracing::warn!(id = %rec.recording_id, error = %e, "catalogue: vod tier update failed");
            }
            count_upsert(&mut counts, res, "vod", &rec.recording_id);
        }
    }
    counts.removed = remove_stale(pool, origin, "vod", existing_vod, &keep_vod, dry_run).await;
    Ok(counts)
}

/// Bring the catalogue in line with the database: add every eligible item,
/// remove rows that should not be there. Idempotent (unchanged rows are not
/// rewritten). Before the recordings and creators passes, local users Synapse
/// reports deactivated are suspended and their rows removed (see
/// [`suspend_deactivated`]). With `dry_run` nothing is written or removed (and a
/// dry run's eligibility reads the room rows as they are, before the channel and
/// suspension changes a real run would make).
///
/// `Err` only when the eligibility queries cannot be read; a bad row or a
/// failed channel/category sync is logged and skipped, a failed category
/// list skips the recordings pass, and a failed Synapse lookup never fails it.
pub async fn reconcile(
    state: &SharedState,
    scope: ReconcileScope,
    dry_run: bool,
) -> Result<ReconcileReport, mm_core::error::MMError> {
    use mm_db::catalog_db::{self, RowFilter};
    let pool = crate::guards::catalogue_pool(state);
    // One config snapshot for the run: the origin and every homeserver lookup read it.
    let cfg = state.config();
    let origin = cfg.matrix.server_name.clone();
    let mut report = ReconcileReport { dry_run, ..Default::default() };

    let filter = match &scope {
        ReconcileScope::All => RowFilter::All,
        ReconcileScope::User(u) => RowFilter::User(u),
        ReconcileScope::Recording(r) => RowFilter::Recording(r),
    };

    // Channels first: the recording and creator eligibility below reads the
    // `kind=room` rows (only a listed channel's recordings and hosts are
    // catalogued), so they must be current. A failed sync is logged and the run
    // goes on with the room rows that exist (R2).
    if matches!(scope, ReconcileScope::All) {
        match sync_local_channels(state, dry_run).await {
            Ok(c) => report.channels = c,
            Err(e) => tracing::warn!(error = %e, "catalogue: reconcile channel sync failed"),
        }
    }

    // Users deactivated straight in Synapse are not flagged here, so the passes below
    // would add their rows back: suspend them first. Fails open (see
    // `suspend_deactivated`). A suspension drops trending's cache at once, as the
    // moderation hook does: the passes below may still return early with an error.
    report.deactivated_suspended =
        suspend_deactivated(state, &cfg, &scope, filter, dry_run).await;
    if !dry_run && report.deactivated_suspended > 0 {
        invalidate_trending(state.trending_engine.as_deref()).await;
    }

    // Order matters for every kind below: read the existing rows FIRST, then the
    // eligibility query, then write, then remove only snapshot rows that are not
    // eligible. A row a writer adds after the snapshot is never in the removal set,
    // so a concurrent stream end or recording finalisation cannot be tombstoned by
    // an eligibility read that predates it.

    // Recordings. Without the category list every row would be rewritten without
    // its category, so a failed lookup skips this pass (no writes, no removals).
    match state.db.get_categories().await {
        Ok(cats) => {
            let slugs: std::collections::HashMap<uuid::Uuid, String> = cats
                .into_iter()
                .filter_map(|c| c.slug.map(|s| (c.id, s)))
                .collect();
            report.recordings =
                reconcile_recordings(pool, &origin, &scope, filter, &slugs, dry_run).await?;
        }
        Err(e) => {
            tracing::warn!(error = %e, "catalogue: category lookup failed, recordings pass skipped")
        }
    }

    // Creators (never for a single recording).
    if !matches!(scope, ReconcileScope::Recording(_)) {
        let existing: Vec<String> = match &scope {
            ReconcileScope::User(u) => catalog_db::local_ids(pool, &origin, "creator")
                .await?
                .into_iter()
                .filter(|id| id == u)
                .collect(),
            _ => catalog_db::local_ids(pool, &origin, "creator").await?.into_iter().collect(),
        };
        let creators = catalog_db::eligible_creators(pool, &origin, filter).await?;
        let mut keep_creators = std::collections::HashSet::new();
        let mut lookup_failures = 0u64;
        for (user_id, profile_name) in &creators {
            keep_creators.insert(user_id.clone());
            report.creators.eligible += 1;
            if dry_run {
                continue;
            }
            let has_name = usable_profile_name(profile_name.as_deref(), user_id).is_some();
            let homeserver_name = if has_name {
                None
            } else {
                match display_name_from_homeserver(&cfg.matrix.homeserver_url, user_id).await {
                    Ok(n) => n,
                    Err(_) => {
                        // Not "no name": keep the row (and its stored title) untouched.
                        lookup_failures += 1;
                        continue;
                    }
                }
            };
            let title = creator_title(profile_name.as_deref(), homeserver_name.as_deref(), user_id);
            let entry = catalog_db::creator_entry(&origin, user_id, &title);
            let res = catalog_db::upsert_entry_if_changed(pool, &entry).await;
            count_upsert(&mut report.creators, res, "creator", user_id);
        }
        if lookup_failures > 0 {
            tracing::warn!(
                lookup_failures,
                "catalogue: reconcile skipped creators whose homeserver name lookup failed"
            );
        }
        report.creators.removed =
            remove_stale(pool, &origin, "creator", existing, &keep_creators, dry_run).await;
    }

    if matches!(scope, ReconcileScope::All) {
        // Live rows whose stream is no longer active, or is unlisted or E2EE (a
        // backstop for an unlist whose own cleanup never ran).
        // Live rows first, then the active set (a stream started in between has a
        // live row we never saw, so it cannot be removed).
        let live = catalog_db::local_ids(pool, &origin, "live").await?;
        let active = catalog_db::listed_active_stream_ids(pool).await?;
        report.live_removed = remove_stale(pool, &origin, "live", live, &active, dry_run).await;

        match sync_categories(state, dry_run).await {
            Ok(c) => report.categories = c,
            Err(e) => tracing::warn!(error = %e, "catalogue: reconcile category sync failed"),
        }
        // A real full run (startup, admin back-fill) may have removed live rows and
        // channels: trending's cached list must not outlive them.
        if !dry_run {
            invalidate_trending(state.trending_engine.as_deref()).await;
        }
    }
    Ok(report)
}

/// Body of `POST /_mm/admin/v1/catalogue/backfill`.
#[derive(Debug, serde::Deserialize)]
pub struct BackfillRequest {
    /// Count only; write nothing. Defaults to `true`: a real run is asked for explicitly.
    #[serde(default = "yes")]
    pub dry_run: bool,
}

fn yes() -> bool {
    true
}

/// The gate on the stream or recording `content_id` was saved or removed: search shows the tier
/// it needs now. Best-effort: a failure is logged and swallowed.
pub async fn on_gate_changed(state: &SharedState, content_id: &str) {
    let pool = crate::guards::catalogue_pool(state);
    let origin = state.config().matrix.server_name.clone();
    let gates_count = crate::client::gates_count(state);
    if let Err(e) =
        mm_db::catalog_db::sync_tiers(pool, &origin, content_id, gates_count).await
    {
        tracing::warn!(content_id, error = %e, "catalogue: tier update after a gate change failed");
    }
}

/// Recordings were deleted (the host's own delete, an admin delete, retention
/// cleanup): their `vod` rows leave search. Best-effort: a failure is logged and
/// swallowed, so the delete never fails because of search.
pub async fn on_recordings_deleted(state: &SharedState, recording_ids: &[String]) {
    let pool = crate::guards::catalogue_pool(state);
    let origin = state.config().matrix.server_name.clone();
    if let Err(e) = mm_db::catalog_db::tombstone_all(pool, &origin, "vod", recording_ids).await {
        tracing::warn!(?recording_ids, error = %e, "catalogue: deleted recording tombstone failed");
    }
}

/// Keep the catalogue in step with a successful moderation action, then drop
/// trending's cache (whatever the action). Best-effort: every failure is logged
/// and swallowed, so a moderation action never fails because of search.
pub async fn on_moderation(state: &SharedState, action: &str, target_id: &str) {
    on_moderation_rows(state, action, target_id).await;
    invalidate_trending(state.trending_engine.as_deref()).await;
}

/// The catalogue-row half of [`on_moderation`].
async fn on_moderation_rows(state: &SharedState, action: &str, target_id: &str) {
    let pool = crate::guards::catalogue_pool(state);
    let origin = state.config().matrix.server_name.clone();
    match action {
        "hide_recording" | "delete_recording" => {
            if let Err(e) = mm_db::catalog_db::tombstone(pool, &origin, "vod", target_id).await {
                tracing::warn!(action, target_id, error = %e, "catalogue: moderation tombstone failed");
            }
        }
        "unhide_recording" => {
            if let Err(e) =
                reconcile(state, ReconcileScope::Recording(target_id.to_string()), false).await
            {
                tracing::warn!(action, target_id, error = %e, "catalogue: moderation reconcile failed");
            }
        }
        "suspend_user" | "deactivate_user" => {
            if let Err(e) = mm_db::catalog_db::tombstone_host(pool, &origin, target_id).await {
                tracing::warn!(action, target_id, error = %e, "catalogue: moderation tombstone failed");
            }
        }
        "unsuspend_user" => {
            if let Err(e) =
                reconcile(state, ReconcileScope::User(target_id.to_string()), false).await
            {
                tracing::warn!(action, target_id, error = %e, "catalogue: moderation reconcile failed");
            }
        }
        "block_channel" | "close_channel" => {
            if let Err(e) = mm_db::catalog_db::tombstone_room(pool, &origin, target_id).await {
                tracing::warn!(action, target_id, error = %e, "catalogue: moderation tombstone failed");
            }
        }
        // The channel, then what is in it: that is listed only in a listed channel.
        "unblock_channel" => {
            if let Err(e) = reconcile(state, ReconcileScope::All, false).await {
                tracing::warn!(action, target_id, error = %e, "catalogue: moderation reconcile failed");
            }
        }
        // The stream-end path already tombstones the live row.
        "force_stop_stream" => {}
        _ => {}
    }
}

/// `POST /catalogue/backfill` (admin): reconcile the whole catalogue.
/// `{"dry_run": true}` (the default) returns the counts only.
pub async fn backfill_handler(
    admin: crate::middleware::AdminAuth,
    axum::extract::State(state): axum::extract::State<SharedState>,
    body: Option<axum::Json<BackfillRequest>>,
) -> Result<axum::Json<ReconcileReport>, crate::error::ApiError> {
    admin.require_admin()?;
    let dry_run = body.map(|b| b.0.dry_run).unwrap_or(true);
    let report = reconcile(&state, ReconcileScope::All, dry_run).await?;
    Ok(axum::Json(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_matrix::client::PublicRoom;
    use std::collections::HashSet;

    fn room(id: &str, name: Option<&str>, alias: Option<&str>, jr: Option<&str>) -> PublicRoom {
        PublicRoom {
            room_id: id.into(),
            name: name.map(Into::into),
            canonical_alias: alias.map(Into::into),
            join_rule: jr.map(Into::into),
        }
    }

    #[test]
    fn room_details_encryption_is_read_fail_closed() {
        use serde_json::json;
        let read = |encryption: serde_json::Value| {
            encryption_in_room_details(&json!({ "join_rules": "public", "encryption": encryption }))
        };
        assert_eq!(read(json!(null)), Some(false));
        assert_eq!(read(json!("m.megolm.v1.aes-sha2")), Some(true));
        // An unexpected shape is never "not encrypted".
        assert_eq!(read(json!("")), Some(true));
        assert_eq!(read(json!({})), Some(true));
        // No field: the lookup cannot tell, so the caller falls back.
        assert_eq!(
            encryption_in_room_details(&json!({ "join_rules": "public" })),
            None
        );
        // Stats missing (state fields null): a null `encryption` proves nothing.
        assert_eq!(
            encryption_in_room_details(&json!({ "join_rules": null, "encryption": null })),
            None
        );
        assert_eq!(
            encryption_in_room_details(&json!({ "encryption": null })),
            None
        );
    }

    #[test]
    fn eligible_channels_filters() {
        let listed = vec![
            room("!ok:x", Some("Ok"), None, Some("public")),
            room("!notmm:x", Some("N"), None, Some("public")),
            room("!off:x", Some("Off"), None, None),
            room("!enc:x", Some("Enc"), None, None),
            room("!inv:x", Some("Inv"), None, Some("invite")),
            room("!alias:x", None, Some("#a:x"), None),
            room("!bare:x", None, None, None),
        ];
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<HashSet<_>>();
        let mm = set(&["!ok:x", "!off:x", "!enc:x", "!inv:x", "!alias:x", "!bare:x"]);
        let got = eligible_channels(&listed, &mm, &set(&["!off:x"]), &set(&["!enc:x"]));
        assert_eq!(
            got,
            vec![
                ("!ok:x".to_string(), "Ok".to_string()),
                ("!alias:x".to_string(), "#a:x".to_string()),
                ("!bare:x".to_string(), "!bare:x".to_string()),
            ]
        );
    }

    #[test]
    fn creator_title_prefers_profile_then_homeserver_then_localpart() {
        assert_eq!(creator_title(Some("Ana"), Some("A"), "@ana:x"), "Ana");
        assert_eq!(creator_title(None, Some(" A "), "@ana:x"), "A");
        assert_eq!(creator_title(Some(""), None, "@ana:x"), "ana");
        assert_eq!(creator_title(Some("  "), Some(""), "@ana:x"), "ana");
    }

    #[test]
    fn creator_title_skips_a_profile_name_that_only_repeats_the_user_id() {
        // Onboarding stored the MXID (Stripe path, client-sent) or the localpart
        // (Lightning path default) as the profile name: the homeserver name wins.
        assert_eq!(creator_title(Some("@kai:x"), Some("Kai"), "@kai:x"), "Kai");
        assert_eq!(creator_title(Some(" kai "), Some("Kai"), "@kai:x"), "Kai");
        // No homeserver name: the localpart, never the MXID.
        assert_eq!(creator_title(Some("@kai:x"), None, "@kai:x"), "kai");
        assert_eq!(creator_title(Some("@kai:x"), Some(" "), "@kai:x"), "kai");
        // A chosen name stays, even one that differs from the localpart only in case.
        assert_eq!(creator_title(Some("Kai"), Some("Other"), "@kai:x"), "Kai");
        assert_eq!(creator_title(Some("kai fan"), Some("Kai"), "@kai:x"), "kai fan");
    }

    #[test]
    fn first_time_is_true_once() {
        let flag = std::sync::atomic::AtomicBool::new(false);
        assert!(first_time(&flag));
        assert!(!first_time(&flag));
        assert!(!first_time(&flag));
    }

    #[test]
    fn server_part_keeps_a_port_and_rejects_non_mxids() {
        assert_eq!(server_part("@ana:example.org"), Some("example.org"));
        assert_eq!(server_part("@ana:example.org:8448"), Some("example.org:8448"));
        assert_eq!(server_part("@ana:"), Some(""));
        assert_eq!(server_part("@ana"), None);
        assert_eq!(server_part("ana:example.org"), None);
    }

    #[test]
    fn usable_profile_name_filters_placeholders() {
        assert_eq!(usable_profile_name(Some("@kai:x"), "@kai:x"), None);
        assert_eq!(usable_profile_name(Some("kai"), "@kai:x"), None);
        assert_eq!(usable_profile_name(Some("  "), "@kai:x"), None);
        assert_eq!(usable_profile_name(None, "@kai:x"), None);
        assert_eq!(usable_profile_name(Some(" Kai "), "@kai:x"), Some(" Kai "));
    }
}
