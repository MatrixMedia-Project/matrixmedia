//! `GET /lightning/rate`: what a dollar is worth in sats, for whoever is about to tip.

use axum::{Json, extract::State};
use chrono::SecondsFormat;
use mm_core::error::{ErrorCode, MMError};
use mm_payment::rate::Rate;
use serde::Serialize;

use crate::error::ApiError;
use crate::guards::require_donations;
use crate::middleware::AuthUser;
use crate::state::SharedState;

#[derive(Debug, Serialize)]
pub struct LightningRateResponse {
    /// Whole sats for one US dollar.
    pub sats_per_usd: i64,
    /// Since when the price page has this price (RFC 3339, UTC).
    pub as_of: String,
    /// For how many seconds asking again brings nothing newer.
    pub valid_secs: i64,
}

/// The rate every Lightning tip with `amount_sats` is judged by.
pub(crate) async fn current(state: &SharedState) -> Result<Rate, MMError> {
    let fixed = state.config().monetization.lightning_sats_per_usd;
    state.lightning_rate.current(fixed).await.ok_or_else(|| {
        MMError::api(
            ErrorCode::RateUnavailable,
            "The price for Lightning is not known at the moment",
        )
    })
}

pub(crate) async fn get_lightning_rate(
    _auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<LightningRateResponse>, ApiError> {
    require_donations(&state)?;
    let rate = current(&state).await?;
    Ok(Json(LightningRateResponse {
        sats_per_usd: rate.sats_per_usd,
        as_of: rate.as_of.to_rfc3339_opts(SecondsFormat::Secs, true),
        valid_secs: rate.valid_secs,
    }))
}
