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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creator_title_prefers_profile_then_homeserver_then_localpart() {
        assert_eq!(creator_title(Some("Ana"), Some("A"), "@ana:x"), "Ana");
        assert_eq!(creator_title(None, Some(" A "), "@ana:x"), "A");
        assert_eq!(creator_title(Some(""), None, "@ana:x"), "ana");
        assert_eq!(creator_title(Some("  "), Some(""), "@ana:x"), "ana");
    }
}
