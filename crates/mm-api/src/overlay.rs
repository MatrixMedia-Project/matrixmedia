//! OBS overlay API (Twitch P0 #5, TWITCH-58/59).
//!
//! Token management is Matrix-authenticated and owner-only; the event
//! stream is authenticated by the overlay token alone so no Matrix
//! credentials ever sit in OBS. The stream polls the V074 event queue once
//! per second, which bounds alert latency well under the 3 s budget, and
//! re-resolves the token on every poll so revocation cuts the stream
//! within one poll cycle (5 s budget).

use std::convert::Infallible;
use std::time::Duration;

use axum::response::sse::{Event, KeepAlive, Sse};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post, put},
};
use futures::stream::Stream;
use serde::Deserialize;
use serde_json::{Value, json};

use mm_core::error::{ErrorCode, MMError};
use mm_db::overlay_db;

use crate::error::ApiError;
use crate::middleware::AuthUser;
use crate::state::SharedState;

pub fn routes(state: SharedState) -> axum::Router {
    axum::Router::new()
        .route("/creator/me/overlay-token", get(get_my_overlay_token))
        .route("/creator/me/overlay-token", post(create_my_overlay_token))
        .route(
            "/creator/me/overlay-token/rotate",
            post(rotate_my_overlay_token),
        )
        .route(
            "/creator/me/overlay-token/revoke",
            post(revoke_my_overlay_token),
        )
        .route("/creator/me/overlay-token/config", put(put_overlay_config))
        .route(
            "/creator/me/overlay-token/test",
            post(send_test_overlay_alert),
        )
        .route("/overlay/{token}/events", get(overlay_event_stream))
        .with_state(state)
}

fn db_err(e: sqlx::Error) -> ApiError {
    MMError::Database(e.to_string()).into()
}

fn token_view(row: &overlay_db::OverlayTokenRow) -> Value {
    json!({
        "has_token": true,
        "masked_token": overlay_db::mask(&row.token_prefix),
        "room_id": row.room_id,
        "kinds": row.kinds.split(',').filter(|s| !s.is_empty()).collect::<Vec<_>>(),
        "settings": row.settings,
        "created_at": row.created_at.to_rfc3339(),
        "last_used_at": row.last_used_at.map(|d| d.to_rfc3339()),
        "revoked": row.revoked_at.is_some(),
    })
}

async fn get_my_overlay_token(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    let row = overlay_db::get_for_creator(&state.signup_pool, auth.user_id.0.as_str())
        .await
        .map_err(db_err)?;
    Ok(Json(match row {
        Some(r) => token_view(&r),
        None => json!({ "has_token": false, "masked_token": null, "room_id": null,
                        "kinds": [], "settings": {}, "created_at": null,
                        "last_used_at": null, "revoked": false }),
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct OverlayTokenCreateRequest {
    pub room_id: Option<String>,
}

async fn create_my_overlay_token(
    auth: AuthUser,
    State(state): State<SharedState>,
    body: Option<Json<OverlayTokenCreateRequest>>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let me = auth.user_id.0.as_str();
    let existing = overlay_db::get_for_creator(&state.signup_pool, me)
        .await
        .map_err(db_err)?;
    if let Some(r) = &existing
        && r.revoked_at.is_none()
    {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "an active overlay token already exists; rotate it instead",
        )
        .into());
    }
    let generated = overlay_db::generate_token();
    let row = overlay_db::upsert_token(
        &state.signup_pool,
        me,
        &generated,
        req.room_id.as_deref(),
    )
    .await
    .map_err(db_err)?;
    let mut view = token_view(&row);
    // The one and only response that ever carries the plaintext token.
    view["token"] = json!(generated.plaintext);
    view["overlay_path"] = json!(format!("/overlay/{}", generated.plaintext));
    Ok((StatusCode::CREATED, Json(view)))
}

async fn rotate_my_overlay_token(
    auth: AuthUser,
    State(state): State<SharedState>,
    body: Option<Json<OverlayTokenCreateRequest>>,
) -> Result<Json<Value>, ApiError> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let me = auth.user_id.0.as_str();
    let existing = overlay_db::get_for_creator(&state.signup_pool, me)
        .await
        .map_err(db_err)?;
    if existing.is_none() {
        return Err(MMError::api(ErrorCode::NotFound, "no overlay token to rotate").into());
    }
    let generated = overlay_db::generate_token();
    let row = overlay_db::upsert_token(
        &state.signup_pool,
        me,
        &generated,
        req.room_id.as_deref(),
    )
    .await
    .map_err(db_err)?;
    tracing::info!(user_id = %me, "overlay token rotated");
    let mut view = token_view(&row);
    view["token"] = json!(generated.plaintext);
    view["overlay_path"] = json!(format!("/overlay/{}", generated.plaintext));
    Ok(Json(view))
}

async fn revoke_my_overlay_token(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    let me = auth.user_id.0.as_str();
    let existed = overlay_db::revoke(&state.signup_pool, me)
        .await
        .map_err(db_err)?;
    if !existed {
        return Err(MMError::api(ErrorCode::NotFound, "no overlay token to revoke").into());
    }
    tracing::info!(user_id = %me, "overlay token revoked");
    Ok(Json(json!({ "revoked": true })))
}

#[derive(Debug, Deserialize)]
pub struct OverlayConfigRequest {
    pub kinds: Option<Vec<String>>,
    pub settings: Option<Value>,
    /// Outer `Some(None)` clears the room scope; inner kept via double Option.
    #[serde(default, deserialize_with = "double_option")]
    pub room_id: Option<Option<String>>,
}

fn double_option<'de, D>(de: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::deserialize(de)?))
}

