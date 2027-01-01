//! Discovery API handlers (Phase 7c).
//!
//! Provides trending, personalized, creator browsing, category listing,
//! and related stream endpoints. All endpoints check
//! `state.config().monetization.enabled` and return 501 when off.

use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde::{Deserialize, Serialize};

use std::sync::Arc;

use mm_core::error::{ErrorCode, MMError};

use crate::error::ApiError;
use crate::guards::{catalogue_pool, payments_pool, require_monetization};
use crate::middleware::AuthUser;
use crate::state::SharedState;
use mm_db::models::{ContentCategory, CreatorFollow, CreatorProfile};
use mm_recommendations::DiscoveryService;
use mm_recommendations::trending::TrendingEngine;

// ---------------------------------------------------------------------------
// GET /discover/trending
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct TrendingQuery {
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct TrendingResponse {
    pub streams: Vec<TrendingStreamResponse>,
}

#[derive(Debug, Serialize)]
pub struct TrendingStreamResponse {
    pub stream_id: String,
    pub title: Option<String>,
    pub host_user_id: String,
    pub viewer_count: i32,
    pub trending_score: f64,
}

/// The shared trending engine, or a 503 if monetization is off.
///
/// Handlers must NOT build their own — the engine's 5-minute cache and its
/// `mm_trending_cache` table rewrite are per-instance, so a fresh engine means a cold
/// cache and a full recalculation on every request.
fn trending_engine(state: &SharedState) -> Result<Arc<TrendingEngine>, ApiError> {
    state.trending_engine.clone().ok_or_else(|| {
        MMError::api(
            ErrorCode::Internal,
            "trending engine unavailable (monetization disabled)",
        )
        .into()
    })
}

/// Return trending streams, sorted by trending score descending.
pub async fn get_trending(
    State(state): State<SharedState>,
    Query(query): Query<TrendingQuery>,
) -> Result<Json<TrendingResponse>, ApiError> {
    require_monetization(&state)?;
    let pool = payments_pool(&state)?;
    let limit = query.limit.unwrap_or(20).clamp(1, 100);

    let engine = trending_engine(&state)?;
    let trending = engine.get_trending(limit).await;

    let streams = trending
        .into_iter()
        .map(|ts| TrendingStreamResponse {
            stream_id: ts.stream_id,
            title: ts.title,
            host_user_id: ts.host_user_id,
            viewer_count: ts.viewer_count,
            trending_score: ts.trending_score,
        })
        .collect();

    Ok(Json(TrendingResponse { streams }))
}

// ---------------------------------------------------------------------------
// GET /discover/for-you
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ForYouQuery {
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ForYouResponse {
    pub items: Vec<DiscoveryItemResponse>,
}

#[derive(Debug, Serialize)]
pub struct DiscoveryItemResponse {
    pub stream_id: String,
    pub title: Option<String>,
    pub host_user_id: String,
    pub viewer_count: i32,
    pub score: f64,
    pub reason: String,
}

/// Return a personalized "for-you" feed.
///
/// Composition: 80% from followed creators, 10% trending, 10% discovery.
pub async fn get_for_you(
    auth: AuthUser,
    State(state): State<SharedState>,
    Query(query): Query<ForYouQuery>,
) -> Result<Json<ForYouResponse>, ApiError> {
    require_monetization(&state)?;
    let pool = payments_pool(&state)?;
    let limit = query.limit.unwrap_or(20).clamp(1, 100);

    let engine = trending_engine(&state)?;
    let discovery = DiscoveryService::new(
        pool.clone(),
        engine,
        state.config().matrix.server_name.clone(),
    );

    let items = discovery.for_you(auth.user_id.0.as_str(), limit).await;

    // Impression logging (R2): first-party only, spawned best-effort.
    {
        let pool = catalogue_pool(&state).clone();
        let user = auth.user_id.0.clone();
        let ids: Vec<String> = items.iter().map(|i| i.stream_id.clone()).collect();
        tokio::spawn(async move {
            let _ = mm_db::catalog_db::record_impressions(
                &pool,
                &user,
                "for_you",
                "for_you_v1",
                &ids,
            )
            .await;
        });
    }

    let response_items = items
        .into_iter()
        .map(|item| DiscoveryItemResponse {
            stream_id: item.stream_id,
            title: item.title,
            host_user_id: item.host_user_id,
            viewer_count: item.viewer_count,
            score: item.score,
            reason: serde_json::to_value(&item.reason)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_else(|| "unknown".to_string()),
        })
        .collect();

    Ok(Json(ForYouResponse {
        items: response_items,
    }))
}

// ---------------------------------------------------------------------------
// GET /discover/creators
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CreatorListQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct CreatorListResponse {
    pub creators: Vec<CreatorSummary>,
}

#[derive(Debug, Serialize)]
pub struct CreatorSummary {
    pub user_id: String,
    pub display_name: String,
    pub onboarding_complete: bool,
    pub created_at: String,
}

/// Browse onboarded creators.
pub async fn list_creators(
    State(state): State<SharedState>,
    Query(query): Query<CreatorListQuery>,
) -> Result<Json<CreatorListResponse>, ApiError> {
    require_monetization(&state)?;

    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let offset = query.offset.unwrap_or(0).max(0);

    let profiles: Vec<CreatorProfile> = state.db.list_creators(limit, offset).await?;

    let creators = profiles
        .into_iter()
        .map(|p| CreatorSummary {
            user_id: p.user_id,
            display_name: p.display_name,
            onboarding_complete: p.onboarding_complete,
            created_at: p.created_at.to_rfc3339(),
        })
        .collect();

    Ok(Json(CreatorListResponse { creators }))
}

// ---------------------------------------------------------------------------
// GET /discover/categories
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct CategoriesResponse {
    pub categories: Vec<CategoryResponse>,
}

#[derive(Debug, Serialize)]
pub struct CategoryResponse {
    pub id: uuid::Uuid,
    pub name: String,
    pub description: Option<String>,
    pub icon_url: Option<String>,
    pub display_order: i32,
    pub slug: Option<String>,
}

/// List content categories for browsing.
pub async fn list_categories(
    State(state): State<SharedState>,
) -> Result<Json<CategoriesResponse>, ApiError> {
    let categories: Vec<ContentCategory> = state.db.get_categories().await?;

    let response = categories
        .into_iter()
        .map(|c| CategoryResponse {
            id: c.id,
            name: c.name,
            description: c.description,
            icon_url: c.icon_url,
            display_order: c.display_order,
            slug: c.slug,
        })
        .collect();

    Ok(Json(CategoriesResponse {
        categories: response,
    }))
}

// ---------------------------------------------------------------------------
// GET /discover/categories/{slug}
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CategoryPageQuery {
    pub tag: Option<String>,
    pub lang: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct CategoryItemResponse {
    pub kind: String,
    pub id: String,
    pub stream_id: Option<String>,
    pub host_user_id: String,
    pub title: Option<String>,
    pub tags: Vec<String>,
    pub language: Option<String>,
    pub content_rating: String,
    pub live: bool,
}

#[derive(Debug, Serialize)]
pub struct CategoryPageResponse {
    pub category: CategoryResponse,
    pub items: Vec<CategoryItemResponse>,
}

/// One category page for a signed-in user: live streams first, then
/// recordings, optionally narrowed by tag and/or language (A4). Items come
/// from the public catalogue through `catalog_db::search`, so every
/// catalogue and query-time gate applies (listed channels only, no hidden or
/// deleted recordings, no suspended or blocking hosts, no mature content).
pub async fn get_category_page(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(slug): Path<String>,
    Query(query): Query<CategoryPageQuery>,
) -> Result<Json<CategoryPageResponse>, ApiError> {
    let pool = catalogue_pool(&state);
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let local_origin = state.config().matrix.server_name.clone();
    let tag = query.tag.as_deref().map(|t| t.trim().to_lowercase());

    let categories = state.db.get_categories().await?;
    let category = categories
        .into_iter()
        .find(|c| c.slug.as_deref() == Some(slug.as_str()))
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "category not found"))?;

    let mut items: Vec<CategoryItemResponse> = Vec::new();
    for kind in ["live", "vod"] {
        let remaining = limit - items.len() as i64;
        if remaining <= 0 {
            break;
        }
        // An empty query matches every catalogued item that passes the filters.
        let entries = mm_db::catalog_db::search(
            pool,
            &local_origin,
            "",
            Some(kind),
            Some(slug.as_str()),
            tag.as_deref(),
            query.lang.as_deref(),
            auth.user_id.0.as_str(),
            false,
            remaining,
            0,
        )
        .await?;
        items.extend(entries.into_iter().map(|e| {
            let live = e.kind == "live";
            CategoryItemResponse {
                // A live row's id is its stream id; a vod row does not carry its stream's.
                stream_id: live.then(|| e.resource_id.clone()),
                kind: e.kind,
                id: e.resource_id,
                host_user_id: e.host_user_id.unwrap_or_default(),
                title: e.title,
                tags: e.tags,
                language: e.language,
                content_rating: e.content_rating,
                live,
            }
        }));
    }

    Ok(Json(CategoryPageResponse {
        category: CategoryResponse {
            id: category.id,
            name: category.name,
            description: category.description,
            icon_url: category.icon_url,
            display_order: category.display_order,
            slug: category.slug,
        },
        items,
    }))
}

// ---------------------------------------------------------------------------
// GET /discover/search
// ---------------------------------------------------------------------------

/// Query parameters of `GET /discover/search`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SearchQuery {
    /// The search text. Empty or absent browses: with `type` or `category` it lists
    /// what they select; with neither it returns no results.
    #[serde(default)]
    #[param(required = false)]
    pub q: String,
    /// Result kind: `live`, `vod`, `room`, `creator` or `category`. Blank = any.
    #[serde(rename = "type")]
    #[param(rename = "type")]
    pub kind: Option<String>,
    /// Category slug. Blank = any.
    pub category: Option<String>,
    /// One tag (lowercased).
    pub tag: Option<String>,
    /// BCP-47 language tag.
    pub lang: Option<String>,
    /// Explicit per-request opt-in to mature-labelled results.
    pub mature: Option<bool>,
    /// Page size, 1-50 (default 20).
    pub limit: Option<i64>,
    /// The `next_cursor` of the previous page.
    pub cursor: Option<i64>,
}

