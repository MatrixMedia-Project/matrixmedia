//! Federation catalogue sync (task F3 / TWITCH-52).
//!
//! `GET /_mm/federation/v1/catalog?since=<rfc3339>&limit=` returns the
//! local public catalogue delta (upserts + tombstones) to allow-listed
//! peer servers. Trust model for v1: the caller must send
//! `x-mm-origin-server: <server_name>` and that server must be on
//! `federation.allow_list` (deny always wins); with an empty allow
//! list the endpoint is closed. Peer base URLs are discovered via the
//! peer's own well-known (see `pull_peer`).
//!
//! The puller (`pull_peers`) is invoked on a timer from mm-server
//! startup for every allow-listed, non-denied peer.

use axum::{
    Json, Router,
    extract::{Query, State},
    http::HeaderMap,
    routing::get,
};
use serde::{Deserialize, Serialize};

use mm_core::config::FederationConfig;
use mm_core::error::{ErrorCode, MMError};
use mm_core::federation::{is_allow_listed, is_deny_listed};

use crate::error::ApiError;
use crate::state::SharedState;

#[derive(Debug, Deserialize)]
pub struct CatalogQuery {
    pub since: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TombstoneResponse {
    pub origin_server: String,
    pub kind: String,
    pub resource_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CatalogResponse {
    pub entries: Vec<mm_db::models::CatalogueEntry>,
    pub tombstones: Vec<TombstoneResponse>,
    pub next_since: String,
}

/// Categories are local to each server (every server has its own list;
/// slugs match across servers), so they are never sent to or accepted from
/// a peer.
pub(crate) fn exportable(kind: &str) -> bool {
    kind != "category"
}

/// Drop the non-exportable entries from a page. The cursor is the last entry
/// of the UNFILTERED page, so a page made only of categories still advances
/// the peer's cursor instead of stalling on it.
fn export_page(
    page: Vec<mm_db::models::CatalogueEntry>,
) -> (Vec<mm_db::models::CatalogueEntry>, chrono::DateTime<chrono::Utc>) {
    let next_since = page
        .last()
        .map(|e| e.updated_at)
        .unwrap_or_else(chrono::Utc::now);
    let kept = page.into_iter().filter(|e| exportable(&e.kind)).collect();
    (kept, next_since)
}

/// Is `origin` allowed to pull our catalogue? Deny wins; an empty
/// allow list closes the endpoint entirely.
pub fn origin_allowed(state: &SharedState, origin: &str) -> bool {
    may_pull(&state.config().federation, origin)
}

fn may_pull(fed: &FederationConfig, origin: &str) -> bool {
    !is_deny_listed(origin, &fed.deny_list) && is_allow_listed(origin, &fed.allow_list)
}

async fn get_catalog(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<CatalogResponse>, ApiError> {
    let origin = headers
        .get("x-mm-origin-server")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !origin_allowed(&state, origin) {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "catalogue pulls are allow-list only",
        )
        .into());
    }
    let pool = crate::guards::catalogue_pool(&state);
    let since = query
        .since
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&chrono::Utc))
        .unwrap_or_else(|| chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).expect("epoch"));
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);

    let local_origin = state.config().matrix.server_name.clone();
    let (entries, next_since) =
        export_page(mm_db::catalog_db::list_since(pool, &local_origin, since, limit).await?);
    let tombstones = mm_db::catalog_db::list_tombstones_since(pool, since, limit)
        .await?
        .into_iter()
        .filter(|(_, kind, _)| exportable(kind))
        .map(|(origin_server, kind, resource_id)| TombstoneResponse {
            origin_server,
            kind,
            resource_id,
        })
        .collect();

    Ok(Json(CatalogResponse {
        entries,
        tombstones,
        next_since: next_since.to_rfc3339(),
    }))
}

/// [`pull_peer`] for each of `peers`. A failure is logged, and the next peer comes.
pub async fn pull_peers(state: &SharedState, peers: &[String]) {
    for peer in peers {
        match pull_peer(state, peer).await {
            Ok(n) if n > 0 => tracing::info!(peer, applied = n, "catalogue pull applied"),
            Ok(_) => {}
            Err(e) => tracing::warn!(peer, error = %e, "catalogue pull failed"),
        }
    }
}