async fn put_overlay_config(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<OverlayConfigRequest>,
) -> Result<Json<Value>, ApiError> {
    let me = auth.user_id.0.as_str();
    let kinds = req
        .kinds
        .as_ref()
        .map(|k| {
            k.iter()
                .map(|s| s.trim())
                .filter(|s| matches!(*s, "tip" | "subscription" | "test"))
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty());
    let updated = overlay_db::update_config(
        &state.signup_pool,
        me,
        kinds.as_deref(),
        req.settings.as_ref(),
        req.room_id.as_ref().map(|r| r.as_deref()),
    )
    .await
    .map_err(db_err)?;
    if !updated {
        return Err(MMError::api(ErrorCode::NotFound, "no overlay token").into());
    }
    let row = overlay_db::get_for_creator(&state.signup_pool, me)
        .await
        .map_err(db_err)?;
    Ok(Json(match row {
        Some(r) => token_view(&r),
        None => json!({ "has_token": false }),
    }))
}

/// Whether a queued event is delivered to a stream with the given kind
/// allow-list and minimum tip amount (settings `min_amount_cents`).
pub fn event_visible(kind: &str, payload: &Value, kinds: &[&str], min_amount_cents: i64) -> bool {
    if !kinds.contains(&kind) {
        return false;
    }
    if kind == "tip"
        && payload
            .get("amount_cents")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            < min_amount_cents
    {
        return false;
    }
    true
}

/// Queue a synthetic alert so the creator can check OBS placement. It is a
/// normal queue row (kind `test`), so it exercises the exact delivery path
/// a real tip takes.
async fn send_test_overlay_alert(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    let me = auth.user_id.0.as_str();
    let row = overlay_db::get_for_creator(&state.signup_pool, me)
        .await
        .map_err(db_err)?;
    let Some(row) = row else {
        return Err(MMError::api(ErrorCode::NotFound, "no overlay token").into());
    };
    if row.revoked_at.is_some() {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "overlay token is revoked; rotate it first",
        )
        .into());
    }
    let id = overlay_db::append_event(
        &state.signup_pool,
        me,
        "test",
        &json!({
            "donor_display_name": "MatrixMedia test",
            "amount_cents": 500,
            "currency": "usd",
            "message": "Test alert — your overlay works",
            "tier": "blue",
        }),
    )
    .await
    .map_err(db_err)?;
    Ok(Json(json!({ "queued": true, "event_id": id })))
}

