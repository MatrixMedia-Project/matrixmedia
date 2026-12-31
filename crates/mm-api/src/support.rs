//! Supporting a creator from their page, at any time: money from wallet to wallet.
//!
//! It needs no account and opens nothing. The server asks the wallet behind the creator's
//! Lightning address for an invoice and passes it on. It keeps nothing of it and never has the
//! money.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};

use mm_core::error::{ErrorCode, MMError};

use crate::client_ip::extract_client_ip;
use crate::creator_page::{find, readable};
use crate::error::ApiError;
use crate::guards::{db, require_donations};
use crate::lightning_rate;
use crate::monetization::wallet_invoice;
use crate::rate_limit::SignupRateLimiter;
use crate::state::SharedState;

/// Everybody may ask, and each question makes this server ask a wallet somewhere: so many a
/// minute for one address, and for one creator.
pub const ASKS_PER_VISITOR: u32 = 6;
pub const ASKS_PER_CREATOR: u32 = 30;
const MAX_MESSAGE: usize = 150;

struct Asks {
    visitor: SignupRateLimiter,
    creator: SignupRateLimiter,
}

pub fn routes(state: SharedState) -> Router {
    let asks = Asks {
        visitor: SignupRateLimiter::per_minute(ASKS_PER_VISITOR),
        creator: SignupRateLimiter::per_minute(ASKS_PER_CREATOR),
    };
    Router::new()
        .route("/creators/{name}/support", post(support))
        .layer(Extension(Arc::new(asks)))
        .with_state(state)
}

/// How much somebody can give.
#[derive(Debug, Serialize)]
pub(crate) struct Offer {
    min_cents: i64,
    max_cents: i64,
}

/// `None` when the server takes no tips, or the creator has no wallet for them.
pub(crate) async fn offer(state: &SharedState, creator: &str) -> Result<Option<Offer>, MMError> {
    if require_donations(state).is_err() || wallet_of(state, creator).await?.is_none() {
        return Ok(None);
    }
    let cfg = state.config();
    Ok(Some(Offer {
        min_cents: cfg.monetization.min_donation_cents,
        max_cents: cfg.monetization.max_donation_cents,
    }))
}

async fn wallet_of(state: &SharedState, creator: &str) -> Result<Option<String>, MMError> {
    let profile = db(state).get_creator_profile(creator).await?;
    Ok(profile.and_then(|p| p.lightning_address).filter(|address| !address.is_empty()))
}

#[derive(Debug, Deserialize)]
struct Gift {
    amount_cents: i64,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Serialize)]
struct Invoice {
    /// BOLT 11, from the creator's own wallet.
    invoice: String,
    amount_cents: i64,
    amount_sats: i64,
}

async fn support(
    State(state): State<SharedState>,
    Extension(asks): Extension<Arc<Asks>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(gift): Json<Gift>,
) -> Result<Json<Invoice>, ApiError> {
    let creator = find(&state, &name).await?.who;
    require_donations(&state)?;
    let cfg = state.config();
    mm_core::validation::validate_donation_amount(
        gift.amount_cents,
        cfg.monetization.min_donation_cents,
        cfg.monetization.max_donation_cents,
    )?;
    let message = gift.message.as_deref().map(readable).filter(|words| !words.is_empty());
    if message.as_ref().is_some_and(|words| words.chars().count() > MAX_MESSAGE) {
        let why = format!("the message is too long (at most {MAX_MESSAGE} characters)");
        return Err(MMError::api(ErrorCode::InvalidRequest, why).into());
    }
    let wallet = wallet_of(&state, &creator).await?.ok_or_else(|| {
        MMError::api(ErrorCode::CreatorNotOnboarded, "This creator has no Lightning address")
    })?;
    for (asks, of) in [(&asks.visitor, &extract_client_ip(&headers)), (&asks.creator, &creator)] {
        asks.allow(of).map_err(MMError::rate_limited)?;
    }

    let rate = lightning_rate::current(&state).await?;
    let sats = mm_payment::sats::worth_now(gift.amount_cents, rate.sats_per_usd);
    let asked = u64::try_from(sats).ok().filter(|sats| *sats > 0).ok_or_else(|| {
        MMError::api(ErrorCode::InvalidAmount, "this is less than one sat")
    })?;
    let (invoice, _) = wallet_invoice(&state, &wallet, asked, message.as_deref()).await?;
    Ok(Json(Invoice { invoice, amount_cents: gift.amount_cents, amount_sats: sats }))
}