/// Pull one peer's delta into our catalogue. Entries are written with
/// their own origin (never rewritten to us); tombstones delete.
pub async fn pull_peer(state: &SharedState, peer: &str) -> Result<usize, MMError> {
    let pool = crate::guards::catalogue_pool(state);
    if !origin_allowed(state, peer) {
        return Ok(0);
    }
    let local = state.config().matrix.server_name.clone();
    let wk: serde_json::Value = mm_core::http::shared()
        .get(format!("https://matrix.{peer}/.well-known/matrix/matrixmedia"))
        .send()
        .await
        .map_err(|e| MMError::Internal(format!("well-known fetch failed: {e}")))?
        .json()
        .await
        .map_err(|e| MMError::Internal(format!("well-known parse failed: {e}")))?;
    let base = wk
        .pointer("/mm_server/base_url")
        .and_then(|b| b.as_str())
        .ok_or_else(|| MMError::Internal("peer well-known has no base_url".to_string()))?;

    let since = mm_db::catalog_db::peer_cursor(pool, peer).await?;
    let resp: CatalogResponse = mm_core::http::shared()
        .get(format!(
            "{base}/_mm/federation/v1/catalog?since={}&limit=500",
            urlencoding::encode(&since.to_rfc3339())
        ))
        .header("x-mm-origin-server", &local)
        .send()
        .await
        .map_err(|e| MMError::Internal(format!("catalog pull failed: {e}")))?
        .json()
        .await
        .map_err(|e| MMError::Internal(format!("catalog parse failed: {e}")))?;

    let mut applied = 0usize;
    for entry in &resp.entries {
        if entry.origin_server != peer || !exportable(&entry.kind) {
            continue; // a peer may only speak for itself; categories stay local
        }
        mm_db::catalog_db::upsert_entry(pool, entry).await?;
        applied += 1;
    }
    for t in &resp.tombstones {
        if t.origin_server != peer || !exportable(&t.kind) {
            continue;
        }
        mm_db::catalog_db::tombstone(pool, &t.origin_server, &t.kind, &t.resource_id).await?;
        applied += 1;
    }
    let next = chrono::DateTime::parse_from_rfc3339(&resp.next_since)
        .map(|d| d.with_timezone(&chrono::Utc))
        .unwrap_or(since);
    mm_db::catalog_db::set_peer_cursor(pool, peer, next).await?;

    // F4 interop: also mirror the peer's Matrix public rooms as
    // kind=room catalogue rows. Best-effort — many homeservers refuse
    // unauthenticated directory reads, and that must not fail the pull.
    match pull_public_rooms(state, peer).await {
        Ok(n) if n > 0 => tracing::info!(peer, rooms = n, "public rooms mirrored"),
        Ok(_) => {}
        Err(e) => tracing::debug!(peer, error = %e, "public rooms mirror skipped"),
    }
    Ok(applied)
}

/// Fetch a peer homeserver's public room directory (client-server
/// `POST /_matrix/client/v3/publicRooms`) and mirror rooms into the
/// catalogue with `provenance = "publicrooms"`.
pub async fn pull_public_rooms(state: &SharedState, peer: &str) -> Result<usize, MMError> {
    let pool = crate::guards::catalogue_pool(state);
    let resp: serde_json::Value = mm_core::http::shared()
        .post(format!("https://matrix.{peer}/_matrix/client/v3/publicRooms"))
        .json(&serde_json::json!({ "limit": 100, "server": peer }))
        .send()
        .await
        .map_err(|e| MMError::Internal(format!("publicRooms fetch failed: {e}")))?
        .json()
        .await
        .map_err(|e| MMError::Internal(format!("publicRooms parse failed: {e}")))?;
    let Some(chunk) = resp.get("chunk").and_then(|c| c.as_array()) else {
        return Ok(0);
    };
    let mut applied = 0usize;
    for room in chunk {
        let Some(room_id) = room.get("room_id").and_then(|r| r.as_str()) else {
            continue;
        };
        let entry = mm_db::models::CatalogueEntry {
            origin_server: peer.to_string(),
            kind: "room".to_string(),
            resource_id: room_id.to_string(),
            room_id: Some(room_id.to_string()),
            host_user_id: None,
            title: room
                .get("name")
                .and_then(|n| n.as_str())
                .map(str::to_string),
            category_slug: None,
            tags: Vec::new(),
            language: None,
            content_rating: "general".to_string(),
            min_tier_level: None,
            status: "available".to_string(),
            thumbnail_hint: None,
            viewer_count: 0,
            provenance: "publicrooms".to_string(),
            updated_at: chrono::Utc::now(),
        };
        mm_db::catalog_db::upsert_entry(pool, &entry).await?;
        applied += 1;
    }
    Ok(applied)
}

