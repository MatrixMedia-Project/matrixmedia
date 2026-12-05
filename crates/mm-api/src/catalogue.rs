//! Public catalogue writers (V070, task C1 / TWITCH-41).
//!
//! Thin best-effort helpers over `mm_db::catalog_db`: every failure is
//! logged, never propagated — discovery must not break stream create,
//! end, or recording finalisation.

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