/// One search result.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SearchResultResponse {
    /// `live`, `vod`, `room`, `creator` or `category`.
    pub kind: String,
    /// The resource id: stream id, recording id, room id, user id or category slug.
    pub id: String,
    pub origin_server: String,
    /// `null` when `locked`.
    pub room_id: Option<String>,
    pub host_user_id: Option<String>,
    pub title: Option<String>,
    /// Category slug.
    pub category: Option<String>,
    pub tags: Vec<String>,
    pub language: Option<String>,
    /// `general` or `mature`.
    pub content_rating: String,
    pub live: bool,
    /// The requester is below the result's tier gate: no room id, show a paywall.
    /// Never for the host's own broadcasts and recordings.
    pub locked: bool,
    /// The row's tier gate (`None` = free), whether or not the requester is
    /// below it, so a locked card can name the tier that opens it.
    pub min_tier_level: Option<i32>,
    pub thumbnail_hint: Option<String>,
}

/// Response for `GET /discover/search`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SearchResponse {
    pub results: Vec<SearchResultResponse>,
    /// Pass as `cursor` for the next page; `null` when there is none.
    pub next_cursor: Option<i64>,
}

/// Search the public catalogue (S1+S2): live broadcasts, VOD, rooms,
/// creators, categories. Safety gates run in the query (blocks, mature
/// filter, visibility gates); tier-gated entries return `locked` with no
/// playable URL and their `min_tier_level`.
///
/// Browse: an empty or absent `q` lists every row that `type` and/or
/// `category` select, live first, newest first (a "Live now" list with
/// `type=live`, a category page with `category=<slug>`), through the same
/// gates and without trending's cache. With neither filter it returns no
/// results. A blank filter counts as absent.
#[utoipa::path(
    get,
    path = "/discover/search",
    tag = "discovery",
    params(SearchQuery),
    responses(
        (status = 200, description = "Search results (empty when `q` is empty and neither `type` nor `category` is given)", body = SearchResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = mm_core::error::ErrorResponse),
        (status = 429, description = "Per-user search rate limit exceeded (MM_RATE_LIMITED)", body = mm_core::error::ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
pub async fn search_catalogue(
    auth: AuthUser,
    State(state): State<SharedState>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<SearchResponse>, ApiError> {
    let pool = catalogue_pool(&state);
    // Per-user limit, keyed on the MXID and read live from config. It runs before the
    // empty-query early return so that path cannot be used to hammer the endpoint.
    let per_minute = state.config().server.search_rate_limit_per_minute;
    if state.search_limiter.allow(&auth.user_id.0, per_minute).is_err() {
        return Err(ApiError(MMError::api(
            ErrorCode::RateLimited,
            "search rate limit exceeded",
        )));
    }
    let q = query.q.trim().to_string();
    let kind = query
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty());
    let category = query
        .category
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    // An empty query browses what `type` or `category` select; with neither, nothing.
    if q.is_empty() && kind.is_none() && category.is_none() {
        return Ok(Json(SearchResponse {
            results: Vec::new(),
            next_cursor: None,
        }));
    }
    let limit = query.limit.unwrap_or(20).clamp(1, 50);
    let offset = query.cursor.unwrap_or(0).max(0);

    let local_origin = state.config().matrix.server_name.clone();
    let entries = mm_db::catalog_db::search(
        pool,
        &local_origin,
        &q,
        kind,
        category,
        query.tag.as_deref().map(|t| t.trim().to_lowercase()).as_deref(),
        query.lang.as_deref(),
        auth.user_id.0.as_str(),
        query.mature.unwrap_or(false),
        limit + 1,
        offset,
    )
    .await?;

    let has_more = entries.len() as i64 > limit;
    let mut results = Vec::new();
    for entry in entries.into_iter().take(limit as usize) {
        // Locked = tier gate above the requester's tier for that creator. Hosts have no
        // subscription to themselves, so what they made is never locked for them.
        let locked = match (entry.min_tier_level, &entry.host_user_id) {
            (Some(gate), Some(host)) if gate > 0 && *host != auth.user_id.0 => {
                let tier = crate::follow_rooms::follower_tier_level(
                    state.db.as_ref(),
                    auth.user_id.0.as_str(),
                    host,
                )
                .await
                .unwrap_or(0);
                tier < gate
            }
            _ => false,
        };
        results.push(SearchResultResponse {
            kind: entry.kind.clone(),
            id: entry.resource_id,
            origin_server: entry.origin_server,
            room_id: if locked { None } else { entry.room_id },
            host_user_id: entry.host_user_id,
            title: entry.title,
            category: entry.category_slug,
            tags: entry.tags,
            language: entry.language,
            content_rating: entry.content_rating,
            live: entry.kind == "live",
            locked,
            min_tier_level: entry.min_tier_level,
            thumbnail_hint: entry.thumbnail_hint,
        });
    }

    Ok(Json(SearchResponse {
        results,
        next_cursor: if has_more { Some(offset + limit) } else { None },
    }))
}

// ---------------------------------------------------------------------------
// GET /discover/skeleton  (R6 provider contract, reference serving)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct SkeletonItem {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct SkeletonResponse {
    pub ranker: String,
    pub items: Vec<SkeletonItem>,
}

/// The external-ranker contract (R6): an ordered list of catalogue
/// ids + reasons, nothing else. A consuming server hydrates these ids
/// from its own catalogue and re-applies every safety gate before
/// serving. This server also serves its own skeleton as the reference
/// provider.
pub async fn get_skeleton(
    auth: AuthUser,
    State(state): State<SharedState>,
    Query(query): Query<ForYouQuery>,
) -> Result<Json<SkeletonResponse>, ApiError> {
    require_monetization(&state)?;
    let pool = payments_pool(&state)?;
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let engine = trending_engine(&state)?;
    let discovery = DiscoveryService::new(
        pool.clone(),
        engine,
        state.config().matrix.server_name.clone(),
    );
    let items = discovery.for_you(auth.user_id.0.as_str(), limit).await;
    Ok(Json(SkeletonResponse {
        ranker: "for_you_v1".to_string(),
        items: items
            .into_iter()
            .map(|i| SkeletonItem {
                id: i.stream_id,
                reason: format!("{:?}", i.reason).to_lowercase(),
            })
            .collect(),
    }))
}

// ---------------------------------------------------------------------------
// GET /discover/continue-watching
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct ContinueWatchingItem {
    pub recording_id: String,
    pub stream_id: String,
    pub host_user_id: String,
    pub title: Option<String>,
    pub watched_secs: i32,
    pub duration_ms: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct ContinueWatchingResponse {
    pub items: Vec<ContinueWatchingItem>,
}

/// Recordings the user started but did not finish (latest view per
/// recording, watched less than the recording's duration). Local data
/// only — nothing here leaves the homeserver.
pub async fn continue_watching(
    auth: AuthUser,
    State(state): State<SharedState>,
    Query(query): Query<ForYouQuery>,
) -> Result<Json<ContinueWatchingResponse>, ApiError> {
    require_monetization(&state)?;
    let pool = payments_pool(&state)?;
    let limit = query.limit.unwrap_or(20).clamp(1, 100) as i64;

    let rows: Vec<(String, String, String, Option<String>, Option<i32>, Option<i64>)> =
        sqlx::query_as(&format!(
            "SELECT r.id, r.stream_id, r.host_user_id, r.title,
                    v.duration_secs, r.duration_ms
             FROM mm_recordings r
             JOIN (
                 SELECT stream_id, MAX(created_at) AS last_view,
                        MAX(duration_secs) AS duration_secs
                 FROM mm_user_interactions
                 WHERE user_id = $1 AND action_type = 'view'
                 GROUP BY stream_id
             ) v ON v.stream_id = r.stream_id
             WHERE (r.duration_ms IS NULL
                    OR COALESCE(v.duration_secs, 0) * 1000 < r.duration_ms)
               AND {}
             ORDER BY v.last_view DESC
             LIMIT $2",
            mm_db::blocked_channels::not_blocked_sql("r")
        ))
        .bind(auth.user_id.0.as_str())
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(|e| MMError::Internal(format!("continue-watching query failed: {e}")))?;

    Ok(Json(ContinueWatchingResponse {
        items: rows
            .into_iter()
            .map(|(recording_id, stream_id, host, title, watched, duration_ms)| {
                ContinueWatchingItem {
                    recording_id,
                    stream_id,
                    host_user_id: host,
                    title,
                    watched_secs: watched.unwrap_or(0),
                    duration_ms,
                }
            })
            .collect(),
    }))
}

// ---------------------------------------------------------------------------
// GET|PUT /discover/prefs
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub struct DiscoveryPrefsRequest {
    pub personalisation: bool,
}

/// Read my discovery personalisation preference (R3 opt-out).
pub async fn get_discovery_prefs(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<DiscoveryPrefsRequest>, ApiError> {
    require_monetization(&state)?;
    let pool = catalogue_pool(&state);
    let personalisation =
        mm_db::catalog_db::get_personalisation(pool, auth.user_id.0.as_str()).await?;
    Ok(Json(DiscoveryPrefsRequest { personalisation }))
}

/// Set my discovery personalisation preference. Off = plain trending /
/// chronological ranking, no affinity use of my history.
pub async fn set_discovery_prefs(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(body): Json<DiscoveryPrefsRequest>,
) -> Result<Json<DiscoveryPrefsRequest>, ApiError> {
    require_monetization(&state)?;
    let pool = catalogue_pool(&state);
    mm_db::catalog_db::set_personalisation(pool, auth.user_id.0.as_str(), body.personalisation)
        .await?;
    Ok(Json(body))
}

// ---------------------------------------------------------------------------
// GET /streams/{id}/related
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct RelatedQuery {
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct RelatedResponse {
    pub items: Vec<DiscoveryItemResponse>,
}

/// Return streams related to a given stream (same creator + trending).
pub async fn get_related(
    State(state): State<SharedState>,
    Path(stream_id): Path<String>,
    Query(query): Query<RelatedQuery>,
) -> Result<Json<RelatedResponse>, ApiError> {
    require_monetization(&state)?;
    let pool = payments_pool(&state)?;
    let limit = query.limit.unwrap_or(10).clamp(1, 50);

    let engine = trending_engine(&state)?;
    let discovery = DiscoveryService::new(
        pool.clone(),
        engine,
        state.config().matrix.server_name.clone(),
    );

    let items = discovery.related(&stream_id, limit).await;

    let response_items = items
        .into_iter()
        .map(|item| DiscoveryItemResponse {
            stream_id: item.stream_id,
            title: item.title,
            host_user_id: item.host_user_id,
            viewer_count: item.viewer_count,
            score: item.score,
            reason: serde_json::to_value(&item.reason)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_else(|| "unknown".to_string()),
        })
        .collect();

    Ok(Json(RelatedResponse {
        items: response_items,
    }))
}

// ---------------------------------------------------------------------------
// POST /discover/interactions
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct RecordInteractionRequest {
    pub stream_id: String,
    pub action_type: String,
    pub view_duration_secs: Option<i32>,
}

#[derive(Debug, Serialize)]
pub struct RecordInteractionResponse {
    pub id: uuid::Uuid,
    pub action_type: String,
    pub stream_id: String,
}

/// Record a user interaction signal (view, like, share).
pub async fn record_interaction(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<RecordInteractionRequest>,
) -> Result<Json<RecordInteractionResponse>, ApiError> {
    require_monetization(&state)?;

    // M6: Normalize action_type (case-insensitive validation)
    let action = mm_core::validation::normalize_action_type(&req.action_type)?;

    let interaction = state
        .db
        .record_interaction(
            auth.user_id.0.as_str(),
            &req.stream_id,
            &action,
            req.view_duration_secs,
        )
        .await?;

    Ok(Json(RecordInteractionResponse {
        id: interaction.id,
        action_type: interaction.action_type,
        stream_id: interaction.stream_id,
    }))
}

// ---------------------------------------------------------------------------
// GET /streams/{id}/interactions
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct InteractionSummaryResponse {
    pub stream_id: String,
    pub views: i64,
    pub likes: i64,
    pub shares: i64,
    pub liked_by_me: bool,
}

/// Per-action interaction counts for a stream, plus whether the caller
/// liked it. Lets clients render like counts instead of hardcoding zero.
pub async fn get_interactions(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(stream_id): Path<String>,
) -> Result<Json<InteractionSummaryResponse>, ApiError> {
    require_monetization(&state)?;

    let summary = state
        .db
        .interaction_summary(auth.user_id.0.as_str(), &stream_id)
        .await?;

    Ok(Json(InteractionSummaryResponse {
        stream_id,
        views: summary.views,
        likes: summary.likes,
        shares: summary.shares,
        liked_by_me: summary.liked_by_me,
    }))
}

// ---------------------------------------------------------------------------
// POST /discover/follow/{creator_user_id}
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct FollowResponse {
    pub user_id: String,
    pub creator_user_id: String,
    pub created_at: String,
}

/// Follow a creator.
pub async fn follow_creator(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(creator_user_id): Path<String>,
) -> Result<Json<FollowResponse>, ApiError> {
    require_monetization(&state)?;

    // A blocked user cannot follow (the same check runs again in
    // `ensure_follow_room`, here it refuses the follow itself).
    if state
        .db
        .is_blocked_by(&creator_user_id, auth.user_id.0.as_str())
        .await?
    {
        return Err(MMError::api(ErrorCode::Forbidden, "blocked by creator").into());
    }

    let follow: CreatorFollow = state
        .db
        .follow_creator(auth.user_id.0.as_str(), &creator_user_id)
        .await?;

    // Hidden follow room (V065): follow = join. Best-effort and spawned
    // so the follow response never waits on the homeserver; the fan-out
    // also ensures the room lazily before posting.
    {
        let state = state.clone();
        let follower = follow.user_id.clone();
        let creator = follow.creator_user_id.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::follow_rooms::ensure_follow_room(
                state.db.as_ref(),
                &state.hs_client,
                &follower,
                &creator,
            )
            .await
            {
                tracing::warn!(follower = %follower, creator = %creator, error = %e, "follow room ensure failed after follow");
            }
        });
    }

    Ok(Json(FollowResponse {
        user_id: follow.user_id,
        creator_user_id: follow.creator_user_id,
        created_at: follow.created_at.to_rfc3339(),
    }))
}

// ---------------------------------------------------------------------------
// DELETE /discover/follow/{creator_user_id}
// ---------------------------------------------------------------------------

/// Unfollow a creator.
pub async fn unfollow_creator(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(creator_user_id): Path<String>,
) -> Result<axum::http::StatusCode, ApiError> {
    require_monetization(&state)?;

    state
        .db
        .unfollow_creator(auth.user_id.0.as_str(), &creator_user_id)
        .await?;

    // Hidden follow room (V065): unfollow = leave (bot kicks). Spawned,
    // best-effort; the room itself is kept for a possible re-follow.
    {
        let state = state.clone();
        let follower = auth.user_id.0.clone();
        let creator = creator_user_id.clone();
        tokio::spawn(async move {
            crate::follow_rooms::teardown_follow_membership(
                state.db.as_ref(),
                &state.hs_client,
                &follower,
                &creator,
                crate::follow_rooms::LeaveMode::Kick,
            )
            .await;
        });
    }

    Ok(axum::http::StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Creator-side follower management (V065)
// DELETE /discover/followers/{user_id}  — remove a follower
// POST   /discover/block/{user_id}      — block (removes + bans)
// DELETE /discover/block/{user_id}      — unblock
// GET    /discover/notify-prefs         — read history preference
// PUT    /discover/notify-prefs         — set history preference
// ---------------------------------------------------------------------------

/// Remove one of my followers (owner-side unfollow).
pub async fn remove_follower(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(user_id): Path<String>,
) -> Result<axum::http::StatusCode, ApiError> {
    require_monetization(&state)?;

    state
        .db
        .unfollow_creator(&user_id, auth.user_id.0.as_str())
        .await?;

    let creator = auth.user_id.0.clone();
    let state2 = state.clone();
    tokio::spawn(async move {
        crate::follow_rooms::teardown_follow_membership(
            state2.db.as_ref(),
            &state2.hs_client,
            &user_id,
            &creator,
            crate::follow_rooms::LeaveMode::Kick,
        )
        .await;
    });

    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Block a user: drops their follow, bans them from my follow room, so they
/// cannot re-follow until unblocked, and ends the free tier they have with me.
pub async fn block_user(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(user_id): Path<String>,
) -> Result<axum::http::StatusCode, ApiError> {
    require_monetization(&state)?;

    state
        .db
        .block_user(auth.user_id.0.as_str(), &user_id)
        .await?;
    crate::monetization::end_free_of_blocked(&state, auth.user_id.0.as_str(), &user_id).await?;
    state
        .db
        .unfollow_creator(&user_id, auth.user_id.0.as_str())
        .await?;

    let creator = auth.user_id.0.clone();
    let state2 = state.clone();
    tokio::spawn(async move {
        crate::follow_rooms::teardown_follow_membership(
            state2.db.as_ref(),
            &state2.hs_client,
            &user_id,
            &creator,
            crate::follow_rooms::LeaveMode::Ban,
        )
        .await;
    });

    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Unblock a user (they may follow again; this does not re-add a follow).
pub async fn unblock_user(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(user_id): Path<String>,
) -> Result<axum::http::StatusCode, ApiError> {
    require_monetization(&state)?;

    state
        .db
        .unblock_user(auth.user_id.0.as_str(), &user_id)
        .await?;

    // Lift the room ban too, so a re-follow can be invited back in.
    if let Ok(Some(room)) = state
        .db
        .get_follow_room(&user_id, auth.user_id.0.as_str())
        .await
    {
        let state2 = state.clone();
        tokio::spawn(async move {
            let _ = state2.hs_client.unban_user(&room.room_id, &user_id).await;
        });
    }

    Ok(axum::http::StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NotifyPrefsRequest {
    pub history_visible: bool,
}

/// Read my follow-notification history preference (default: visible).
pub async fn get_notify_prefs(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<NotifyPrefsRequest>, ApiError> {
    require_monetization(&state)?;

    let history_visible = state
        .db
        .get_notify_history_visible(auth.user_id.0.as_str())
        .await?;

    Ok(Json(NotifyPrefsRequest { history_visible }))
}

/// Set my follow-notification history preference (applies to follow
/// rooms created after the change).
pub async fn set_notify_prefs(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(body): Json<NotifyPrefsRequest>,
) -> Result<Json<NotifyPrefsRequest>, ApiError> {
    require_monetization(&state)?;

    state
        .db
        .set_notify_history_visible(auth.user_id.0.as_str(), body.history_visible)
        .await?;

    Ok(Json(body))
}

// ---------------------------------------------------------------------------
// GET /discover/following
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct FollowingResponse {
    pub following: Vec<FollowResponse>,
}

/// List creators the authenticated user follows.
pub async fn list_following(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<FollowingResponse>, ApiError> {
    require_monetization(&state)?;

    let follows: Vec<CreatorFollow> = state
        .db
        .get_followed_creators(auth.user_id.0.as_str())
        .await?;

    let following = follows
        .into_iter()
        .map(|f| FollowResponse {
            user_id: f.user_id,
            creator_user_id: f.creator_user_id,
            created_at: f.created_at.to_rfc3339(),
        })
        .collect();

    Ok(Json(FollowingResponse { following }))
}

// ---------------------------------------------------------------------------
// Route builders
// ---------------------------------------------------------------------------

/// The discovery routes that are in the generated OpenAPI spec so far (nested
/// under `/_mm/client/v1` by `openapi::api_doc`): `GET /discover/search`.
pub fn openapi_fragment() -> utoipa::openapi::OpenApi {
    utoipa_axum::router::OpenApiRouter::<SharedState>::new()
        .routes(utoipa_axum::routes!(search_catalogue))
        .split_for_parts()
        .1
}

/// Discovery routes (nested under `/_mm/client/v1/`).
pub fn routes(state: SharedState) -> axum::Router {
    use axum::routing::{delete, get, post};

    axum::Router::new()
        // Browsing / discovery
        .route("/discover/trending", get(get_trending))
        .route("/discover/for-you", get(get_for_you))
        .route("/discover/creators", get(list_creators))
        .route("/discover/categories", get(list_categories))
        .route("/discover/categories/{slug}", get(get_category_page))
        .route("/discover/search", get(search_catalogue))
        .route("/discover/prefs", get(get_discovery_prefs))
        .route("/discover/continue-watching", get(continue_watching))
        .route("/discover/skeleton", get(get_skeleton))
        .route("/discover/prefs", axum::routing::put(set_discovery_prefs))
        // Signal collection
        .route("/discover/interactions", post(record_interaction))
        .route("/streams/{id}/interactions", get(get_interactions))
        // Follow / unfollow
        .route("/discover/follow/{creator_user_id}", post(follow_creator))
        .route(
            "/discover/follow/{creator_user_id}",
            delete(unfollow_creator),
        )
        .route("/discover/following", get(list_following))
        // Creator-side follower management (V065)
        .route("/discover/followers/{user_id}", delete(remove_follower))
        .route("/discover/block/{user_id}", post(block_user))
        .route("/discover/block/{user_id}", delete(unblock_user))
        .route("/discover/notify-prefs", get(get_notify_prefs))
        .route(
            "/discover/notify-prefs",
            axum::routing::put(set_notify_prefs),
        )
        // Related streams (mounted at stream level)
        .route("/streams/{id}/related", get(get_related))
        .with_state(state)
}