/// Append a tip event for a succeeded donation (called from the donation
/// side-effect fan-out). Best-effort: overlay delivery must never fail a
/// payment path.
pub async fn queue_tip_event(state: &SharedState, donation: &mm_db::models::Donation) {
    let payload = json!({
        "donor_display_name": donation.donor_user_id,
        "amount_cents": donation.amount_cents,
        "currency": donation.currency,
        "message": donation.message,
        "tier": donation.tier,
        "stream_id": donation.stream_id,
    });
    if let Err(e) = overlay_db::append_event(
        &state.signup_pool,
        &donation.recipient_user_id,
        "tip",
        &payload,
    )
    .await
    {
        tracing::warn!(error = %e, "queue overlay tip event failed (non-fatal)");
    }
}

pub async fn queue_subscription_event(
    state: &SharedState,
    creator_user_id: &str,
    subscriber_user_id: &str,
) {
    let payload = json!({
        "donor_display_name": subscriber_user_id,
        "message": "New subscription",
    });
    if let Err(e) =
        overlay_db::append_event(&state.signup_pool, creator_user_id, "subscription", &payload)
            .await
    {
        tracing::warn!(error = %e, "queue overlay subscription event failed (non-fatal)");
    }
}

async fn overlay_event_stream(
    State(state): State<SharedState>,
    Path(token): Path<String>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let Some(row) = overlay_db::resolve_token(&state.signup_pool, &token)
        .await
        .map_err(db_err)?
    else {
        return Err(MMError::api(ErrorCode::InvalidToken, "invalid overlay token").into());
    };
    let creator = row.creator_user_id.clone();
    overlay_db::touch_last_used(&state.signup_pool, &creator).await;
    // Cursor starts at the newest event: alerts are live-only, a reconnect
    // must not replay history into OBS.
    let cursor = overlay_db::latest_event_id(&state.signup_pool, &creator)
        .await
        .map_err(db_err)?;
    let pool = state.signup_pool.clone();
    // One unfold step per poll tick: fetch a batch, emit its first event,
    // keep the rest buffered for immediate follow-up steps.
    struct Poll {
        pool: sqlx::PgPool,
        token: String,
        creator: String,
        cursor: i64,
        buffered: std::collections::VecDeque<Event>,
        settings: Value,
        done: bool,
    }
    let init = Poll {
        pool,
        token,
        creator,
        cursor,
        buffered: Default::default(),
        settings: Value::Null,
        done: false,
    };
    let stream = futures::stream::unfold(init, |mut st| async move {
        loop {
            if st.done {
                return None;
            }
            if let Some(ev) = st.buffered.pop_front() {
                return Some((Ok(ev), st));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            // Revocation (or rotation) ends the stream within one poll.
            let current = match overlay_db::resolve_token(&st.pool, &st.token).await {
                Ok(Some(c)) => c,
                _ => {
                    st.done = true;
                    return None;
                }
            };
            st.settings = current.settings.clone();
            let kinds: Vec<&str> = current.kinds.split(',').filter(|s| !s.is_empty()).collect();
            let min_amount = current
                .settings
                .get("min_amount_cents")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            match overlay_db::events_after(&st.pool, &st.creator, st.cursor, &kinds, 50).await {
                Ok(events) => {
                    for ev in events {
                        st.cursor = ev.id;
                        if !event_visible(&ev.kind, &ev.payload, &kinds, min_amount) {
                            continue;
                        }
                        let data = json!({
                            "id": ev.id,
                            "kind": ev.kind,
                            "payload": ev.payload,
                            "created_at": ev.created_at.to_rfc3339(),
                            "settings": st.settings,
                        });
                        st.buffered.push_back(
                            Event::default()
                                .event(ev.kind.clone())
                                .id(ev.id.to_string())
                                .data(data.to_string()),
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "overlay event poll failed");
                }
            }
        }
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_honours_kinds_and_min_amount() {
        let kinds = ["tip", "test"];
        let tip = json!({"amount_cents": 500});
        assert!(event_visible("tip", &tip, &kinds, 0));
        assert!(event_visible("tip", &tip, &kinds, 500));
        assert!(!event_visible("tip", &tip, &kinds, 501));
        assert!(!event_visible("subscription", &json!({}), &kinds, 0));
        assert!(event_visible("test", &json!({}), &kinds, 10_000));
        // A tip without an amount reads as 0 and is filtered by any minimum.
        assert!(!event_visible("tip", &json!({}), &kinds, 1));
    }
}
