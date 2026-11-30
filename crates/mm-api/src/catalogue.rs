//! Public catalogue writers (V070, task C1 / TWITCH-41).
//!
//! Thin best-effort helpers over `mm_db::catalog_db`: every failure is
//! logged, never propagated — discovery must not break stream create,
//! end, or recording finalisation.

use mm_db::catalog_db;
use mm_db::models::Stream;

use crate::state::SharedState;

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

/// Write the VOD catalogue entry for a finished recording (same stream
/// metadata, kind=vod). Skipped silently for unlisted/E2EE streams.
pub async fn upsert_vod_for_recording(
    state: &SharedState,
    stream: &Stream,
    recording_id: &str,
    title: Option<&str>,
    thumbnail_hint: Option<String>,
) {
    let Some(pool) = state.pg_pool.as_ref() else {
        return;
    };
    if !stream.discoverable || stream.e2ee_enabled {
        return;
    }
    let category_slug = match stream.category_id {
        Some(cid) => category_slug(state, cid).await,
        None => None,
    };
    let entry = mm_db::models::CatalogueEntry {
        origin_server: state.config().matrix.server_name.clone(),
        kind: "vod".to_string(),
        resource_id: recording_id.to_string(),
        room_id: None,
        host_user_id: Some(stream.host_user_id.clone()),
        title: title.map(str::to_string).or_else(|| stream.title.clone()),
        category_slug,
        tags: stream.tags.clone(),
        language: stream.language.clone(),
        content_rating: stream.content_rating.clone(),
        min_tier_level: stream.min_tier_level,
        status: "available".to_string(),
        thumbnail_hint,
        viewer_count: 0,
        provenance: "local".to_string(),
        updated_at: chrono::Utc::now(),
    };
    if let Err(e) = catalog_db::upsert_entry(pool, &entry).await {
        tracing::warn!(recording_id, error = %e, "catalogue vod upsert failed");
    }
}

/// Remove a stream's live catalogue entry (stream ended).
pub async fn tombstone_live(state: &SharedState, stream: &Stream) {
    let Some(pool) = state.pg_pool.as_ref() else {
        return;
    };
    let origin = state.config().matrix.server_name.clone();
    if let Err(e) = catalog_db::tombstone(pool, &origin, "live", &stream.id).await {
        tracing::warn!(stream_id = %stream.id, error = %e, "catalogue live tombstone failed");
    }
}