#[derive(Debug, Deserialize)]
pub struct FederationSearchQuery {
    pub q: String,
    pub limit: Option<i64>,
}

/// Provider search (S5): the same catalogue search our own clients
/// use, exposed to allow-listed peers / external index providers.
async fn get_federation_search(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(query): Query<FederationSearchQuery>,
) -> Result<Json<Vec<mm_db::models::CatalogueEntry>>, ApiError> {
    let origin = headers
        .get("x-mm-origin-server")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !origin_allowed(&state, origin) {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "federation search is allow-list only",
        )
        .into());
    }
    let pool = crate::guards::catalogue_pool(&state);
    let local_origin = state.config().matrix.server_name.clone();
    let entries = mm_db::catalog_db::search(
        pool, &local_origin, &query.q, None, None, None, None, origin, false,
        query.limit.unwrap_or(50).clamp(1, 200), 0,
    )
    .await?;
    // Categories are local-only: never handed to a peer.
    let entries: Vec<_> = entries
        .into_iter()
        .filter(|e| exportable(&e.kind))
        .collect();
    Ok(Json(entries))
}

pub fn routes(state: SharedState) -> Router {
    Router::new()
        .route("/catalog", get(get_catalog))
        .route("/search", get(get_federation_search))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(kind: &str, at: i64) -> mm_db::models::CatalogueEntry {
        mm_db::models::CatalogueEntry {
            origin_server: "x".into(),
            kind: kind.into(),
            resource_id: kind.into(),
            room_id: None,
            host_user_id: None,
            title: None,
            category_slug: None,
            tags: vec![],
            language: None,
            content_rating: "general".into(),
            min_tier_level: None,
            status: "available".into(),
            thumbnail_hint: None,
            viewer_count: 0,
            provenance: "local".into(),
            updated_at: chrono::DateTime::<chrono::Utc>::from_timestamp(at, 0).unwrap(),
        }
    }

    #[test]
    fn a_denied_server_may_not_pull_however_its_name_is_written() {
        let fed = |allow: &[&str], deny: &[&str]| FederationConfig {
            allow_list: allow.iter().map(|s| s.to_string()).collect(),
            deny_list: deny.iter().map(|s| s.to_string()).collect(),
            ..FederationConfig::default()
        };
        let both = fed(&["peer.example", "peer.example:8448"], &["Peer.example"]);
        for origin in ["peer.example", "PEER.example", "peer.example:8448"] {
            assert!(!may_pull(&both, origin), "{origin}");
        }
        let allowed = fed(&["Peer.example"], &["other.example"]);
        assert!(may_pull(&allowed, "peer.example"));
        assert!(!may_pull(&allowed, "peer.example:8448"));
        assert!(
            !may_pull(&fed(&[], &[]), "peer.example"),
            "closed without an allow list"
        );
        assert!(!may_pull(&allowed, ""), "no server named");
    }

    #[test]
    fn categories_are_not_exported() {
        assert!(!exportable("category"));
        assert!(exportable("room"));
        assert!(exportable("live"));
    }

    #[test]
    fn page_cursor_comes_from_the_unfiltered_page() {
        let t = |s: i64| chrono::DateTime::<chrono::Utc>::from_timestamp(s, 0).unwrap();
        let (kept, next) = export_page(vec![mk("category", 5), mk("category", 9)]);
        assert!(kept.is_empty());
        assert_eq!(next, t(9), "cursor must pass the filtered-out categories");

        let (kept, next) = export_page(vec![mk("room", 5), mk("category", 9)]);
        assert_eq!(kept.len(), 1);
        assert_eq!(next, t(9));

        let (kept, next) = export_page(vec![]);
        assert!(kept.is_empty());
        assert!(next > t(1), "an empty page falls back to now");
    }
}
