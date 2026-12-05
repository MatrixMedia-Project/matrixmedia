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

/// Title for a creator row: the first non-empty trimmed name (profile, then
/// homeserver), else the MXID localpart (`@ana:x` -> `ana`).
pub fn creator_title(
    profile_name: Option<&str>,
    homeserver_name: Option<&str>,
    user_id: &str,
) -> String {
    [profile_name, homeserver_name]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|n| !n.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let rest = user_id.strip_prefix('@').unwrap_or(user_id);
            rest.split(':').next().unwrap_or(rest).to_string()
        })
}

/// The user's homeserver display name, `None` on any error.
async fn display_name_from_homeserver(state: &SharedState, user_id: &str) -> Option<String> {
    let cfg = state.config();
    let url = format!(
        "{}/_matrix/client/v3/profile/{}/displayname",
        cfg.matrix.homeserver_url.trim_end_matches('/'),
        urlencoding::encode(user_id)
    );
    let resp = mm_core::http::shared()
        .get(&url)
        .timeout(std::time::Duration::from_secs(5))
        .send_timed(mm_core::http::DEP_SYNAPSE)
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    body.get("displayname")?.as_str().map(str::to_string)
}

/// Make sure the streamer has a `kind=creator` catalogue row and refresh its
/// title. Runs on every discoverable stream start. Best-effort.
pub async fn ensure_creator(state: &SharedState, user_id: &str) {
    let profile_name = match state.db.get_creator_profile(user_id).await {
        Ok(p) => p.map(|p| p.display_name),
        Err(e) => {
            tracing::warn!(user_id, error = %e, "catalogue: creator profile lookup failed");
            None
        }
    };
    let has_profile_name = profile_name.as_deref().is_some_and(|n| !n.trim().is_empty());
    let homeserver_name = if has_profile_name {
        None
    } else {
        display_name_from_homeserver(state, user_id).await
    };
    let title = creator_title(profile_name.as_deref(), homeserver_name.as_deref(), user_id);
    let origin = state.config().matrix.server_name.clone();
    let entry = mm_db::catalog_db::creator_entry(&origin, user_id, &title);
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
    let mut encrypted = std::collections::HashSet::new();
    for room in listed.iter().filter(|r| mm_rooms.contains(&r.room_id)) {
        match state.hs_client.check_room_encrypted(&room.room_id).await {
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
}
