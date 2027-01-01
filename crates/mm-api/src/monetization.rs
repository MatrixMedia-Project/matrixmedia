//! Monetization API handlers (Phase 7a: Donations, Phase 7b: Subscriptions).
//!
//! All endpoints check `state.config().monetization.enabled` and return
//! 501 MM_MONETIZATION_DISABLED when the feature is off.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::{ApiError, status_for_code};
use crate::google_play::{FromGooglePlay, require_subscription_sale, sells_to};
use crate::guards::{
    db, entitlement_service, payment_registry, payments_pool, require_donations, require_monetization,
    require_subscriptions,
};
use crate::lightning_rate;
use crate::middleware::{AuthUser, tier_gate};
use crate::return_pages::{self, CheckoutKind};
use crate::state::SharedState;
use crate::stripe_accounts;
use crate::tier_requests::{check_ladder, hold_ladder, only_free_tiers_ask, set_needs_approval};
use mm_core::error::{ErrorCode, MMError};
use mm_core::permissions::TierPermissions;
use mm_core::types::{StreamId, UserId};
use mm_db::Database;
use mm_db::models::{Donation, DonationStatus};
use mm_db::monetization_db::donation_by_idempotency_key;
use mm_payment::donations::{calculate_fees, tier_for_amount};
use mm_payment::lnurl::LnurlError;
use mm_payment::provider::{
    ChargeMode, CheckoutMode, CheckoutRequest, CheckoutResponse, ConnectAccountType,
    OnboardingRequest,
};
use mm_payment::sats::{still_worth, usd_cents_to_sats};
use mm_payment::subscriptions;

/// What a Lightning tip or share-link paywall answers (412, `CreatorNotOnboarded`) when
/// the creator has not published a Lightning Address. Creator Lightning payments go only
/// to that address; there is no operator wallet to fall back to.
pub const LIGHTNING_ADDRESS_REQUIRED: &str =
    "This creator can't receive Lightning payments yet: they haven't added a Lightning Address.";

/// What a payer hears when the wallet behind a creator's Lightning Address gave no usable
/// invoice (402, `PaymentFailed`). What this server saw at that address goes to the log only.
pub(crate) fn lightning_wallet_failed(address: &str, detail: impl std::fmt::Display) -> MMError {
    tracing::warn!(address, error = %detail, "a Lightning Address gave no usable invoice");
    MMError::api(ErrorCode::PaymentFailed, "this Lightning Address did not answer correctly")
}

/// [`lightning_wallet_failed`] for a tip, with the reason where the donor can act on it: the
/// amount, the message, or a creator to tell that their address is wrong.
fn lightning_invoice_error(address: &str, error: LnurlError) -> MMError {
    let reason = match &error {
        LnurlError::AmountOutOfRange { min_msat, max_msat, .. } => format!(
            "this Lightning Address takes between {} and {} sats",
            min_msat.div_ceil(1_000),
            max_msat / 1_000
        ),
        LnurlError::CommentTooLong { max_allowed, .. } => format!(
            "the message is too long for this Lightning Address (at most {max_allowed} characters)"
        ),
        LnurlError::InvalidAddress(_) => "this Lightning Address is not valid".to_owned(),
        _ => return lightning_wallet_failed(address, error),
    };
    tracing::warn!(address, error = %error, "no invoice from a Lightning Address");
    MMError::api(ErrorCode::PaymentFailed, reason)
}

// ---------------------------------------------------------------------------
// POST /creator/onboard
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CreatorOnboardRequest {
    /// Optional. When omitted, an existing profile keeps its stored name and a
    /// new one gets the creator's MXID.
    #[serde(default)]
    pub display_name: String,
    /// Connect a NEW Stripe account in place of the current one. The current
    /// account keeps taking money until the new one can charge.
    #[serde(default)]
    pub reconnect: bool,
}

#[derive(Debug, Serialize)]
pub struct CreatorOnboardResponse {
    pub creator_id: Uuid,
    pub onboarding_url: String,
}

/// Start (or resume) Stripe Connect onboarding for the authenticated user.
///
/// The account type follows the server's charge mode when a new account is
/// created (Standard in direct mode, Express in destination mode). An existing
/// account is reused: a repeat call only issues a fresh onboarding link for it,
/// or for the pending account of an unfinished reconnect. `reconnect` creates
/// a new account as *pending*; `handle_account_updated` promotes it once it can
/// charge.
pub async fn creator_onboard(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<CreatorOnboardRequest>,
) -> Result<Json<CreatorOnboardResponse>, ApiError> {
    require_monetization(&state)?;
    let db = db(&state);
    let pool = payments_pool(&state)?;
    let registry = payment_registry(&state)?;
    let cfg = state.config();

    let user_id = auth.user_id.0.as_str();

    let base_url = cfg
        .server
        .public_url
        .as_deref()
        .unwrap_or("https://10.0.0.105:6167");

    let stored = stripe_accounts::creator_payment_account(pool, user_id).await?;
    let server_mode = stripe_accounts::server_charge_mode(&state);

    // What to do: link an account the creator already has (the pending one
    // first, as it is the newer), or create one as the current or the pending
    // account. A disconnected current account gets a new one, unless a
    // pending account is still being set up: that one is finished instead.
    enum Plan {
        LinkExisting(String),
        CreateCurrent,
        CreatePending,
    }
    let plan = match stored.as_ref().and_then(|a| a.account_id.as_ref().map(|c| (a, c))) {
        None => Plan::CreateCurrent,
        Some(_) if req.reconnect => Plan::CreatePending,
        Some((acct, _)) if acct.deauthorized => match &acct.pending_account_id {
            Some(pending) => Plan::LinkExisting(pending.clone()),
            None => Plan::CreateCurrent,
        },
        Some((acct, current)) => {
            Plan::LinkExisting(acct.pending_account_id.clone().unwrap_or_else(|| current.clone()))
        }
    };

    let creator_id = match &plan {
        Plan::LinkExisting(_) | Plan::CreatePending => {
            db.get_creator_profile(user_id)
                .await?
                .ok_or_else(|| MMError::Internal("creator profile vanished".to_string()))?
                .id
        }
        Plan::CreateCurrent => {
            // Create or upsert creator profile in PG.
            // An omitted name keeps the stored one; only a brand-new profile
            // falls back to the MXID.
            let stored_name = if req.display_name.is_empty() {
                db.get_creator_profile(user_id)
                    .await?
                    .map(|p| p.display_name)
            } else {
                None
            };
            let display_name = if !req.display_name.is_empty() {
                req.display_name.as_str()
            } else {
                stored_name.as_deref().unwrap_or(user_id)
            };
            let profile = db
                .create_creator_profile(user_id, display_name, cfg.monetization.platform_fee_pct)
                .await?;

            // Public catalogue (V070, C1): creator entry. Best-effort.
            let entry = mm_db::models::CatalogueEntry {
                origin_server: cfg.matrix.server_name.clone(),
                kind: "creator".to_string(),
                resource_id: user_id.to_string(),
                room_id: None,
                host_user_id: Some(user_id.to_string()),
                title: Some(display_name.to_string()),
                category_slug: None,
                tags: Vec::new(),
                language: None,
                content_rating: "general".to_string(),
                min_tier_level: None,
                status: "available".to_string(),
                thumbnail_hint: None,
                viewer_count: 0,
                provenance: "local".to_string(),
                updated_at: chrono::Utc::now(),
            };
            if let Err(e) =
                mm_db::catalog_db::upsert_entry(crate::guards::catalogue_pool(&state), &entry).await
            {
                tracing::warn!(user_id, error = %e, "catalogue creator upsert failed");
            }
            profile.id
        }
    };

    let (account_type, existing_account_id) = match &plan {
        Plan::LinkExisting(id) => (ConnectAccountType::for_mode(server_mode), Some(id.clone())),
        Plan::CreateCurrent | Plan::CreatePending => {
            if server_mode == ChargeMode::Destination {
                stripe_accounts::warn_destination_mode();
            }
            (ConnectAccountType::for_mode(server_mode), None)
        }
    };

    let onboard_resp = registry
        .onboard(
            "stripe",
            OnboardingRequest {
                user_id: user_id.to_string(),
                return_url: return_pages::onboarding_return_url(base_url),
                refresh_url: return_pages::onboarding_refresh_url(base_url),
                account_type,
                existing_account_id,
            },
        )
        .await
        .map_err(|e| MMError::Stripe(e.to_string()))?;

    match plan {
        Plan::LinkExisting(_) => {}
        Plan::CreateCurrent => {
            stripe_accounts::set_current_account(
                pool,
                user_id,
                &onboard_resp.account_id,
                server_mode,
            )
            .await?;
            state.metrics.creator_onboarding_total.inc();
        }
        Plan::CreatePending => {
            stripe_accounts::set_pending_account(
                pool,
                user_id,
                &onboard_resp.account_id,
                server_mode,
            )
            .await?;
            state.metrics.creator_onboarding_total.inc();
        }
    }

    Ok(Json(CreatorOnboardResponse {
        creator_id,
        onboarding_url: onboard_resp.onboarding_url,
    }))
}

// ---------------------------------------------------------------------------
// GET /creator/profile
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct CreatorProfileResponse {
    pub id: Uuid,
    pub user_id: String,
    pub display_name: String,
    pub onboarding_complete: bool,
    pub platform_fee_pct: f64,
    /// Lightning Address (LUD-16) the creator publishes for direct P2P tips.
    /// `None` means the creator cannot receive Lightning payments (card tips still work).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lightning_address: Option<String>,
    pub created_at: String,
    /// The creator's Stripe connection (GET only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stripe: Option<CreatorStripeStatus>,
    /// The mode a creator who connects now would get (GET only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_mode: Option<&'static str>,
}

/// What Creator Studio shows about a creator's Stripe connection.
#[derive(Debug, Serialize)]
pub struct CreatorStripeStatus {
    /// An account is stored and has not been deauthorized.
    pub connected: bool,
    /// `"direct"` or `"destination"` while connected, else `null`.
    pub mode: Option<&'static str>,
    pub charges_enabled: bool,
    /// Stripe Tax is ready on a direct creator's account.
    pub tax_collection_active: bool,
    /// A replacement account is being connected.
    pub reconnect_pending: bool,
    /// The creator revoked access at Stripe.
    pub disconnected: bool,
}

impl CreatorProfileResponse {
    fn from_db(profile: mm_db::models::CreatorProfile) -> Self {
        Self {
            id: profile.id,
            user_id: profile.user_id,
            display_name: profile.display_name,
            onboarding_complete: profile.onboarding_complete,
            platform_fee_pct: profile.platform_fee_pct,
            lightning_address: profile.lightning_address,
            created_at: profile.created_at.to_rfc3339(),
            stripe: None,
            server_mode: None,
        }
    }
}

/// How long `GET /creator/profile` and a subscribe wait for Stripe's tax
/// settings before they go on with tax off, so a slow Stripe never blocks
/// them.
const TAX_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// [`stripe_accounts::creator_tax_active`] bounded by [`TAX_READ_TIMEOUT`]: a
/// read that takes longer counts as tax off, with a WARN.
async fn creator_tax_active_bounded(state: &SharedState, account: &str) -> bool {
    match tokio::time::timeout(
        TAX_READ_TIMEOUT,
        stripe_accounts::creator_tax_active(state, account),
    )
    .await
    {
        Ok(active) => active,
        Err(_) => {
            tracing::warn!(account = %account, "Stripe tax settings read timed out; tax is off");
            false
        }
    }
}

/// Return the creator profile for the authenticated user.
pub async fn get_creator_profile(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<CreatorProfileResponse>, ApiError> {
    require_monetization(&state)?;
    let db = db(&state);

    let profile = db
        .get_creator_profile(auth.user_id.0.as_str())
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Creator profile not found"))?;

    let mut resp = CreatorProfileResponse::from_db(profile);
    let pool = payments_pool(&state)?;
    if let Some(account) =
        stripe_accounts::creator_payment_account(pool, auth.user_id.0.as_str()).await?
    {
        let connected = account.account_id.is_some() && !account.deauthorized;
        let direct = connected && account.mode == ChargeMode::Direct;
        let tax_collection_active = match (&account.account_id, direct) {
            (Some(id), true) => creator_tax_active_bounded(&state, id).await,
            _ => false,
        };
        resp.stripe = Some(CreatorStripeStatus {
            connected,
            mode: connected.then(|| account.mode.as_str()),
            charges_enabled: account.onboarding_complete,
            tax_collection_active,
            reconnect_pending: account.pending_account_id.is_some(),
            disconnected: account.deauthorized,
        });
    }
    resp.server_mode = Some(stripe_accounts::server_charge_mode(&state).as_str());
    Ok(Json(resp))
}

// ---------------------------------------------------------------------------
// GET /creators/{user_id}/profile  -- public lookup (no auth)
// ---------------------------------------------------------------------------
//
// Returns the public-facing slice of another creator's profile so viewers /
// channel members can see the recipient's published Lightning Address (LUD-16)
// without authenticating. The Channel Settings screen on every client uses
// this to surface the channel admin's tip address read-only.
//
// 404 when the user has not completed creator onboarding.

#[derive(Debug, Serialize)]
pub struct PublicCreatorProfileResponse {
    pub user_id: String,
    pub display_name: String,
    /// LUD-16 Lightning Address. `None` when the creator has not published one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lightning_address: Option<String>,
}

/// Public read of another user's creator profile. No auth required.
pub async fn get_public_creator_profile(
    State(state): State<SharedState>,
    Path(user_id): Path<String>,
) -> Result<Json<PublicCreatorProfileResponse>, ApiError> {
    require_monetization(&state)?;
    let db = db(&state);

    let profile = db
        .get_creator_profile(user_id.as_str())
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Creator profile not found"))?;

    Ok(Json(PublicCreatorProfileResponse {
        user_id: profile.user_id,
        display_name: profile.display_name,
        lightning_address: profile.lightning_address,
    }))
}

// ---------------------------------------------------------------------------
// PUT /creator/profile  — self-service settings update (M1.LN.6)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct UpdateCreatorProfileRequest {
    /// New Lightning Address. Send `Some("")` or `None` to clear.
    #[serde(default)]
    pub lightning_address: Option<String>,
}

/// Update self-service fields on the authenticated user's creator profile.
///
/// Currently only `lightning_address`. Strict-validates LUD-16 format. To
/// clear an address send `lightning_address: ""` or `null`.
pub async fn update_creator_profile(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<UpdateCreatorProfileRequest>,
) -> Result<Json<CreatorProfileResponse>, ApiError> {
    require_monetization(&state)?;
    let db = db(&state);

    // Normalise: empty string → clear; otherwise parse + lowercase per LUD-16.
    let normalized: Option<String> = match req.lightning_address.as_deref() {
        None => None,
        Some(s) if s.trim().is_empty() => None,
        Some(s) => {
            let parsed = mm_payment::lnurl::parse_lightning_address(s).map_err(|e| {
                MMError::api(
                    ErrorCode::InvalidLightningAddress,
                    format!("Invalid lightning_address: {e}"),
                )
            })?;
            Some(format!("{}@{}", parsed.local_part, parsed.domain))
        }
    };

    // Upsert: first-time creators have no `mm_creator_profiles` row yet
    // (the row used to come only from POST /creator/onboard, which is the
    // Stripe Connect path). Auto-create on the LN-only path with the
    // MXID localpart as the default display name. `create_creator_profile`
    // is `ON CONFLICT DO UPDATE`, so this is safe for existing rows too.
    let user_id = auth.user_id.0.as_str();
    let existing = db.get_creator_profile(user_id).await?;
    if existing.is_none() {
        let default_display = user_id
            .trim_start_matches('@')
            .split(':')
            .next()
            .unwrap_or(user_id)
            .to_string();
        db.create_creator_profile(
            user_id,
            &default_display,
            state.config().monetization.platform_fee_pct,
        )
        .await?;
    }

    let updated = db
        .set_creator_lightning_address(user_id, normalized.as_deref())
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Creator profile not found"))?;

    Ok(Json(CreatorProfileResponse::from_db(updated)))
}

// ---------------------------------------------------------------------------
// POST /donations
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CreateDonationRequest {
    pub stream_id: String,
    pub amount_cents: i64,
    pub message: Option<String>,
    /// Payment provider: "stripe" (default) or "lightning".
    /// Default keeps existing clients working unchanged.
    #[serde(default = "default_payment_provider")]
    pub payment_provider: String,
    /// Lightning only: the sats the donor has seen, for exactly which the invoice is made.
    /// Apps that do not say it are charged at the rate they were built with
    /// ([`mm_payment::sats::SATS_PER_USD_FOR_OLD_APPS`]).
    #[serde(default)]
    pub amount_sats: Option<i64>,
}

fn default_payment_provider() -> String {
    "stripe".to_owned()
}

/// Whether a `payment_provider` value means Lightning (`ln` is the short alias).
fn asks_for_lightning(payment_provider: &str) -> bool {
    matches!(
        payment_provider.to_lowercase().as_str(),
        "lightning" | "ln"
    )
}

#[derive(Debug, Serialize)]
pub struct CreateDonationResponse {
    pub donation_id: Uuid,
    /// For Stripe: `https://checkout.stripe.com/...`. For Lightning: BOLT11 string.
    pub checkout_url: String,
    /// Lightning-only metadata. Omitted for Stripe responses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invoice: Option<LightningInvoice>,
    pub tier: String,
    pub pin_duration_secs: u32,
    /// V047 sandbox marker: true when the donor is allowlisted and this
    /// invoice is simulated. Clients MUST badge it (banner/chip).
    #[serde(default)]
    pub is_mock: bool,
}

/// Lightning invoice metadata returned for `payment_provider == "lightning"`.
/// Sufficient for the client to render a QR + poll payment status.
#[derive(Debug, Serialize)]
pub struct LightningInvoice {
    /// BOLT11 invoice string (e.g. `lnbc500m1...`).
    pub bolt11: String,
    /// Payment hash (hex), used for status polling.
    pub payment_hash: String,
    /// QR code as `data:image/svg+xml;base64,...`. Populated by follow-up PR (PR B).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qr_data_url: Option<String>,
    /// What the invoice asks for, read from the invoice. Never absent from a tip made here: an
    /// invoice over another number than the one the wallet was asked for is refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount_sats: Option<i64>,
}

/// Why `POST /donations` made no tip.
pub enum DonationRefused {
    Error(ApiError),
    /// The rate moved away from the sats the donor has seen. The app needs the new one.
    RateChanged {
        sats_per_usd: i64,
    },
    /// The request is a repeated one, and its tip is paid.
    AlreadyPaid {
        donation_id: Uuid,
    },
    /// The request is a repeated one, and its tip can no longer be paid.
    NotPayable {
        donation_id: Uuid,
    },
}

impl From<MMError> for DonationRefused {
    fn from(error: MMError) -> Self {
        Self::Error(error.into())
    }
}

impl From<ApiError> for DonationRefused {
    fn from(error: ApiError) -> Self {
        Self::Error(error)
    }
}

impl IntoResponse for DonationRefused {
    fn into_response(self) -> Response {
        let (code, message, detail, value) = match self {
            Self::Error(error) => return error.into_response(),
            Self::RateChanged { sats_per_usd } => (
                ErrorCode::RateChanged,
                "The Lightning rate has changed: show the new number of sats before asking again",
                "sats_per_usd",
                json!(sats_per_usd),
            ),
            Self::AlreadyPaid { donation_id } => (
                ErrorCode::TipAlreadyPaid,
                "This tip is already paid",
                "donation_id",
                json!(donation_id),
            ),
            Self::NotPayable { donation_id } => (
                ErrorCode::TipNotPayable,
                "The invoice of this tip can no longer be paid",
                "donation_id",
                json!(donation_id),
            ),
        };
        let body = json!({ "error": code, "message": message, detail: value });
        (status_for_code(code), Json(body)).into_response()
    }
}

/// The `Idempotency-Key` of a request as it is stored. The donor is part of it, so a key
/// never leads to somebody else's tip.
fn stored_idempotency_key(headers: &HeaderMap, donor: &str) -> Result<Option<String>, MMError> {
    let Some(key) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let key = key
        .to_str()
        .map(str::trim)
        .ok()
        .filter(|key| (1..=255).contains(&key.len()))
        .ok_or_else(|| {
            MMError::api(
                ErrorCode::InvalidRequest,
                "Idempotency-Key must have 1 to 255 plain characters",
            )
        })?;
    let digest = Sha256::digest(format!("{donor}\n{key}"));
    Ok(Some(format!("tip:{}", hex::encode(digest))))
}

/// The answer to a tip with `amount_sats`, from its row, so that a repeated request gets the
/// very same one.
fn lightning_tip_answer(tip: &Donation) -> Result<CreateDonationResponse, MMError> {
    let (Some(bolt11), Some(payment_hash)) = (&tip.bolt11, &tip.payment_hash) else {
        return Err(MMError::Internal(format!(
            "Lightning tip {} has no invoice",
            tip.id
        )));
    };
    Ok(CreateDonationResponse {
        donation_id: tip.id,
        checkout_url: bolt11.clone(),
        invoice: Some(LightningInvoice {
            bolt11: bolt11.clone(),
            payment_hash: payment_hash.clone(),
            qr_data_url: None,
            amount_sats: invoice_sats(bolt11),
        }),
        tier: tip.tier.clone(),
        pin_duration_secs: tip.pin_duration_secs as u32,
        is_mock: tip.is_mock,
    })
}

/// The tip a repeated request already made, while it can still be paid. A paid one is not
/// given back, because apps show the invoice of every answer as one to pay, and neither is
/// one that no wallet can pay any more. The same key with another tip is refused: neither the
/// old invoice nor a second one is what the donor asked for.
async fn repeated_tip(
    state: &SharedState,
    auth: &AuthUser,
    idempotency_key: &str,
    req: &CreateDonationRequest,
    message: Option<&str>,
) -> Result<Option<CreateDonationResponse>, DonationRefused> {
    let Some(mut tip) = donation_by_idempotency_key(&state.db_pool, idempotency_key).await? else {
        return Ok(None);
    };
    let answer = lightning_tip_answer(&tip)?;
    let sats = answer.invoice.as_ref().and_then(|i| i.amount_sats);
    let same = tip.stream_id == req.stream_id
        && tip.amount_cents == req.amount_cents
        && tip.message.as_deref() == message
        && sats == req.amount_sats;
    if !same {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "This Idempotency-Key was already used for another tip",
        )
        .into());
    }

    // A test account that settles by itself: the first request ended before it did, or is
    // about to.
    if tip.is_mock
        && tip.status == DonationStatus::Pending.as_str()
        && db(state)
            .mock_auto_settle(&auth.user_id.0)
            .await
            .unwrap_or(false)
    {
        tip = settle_mock_donation(state, tip.id, auth, true).await?;
    }

    let donation_id = tip.id;
    match DonationStatus::from_str(&tip.status) {
        DonationStatus::Succeeded => Err(DonationRefused::AlreadyPaid { donation_id }),
        // The invoice of a test account names no time, and it is settled without a wallet.
        DonationStatus::Pending
            if tip.is_mock
                || mm_payment::bolt11::can_be_paid_at(&answer.checkout_url, chrono::Utc::now())
                    .unwrap_or(false) =>
        {
            Ok(Some(answer))
        }
        // It stays pending: the proof of a payment made in time may still come.
        DonationStatus::Pending | DonationStatus::Failed | DonationStatus::Refunded => {
            Err(DonationRefused::NotPayable { donation_id })
        }
    }
}

/// An invoice over exactly `sats` from the wallet behind `address`, and its payment hash. The money
/// goes from the payer's wallet to that one; this server only passes the invoice on.
pub(crate) async fn wallet_invoice(
    state: &SharedState,
    address: &str,
    sats: u64,
    message: Option<&str>,
) -> Result<(String, String), MMError> {
    let invoice = state
        .lnurl_client
        .request_invoice(address, sats.saturating_mul(1_000), message)
        .await
        .map_err(|e| lightning_invoice_error(address, e))?
        .pr;
    // Whoever pays it pays what it says, so it must ask for exactly the number asked for.
    mm_payment::bolt11::assert_invoice_amount_sats(&invoice, sats)
        .map_err(|e| lightning_wallet_failed(address, format!("not the invoice we asked for: {e}")))?;
    // Parsed at once: an invoice nobody can verify later is refused now.
    let hash = mm_payment::bolt11::extract_payment_hash(&invoice)
        .map_err(|e| lightning_wallet_failed(address, format!("invoice we could not parse: {e}")))?;
    Ok((invoice, hash))
}

/// Create a donation to the host of the specified stream.
///
/// Returns a Stripe Checkout URL. The viewer is redirected there to complete payment.
///
/// With `amount_sats` nobody is asked for another number of sats than the one they have
/// seen: when the rate has moved away from it, or is not known, there is no tip.
pub async fn create_donation(
    auth: AuthUser,
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<CreateDonationRequest>,
) -> Result<Json<CreateDonationResponse>, DonationRefused> {
    require_donations(&state)?;

    // E3 moderation: suspended users may not create donations (guard the donor).
    if mm_db::moderation_db::is_user_suspended(&state.db_pool, &auth.user_id.0)
        .await
        .unwrap_or(false)
    {
        return Err(MMError::api(ErrorCode::Forbidden, "account suspended").into());
    }

    let db = db(&state);
    let cfg = state.config();

    // M13: Validate donation amount (positive + within configured bounds)
    mm_core::validation::validate_donation_amount(
        req.amount_cents,
        cfg.monetization.min_donation_cents,
        cfg.monetization.max_donation_cents,
    )?;

    // M7: Sanitize donation message (strip control chars, HTML-escape, fit into 150)
    let message = req
        .message
        .as_deref()
        .map(|m| mm_core::validation::sanitize_display_text(m, 150));

    // Judged on the rail the donor asked for: the sandbox sends every tip to "mock".
    if req.amount_sats.is_some() && !asks_for_lightning(&req.payment_provider) {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "amount_sats is only for Lightning tips",
        )
        .into());
    }

    // Before the rate is looked at: a tip that exists stays what it is. Requests without
    // `amount_sats` never had their key read, and still have not.
    let repeat_key = match req.amount_sats {
        Some(_) => stored_idempotency_key(&headers, &auth.user_id.0)?,
        None => None,
    };
    if let Some(key) = &repeat_key
        && let Some(tip) = repeated_tip(&state, &auth, key, &req, message.as_deref()).await?
    {
        return Ok(Json(tip));
    }

    // Look up the stream to get the host user_id.
    let stream = state
        .db
        .get_stream(&StreamId(req.stream_id.clone()))
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Stream not found"))?;

    if stream.status != "active" {
        return Err(MMError::api(ErrorCode::StreamEnded, "Stream is not active").into());
    }
    refuse_closed_creator(&state, &stream.host_user_id).await?;

    // The host's "Allow Lightning tips" choice (V079). Judged on the rail the
    // viewer asked for, not on `provider` below: a sandbox user asking for
    // Lightning is routed to "mock" and would otherwise slip past.
    // An existing error code on purpose: shipped apps read the code list as
    // closed (tests/rest_contract_compat.rs).
    if !stream.allow_lightning_tips && asks_for_lightning(&req.payment_provider) {
        return Err(MMError::api(
            ErrorCode::InvalidPaymentProvider,
            "The host does not take Lightning tips on this stream",
        )
        .into());
    }

    // Look up the creator profile for the stream host.
    let creator = db
        .get_creator_profile(&stream.host_user_id)
        .await?
        .ok_or_else(|| {
            MMError::api(
                ErrorCode::CreatorNotOnboarded,
                "Stream host has not set up donations",
            )
        })?;

    // V047 sandbox: allowlisted users run against the mock provider on this
    // same server (real entitlement path, simulated money). Flag-read
    // failure → real provider (fail closed toward real money).
    // The creator Stripe-onboarding gate and the LNURL-pay branch below
    // only trigger for "stripe"/"lightning", so mock users skip both.
    let mock_user = db
        .mock_payments_enabled(&auth.user_id.0)
        .await
        .unwrap_or(false);

    // Validate + normalize the requested payment provider. Lightning aliases
    // accepted for ergonomics. Anything else → 400 with a stable error code so
    // the client can surface a useful message.
    let provider: &str = if mock_user {
        "mock"
    } else {
        match req.payment_provider.to_lowercase().as_str() {
            "lightning" | "ln" => "lightning",
            "stripe" | "" => "stripe",
            other => {
                return Err(MMError::api(
                    ErrorCode::InvalidPaymentProvider,
                    format!("Unknown payment provider: {other}"),
                )
                .into());
            }
        }
    };

    // Stripe requires a connected account + completed onboarding. Lightning
    // requires the creator's own Lightning Address: the invoice is requested
    // from their wallet (LNURL-pay), so the operator never holds the money.
    // There is no operator-wallet fallback; a creator without an address
    // cannot receive Lightning tips and the request is refused.
    let lnurl_address = creator.lightning_address.as_deref().filter(|a| !a.is_empty());
    if provider == "lightning" && lnurl_address.is_none() {
        return Err(
            MMError::api(ErrorCode::CreatorNotOnboarded, LIGHTNING_ADDRESS_REQUIRED).into(),
        );
    }
    if provider == "stripe" {
        if !creator.onboarding_complete {
            return Err(MMError::api(
                ErrorCode::CreatorNotOnboarded,
                "Stream host has not completed Stripe onboarding",
            )
            .into());
        }
        if creator.stripe_account_id.is_none() {
            return Err(MMError::api(
                ErrorCode::CreatorNotOnboarded,
                "Stream host has no Stripe account",
            )
            .into());
        }
    }

    // The creator's charge mode (the mode they onboarded with, never the server
    // setting). A direct creator's tip is a Checkout Session on their own
    // account; everything else, the sandbox included, is the destination form.
    let direct_account: Option<String> = if provider == "stripe" {
        match crate::stripe_accounts::creator_payment_account(payments_pool(&state)?, &stream.host_user_id)
            .await?
        {
            Some(acct) if acct.mode == ChargeMode::Direct => acct.account_id,
            _ => None,
        }
    } else {
        None
    };

    // Before anything is made. A tip without `amount_sats` needs no rate and never gets
    // these two answers, which the released apps do not know.
    if let Some(seen) = req.amount_sats {
        let sats_per_usd = lightning_rate::current(&state).await?.sats_per_usd;
        if !still_worth(req.amount_cents, seen, sats_per_usd) {
            return Err(DonationRefused::RateChanged { sats_per_usd });
        }
    }

    // Calculate tier and fees.
    let tier_info = tier_for_amount(req.amount_cents);
    let fees = calculate_fees(req.amount_cents, creator.platform_fee_pct);

    // Generate donation ID and idempotency key.
    let donation_id = Uuid::new_v4();
    let idempotency_key = repeat_key
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    // Build metadata for the checkout session (Stripe + Lightning both honor it).
    let donor_user_id = auth.user_id.0.clone();
    let mut metadata = std::collections::HashMap::with_capacity(3);
    metadata.insert("donation_id".to_owned(), donation_id.to_string());
    metadata.insert("stream_id".to_owned(), req.stream_id.clone());
    metadata.insert("donor_user_id".to_owned(), donor_user_id.clone());

    let base_url = cfg
        .server
        .public_url
        .as_deref()
        .unwrap_or("https://localhost:6167");
    let registry = payment_registry(&state)?;

    // Provider routing:
    //  * Lightning (the creator's Lightning Address, checked above) → LNURL-pay, wallet to wallet
    //  * Stripe and the sandbox                                     → checkout via the registry
    //
    // The LNURL-pay path bypasses the registry entirely because the operator
    // has no Lightning node — invoices come straight from the recipient's wallet.
    // BOLT11 + payment_hash captured here when the LNURL-pay path runs;
    // both get persisted on the donation row so the lightning-proof
    // endpoint can verify donor-supplied preimages without re-parsing
    // anything client-controlled.
    let mut bolt11_for_storage: Option<String> = None;
    let mut payment_hash_for_storage: Option<String> = None;
    // Sandbox lightning (V047+settle): a mock user asking for Lightning gets
    // a fake invoice, never "unavailable". The BOLT11 is deliberately
    // unpayable on any real network (lnmock prefix); settlement happens only
    // through the mock settle endpoint / auto_settle below, which flip the
    // mock-tagged row and run the real entitlement side-effects.
    let mock_lightning = mock_user && asks_for_lightning(&req.payment_provider);
    if mock_lightning {
        let (fake_bolt11, fake_hash) = mock_lightning_invoice(req.amount_cents, req.amount_sats);
        bolt11_for_storage = Some(fake_bolt11);
        payment_hash_for_storage = Some(fake_hash);
    }
    let checkout_resp = if provider == "lightning"
        && let Some(addr) = lnurl_address
    {
        let amount_sats = req
            .amount_sats
            .unwrap_or_else(|| usd_cents_to_sats(req.amount_cents));
        if amount_sats <= 0 {
            return Err(
                MMError::Lightning("amount converts to <= 0 sats".to_owned()).into(),
            );
        }
        // The amount is also the one the donor has seen: released apps, which send no
        // `amount_sats`, show the same 1,500 for a dollar.
        let (invoice, payment_hash) =
            wallet_invoice(&state, addr, amount_sats as u64, message.as_deref()).await?;
        bolt11_for_storage = Some(invoice.clone());
        payment_hash_for_storage = Some(payment_hash);

        // session_id is the donation_id (our local correlation key) — the
        // operator has no Lightning settlement webhook, so the donation row
        // moves to Succeeded via the lightning-proof endpoint when the
        // donor's wallet returns a preimage that hashes to this BOLT11's
        // payment_hash.
        CheckoutResponse {
            session_id: donation_id.to_string(),
            checkout_url: invoice,
        }
    } else {
        let creator_account = direct_account
            .clone()
            .or_else(|| creator.stripe_account_id.clone())
            .unwrap_or_default();

        registry
            .create_checkout(
                provider,
                CheckoutRequest {
                    mode: CheckoutMode::Payment,
                    amount_cents: Some(req.amount_cents),
                    currency: "usd".to_owned(),
                    creator_account_id: creator_account,
                    platform_fee_cents: Some(fees.platform_fee_cents),
                    success_url: return_pages::checkout_success_url(base_url, CheckoutKind::Donation, donation_id),
                    cancel_url: return_pages::checkout_cancel_url(base_url, CheckoutKind::Donation, donation_id),
                    metadata,
                    price_id: None,
                    charge_mode: if direct_account.is_some() {
                        ChargeMode::Direct
                    } else {
                        ChargeMode::Destination
                    },
                    automatic_tax: false,
                },
            )
            .await
            .map_err(|e| MMError::Stripe(e.to_string()))?
    };

    // Insert donation row in PG (status: pending).
    let donation = Donation {
        id: donation_id,
        stream_id: req.stream_id.clone(),
        donor_user_id,
        recipient_user_id: stream.host_user_id,
        amount_cents: req.amount_cents,
        currency: "usd".to_owned(),
        message: message.clone(),
        tier: tier_info.name.to_owned(),
        pin_duration_secs: tier_info.pin_duration_secs as i32,
        stripe_session_id: Some(checkout_resp.session_id.clone()),
        stripe_payment_intent_id: None,
        status: DonationStatus::Pending.as_str().to_owned(),
        idempotency_key,
        created_at: chrono::Utc::now(),
        bolt11: bolt11_for_storage.clone(),
        payment_hash: payment_hash_for_storage.clone(),
        // V047: tagged at WRITE time — mock rows must never reach real
        // disbursement, and clients badge (never hide) the marker.
        is_mock: mock_user,
        // The account the session lives on, in the insert itself: later
        // events for this row are honoured only from that account, and the
        // session's completion can arrive as soon as the row exists.
        stripe_account_id: direct_account.clone(),
    };
    if let Err(error) = db.create_donation(&donation).await {
        // The same request at the same time was faster: its tip is the tip, and the invoice
        // made here is shown to nobody.
        if let Some(key) = &repeat_key
            && let Some(tip) = repeated_tip(&state, &auth, key, &req, message.as_deref()).await?
        {
            return Ok(Json(tip));
        }
        return Err(error.into());
    }

    state.metrics.donations_total.inc();

    // Sandbox auto_settle (V047+settle): the allowlisted user asked for
    // instant sandbox completion — settle now through the same path the
    // manual endpoint uses (real side-effects, mock-tagged row, audited).
    // Flag-read failure → manual settle only (fail closed).
    if mock_user
        && db
            .mock_auto_settle(auth.user_id.0.as_str())
            .await
            .unwrap_or(false)
    {
        settle_mock_donation(&state, donation_id, &auth, true).await?;
    }

    // Only auto-complete in debug builds with mock provider.
    // In release builds, MockProvider donations stay "pending" -- operator must
    // manually approve via admin panel or use real Stripe webhooks.
    if cfg!(debug_assertions)
        && let Some(p) = registry.get("stripe")
        && p.is_mock()
    {
        tracing::info!(donation_id = %donation_id, "MockProvider: auto-completing donation (debug build only)");
        db.update_donation_status(
            donation.stripe_session_id.as_deref().unwrap_or_default(),
            mm_db::models::DonationStatus::Succeeded,
            Some("mock_pi_auto"),
        )
        .await
        .ok(); // Best-effort, don't fail the response
        state
            .metrics
            .donations_amount_cents_total
            .inc_by(req.amount_cents as u64);
    }

    if req.amount_sats.is_some() {
        return Ok(Json(lightning_tip_answer(&donation)?));
    }

    // Lightning responses surface the BOLT11 + payment hash so the client can
    // render a QR and poll status. Stripe responses omit `invoice` entirely
    // (serde `skip_serializing_if`) — backward-compatible.
    // Sandbox lightning serves the stored fake invoice (never "unavailable");
    // `is_mock` on the response tells clients to badge it.
    let invoice = if mock_lightning
        && let (Some(bolt11), Some(payment_hash)) =
            (bolt11_for_storage.clone(), payment_hash_for_storage.clone())
    {
        Some(LightningInvoice {
            amount_sats: invoice_sats(&bolt11),
            bolt11,
            payment_hash,
            qr_data_url: None,
        })
    } else if provider == "lightning" {
        Some(LightningInvoice {
            bolt11: checkout_resp.checkout_url.clone(),
            payment_hash: checkout_resp.session_id.clone(),
            qr_data_url: None, // PR B (qrcode crate) lands separately.
            amount_sats: invoice_sats(&checkout_resp.checkout_url),
        })
    } else {
        None
    };

    Ok(Json(CreateDonationResponse {
        donation_id,
        checkout_url: checkout_resp.checkout_url,
        invoice,
        tier: tier_info.name.to_owned(),
        pin_duration_secs: tier_info.pin_duration_secs,
        // V047 client visibility: sandboxed users MUST badge this.
        is_mock: mock_user,
    }))
}

// ---------------------------------------------------------------------------
// POST /donations/{id}/lightning-proof
// ---------------------------------------------------------------------------
//
// Lets the donor's wallet (or the donor manually) prove a Lightning
// donation actually settled, by handing the operator the BOLT11
// preimage. The operator hashes it and compares to the payment_hash
// we extracted from the BOLT11 at /donations time:
//
//     SHA256(preimage) == payment_hash    ⇒ flip status to Succeeded
//
// This is cryptographic — not a trust signal. The wallet literally
// cannot produce the preimage unless settlement happened on the
// Lightning network.
//
// Donors reach this endpoint via:
//   * Web (mm-viewer / fluffychat-mm web): WebLN auto-confirms on Alby /
//     Bitcoin Connect; manual paste field as fallback for `lightning:`
//     URI handoff users.
//   * Mobile: manual paste field on the BOLT11 sheet (M2 NWC will
//     auto-confirm via NIP-47 pay_invoice over the paired relay).

#[derive(Debug, Deserialize)]
pub struct LightningProofRequest {
    /// Hex-encoded preimage (64 chars / 32 raw bytes).
    pub preimage: String,
}

#[derive(Debug, Serialize)]
pub struct LightningProofResponse {
    pub donation_id: Uuid,
    pub status: String,
    pub confirmed_at: String,
}

pub async fn submit_lightning_proof(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(donation_id): Path<Uuid>,
    Json(req): Json<LightningProofRequest>,
) -> Result<Json<LightningProofResponse>, ApiError> {
    require_donations(&state)?;
    let db = db(&state);

    let donation = db
        .get_donation(donation_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Donation not found"))?;

    // Only the original donor (or the recipient) can submit a proof. This
    // prevents a third party from spamming the endpoint with random
    // preimages — though even without this check the cryptographic
    // verification means at worst they could only confirm donations they
    // somehow obtained the preimage for.
    let me = auth.user_id.0.as_str();
    if me != donation.donor_user_id && me != donation.recipient_user_id {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "Only the donor or recipient can submit a Lightning payment proof",
        )
        .into());
    }

    let payment_hash = donation.payment_hash.as_deref().ok_or_else(|| {
        MMError::api(
            ErrorCode::InvalidRequest,
            "This donation has no associated Lightning invoice (Stripe rail or pre-V018 row)",
        )
    })?;

    // Already confirmed? Idempotent — return the existing state instead
    // of re-hashing.
    if donation.status == DonationStatus::Succeeded.as_str() {
        return Ok(Json(LightningProofResponse {
            donation_id,
            status: donation.status.clone(),
            confirmed_at: donation.created_at.to_rfc3339(),
        }));
    }

    mm_payment::bolt11::verify_preimage(&req.preimage, payment_hash).map_err(|e| match e {
        mm_payment::bolt11::Bolt11Error::PreimageMismatch => MMError::api(
            ErrorCode::InvalidRequest,
            "Preimage does not match this donation's payment_hash",
        ),
        mm_payment::bolt11::Bolt11Error::BadPreimage => MMError::api(
            ErrorCode::InvalidRequest,
            "Preimage must be 32 bytes hex-encoded (64 hex characters)",
        ),
        other => MMError::Internal(format!("preimage verification failed: {other}")),
    })?;

    // Hash matched — flip the row to Succeeded. We re-use the existing
    // update_donation_status path so all the downstream side effects
    // (metrics, donation feed broadcast, etc.) fire identically to the
    // Stripe webhook flow.
    let session_id = donation
        .stripe_session_id
        .as_deref()
        .ok_or_else(|| MMError::Internal("donation row missing session_id".into()))?;
    let updated = db
        .update_donation_status(session_id, DonationStatus::Succeeded, None)
        .await?
        .ok_or_else(|| MMError::Internal("donation row vanished mid-update".into()))?;

    state
        .metrics
        .donations_amount_cents_total
        .inc_by(updated.amount_cents as u64);

    // OBS overlay: same tip alert as the card path.
    crate::overlay::queue_tip_event(&state, &updated).await;

    tracing::info!(
        donation_id = %donation_id,
        amount_cents = updated.amount_cents,
        "Lightning donation confirmed via preimage proof"
    );

    Ok(Json(LightningProofResponse {
        donation_id,
        status: updated.status.clone(),
        confirmed_at: chrono::Utc::now().to_rfc3339(),
    }))
}

// ---------------------------------------------------------------------------
// GET /streams/{id}/donations
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct DonationFeedQuery {
    pub limit: Option<i64>,
    pub after: Option<String>, // ISO 8601 timestamp
}

#[derive(Debug, Serialize)]
pub struct DonationFeedResponse {
    pub donations: Vec<DonationDetailResponse>,
}

#[derive(Debug, Serialize)]
pub struct DonationDetailResponse {
    pub id: Uuid,
    pub stream_id: String,
    /// For the host the donor's Matrix id: the apps add up a person's donations by it, and
    /// two people can have the same name. For everybody else only its localpart.
    pub donor_display_name: String,
    pub amount_cents: i64,
    pub currency: String,
    pub message: Option<String>,
    pub tier: String,
    pub pin_duration_secs: i32,
    pub color: String,
    pub status: String,
    pub created_at: String,
}

/// Return recent successful donations for a stream (overlay feed), to someone who may see
/// the stream (else 404).
pub async fn get_donation_feed(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(stream_id): Path<String>,
    Query(query): Query<DonationFeedQuery>,
) -> Result<Json<DonationFeedResponse>, ApiError> {
    require_donations(&state)?;
    // Every viewer polls this.
    let stream = crate::client::watched_stream_or_404(&state, &stream_id, &auth.user_id).await?;
    let is_host = stream.host_user_id == auth.user_id.0;
    let db = db(&state);

    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let after = query
        .after
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));

    let donations = db.get_donation_feed(&stream_id, limit, after).await?;

    let details: Vec<DonationDetailResponse> = donations
        .into_iter()
        .map(|d| {
            let tier_info = tier_for_amount(d.amount_cents);
            DonationDetailResponse {
                id: d.id,
                stream_id: d.stream_id,
                donor_display_name: if is_host {
                    d.donor_user_id
                } else {
                    crate::catalogue::localpart(&d.donor_user_id).to_string()
                },
                amount_cents: d.amount_cents,
                currency: d.currency,
                message: d.message,
                tier: d.tier,
                pin_duration_secs: d.pin_duration_secs,
                color: tier_info.color.to_string(),
                status: d.status,
                created_at: d.created_at.to_rfc3339(),
            }
        })
        .collect();

    Ok(Json(DonationFeedResponse { donations: details }))
}

// ---------------------------------------------------------------------------
// POST /webhooks/stripe and POST /webhooks/stripe/connect
// ---------------------------------------------------------------------------

/// The webhook endpoint a verified event came in on. It decides which Stripe
/// account the event speaks for ([`WebhookOrigin::event_account`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookOrigin {
    /// `POST /_mm/webhooks/stripe`: the operator's own Stripe account, signed
    /// with `webhook_signing_secret`.
    Platform,
    /// `POST /_mm/webhooks/stripe/connect`: creators' connected accounts,
    /// signed with `connect_webhook_signing_secret`.
    Connect,
}

impl WebhookOrigin {
    /// The account an event speaks for: on the Connect endpoint, the connected
    /// account Stripe names in `event.account`; on the platform endpoint, the
    /// platform account (`None`), whatever the payload carries.
    pub fn event_account(self, event: &stripe::Event) -> Option<&str> {
        match self {
            Self::Platform => None,
            Self::Connect => event.account.as_deref(),
        }
    }
}

/// Stripe webhook for the operator's own account. Verifies the signature with
/// `webhook_signing_secret`, then runs the event (`process_verified_event`).
///
/// This endpoint is UNAUTHENTICATED (no JWT) -- authentication is via Stripe
/// signature verification.
pub async fn stripe_webhook(
    State(state): State<SharedState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<axum::http::StatusCode, ApiError> {
    require_monetization(&state)?;

    // Runtime guard: even if startup validation passed, verify the webhook
    // signing secret is still present and meets minimum length for HMAC security.
    let cfg = state.config();
    let secret = &cfg.monetization.webhook_signing_secret;
    if secret.len() < 32 {
        tracing::error!("Webhook secret too short or empty -- rejecting all webhooks");
        return Err(
            MMError::api(ErrorCode::WebhookInvalid, "Webhook processing unavailable").into(),
        );
    }

    let event = verify_stripe_event(&headers, &body, secret)?;
    process_verified_event(state, event, WebhookOrigin::Platform).await
}

/// Stripe webhook for creators' connected accounts (a Connect endpoint).
/// Verifies the signature with `connect_webhook_signing_secret`, then runs the
/// event like the platform endpoint, with the event's `account` as the account
/// it speaks for.
///
/// UNAUTHENTICATED (no JWT) like the platform endpoint: authentication is the
/// Stripe signature.
pub async fn stripe_connect_webhook(
    State(state): State<SharedState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<axum::http::StatusCode, ApiError> {
    require_monetization(&state)?;

    let cfg = state.config();
    let secret = &cfg.monetization.connect_webhook_signing_secret;
    if secret.len() < 32 {
        tracing::error!(
            "Connect webhook secret too short or empty -- rejecting all Connect webhooks"
        );
        return Err(MMError::Internal("Connect webhook processing unavailable".to_string()).into());
    }

    let event = verify_stripe_event(&headers, &body, secret)?;
    process_verified_event(state, event, WebhookOrigin::Connect).await
}

/// Check the `Stripe-Signature` of `body` against `secret` and parse the event.
fn verify_stripe_event(
    headers: &axum::http::HeaderMap,
    body: &[u8],
    secret: &str,
) -> Result<stripe::Event, ApiError> {
    // Extract Stripe-Signature header.
    let sig = headers
        .get("Stripe-Signature")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            MMError::api(ErrorCode::WebhookInvalid, "Missing Stripe-Signature header")
        })?;

    // Verify signature and parse event.
    let payload_str = std::str::from_utf8(body)
        .map_err(|e| MMError::api(ErrorCode::WebhookInvalid, format!("Invalid UTF-8: {e}")))?;

    let event = stripe::Webhook::construct_event(
        payload_str,
        sig,
        secret,
    )
    .map_err(|e| {
        MMError::api(
            ErrorCode::WebhookInvalid,
            format!("Signature verification failed: {e}"),
        )
    })?;
    Ok(event)
}

/// Run a verified event once: the claim (advisory lock and `mm_webhook_log`),
/// the slot permits, the processing timeout and the retry rules are the same
/// for both endpoints. `origin` decides the account the event speaks for.
pub(crate) async fn process_verified_event(
    state: SharedState,
    event: stripe::Event,
    origin: WebhookOrigin,
) -> Result<axum::http::StatusCode, ApiError> {
    let event_id = event.id.as_str();
    let event_account = origin.event_account(&event);
    let event_type_str = event.type_.to_string();

    // A bounded number of deliveries process at once; a delivery that waits
    // too long for a slot is told to come back.
    let Ok(Ok(_permit)) =
        tokio::time::timeout(WEBHOOK_PERMIT_WAIT, webhook_slots_state().permits.acquire()).await
    else {
        tracing::warn!(event_id = %event_id, "No webhook slot free; asking Stripe to retry");
        return Ok(axum::http::StatusCode::SERVICE_UNAVAILABLE);
    };

    // Claim the event for the whole of processing. Only a processed event
    // (or one that failed for good) leaves a log row, so a delivery that
    // fails on an error that can pass is redelivered and run again.
    let pool = payments_pool(&state)?;
    let claim = match claim_webhook_event(pool, event_id).await {
        Ok(WebhookClaim::Held(claim)) => claim,
        Ok(WebhookClaim::InFlight) => {
            tracing::info!(event_id = %event_id, "Webhook event in flight elsewhere; asking Stripe to retry");
            return Ok(axum::http::StatusCode::SERVICE_UNAVAILABLE);
        }
        Ok(WebhookClaim::Done) => {
            tracing::debug!(event_id = %event_id, "Duplicate webhook event, ignoring");
            return Ok(axum::http::StatusCode::OK);
        }
        Err(e) => {
            tracing::error!(event_id = %event_id, error = %e, "Webhook claim failed; asking Stripe to retry");
            return Ok(axum::http::StatusCode::SERVICE_UNAVAILABLE);
        }
    };

    state.metrics.stripe_webhook_received_total.inc();

    // Route by event type.
    let outcome = tokio::time::timeout(WEBHOOK_PROCESSING_TIMEOUT, async {
        match event.type_ {
            // Stripe names the connected account on every Connect event. One
            // without it would read as the platform's and could reach
            // platform rows, so it is refused whatever its type.
            _ if origin == WebhookOrigin::Connect && event.account.is_none() => {
                warn_not_owner(event_id, None, &"(the event names no account)");
                Ok(())
            }
            stripe::EventType::CheckoutSessionCompleted => {
                handle_checkout_completed(&state, &event, event_account).await
            }
            stripe::EventType::AccountUpdated => match &event.data.object {
                stripe::EventObject::Account(account) => {
                    handle_account_updated(
                        &state,
                        event_id,
                        account,
                        origin,
                        event.account.as_deref(),
                    )
                    .await
                }
                _ => Err(MMError::Internal(
                    "Expected Account in account.updated".to_string(),
                )),
            },
            stripe::EventType::AccountApplicationDeauthorized => {
                handle_account_deauthorized(&state, &event, origin).await
            }
            stripe::EventType::CustomerSubscriptionDeleted => {
                handle_subscription_deleted(&state, &event, event_account).await
            }
            stripe::EventType::CustomerSubscriptionUpdated => {
                handle_subscription_updated(&state, &event, event_account).await
            }
            stripe::EventType::InvoicePaymentFailed => {
                handle_invoice_payment_failed(&state, &event, event_account).await
            }
            stripe::EventType::InvoicePaid => {
                handle_invoice_paid(&state, &event, event_account).await
            }
            stripe::EventType::ChargeDisputeCreated => {
                handle_charge_revoked(&state, &event, event_account, "dispute").await
            }
            stripe::EventType::ChargeRefunded => {
                handle_charge_revoked(&state, &event, event_account, "refund").await
            }
            other => {
                tracing::info!(event_type = %other, "Unhandled Stripe event type");
                Ok(())
            }
        }
    })
    .await;

    // A timeout counts as an error that can pass.
    let (error, retry) = match outcome {
        Ok(Ok(())) => return Ok(commit_webhook_claim(claim, event_id, &event_type_str).await),
        Ok(Err(e)) => {
            let retry = is_retryable_webhook_error(&e);
            (e.to_string(), retry)
        }
        Err(_) => (
            format!(
                "processing took longer than {} s",
                WEBHOOK_PROCESSING_TIMEOUT.as_secs()
            ),
            true,
        ),
    };
    state.metrics.stripe_webhook_failed_total.inc();
    if retry {
        tracing::error!(event_id = %event_id, error = %error, "Webhook processing failed");
        // Nothing is recorded: the rollback releases the claim, and Stripe's
        // redelivery runs the event again.
        if let Err(e) = claim.rollback().await {
            tracing::warn!(event_id = %event_id, error = %e, "Webhook claim rollback failed");
        }
        return Ok(axum::http::StatusCode::SERVICE_UNAVAILABLE);
    }
    tracing::error!(
        event_id = %event_id,
        error = %error,
        "Webhook processing failed (permanent, not retried)"
    );
    Ok(commit_webhook_claim(claim, event_id, &event_type_str).await)
}

/// The most webhook deliveries processed at once (the default pool of 20
/// connections gets this many). Each delivery holds a pooled connection (its
/// claim) for the whole of processing and its handler takes another, so the
/// slots bound the share of the pool webhooks can take from API traffic.
const MAX_WEBHOOK_SLOTS: usize = 4;
/// How long a delivery waits for a free slot before it answers 503.
const WEBHOOK_PERMIT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// Processing that takes longer rolls the claim back and answers 503.
const WEBHOOK_PROCESSING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// How long one delivery of `account.application.deauthorized` spends on
/// disconnect notices ([`crate::account_notices::SubscriberNotifier::send_budget`]):
/// none is started after it, and one still unanswered at its end is cut off.
/// The rest of the processing timeout is left for the marks.
pub(crate) const DISCONNECT_NOTICE_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);
const _: () =
    assert!(DISCONNECT_NOTICE_BUDGET.as_secs() + 5 <= WEBHOOK_PROCESSING_TIMEOUT.as_secs());

/// The webhook slots: set once at startup from the pool size
/// ([`init_webhook_slots`]); a state that was never sized (one a test builds)
/// gets the default pool's [`MAX_WEBHOOK_SLOTS`].
static WEBHOOK_SLOTS: std::sync::OnceLock<WebhookSlots> = std::sync::OnceLock::new();

struct WebhookSlots {
    slots: usize,
    permits: tokio::sync::Semaphore,
}

impl WebhookSlots {
    fn new(slots: usize) -> Self {
        Self {
            slots,
            permits: tokio::sync::Semaphore::new(slots),
        }
    }
}

/// Webhook slots for a pool of `max_conns` connections: a quarter of the pool,
/// so deliveries in flight (two connections each) take at most half of a pool
/// of 4 or more; at least one, at most [`MAX_WEBHOOK_SLOTS`].
fn webhook_slots_for(max_conns: u32) -> usize {
    (max_conns as usize / 4).clamp(1, MAX_WEBHOOK_SLOTS)
}

/// Size the webhook slots for a Postgres pool of `pool_max_conns` connections
/// (`MM_PG_MAX_CONNS`). Called once at startup, before the webhook routes
/// serve; a later call changes nothing.
pub fn init_webhook_slots(pool_max_conns: u32) {
    let slots = webhook_slots_for(pool_max_conns);
    match WEBHOOK_SLOTS.set(WebhookSlots::new(slots)) {
        Ok(()) => tracing::info!(
            webhook_slots = slots,
            pool_max_connections = pool_max_conns,
            "Stripe webhook slots sized for the database pool"
        ),
        Err(_) => tracing::warn!(
            webhook_slots = webhook_slots(),
            pool_max_connections = pool_max_conns,
            "Stripe webhook slots were already set; keeping them"
        ),
    }
}

/// How many webhook deliveries are processed at once.
pub fn webhook_slots() -> usize {
    webhook_slots_state().slots
}

fn webhook_slots_state() -> &'static WebhookSlots {
    WEBHOOK_SLOTS.get_or_init(|| WebhookSlots::new(MAX_WEBHOOK_SLOTS))
}

enum WebhookClaim {
    /// This delivery holds the event's lock (inside the transaction) and runs it.
    Held(sqlx::Transaction<'static, sqlx::Postgres>),
    /// Another delivery of the same event holds the lock right now.
    InFlight,
    /// The event was processed, or failed for good, before.
    Done,
}

/// Take the event's advisory lock without waiting: a duplicate must never
/// wait while it holds a pooled connection the handler it waits for may need.
async fn claim_webhook_event(pool: &PgPool, event_id: &str) -> Result<WebhookClaim, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtext($1))")
        .bind(event_id)
        .fetch_one(&mut *tx)
        .await?;
    if !locked {
        tx.rollback().await?;
        return Ok(WebhookClaim::InFlight);
    }
    let done: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mm_webhook_log WHERE stripe_event_id = $1)",
    )
    .bind(event_id)
    .fetch_one(&mut *tx)
    .await?;
    if done {
        tx.rollback().await?;
        return Ok(WebhookClaim::Done);
    }
    Ok(WebhookClaim::Held(tx))
}

/// Record the event as handled and release its claim: 200, or 503 when the
/// record did not land (Stripe then redelivers, and the handlers are safe to
/// run again).
async fn commit_webhook_claim(
    mut claim: sqlx::Transaction<'static, sqlx::Postgres>,
    event_id: &str,
    event_type: &str,
) -> axum::http::StatusCode {
    let recorded = async {
        sqlx::query("INSERT INTO mm_webhook_log (stripe_event_id, event_type) VALUES ($1, $2)")
            .bind(event_id)
            .bind(event_type)
            .execute(&mut *claim)
            .await?;
        claim.commit().await
    }
    .await;
    match recorded {
        Ok(()) => axum::http::StatusCode::OK,
        Err(e) => {
            tracing::error!(event_id = %event_id, error = %e, "Webhook log commit failed; asking Stripe to retry");
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

/// A handler error that can pass (a database, Stripe, Redis or homeserver
/// hiccup) is worth Stripe's retry. Everything else (a payload of the wrong
/// shape, an id that does not parse, Stripe's own 4xx answer other than 401,
/// 403 and 429: see `stripe_call_error`) fails the same way every time.
fn is_retryable_webhook_error(e: &MMError) -> bool {
    matches!(
        e,
        MMError::Database(_) | MMError::Stripe(_) | MMError::Redis(_) | MMError::Homeserver(_)
    )
}

/// Classify a Stripe API error where the call is made.
///
/// Permanent: the API's 402 `MM_PAYMENT_FAILED`, which a webhook records.
/// - Stripe's own 4xx answer, except 401, 403 and 429: it will be the same
///   next time.
/// - A request mm-core cannot build (`QueryStringSerialize`,
///   `UnsupportedVersion`): it fails the same way every time.
///
/// Retried by a webhook: `MMError::Stripe`, the same 402 to API callers.
/// - A 401 or 403: a rolled or restricted key, which an operator can fix.
///   Recording it would drop the event for good (after a full refund,
///   Stripe would go on billing a subscription that has ended here).
/// - A 429, a 5xx, network and timeout errors.
/// - `JSONSerialize`: async-stripe also reports a non-2xx answer whose body
///   is not Stripe's error JSON this way (a proxy's 502 page, an empty 5xx),
///   and drops the status, so it cannot be told apart from a passing outage.
fn stripe_call_error(e: stripe::StripeError) -> MMError {
    match &e {
        stripe::StripeError::Stripe(req)
            if (400..500).contains(&req.http_status)
                && !matches!(req.http_status, 401 | 403 | 429) =>
        {
            tracing::warn!(http_status = req.http_status, error = %e, "Stripe refused the call");
        }
        stripe::StripeError::QueryStringSerialize(_) | stripe::StripeError::UnsupportedVersion => {
            tracing::warn!(error = %e, "Stripe call could not be made");
        }
        _ => return MMError::Stripe(e.to_string()),
    }
    MMError::api(ErrorCode::PaymentFailed, "Payment processing failed")
}

/// The Stripe client for objects on `account` (a subscription row's
/// `stripe_account_id`; `None` is the platform account). `Ok(None)` when the
/// server has no Stripe client. An account id that does not parse is a
/// permanent error for that row: it never falls back to the platform client,
/// which would act on the wrong account.
fn client_for_account(
    state: &SharedState,
    account: Option<&str>,
) -> Result<Option<stripe::Client>, MMError> {
    if state.stripe_client.is_none() {
        return Ok(None);
    }
    match crate::stripe_accounts::stripe_client_for(state, account) {
        Some(client) => Ok(Some(client)),
        None => {
            tracing::error!(
                account = account.unwrap_or(""),
                "Stripe account stored on the row is not a valid account id"
            );
            Err(MMError::Internal(
                "stored Stripe account id is not valid".to_string(),
            ))
        }
    }
}

/// A row a webhook would change, and the Stripe account its objects live on
/// (`None` = the platform account).
#[derive(Debug, sqlx::FromRow)]
struct OwnedRow {
    id: Uuid,
    stripe_account_id: Option<String>,
    /// A subscription whose creator disconnected the account it lives on
    /// (`disconnect_notice_sent_at`); read by [`subscription_row`] only.
    #[sqlx(default)]
    disconnected: bool,
}

/// The account binding. A webhook changes a subscription or donation row, or
/// calls Stripe about it, only when the event speaks for the account the row's
/// objects live on: `event_account` ([`WebhookOrigin::event_account`]) must
/// equal the row's `stripe_account_id`, `None` for the platform on both sides.
/// Otherwise this logs the refusal and answers `false`; the caller then
/// changes nothing and returns `Ok`, so the event is recorded and answered 200,
/// a permanent no-op.
///
/// A creator owns a full Stripe account and can put any metadata on objects
/// there, so an event's own account is the only thing about it that says
/// which rows it may touch.
fn event_owns_row(
    event_id: &str,
    event_account: Option<&str>,
    row_id: &dyn std::fmt::Display,
    row_account: Option<&str>,
) -> bool {
    if event_account == row_account {
        return true;
    }
    warn_not_owner(event_id, event_account, row_id);
    false
}

/// The WARN of a refused event: `row_id` is the row (or the Stripe account,
/// for account events) the event named.
fn warn_not_owner(event_id: &str, event_account: Option<&str>, row_id: &dyn std::fmt::Display) {
    tracing::warn!(
        event_id = %event_id,
        event_account = %event_account.unwrap_or("platform"),
        row_id = %row_id,
        "Stripe event account does not own the row"
    );
}

/// The subscription row carrying `stripe_sub_id`, whatever its status.
async fn subscription_row(pool: &PgPool, stripe_sub_id: &str) -> Result<Option<OwnedRow>, MMError> {
    sqlx::query_as::<_, OwnedRow>(
        "SELECT id, stripe_account_id, disconnect_notice_sent_at IS NOT NULL AS disconnected
           FROM mm_subscriptions WHERE stripe_subscription_id = $1",
    )
    .bind(stripe_sub_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))
}

/// The subscription row carrying `stripe_sub_id`, when the event may change
/// it ([`event_owns_row`]). `None` when no row carries the id (there is
/// nothing to change, and no Stripe call is made about it), or when the row
/// belongs to another account.
async fn bound_subscription(
    pool: &PgPool,
    event_id: &str,
    event_account: Option<&str>,
    stripe_sub_id: &str,
) -> Result<Option<OwnedRow>, MMError> {
    let row = subscription_row(pool, stripe_sub_id).await?;
    Ok(row.filter(|row| {
        event_owns_row(
            event_id,
            event_account,
            &row.id,
            row.stripe_account_id.as_deref(),
        )
    }))
}

/// Whether `row` is a subscription whose creator disconnected the account it
/// lives on. Such a row stays as the disconnect left it, ending at its period
/// end: an update, renewal or failed payment from that account changes
/// nothing and leads to no Stripe call about it. Logged when so.
fn left_disconnected(event_id: &str, row: &OwnedRow) -> bool {
    if row.disconnected {
        tracing::info!(
            event_id = %event_id,
            subscription_id = %row.id,
            "Subscription's creator disconnected their payments; the event changes nothing"
        );
    }
    row.disconnected
}

/// Stripe's current state of `stripe_sub_id` on `account` (the row's
/// account), read when there is a Stripe client and the id is a real `sub_`
/// id; `None` otherwise.
async fn current_stripe_subscription(
    state: &SharedState,
    stripe_sub_id: &str,
    account: Option<&str>,
) -> Result<Option<stripe::Subscription>, MMError> {
    let Some(client) = client_for_account(state, account)? else {
        return Ok(None);
    };
    if !stripe_sub_id.starts_with("sub_") {
        return Ok(None);
    }
    let sid: stripe::SubscriptionId = stripe_sub_id
        .parse()
        .map_err(|_| MMError::Internal(format!("Invalid subscription id {stripe_sub_id}")))?;
    stripe::Subscription::retrieve(&client, &sid, &[])
        .await
        .map(Some)
        .map_err(stripe_call_error)
}

/// Handle checkout.session.completed: update donation OR subscription status
/// to active/succeeded depending on the session mode.
async fn handle_checkout_completed(
    state: &SharedState,
    event: &stripe::Event,
    event_account: Option<&str>,
) -> Result<(), MMError> {
    let session = match &event.data.object {
        stripe::EventObject::CheckoutSession(s) => s,
        _ => {
            return Err(MMError::Internal(
                "Expected CheckoutSession in checkout.session.completed".to_string(),
            ));
        }
    };

    let session_id = session.id.as_str();

    // Subscription mode: activate the pending subscription row. mm-core
    // inserts subscriptions with status='incomplete' and
    // `stripe_subscription_id=session_id`; the webhook flips that to 'active'
    // and, if the session carries a subscription id, swaps the column to the
    // real sub_* identifier.
    if matches!(session.mode, stripe::CheckoutSessionMode::Subscription) {
        return handle_subscription_checkout_completed(
            state,
            event.id.as_str(),
            event_account,
            session,
            session_id,
        )
        .await;
    }

    // Extract payment_intent ID if available.
    let payment_intent_id: Option<String> = session
        .payment_intent
        .as_ref()
        .map(|pi| pi.id().as_str().to_owned());

    // The binding: the tip's row must be on the event's account.
    let pool = payments_pool(state)?;
    let tip = sqlx::query_as::<_, OwnedRow>(
        "SELECT id, stripe_account_id FROM mm_donations WHERE stripe_session_id = $1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    let Some(tip) = tip else {
        return Ok(());
    };
    if !event_owns_row(
        event.id.as_str(),
        event_account,
        &tip.id,
        tip.stripe_account_id.as_deref(),
    ) {
        return Ok(());
    }

    // Update donation status to succeeded. Only the delivery that moves it
    // there runs the side effects, so a replayed event does not repeat them.
    let donation = succeed_donation_once(
        pool,
        session_id,
        payment_intent_id.as_deref(),
        event_account,
    )
    .await?;

    if let Some(donation) = donation {
        spawn_donation_side_effects(state, donation);
    }

    Ok(())
}

/// Move the checkout's donation from `pending` to `succeeded`. The row comes
/// back only from the update that made the move, so a replay neither repeats
/// the side effects nor revives a refunded or failed donation. Only a row on
/// `account` (the event's, already checked by the caller) is moved.
async fn succeed_donation_once(
    pool: &PgPool,
    session_id: &str,
    payment_intent_id: Option<&str>,
    account: Option<&str>,
) -> Result<Option<Donation>, MMError> {
    sqlx::query_as::<_, Donation>(
        "UPDATE mm_donations
         SET status = 'succeeded', stripe_payment_intent_id = COALESCE($2, stripe_payment_intent_id)
         WHERE stripe_session_id = $1 AND status = 'pending'
           AND stripe_account_id IS NOT DISTINCT FROM $3::text
         RETURNING id, stream_id, donor_user_id, recipient_user_id, amount_cents,
                   currency, message, tier, pin_duration_secs, stripe_session_id,
                   stripe_payment_intent_id, status, idempotency_key, created_at, bolt11, payment_hash, is_mock,
                   stripe_account_id",
    )
    .bind(session_id)
    .bind(payment_intent_id)
    .bind(account)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))
}

/// Run `donation_succeeded_side_effects` in its own task. The status has
/// already committed, and only the delivery that moved it gets the row, so a
/// webhook that times out (and rolls its claim back) during a slow homeserver
/// send would leave a redelivery with nothing to run: the event would be lost.
/// Run outside the webhook limit, the send finishes or fails on its own.
fn spawn_donation_side_effects(state: &SharedState, donation: Donation) {
    let state = state.clone();
    tokio::spawn(async move {
        donation_succeeded_side_effects(&state, &donation).await;
    });
}

/// The real entitlement path for a succeeded donation: metrics + the Matrix
/// donation event (tier pin). Shared by the Stripe webhook and the mock
/// settle path — the mock exercises this exact code, only money movement is
/// simulated (the row carries `is_mock` from its insert on).
async fn donation_succeeded_side_effects(state: &SharedState, donation: &Donation) {
    state
        .metrics
        .donations_amount_cents_total
        .inc_by(donation.amount_cents as u64);

    // OBS overlay: queue the tip alert for the recipient's overlay stream.
    crate::overlay::queue_tip_event(state, donation).await;

    // Emit Matrix donation event.
    // Look up the stream to find the room.
    if let Ok(Some(stream)) = state
        .db
        .get_stream(&StreamId(donation.stream_id.clone()))
        .await
    {
        // Look up room to get matrix_room_id.
        if let Ok(Some(room)) = state.db.get_room(stream.room_id).await {
            let tier_info = tier_for_amount(donation.amount_cents);
            let content = mm_matrix::events::DonationEventContent {
                donation_id: donation.id.to_string(),
                stream_id: donation.stream_id.clone(),
                donor_display_name: donation.donor_user_id.clone(),
                amount_cents: donation.amount_cents,
                currency: donation.currency.clone(),
                message: donation.message.clone(),
                tier: donation.tier.clone(),
                pin_duration_secs: tier_info.pin_duration_secs,
                color: tier_info.color.to_string(),
                version: 1,
            };

            let cfg = state.config();
            let marker_ctx = crate::stream_lifecycle::MarkerContext::from_state(&state, &cfg);
            match crate::matrix_writes::emit_donation(&marker_ctx, &room.matrix_room_id, &content)
                .await
            {
                Ok((donation_eid, notice_eid)) => {
                    tracing::info!(
                        donation_id = %donation.id,
                        donation_event_id = %donation_eid,
                        notice_event_id = %notice_eid,
                        "Donation event emitted to Matrix"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        donation_id = %donation.id,
                        error = %e,
                        "Failed to emit donation event to Matrix (non-fatal)"
                    );
                }
            }
        }
    }
}

/// A Stripe Checkout Session expires at most 24 h after it is created.
const CHECKOUT_SESSION_MAX_AGE_SECS: i64 = 24 * 3600;

/// Handle checkout.session.completed when the session is in subscription mode.
///
/// The subscription row was inserted at POST /subscriptions with
/// `status='incomplete'` and `stripe_subscription_id=<checkout session id>`.
/// Once the fake (or real) Stripe confirms the session, flip status to
/// 'active', extend the period end by 30 days, populate the real
/// `sub_*` id if the session includes one, and invalidate the entitlement and
/// permissions caches so the next gate check sees the fresh state.
///
/// Whichever row the session names (by its session id, or by
/// `metadata.subscription_id`), it is activated only when it is on the
/// event's account ([`event_owns_row`]).
async fn handle_subscription_checkout_completed(
    state: &SharedState,
    event_id: &str,
    event_account: Option<&str>,
    session: &stripe::CheckoutSession,
    session_id: &str,
) -> Result<(), MMError> {
    let pool = match payments_pool(state) {
        Ok(p) => p,
        Err(_) => return Ok(()),
    };

    // Try to pull a real subscription id out of the session if the payload
    // included one (fakestripe + real Stripe both do this).
    let real_sub_id: Option<String> = session
        .subscription
        .as_ref()
        .map(|s| s.id().as_str().to_owned());

    let new_sub_id = real_sub_id.clone().unwrap_or_else(|| session_id.to_owned());
    let period_end = chrono::Utc::now() + chrono::Duration::days(30);

    // Backfill room scope from the Checkout Session metadata in case the row
    // was created without it (defensive; create_subscription already persists
    // room_id at INSERT time). COALESCE keeps any existing value.
    let metadata_room_id: Option<String> = session
        .metadata
        .as_ref()
        .and_then(|m| m.get("mm_room_id").cloned());

    // The binding, on the row that stores this session's id.
    let by_session = sqlx::query_as::<_, OwnedRow>(
        "SELECT id, stripe_account_id FROM mm_subscriptions WHERE stripe_subscription_id = $1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if let Some(row) = &by_session
        && !event_owns_row(
            event_id,
            event_account,
            &row.id,
            row.stripe_account_id.as_deref(),
        )
    {
        return Ok(());
    }

    let mut result = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions
         SET status = 'active',
             stripe_subscription_id = $1,
             current_period_end = $2,
             room_id = COALESCE(room_id, $4),
             updated_at = now()
         WHERE stripe_subscription_id = $3 AND status = 'incomplete'
           AND stripe_account_id IS NOT DISTINCT FROM $5::text
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(&new_sub_id)
    .bind(period_end)
    .bind(session_id)
    .bind(metadata_room_id.as_deref())
    .bind(event_account)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    // A repeat subscribe reuses the row and stores only its NEWEST session
    // id. An older session of the same row can still complete (a second open
    // checkout tab, or this webhook arriving after the viewer re-subscribed);
    // it names the row in its metadata, so activate by id rather than leave a
    // paid checkout without access. Still only from 'incomplete'. This
    // webhook only settles the real provider (the mock provider never sends
    // one), so the row is real money from here on: is_mock goes false.
    //
    // Only for a session young enough to still be completing: a checkout
    // session lives at most 24 h. Stripe may deliver an event twice, and a
    // late duplicate of a long-finished session must not re-activate a row
    // that has since been cancelled and re-subscribed.
    //
    // The row's tier_id is the NEWEST request's tier, so activation by id
    // takes the tier from this session's own metadata: paying an older
    // checkout for a cheaper tier must not unlock the pricier one asked for
    // later. A session without a readable tier_id is not activated by id, and
    // one naming another creator's tier keeps the row's tier.
    let metadata_uuid = |key: &str| {
        session
            .metadata
            .as_ref()
            .and_then(|m| m.get(key))
            .and_then(|id| Uuid::parse_str(id).ok())
    };
    let metadata_row_id = metadata_uuid("subscription_id");
    let metadata_tier_id = metadata_uuid("tier_id");
    if result.is_none()
        && let Some(row_id) = metadata_row_id
    {
        let session_age_secs = chrono::Utc::now().timestamp() - session.created;
        if metadata_tier_id.is_none() {
            tracing::warn!(
                session_id,
                subscription_id = %row_id,
                "Checkout session names a row but no tier; not activating it by id"
            );
        } else if session_age_secs > CHECKOUT_SESSION_MAX_AGE_SECS {
            tracing::info!(
                session_id,
                subscription_id = %row_id,
                session_age_secs,
                "Checkout session is past the checkout lifetime; not activating its row by id"
            );
        } else {
            // The binding, on the row the metadata names: a creator can put
            // any metadata on a session of their own account, and naming
            // another account's row must change nothing.
            let named = sqlx::query_as::<_, OwnedRow>(
                "SELECT id, stripe_account_id FROM mm_subscriptions WHERE id = $1",
            )
            .bind(row_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            if let Some(row) = &named
                && !event_owns_row(
                    event_id,
                    event_account,
                    &row.id,
                    row.stripe_account_id.as_deref(),
                )
            {
                return Ok(());
            }
            // The same goes for the tier the metadata names: it is taken only
            // when it is the row's creator's. Otherwise the payment still
            // activates the row, on the tier it already has.
            let creators_tier: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM mm_subscription_tiers t
                      JOIN mm_subscriptions s ON s.creator_user_id = t.creator_user_id
                     WHERE s.id = $1 AND t.id = $2)",
            )
            .bind(row_id)
            .bind(metadata_tier_id)
            .fetch_one(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            if !creators_tier {
                tracing::warn!(
                    event_id,
                    session_id,
                    subscription_id = %row_id,
                    tier_id = ?metadata_tier_id,
                    "Checkout session names a tier that is not the row's creator's; keeping the row's tier"
                );
            }
            result = sqlx::query_as::<_, SubscriptionChangeRow>(
                "UPDATE mm_subscriptions
                 SET status = 'active',
                     stripe_subscription_id = $1,
                     current_period_end = $2,
                     room_id = COALESCE(room_id, $4),
                     tier_id = COALESCE($5, tier_id),
                     is_mock = false,
                     updated_at = now()
                 WHERE id = $3 AND status = 'incomplete'
                   AND stripe_account_id IS NOT DISTINCT FROM $6::text
                 RETURNING id, subscriber_user_id, creator_user_id",
            )
            .bind(&new_sub_id)
            .bind(period_end)
            .bind(row_id)
            .bind(metadata_room_id.as_deref())
            .bind(metadata_tier_id.filter(|_| creators_tier))
            .bind(event_account)
            .fetch_optional(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            if result.is_some() {
                tracing::info!(
                    session_id,
                    subscription_id = %row_id,
                    "Activated a reused subscription row from an earlier checkout session"
                );
            }
        }
    }

    if let Some(row) = result {
        tracing::info!(
            subscription_id = %row.id,
            subscriber = %row.subscriber_user_id,
            creator = %row.creator_user_id,
            stripe_sub_id = %new_sub_id,
            "Subscription activated via checkout.session.completed"
        );
        state.metrics.subscriptions_active.inc();

        // The fresh subscription must be visible on the very next check.
        subscription_changed(state, &row).await;

        // OBS overlay: queue the new-subscription alert.
        crate::overlay::queue_subscription_event(state, &row.creator_user_id, &row.subscriber_user_id)
            .await;
    } else {
        tracing::info!(
            session_id,
            "No incomplete subscription found for session; nothing to activate"
        );
    }

    Ok(())
}

/// Handle customer.subscription.deleted: mark the DB row cancelled.
async fn handle_subscription_deleted(
    state: &SharedState,
    event: &stripe::Event,
    event_account: Option<&str>,
) -> Result<(), MMError> {
    let sub = match &event.data.object {
        stripe::EventObject::Subscription(s) => s,
        _ => {
            return Err(MMError::Internal(
                "Expected Subscription in customer.subscription.deleted".to_string(),
            ));
        }
    };

    let stripe_sub_id = sub.id.as_str();
    let pool = match payments_pool(state) {
        Ok(p) => p,
        Err(_) => return Ok(()),
    };

    let Some(bound) =
        bound_subscription(pool, event.id.as_str(), event_account, stripe_sub_id).await?
    else {
        return Ok(());
    };

    let row = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions
         SET status = 'cancelled',
             cancelled_at = now(),
             updated_at = now()
         WHERE stripe_subscription_id = $1 AND status != 'cancelled'
           AND stripe_account_id IS NOT DISTINCT FROM $2::text
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(stripe_sub_id)
    .bind(bound.stripe_account_id.as_deref())
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    if let Some(row) = row {
        tracing::info!(
            subscription_id = %row.id,
            stripe_sub_id,
            "Subscription cancelled via customer.subscription.deleted"
        );
        subscription_changed(state, &row).await;
    }

    Ok(())
}

/// GA lifecycle (TWITCH-70): a renewal invoice failed. The subscription
/// goes `past_due`; access continues for the grace days from now in the
/// entitlement query while Stripe retries. The invoice is recorded as the
/// newest receipt either way.
///
/// With a Stripe client the row is synced from Stripe's current
/// subscription instead, and the invoice is recorded only while Stripe says
/// `past_due` or `unpaid`, and only if it is Stripe's latest invoice: a
/// failure arriving after the later paid invoice must not leave a paid row
/// `past_due`, nor replace the later receipt.
async fn handle_invoice_payment_failed(
    state: &SharedState,
    event: &stripe::Event,
    event_account: Option<&str>,
) -> Result<(), MMError> {
    let stripe::EventObject::Invoice(invoice) = &event.data.object else {
        return Err(MMError::Internal("Expected Invoice in invoice.payment_failed".into()));
    };
    let Some(stripe_sub_id) = invoice_subscription_id(invoice) else {
        return Ok(());
    };
    let pool = match payments_pool(state) {
        Ok(p) => p,
        Err(_) => return Ok(()),
    };
    let Some(bound) =
        bound_subscription(pool, event.id.as_str(), event_account, &stripe_sub_id).await?
    else {
        return Ok(());
    };
    if left_disconnected(event.id.as_str(), &bound) {
        return Ok(());
    }
    let account = bound.stripe_account_id;
    if let Some(current) =
        current_stripe_subscription(state, &stripe_sub_id, account.as_deref()).await?
    {
        sync_subscription_row(state, pool, &current, account.as_deref()).await?;
        if matches!(
            current.status,
            stripe::SubscriptionStatus::PastDue | stripe::SubscriptionStatus::Unpaid
        ) {
            record_latest_invoice(pool, &stripe_sub_id, &current, account.as_deref(), invoice)
                .await?;
        }
        return Ok(());
    }
    let row = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions
         SET status = 'past_due',
             last_invoice_id = $2,
             last_invoice_url = $3,
             updated_at = now()
         WHERE stripe_subscription_id = $1 AND status = 'active'
           AND stripe_account_id IS NOT DISTINCT FROM $4::text
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(&stripe_sub_id)
    .bind(invoice.id.as_str())
    .bind(invoice.hosted_invoice_url.as_deref())
    .bind(account.as_deref())
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if let Some(row) = row {
        tracing::info!(subscription_id = %row.id, "Subscription past_due via invoice.payment_failed");
        subscription_changed(state, &row).await;
    }
    Ok(())
}

/// A paid invoice is the receipt (TWITCH-73) and revives a past_due
/// subscription back to active with its new period end. With a Stripe
/// client the row is synced from Stripe's current subscription instead,
/// then the receipt is recorded if the invoice is Stripe's latest: a late or
/// retried older invoice is acknowledged and leaves the newer receipt.
async fn handle_invoice_paid(
    state: &SharedState,
    event: &stripe::Event,
    event_account: Option<&str>,
) -> Result<(), MMError> {
    let stripe::EventObject::Invoice(invoice) = &event.data.object else {
        return Err(MMError::Internal("Expected Invoice in invoice.paid".into()));
    };
    let Some(stripe_sub_id) = invoice_subscription_id(invoice) else {
        return Ok(());
    };
    let pool = match payments_pool(state) {
        Ok(p) => p,
        Err(_) => return Ok(()),
    };
    let Some(bound) =
        bound_subscription(pool, event.id.as_str(), event_account, &stripe_sub_id).await?
    else {
        return Ok(());
    };
    if left_disconnected(event.id.as_str(), &bound) {
        return Ok(());
    }
    let account = bound.stripe_account_id;
    if let Some(current) =
        current_stripe_subscription(state, &stripe_sub_id, account.as_deref()).await?
    {
        sync_subscription_row(state, pool, &current, account.as_deref()).await?;
        return record_latest_invoice(pool, &stripe_sub_id, &current, account.as_deref(), invoice)
            .await;
    }
    let row = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions
         SET status = 'active',
             last_invoice_id = $2,
             last_invoice_url = $3,
             updated_at = now()
         WHERE stripe_subscription_id = $1 AND status = 'past_due'
           AND stripe_account_id IS NOT DISTINCT FROM $4::text
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(&stripe_sub_id)
    .bind(invoice.id.as_str())
    .bind(invoice.hosted_invoice_url.as_deref())
    .bind(account.as_deref())
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if let Some(row) = row {
        tracing::info!(subscription_id = %row.id, "Subscription revived via invoice.paid");
        subscription_changed(state, &row).await;
    } else {
        // Still record the receipt on an already-active row.
        record_invoice(pool, &stripe_sub_id, account.as_deref(), invoice).await?;
    }
    Ok(())
}

/// Record `invoice` as the receipt of subscription `stripe_sub_id` on
/// `account` if it is the latest invoice of `current` (that subscription as
/// Stripe answers it now), so a late or retried older invoice never replaces
/// a newer receipt (the receipt is what a refund is matched against first).
/// An older invoice is skipped, not an error. A subscription that names no
/// latest invoice (a Stripe stand-in without the field, such as
/// mm-fakestripe) records it as before.
async fn record_latest_invoice(
    pool: &PgPool,
    stripe_sub_id: &str,
    current: &stripe::Subscription,
    account: Option<&str>,
    invoice: &stripe::Invoice,
) -> Result<(), MMError> {
    if let Some(latest) = &current.latest_invoice
        && latest.id() != invoice.id
    {
        tracing::info!(
            stripe_subscription_id = stripe_sub_id,
            invoice_id = %invoice.id,
            latest_invoice_id = %latest.id(),
            "Invoice is not the subscription's latest; receipt left as is"
        );
        return Ok(());
    }
    record_invoice(pool, stripe_sub_id, account, invoice).await
}

/// Record `invoice` as the newest receipt of the subscription on `account`.
async fn record_invoice(
    pool: &PgPool,
    stripe_sub_id: &str,
    account: Option<&str>,
    invoice: &stripe::Invoice,
) -> Result<(), MMError> {
    sqlx::query(
        "UPDATE mm_subscriptions SET last_invoice_id = $2, last_invoice_url = $3, updated_at = now()
         WHERE stripe_subscription_id = $1 AND stripe_account_id IS NOT DISTINCT FROM $4::text",
    )
    .bind(stripe_sub_id)
    .bind(invoice.id.as_str())
    .bind(invoice.hosted_invoice_url.as_deref())
    .bind(account)
    .execute(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(())
}

/// customer.subscription.updated: keep the local row in lockstep with
/// Stripe — status, period end, pending-cancellation flag, and tier
/// (matched through `mm_tier_prices` on the row's account; proration is
/// Stripe's side).
/// With a Stripe client the row follows Stripe's current subscription, not
/// the payload, so a late or replayed event cannot roll it back.
async fn handle_subscription_updated(
    state: &SharedState,
    event: &stripe::Event,
    event_account: Option<&str>,
) -> Result<(), MMError> {
    let stripe::EventObject::Subscription(sub) = &event.data.object else {
        return Err(MMError::Internal(
            "Expected Subscription in customer.subscription.updated".into(),
        ));
    };
    let pool = match payments_pool(state) {
        Ok(p) => p,
        Err(_) => return Ok(()),
    };
    let Some(bound) =
        bound_subscription(pool, event.id.as_str(), event_account, sub.id.as_str()).await?
    else {
        return Ok(());
    };
    if left_disconnected(event.id.as_str(), &bound) {
        return Ok(());
    }
    let account = bound.stripe_account_id;
    match current_stripe_subscription(state, sub.id.as_str(), account.as_deref()).await? {
        Some(current) => sync_subscription_row(state, pool, &current, account.as_deref()).await,
        None => sync_subscription_row(state, pool, sub, account.as_deref()).await,
    }
}

/// Set the local row from `sub`: status, period end, pending-cancellation
/// flag and tier (by the first item's price, looked up in `mm_tier_prices` on
/// the row's `account`; a synthetic price id, kept by a subscription from
/// before its tier got a real price, names its tier when that tier is the
/// row's creator's). A price that maps to no tier leaves the tier as it is.
/// A cancelled row stays cancelled. Only a row on `account` is changed.
async fn sync_subscription_row(
    state: &SharedState,
    pool: &PgPool,
    sub: &stripe::Subscription,
    account: Option<&str>,
) -> Result<(), MMError> {
    let status = match sub.status {
        stripe::SubscriptionStatus::Active => "active",
        stripe::SubscriptionStatus::PastDue => "past_due",
        stripe::SubscriptionStatus::Canceled => "cancelled",
        stripe::SubscriptionStatus::Incomplete
        | stripe::SubscriptionStatus::IncompleteExpired => "incomplete",
        _ => "expired",
    };
    let period_end =
        chrono::DateTime::from_timestamp(sub.current_period_end, 0).unwrap_or(chrono::Utc::now());
    // Tier change: the first item's price names the new tier, if we sell it.
    let price_id = sub
        .items
        .data
        .first()
        .and_then(|i| i.price.as_ref())
        .map(|p| p.id.as_str().to_owned());
    let new_tier: Option<Uuid> = match &price_id {
        Some(pid) => {
            let tier: Option<Uuid> = sqlx::query_scalar(
                "SELECT tier_id FROM mm_tier_prices
                  WHERE stripe_price_id = $1
                    AND stripe_account_id IS NOT DISTINCT FROM $2::text
                  LIMIT 1",
            )
            .bind(pid)
            .bind(account)
            .fetch_optional(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            let tier = match (tier, crate::stripe_accounts::synthetic_price_tier(pid)) {
                (None, Some(synthetic)) => sqlx::query_scalar(
                    "SELECT t.id FROM mm_subscription_tiers t
                       JOIN mm_subscriptions s ON s.creator_user_id = t.creator_user_id
                      WHERE t.id = $1 AND s.stripe_subscription_id = $2
                        AND s.stripe_account_id IS NOT DISTINCT FROM $3::text",
                )
                .bind(synthetic)
                .bind(sub.id.as_str())
                .bind(account)
                .fetch_optional(pool)
                .await
                .map_err(|e| MMError::Database(e.to_string()))?,
                (tier, _) => tier,
            };
            if tier.is_none() {
                tracing::warn!(
                    stripe_subscription_id = %sub.id,
                    price_id = %pid,
                    "Stripe price maps to no tier on this account; tier left unchanged"
                );
            }
            tier
        }
        None => None,
    };
    let row = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions
         SET status = $2,
             current_period_end = $3,
             cancel_at_period_end = $4,
             tier_id = COALESCE($5, tier_id),
             cancelled_at = CASE WHEN $2 = 'cancelled' THEN now() ELSE cancelled_at END,
             updated_at = now()
         WHERE stripe_subscription_id = $1 AND status != 'cancelled'
           AND stripe_account_id IS NOT DISTINCT FROM $6::text
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(sub.id.as_str())
    .bind(status)
    .bind(period_end)
    .bind(sub.cancel_at_period_end)
    .bind(new_tier)
    .bind(account)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if let Some(row) = row {
        tracing::info!(subscription_id = %row.id, status, "Subscription synced via customer.subscription.updated");
        subscription_changed(state, &row).await;
    }
    Ok(())
}

/// A dispute, or a full refund, of a subscription payment revokes access at
/// once (acceptance: <60 s from the webhook — this handler *is* the webhook,
/// and it invalidates both entitlement caches before returning) and ends the
/// subscription at Stripe, so it is not billed again. A partial refund
/// changes nothing. A row on another account than the event's is left alone,
/// here and at Stripe. A subscription no row carries is still ended at Stripe
/// on the platform endpoint, as before, but never on a connected account,
/// which can hold subscriptions MatrixMedia never sold.
async fn handle_charge_revoked(
    state: &SharedState,
    event: &stripe::Event,
    event_account: Option<&str>,
    kind: &str,
) -> Result<(), MMError> {
    // A refund carries the charge, which names the invoice it paid; a
    // dispute carries only the disputed charge's id.
    let (invoice_id, charge_id) = match &event.data.object {
        stripe::EventObject::Dispute(d) => (None, Some(d.charge.id())),
        stripe::EventObject::Charge(c) if !c.refunded => {
            tracing::info!(
                charge_id = %c.id,
                amount_refunded = c.amount_refunded,
                "Partial refund; access and billing unchanged"
            );
            return Ok(());
        }
        stripe::EventObject::Charge(c) => (c.invoice.as_ref().map(|i| i.id()), None),
        _ => (None, None),
    };
    let pool = match payments_pool(state) {
        Ok(p) => p,
        Err(_) => return Ok(()),
    };
    // The refunded invoice is matched against the receipt the row recorded
    // (invoice webhooks keep last_invoice_id current) with no API call, so
    // this resolves against a Stripe without invoice or charge routes too.
    let recorded: Option<String> = match &invoice_id {
        Some(inv) => sqlx::query_scalar(
            "SELECT stripe_subscription_id FROM mm_subscriptions WHERE last_invoice_id = $1",
        )
        .bind(inv.as_str())
        .fetch_optional(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .flatten(),
        None => None,
    };
    // Otherwise walk charge -> invoice -> subscription through the client,
    // on the account the event came from (the platform on the platform
    // endpoint).
    let event_client = match &recorded {
        Some(_) => None,
        None => client_for_account(state, event_account)?,
    };
    let stripe_sub_id = match (recorded, &event_client) {
        (Some(id), _) => Some(id),
        (None, Some(client)) => {
            let invoice_id = match (invoice_id, charge_id) {
                (Some(inv), _) => Some(inv),
                (None, Some(ch)) => stripe::Charge::retrieve(client, &ch, &[])
                    .await
                    .map_err(stripe_call_error)?
                    .invoice
                    .map(|i| i.id()),
                (None, None) => None,
            };
            match invoice_id {
                Some(inv) => {
                    let invoice = stripe::Invoice::retrieve(client, &inv, &[])
                        .await
                        .map_err(stripe_call_error)?;
                    invoice_subscription_id(&invoice)
                }
                None => None,
            }
        }
        (None, None) => None,
    };
    let Some(stripe_sub_id) = stripe_sub_id else {
        tracing::warn!(kind, "charge event without a resolvable subscription; nothing revoked");
        return Ok(());
    };
    let mut disconnected = false;
    let account = match subscription_row(pool, &stripe_sub_id).await? {
        Some(row) => {
            if !event_owns_row(
                event.id.as_str(),
                event_account,
                &row.id,
                row.stripe_account_id.as_deref(),
            ) {
                return Ok(());
            }
            disconnected = row.disconnected;
            row.stripe_account_id
        }
        // No row carries the subscription (its row has since been reused for a
        // new checkout, say). On the platform endpoint it is the operator's
        // own and is still ended at Stripe, so it is not billed again. A
        // connected account can hold subscriptions MatrixMedia never sold:
        // nothing is done there.
        None if event_account.is_none() => None,
        None => {
            tracing::info!(
                kind,
                stripe_subscription_id = %stripe_sub_id,
                "charge event for a subscription no row carries; nothing revoked"
            );
            return Ok(());
        }
    };
    let row = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions
         SET status = 'cancelled', cancelled_at = now(), updated_at = now()
         WHERE stripe_subscription_id = $1 AND status != 'cancelled'
           AND stripe_account_id IS NOT DISTINCT FROM $2::text
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(&stripe_sub_id)
    .bind(account.as_deref())
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if let Some(row) = row {
        tracing::warn!(subscription_id = %row.id, kind, "Subscription revoked via charge event");
        state.metrics.subscriptions_active.dec();
        subscription_changed(state, &row).await;
    }
    // Keyed on the resolved row, not on the UPDATE returning it: the
    // redelivery after a failed cancel finds the row already cancelled and
    // still cancels at Stripe. The cancel runs on the row's own account,
    // unless its creator disconnected that account from us.
    if disconnected {
        return Ok(());
    }
    cancel_at_stripe_now(state, &stripe_sub_id, account.as_deref()).await
}

/// End `stripe_sub_id` at Stripe now, so it is never billed again, on
/// `account` (the row's Stripe account; `None` is the platform). Without a
/// Stripe client, or for an id that is not a real `sub_` id (a mock row),
/// there is nothing to end. A subscription Stripe already ended, or no
/// longer has (404), counts as ended.
async fn cancel_at_stripe_now(
    state: &SharedState,
    stripe_sub_id: &str,
    account: Option<&str>,
) -> Result<(), MMError> {
    let Some(client) = client_for_account(state, account)? else {
        return Ok(());
    };
    let client = &client;
    if !stripe_sub_id.starts_with("sub_") {
        return Ok(());
    }
    let sid: stripe::SubscriptionId = stripe_sub_id
        .parse()
        .map_err(|_| MMError::Internal(format!("Invalid subscription id {stripe_sub_id}")))?;
    match stripe::Subscription::retrieve(client, &sid, &[]).await {
        Ok(sub) if sub.status == stripe::SubscriptionStatus::Canceled => return Ok(()),
        Ok(_) => {}
        Err(e) if stripe_not_found(&e) => {
            tracing::info!(
                stripe_subscription_id = stripe_sub_id,
                "Stripe no longer has the subscription; nothing to cancel"
            );
            return Ok(());
        }
        Err(e) => return Err(stripe_call_error(e)),
    }
    match stripe::Subscription::cancel(client, &sid, stripe::CancelSubscription::default()).await {
        Ok(_) => {
            tracing::info!(
                stripe_subscription_id = stripe_sub_id,
                "Stripe subscription cancelled now"
            );
            Ok(())
        }
        Err(e) if stripe_not_found(&e) => Ok(()),
        Err(e) => Err(stripe_call_error(e)),
    }
}

/// Stripe answered 404: it no longer has the object.
pub(crate) fn stripe_not_found(e: &stripe::StripeError) -> bool {
    matches!(e, stripe::StripeError::Stripe(req) if req.http_status == 404)
}

/// Stripe refused the request for good: a 4xx other than 401, 403, 404 and
/// 429 (see [`stripe_call_error`]).
fn stripe_refused(e: &stripe::StripeError) -> bool {
    matches!(
        e,
        stripe::StripeError::Stripe(req)
            if (400..500).contains(&req.http_status)
                && !matches!(req.http_status, 401 | 403 | 404 | 429)
    )
}

/// What is left of an unpaid subscription's Checkout Session once
/// [`expire_open_checkout`] has closed it.
#[derive(Debug)]
enum OpenCheckout {
    /// Nobody can pay it any more.
    Closed,
    /// It was paid first. Stripe started the subscription named here (if the
    /// session names one), and only `checkout.session.completed` ties it to
    /// a row: one that is no longer `incomplete` never gets it.
    Paid(Option<String>),
}

/// Expire the Checkout Session `session_id` on `account` (the row's Stripe
/// account; `None` is the platform), so it can no longer be paid.
///
/// `Closed` when Stripe expired it now or before, does not know it (404),
/// the id is not a Checkout Session id (`cs_`), or there is no Stripe client.
/// When Stripe refuses the expire, the session is read: `complete` is
/// `Paid`, `expired` is `Closed`, and one still `open` returns the refusal.
/// Any other failure goes through [`stripe_call_error`].
async fn expire_open_checkout(
    state: &SharedState,
    session_id: &str,
    account: Option<&str>,
) -> Result<OpenCheckout, MMError> {
    if !session_id.starts_with("cs_") {
        return Ok(OpenCheckout::Closed);
    }
    let Some(client) = client_for_account(state, account)? else {
        return Ok(OpenCheckout::Closed);
    };
    let id: stripe::CheckoutSessionId = session_id
        .parse()
        .map_err(|_| MMError::Internal(format!("Invalid checkout session id {session_id}")))?;
    let refused = match stripe::CheckoutSession::expire(&client, &id).await {
        Ok(session) => return Ok(settled_checkout(&session).unwrap_or(OpenCheckout::Closed)),
        Err(e) if stripe_not_found(&e) => return Ok(OpenCheckout::Closed),
        Err(e) if stripe_refused(&e) => e,
        Err(e) => return Err(stripe_call_error(e)),
    };
    match stripe::CheckoutSession::retrieve(&client, &id, &[]).await {
        Ok(session) => match settled_checkout(&session) {
            Some(outcome) => Ok(outcome),
            None => Err(stripe_call_error(refused)),
        },
        Err(e) if stripe_not_found(&e) => Ok(OpenCheckout::Closed),
        Err(e) => Err(stripe_call_error(e)),
    }
}

/// A session that can no longer change: `complete` or `expired`.
fn settled_checkout(session: &stripe::CheckoutSession) -> Option<OpenCheckout> {
    match session.status {
        Some(stripe::CheckoutSessionStatus::Complete) => Some(OpenCheckout::Paid(
            session
                .subscription
                .as_ref()
                .map(|s| s.id().as_str().to_owned()),
        )),
        Some(stripe::CheckoutSessionStatus::Expired) => Some(OpenCheckout::Closed),
        _ => None,
    }
}

fn invoice_subscription_id(invoice: &stripe::Invoice) -> Option<String> {
    invoice
        .subscription
        .as_ref()
        .map(|s| s.id().as_str().to_owned())
}

#[derive(Debug, sqlx::FromRow)]
struct SubscriptionChangeRow {
    id: Uuid,
    subscriber_user_id: String,
    creator_user_id: String,
}

/// A subscription just started or ended: drop both caches that answer from its
/// state — the entitlement cache (the `min_tier_level` check) and the tier
/// gate's permissions cache (the capability checks) — so neither serves the old
/// answer. Both invalidations are awaited (H6).
async fn subscription_changed(state: &SharedState, row: &SubscriptionChangeRow) {
    if let Ok(ent_svc) = entitlement_service(state) {
        ent_svc
            .invalidate(&row.subscriber_user_id, &row.creator_user_id)
            .await;
    }
    // Every cached room of the subscriber, whatever room the row names: an
    // older row can hold a creator-wide tier under the room it was bought in.
    tier_gate::invalidate_subscription(&state.permissions_cache, &row.subscriber_user_id, None).await;
}

/// Handle account.updated for a creator's connected account.
///
/// `event_account` is the event's `account` as Stripe sent it. On the Connect
/// endpoint it must be the account the object describes, and that account
/// must be some creator's current or pending account; anything else is
/// logged as a refused event and changes nothing. On the platform endpoint an
/// event without `account` is accepted as before (only the operator's own
/// Stripe signs there), and one with `account` must name the object's
/// account. The creator is found by current or pending account:
/// * the current account sets `onboarding_complete` to `charges_enabled`, both
///   ways, unless the account was disconnected (`stripe_deauthorized_at`);
/// * a pending account that can charge replaces the current one.
pub(crate) async fn handle_account_updated(
    state: &SharedState,
    event_id: &str,
    account: &stripe::Account,
    origin: WebhookOrigin,
    event_account: Option<&str>,
) -> Result<(), MMError> {
    let account_id = account.id.as_str();
    let from_this_account = match event_account {
        Some(from) => from == account_id,
        None => origin == WebhookOrigin::Platform,
    };
    if !from_this_account {
        warn_not_owner(event_id, event_account, &account_id);
        return Ok(());
    }
    let charges_enabled = account.charges_enabled.unwrap_or(false);
    let pool = payments_pool(state)?;
    let Some(creator) = stripe_accounts::creator_by_account(pool, account_id).await? else {
        if origin == WebhookOrigin::Connect {
            warn_not_owner(event_id, event_account, &account_id);
        }
        return Ok(());
    };

    if creator.account_id.as_deref() == Some(account_id) {
        // A disconnected account stays not onboarded: Stripe does not order
        // deliveries, and a late account.updated must not undo the disconnect.
        let changed = sqlx::query(
            "UPDATE mm_creator_profiles
                SET onboarding_complete = $2, updated_at = now()
              WHERE user_id = $1 AND stripe_account_id = $3
                AND stripe_deauthorized_at IS NULL
                AND onboarding_complete IS DISTINCT FROM $2",
        )
        .bind(&creator.user_id)
        .bind(charges_enabled)
        .bind(account_id)
        .execute(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .rows_affected();
        if charges_enabled && changed > 0 {
            state.metrics.creator_onboarding_total.inc();
            tracing::info!(
                stripe_account_id = %account_id,
                "Creator onboarding completed (charges_enabled)"
            );
        }
    } else if creator.pending_account_id.as_deref() == Some(account_id) && charges_enabled {
        sqlx::query(
            "UPDATE mm_creator_profiles
                SET stripe_account_id = stripe_account_pending_id,
                    stripe_connect_mode = stripe_pending_mode,
                    stripe_account_pending_id = NULL,
                    stripe_pending_mode = NULL,
                    stripe_deauthorized_at = NULL,
                    onboarding_complete = true,
                    updated_at = now()
              WHERE user_id = $1 AND stripe_account_pending_id = $2",
        )
        .bind(&creator.user_id)
        .bind(account_id)
        .execute(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
        tracing::info!(
            stripe_account_id = %account_id,
            "Pending Stripe account promoted to current (charges_enabled)"
        );
    }

    Ok(())
}

/// account.application.deauthorized: a creator removed MatrixMedia from the
/// Stripe account the event comes from. Accepted only on the Connect endpoint;
/// on the platform endpoint it is logged and ignored.
///
/// * The creator whose current account it is is marked disconnected
///   (`stripe_deauthorized_at`) and not onboarded, so new tips and
///   subscriptions to them are refused. A creator whose pending account it is
///   loses that pending account; their current one keeps working.
/// * Each live subscription (`active` or `past_due`) on the account whose
///   subscriber was not told yet gets the disconnect notice from the bot, and
///   only then is marked (`disconnect_notice_sent_at`) and set to end at its
///   period end (`cancel_at_period_end`), one row at a time, so a redelivered
///   or repeated event never sends a notice twice. Stripe keeps billing these
///   subscriptions on the creator's account and MatrixMedia can no longer
///   cancel them; access ends at `current_period_end`. A row already ending
///   at its period end gets no notice (its billing stops anyway) and is only
///   marked. A row from before a reconnect, on an account that is no longer
///   the creator's, is handled the same. A marked row makes no Stripe call
///   again, and no event changes it except one that ends it.
/// * A notice the bot could not send leaves its row unmarked and fails the
///   event with an error Stripe retries, after every other notice was tried.
///   With no bot configured the rows are marked without a notice (WARN).
/// * An account that is no creator's and has no subscriptions is a refused
///   event: logged, and nothing changes.
async fn handle_account_deauthorized(
    state: &SharedState,
    event: &stripe::Event,
    origin: WebhookOrigin,
) -> Result<(), MMError> {
    let event_id = event.id.as_str();
    if origin == WebhookOrigin::Platform {
        tracing::warn!(
            event_id = %event_id,
            "account.application.deauthorized on the platform endpoint; it is only taken from the Connect endpoint, ignored"
        );
        return Ok(());
    }
    let Some(account_id) = event.account.as_deref() else {
        warn_not_owner(event_id, None, &"(no account)");
        return Ok(());
    };
    let pool = payments_pool(state)?;
    let creator = stripe_accounts::creator_by_account(pool, account_id).await?;
    match &creator {
        Some(c) if c.account_id.as_deref() == Some(account_id) => {
            sqlx::query(
                "UPDATE mm_creator_profiles
                    SET stripe_deauthorized_at = COALESCE(stripe_deauthorized_at, now()),
                        onboarding_complete = false,
                        updated_at = now()
                  WHERE user_id = $1 AND stripe_account_id = $2",
            )
            .bind(&c.user_id)
            .bind(account_id)
            .execute(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            tracing::warn!(
                stripe_account_id = %account_id,
                "Creator disconnected their Stripe account; tips and subscriptions to them are refused"
            );
        }
        Some(c) => {
            sqlx::query(
                "UPDATE mm_creator_profiles
                    SET stripe_account_pending_id = NULL,
                        stripe_pending_mode = NULL,
                        updated_at = now()
                  WHERE user_id = $1 AND stripe_account_pending_id = $2",
            )
            .bind(&c.user_id)
            .bind(account_id)
            .execute(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            tracing::info!(
                stripe_account_id = %account_id,
                "Creator revoked the Stripe account being connected; the current account is unchanged"
            );
        }
        None => {
            let has_rows: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM mm_subscriptions WHERE stripe_account_id = $1)",
            )
            .bind(account_id)
            .fetch_one(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            if !has_rows {
                warn_not_owner(event_id, Some(account_id), &account_id);
                return Ok(());
            }
        }
    }
    notify_disconnected_subscribers(state, pool, account_id).await
}

/// A live subscription on a disconnected account whose subscriber was not
/// told yet.
#[derive(Debug, sqlx::FromRow)]
struct DisconnectNoticeRow {
    id: Uuid,
    subscriber_user_id: String,
    creator_user_id: String,
    display_name: Option<String>,
    /// When its access ends: the period end, or for a `past_due` row the end
    /// of its grace if that comes first.
    access_ends: chrono::DateTime<chrono::Utc>,
}

/// Send the disconnect notice for every live, not yet told subscription on
/// `account_id`, marking each row once its notice is sent (see
/// [`handle_account_deauthorized`]).
///
/// Every row it could not settle is left unmarked and makes the event fail
/// with an error Stripe retries: a notice the bot could not send (or that had
/// no answer by the end of the notifier's `send_budget`, where it is cut
/// off), a row another writer holds right now, and the rows not started
/// before the budget ran out.
async fn notify_disconnected_subscribers(
    state: &SharedState,
    pool: &PgPool,
    account_id: &str,
) -> Result<(), MMError> {
    let rows = sqlx::query_as::<_, DisconnectNoticeRow>(
        "SELECT s.id, s.subscriber_user_id, s.creator_user_id, p.display_name,
                CASE WHEN s.status = 'past_due'
                     THEN LEAST(s.current_period_end,
                                s.past_due_since + make_interval(days => $2))
                     ELSE s.current_period_end
                END AS access_ends
           FROM mm_subscriptions s
           LEFT JOIN mm_creator_profiles p ON p.user_id = s.creator_user_id
          WHERE s.stripe_account_id = $1
            AND s.status IN ('active', 'past_due')
            AND s.disconnect_notice_sent_at IS NULL
          ORDER BY s.created_at, s.id",
    )
    .bind(account_id)
    .bind(mm_payment::entitlement::PAST_DUE_GRACE_DAYS)
    .fetch_all(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if rows.is_empty() {
        return Ok(());
    }
    let notifier = state.subscriber_notifier.as_ref();
    if notifier.is_none() {
        tracing::warn!(
            stripe_account_id = %account_id,
            subscriptions = rows.len(),
            "No bot to send disconnect notices; marking them sent without sending"
        );
    }

    let started = std::time::Instant::now();
    let total = rows.len();
    let mut failed = 0usize;
    let mut held = 0usize;
    let mut not_started = 0usize;
    for (n, row) in rows.into_iter().enumerate() {
        // Stop starting messages before the webhook's processing timeout
        // could cancel one in flight; the redelivery sends the rest.
        if let Some(notifier) = notifier
            && started.elapsed() >= notifier.send_budget
        {
            not_started = total - n;
            break;
        }
        // The row stays locked while its notice goes out, so a concurrent
        // delivery skips it instead of sending it a second time. The mark is
        // committed per row, outside the event's claim: a later failure (and
        // the claim's rollback) never makes a sent notice go out again.
        let mut tx = pool
            .begin()
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
        // `Some(cancel_at_period_end)` while the row is still to settle.
        let due: Option<bool> = sqlx::query_scalar(
            "SELECT cancel_at_period_end FROM mm_subscriptions
              WHERE id = $1 AND disconnect_notice_sent_at IS NULL
                FOR UPDATE SKIP LOCKED",
        )
        .bind(row.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
        let Some(already_ending) = due else {
            // Told already, or locked right now by another writer: a sibling
            // delivery sending it, but just as well a sync or a cancel of the
            // row. A row still unmarked is left for the retry, never dropped.
            let unmarked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM mm_subscriptions
                                 WHERE id = $1 AND disconnect_notice_sent_at IS NULL)",
            )
            .bind(row.id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            if unmarked {
                tracing::info!(
                    subscription_id = %row.id,
                    "Subscription row held by another writer; its disconnect notice waits for the retry"
                );
                held += 1;
            }
            continue;
        };
        // A subscriber who already cancelled is billed no more, so the
        // notice ("Stripe keeps billing you") would be wrong for them.
        if !already_ending && let Some(notifier) = notifier {
            let text = crate::account_notices::disconnect_notice(
                row.display_name.as_deref(),
                &row.creator_user_id,
                row.access_ends,
            );
            // Never past the budget: a send the homeserver does not answer is
            // cut off here and retried with the event, rather than cancelled
            // by the webhook's processing timeout along with the rest.
            let left = notifier.send_budget.saturating_sub(started.elapsed());
            let sent =
                tokio::time::timeout(left, notifier.sender.send(&row.subscriber_user_id, &text))
                    .await
                    .unwrap_or_else(|_| {
                        Err("no answer before the notice budget ran out".to_string())
                    });
            if let Err(e) = sent {
                tracing::warn!(
                    subscription_id = %row.id,
                    error = %e,
                    "Disconnect notice not sent; the event will be retried for it"
                );
                failed += 1;
                continue;
            }
        }
        // The row ends at the period end like any other pending cancel;
        // access ends then, or for a past_due row at the end of its grace if
        // that comes first, as the notice says.
        sqlx::query(
            "UPDATE mm_subscriptions
                SET disconnect_notice_sent_at = now(), cancel_at_period_end = true,
                    updated_at = now()
              WHERE id = $1",
        )
        .bind(row.id)
        .execute(&mut *tx)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
        if already_ending {
            tracing::info!(subscription_id = %row.id, "Disconnected subscription was already cancelling; no notice");
        } else {
            tracing::info!(subscription_id = %row.id, "Disconnect notice sent");
        }
    }
    let left = failed + held + not_started;
    if left > 0 {
        return Err(MMError::Homeserver(format!(
            "{left} disconnect notice(s) left for the retry: {failed} not sent, \
             {held} held by another writer, {not_started} not started in time"
        )));
    }
    Ok(())
}

// ===========================================================================
// Phase 7b: Subscription Endpoints
// ===========================================================================

// ---------------------------------------------------------------------------
// POST /creator/tiers -- Create a subscription tier
// ---------------------------------------------------------------------------

/// What a non-owner is told when they touch a tier that is not theirs. Shared by
/// tier update and the badge image upload so both answer identically.
pub const NOT_YOUR_TIER: &str =
    "Not your tier (platform defaults are read-only; create your own to override)";

/// The longest badge URL a tier may carry, in characters.
const BADGE_URL_MAX_CHARS: usize = 2048;

/// What a tier write is told when its badge_url is on this server's host but is not the
/// URL of an uploaded badge image.
const BADGE_NOT_UPLOADED_HERE: &str =
    "Badge images on this server must be uploaded with the badge upload.";

/// Refuses a tier whose owner is not `user_id` (platform defaults have no owner).
pub(crate) fn ensure_tier_owner(owner: Option<&str>, user_id: &str) -> Result<(), MMError> {
    if owner == Some(user_id) {
        Ok(())
    } else {
        Err(MMError::api(ErrorCode::Forbidden, NOT_YOUR_TIER))
    }
}

/// A tier's chat badge URL on a write: empty (clears the badge) or an `https://` URL
/// of at most 2048 characters. On the host of `public_url` (`server.public_url`) it must
/// be an uploaded badge image ([`crate::badge_image::badge_url_allowed_on_this_host`]).
/// Existing rows are not re-checked.
pub(crate) fn validate_badge_url(raw: &str, public_url: Option<&str>) -> Result<(), MMError> {
    if raw.is_empty() {
        return Ok(());
    }
    if raw.chars().count() > BADGE_URL_MAX_CHARS {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "badge_url is longer than 2048 characters",
        ));
    }
    let url = url::Url::parse(raw).ok().filter(|u| {
        raw.starts_with("https://")
            && !raw.chars().any(|c| c.is_whitespace() || c.is_control())
            && u.host_str().is_some_and(|h| !h.is_empty())
    });
    let Some(url) = url else {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "badge_url must be an https:// URL, or empty to clear the badge",
        ));
    };
    if !crate::badge_image::badge_url_allowed_on_this_host(&url, public_url) {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            BADGE_NOT_UPLOADED_HERE,
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct CreateTierRequest {
    /// When set, the tier is scoped to this room (room-specific ladder).
    /// When omitted, it joins the creator-wide default ladder.
    pub room_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub tier_level: i32,
    pub price_cents: i64,
    /// The creator lets people in. Only for a tier that costs nothing.
    #[serde(default)]
    pub needs_approval: bool,
    pub currency: Option<String>,
    pub perks: Option<Vec<String>>,
    /// Per-tier capability permissions (V027). Omitted = all-false
    /// (deny). For a paid tier the creator typically sends a populated
    /// blob; for the auto-created Spectator tier the server seeds
    /// read+tip.
    pub permissions: Option<TierPermissions>,
    /// Chat badge image URL for subscribers of this tier (V005 column;
    /// surfaced by the badges endpoint and the tiers event). An https:// URL
    /// (at most 2048 characters); anything else is refused with 400. On this
    /// server's own host only an uploaded badge image's URL is accepted.
    pub badge_url: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct TierResponse {
    pub id: Uuid,
    /// `None` for platform-default tiers (available to all creators).
    pub creator_user_id: Option<String>,
    /// `None` = creator-wide default ladder. `Some(..)` = room-scoped tier.
    pub room_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub tier_level: i32,
    pub price_cents: i64,
    pub currency: String,
    pub stripe_price_id: Option<String>,
    pub badge_url: Option<String>,
    pub perks: Vec<String>,
    /// Free, and the creator lets people in: ask with `POST /tiers/{id}/request`.
    pub needs_approval: bool,
    pub permissions: TierPermissions,
    pub active: bool,
    pub created_at: String,
}

/// Create a subscription tier for the authenticated creator.
///
/// Validates: tier_level 1-5, price 0 or 99-4999, max 5 tiers, and for a tier
/// that costs something that the creator is onboarded. Such a tier gets a Stripe
/// Price ([`price_at_stripe`]).
pub async fn create_tier(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<CreateTierRequest>,
) -> Result<Json<TierResponse>, ApiError> {
    require_subscriptions(&state)?;
    if let Some(u) = req.badge_url.as_deref() {
        validate_badge_url(u, state.config().server.public_url.as_deref())?;
    }
    let db = db(&state);
    let user_id = auth.user_id.0.as_str();
    let is_free = req.price_cents == 0;
    crate::channels::refuse_if_blocked(&state.db_pool, req.room_id.as_deref()).await?;

    // Whoever takes money has to be set up for it.
    if !is_free {
        let creator = db.get_creator_profile(user_id).await?.ok_or_else(|| {
            MMError::api(ErrorCode::CreatorNotOnboarded, "Creator profile not found")
        })?;
        if !creator.onboarding_complete {
            return Err(MMError::api(
                ErrorCode::CreatorNotOnboarded,
                "Complete Stripe onboarding first",
            )
            .into());
        }
        if creator.stripe_account_id.is_none() {
            return Err(MMError::api(ErrorCode::CreatorNotOnboarded, "No Stripe account").into());
        }
    }

    // Count the active tiers of this very scope: the creator-wide ones, or
    // the room's own. The 5-tier limit is per scope, so each room can have its
    // own full ladder. The Spectator level (0) is no tier the creator
    // offers. (`list_tiers_for_room` would not do: for a room without tiers of
    // its own it answers the creator-wide ones.)
    let existing_tier_count = db
        .get_creator_tiers(user_id)
        .await?
        .iter()
        .filter(|t| t.room_id == req.room_id && t.is_active && t.tier_level > 0)
        .count();

    // Validate tier parameters.
    subscriptions::validate_tier(req.tier_level, req.price_cents, existing_tier_count)
        .map_err(|msg| MMError::api(ErrorCode::InvalidAmount, msg))?;

    // A removed tier keeps its level (V025), so that nobody who still has it finds themselves on
    // another one with another price.
    if let Ok(pool) = payments_pool(&state) {
        let is_used: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM mm_subscription_tiers
              WHERE creator_user_id = $1 AND COALESCE(room_id, '') = COALESCE($2, '')
                AND tier_level = $3)",
        )
        .bind(user_id)
        .bind(req.room_id.as_deref())
        .bind(req.tier_level)
        .fetch_one(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
        if is_used {
            return Err(MMError::api(
                ErrorCode::TierLimitReached,
                "This level has a tier already, or had one that was removed; choose another level",
            )
            .into());
        }
    }

    if req.needs_approval && !is_free {
        return Err(only_free_tiers_ask().into());
    }
    let perks = req.perks.unwrap_or_default();
    // Default = all-false (deny) when omitted.
    let permissions = req.permissions.unwrap_or_default();
    let permissions_value = serde_json::to_value(permissions)
        .map_err(|e| MMError::Internal(format!("Failed to serialize permissions: {e}")))?;
    let perks_value = serde_json::to_value(&perks)
        .map_err(|e| MMError::Internal(format!("Failed to serialize perks: {e}")))?;

    let pool = payments_pool(&state)?;
    let mut tx = pool.begin().await.map_err(|e| MMError::Database(e.to_string()))?;
    hold_ladder(&mut tx, user_id).await?;
    check_ladder(&mut tx, user_id, req.tier_level, req.needs_approval, None).await?;
    let new = mm_db::monetization_db::NewTier {
        creator_user_id: user_id,
        room_id: req.room_id.as_deref(),
        tier_level: req.tier_level,
        name: &req.name,
        price_cents: req.price_cents,
        perks: perks_value,
        description: req.description.as_deref(),
        badge_url: req.badge_url.as_deref(),
        permissions: permissions_value,
        needs_approval: req.needs_approval,
    };
    let tier = mm_db::monetization_db::insert_tier(&mut tx, &new).await?;
    tx.commit().await.map_err(|e| MMError::Database(e.to_string()))?;

    // A real Stripe Price on the creator's account in direct mode (the request
    // fails, and the tier is withdrawn, when Stripe refuses it); in destination
    // mode on the platform account, falling back to a synthetic `price_<tier_id>`
    // when the Stripe client is unavailable or the call fails.
    // A tier that costs nothing has no price at Stripe.
    let stripe_price_id = if is_free { None } else { Some(price_at_stripe(&state, &tier).await?) };

    let result_perks: Vec<String> =
        serde_json::from_value(tier.perks_json.clone()).unwrap_or_default();

    Ok(Json(TierResponse {
        id: tier.id,
        creator_user_id: tier.creator_user_id,
        room_id: tier.room_id,
        name: tier.name,
        description: tier.description,
        tier_level: tier.tier_level,
        price_cents: tier.price_cents,
        currency: tier.currency,
        stripe_price_id,
        badge_url: tier.badge_url,
        perks: result_perks,
        needs_approval: req.needs_approval,
        permissions,
        active: tier.is_active,
        created_at: tier.created_at.to_rfc3339(),
    }))
}

/// The Stripe price of a new tier. When it cannot be made, the tier is withdrawn.
async fn price_at_stripe(
    state: &SharedState,
    tier: &mm_db::models::SubscriptionTier,
) -> Result<String, MMError> {
    let creator = tier.creator_user_id.as_deref().unwrap_or_default();
    let direct_account = match payments_pool(state) {
        Ok(pool) => match stripe_accounts::creator_payment_account(pool, creator).await? {
            Some(acct) if acct.mode == ChargeMode::Direct => acct.account_id,
            _ => None,
        },
        Err(_) => None,
    };
    let made = stripe_accounts::ensure_tier_price(state, tier, direct_account.as_deref()).await;
    if made.is_err()
        && let Ok(pool) = payments_pool(state)
    {
        let _ = sqlx::query("DELETE FROM mm_subscription_tiers WHERE id = $1")
            .bind(tier.id)
            .execute(pool)
            .await;
    }
    made
}

// ---------------------------------------------------------------------------
// PUT /creator/tiers/{tier_id} -- Update tier (name, description, perks only)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct UpdateTierRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    pub perks: Option<Vec<String>>,
    /// Replace the tier's capability permissions (V027). Omitted = leave
    /// the existing blob untouched.
    pub permissions: Option<TierPermissions>,
    /// Replace the chat badge image URL: an https:// URL, or "" to clear. Omitted = leave untouched.
    /// On this server's own host only an uploaded badge image's URL is accepted.
    pub badge_url: Option<String>,
    /// Whether the creator lets people in, for a tier that costs nothing. Omitted = as it is.
    /// Whoever has the tier keeps it.
    pub needs_approval: Option<bool>,
}

/// Update a subscription tier's display fields (name, description, perks), and
/// who can join a free one.
///
/// Price and tier_level are immutable after creation (Stripe constraint).
pub async fn update_tier(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(tier_id): Path<Uuid>,
    Json(req): Json<UpdateTierRequest>,
) -> Result<Json<TierResponse>, ApiError> {
    require_subscriptions(&state)?;
    if let Some(u) = req.badge_url.as_deref() {
        validate_badge_url(u, state.config().server.public_url.as_deref())?;
    }
    let pool = payments_pool(&state)?;
    let user_id = auth.user_id.0.as_str();

    // Fetch existing tier and verify ownership.
    let tier = sqlx::query_as::<_, TierRow>(
        "SELECT id, creator_user_id, room_id, name, description, tier_level, price_cents, currency,
                stripe_price_id, perks_json, badge_url, needs_approval, is_active, created_at
         FROM mm_subscription_tiers
         WHERE id = $1",
    )
    .bind(tier_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?
    .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Tier not found"))?;

    ensure_tier_owner(tier.creator_user_id.as_deref(), user_id)?;

    let new_name = req.name.as_deref().unwrap_or(&tier.name);
    let new_description = req.description.as_deref().or(tier.description.as_deref());
    let new_perks_json = if let Some(ref perks) = req.perks {
        serde_json::to_value(perks)
            .map_err(|e| MMError::Internal(format!("Failed to serialize perks: {e}")))?
    } else {
        tier.perks_json.clone()
    };

    // V027: replace the permission blob only when the caller sent one
    // (COALESCE($5, permissions) leaves the existing blob untouched on omit).
    let new_permissions_json: Option<serde_json::Value> = match &req.permissions {
        Some(p) => Some(
            serde_json::to_value(p)
                .map_err(|e| MMError::Internal(format!("Failed to serialize permissions: {e}")))?,
        ),
        None => None,
    };

    let mut tx = pool.begin().await.map_err(|e| MMError::Database(e.to_string()))?;
    if let Some(needs_approval) = req.needs_approval {
        set_needs_approval(&mut tx, user_id, tier_id, needs_approval).await?;
    }
    sqlx::query(
        "UPDATE mm_subscription_tiers
         SET name = $1, description = $2, perks_json = $3,
             permissions = COALESCE($5, permissions),
             badge_url = COALESCE($6, badge_url), updated_at = now()
         WHERE id = $4",
    )
    .bind(new_name)
    .bind(new_description)
    .bind(&new_perks_json)
    .bind(tier_id)
    .bind(&new_permissions_json)
    .bind(req.badge_url.as_deref())
    .execute(&mut *tx)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    tx.commit().await.map_err(|e| MMError::Database(e.to_string()))?;

    let perks: Vec<String> = serde_json::from_value(new_perks_json).unwrap_or_default();

    // Read back the effective permission blob (changed or pre-existing).
    let effective: serde_json::Value =
        sqlx::query_scalar("SELECT permissions FROM mm_subscription_tiers WHERE id = $1")
            .bind(tier_id)
            .fetch_one(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
    let permissions: TierPermissions = serde_json::from_value(effective).unwrap_or_default();

    Ok(Json(TierResponse {
        id: tier.id,
        creator_user_id: tier.creator_user_id,
        room_id: tier.room_id,
        name: new_name.to_string(),
        description: new_description.map(|s| s.to_string()),
        tier_level: tier.tier_level,
        price_cents: tier.price_cents,
        currency: tier.currency,
        stripe_price_id: tier.stripe_price_id,
        badge_url: req.badge_url.clone().or(tier.badge_url),
        perks,
        needs_approval: req.needs_approval.unwrap_or(tier.needs_approval),
        permissions,
        active: tier.is_active,
        created_at: tier.created_at.to_rfc3339(),
    }))
}

// ---------------------------------------------------------------------------
// DELETE /creator/tiers/{tier_id} -- Deactivate tier
// ---------------------------------------------------------------------------

/// Deactivate a subscription tier (soft delete).
///
/// Existing subscribers remain active until their current period ends. Whoever
/// pays nothing has no paid period: these subscriptions end now.
pub async fn delete_tier(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(tier_id): Path<Uuid>,
) -> Result<axum::http::StatusCode, ApiError> {
    require_subscriptions(&state)?;
    let pool = payments_pool(&state)?;
    let user_id = auth.user_id.0.as_str();

    // Verify ownership.
    let tier = sqlx::query_as::<_, TierRow>(
        "SELECT id, creator_user_id, room_id, name, description, tier_level, price_cents, currency,
                stripe_price_id, perks_json, needs_approval, is_active, created_at
         FROM mm_subscription_tiers
         WHERE id = $1",
    )
    .bind(tier_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?
    .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Tier not found"))?;

    if tier.creator_user_id.as_deref() != Some(user_id) {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "Not your tier (cannot delete platform defaults)",
        )
        .into());
    }

    // Together, see `enter_free`.
    let mut tx = pool.begin().await.map_err(|e| MMError::Database(e.to_string()))?;
    sqlx::query(
        "UPDATE mm_subscription_tiers SET is_active = false, updated_at = now() WHERE id = $1",
    )
    .bind(tier_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    let ended = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions SET status = 'cancelled', cancelled_at = now(), updated_at = now()
         WHERE tier_id = $1 AND is_free AND status = 'active'
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(tier_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    sqlx::query("DELETE FROM mm_tier_requests WHERE tier_id = $1")
        .bind(tier_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    tx.commit().await.map_err(|e| MMError::Database(e.to_string()))?;
    for row in &ended {
        subscription_changed(&state, row).await;
    }

    Ok(axum::http::StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// GET /creators/{creator_id}/tiers -- List active tiers for a creator
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct TierListResponse {
    pub tiers: Vec<TierResponse>,
}

/// List the tiers a viewer can subscribe to (public endpoint): the creator's
/// own active creator-wide tiers.
///
/// Platform defaults are not among them. They cannot be bought until the
/// creator adopts one (`create_subscription` refuses them), and then the copy
/// is the creator's own. The creator finds them on their own tier page.
///
/// One caller still gets the defaults: a room id in place of a creator. The
/// contract does not allow it, but released Android apps ask that way to name
/// the levels in the host's "Who can watch" picker, and a room sells nothing (also
/// not to an app from Google Play).
pub async fn list_creator_tiers(
    from: FromGooglePlay,
    State(state): State<SharedState>,
    Path(creator_id): Path<String>,
) -> Result<Json<TierListResponse>, ApiError> {
    require_subscriptions(&state)?;
    let pool = payments_pool(&state)?;

    let mut rows = sqlx::query_as::<_, TierRow>(
        "SELECT id, creator_user_id, room_id, name, description, tier_level, price_cents,
                currency, stripe_price_id, perks_json, permissions, badge_url, needs_approval,
                is_active, created_at
         FROM mm_subscription_tiers
         WHERE (creator_user_id = $1 OR (creator_user_id IS NULL AND starts_with($1, '!')))
           AND room_id IS NULL AND is_active = true
         ORDER BY tier_level ASC",
    )
    .bind(&creator_id)
    .fetch_all(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    // An app from Google Play, where that is not allowed: only what costs nothing.
    if !creator_id.starts_with('!') && !sells_to(&state.config(), from) {
        rows.retain(|tier| tier.price_cents == 0);
        if rows.is_empty() {
            require_subscription_sale(&state, from)?;
        }
    }

    let tiers = rows
        .into_iter()
        .map(|r| {
            let perks: Vec<String> =
                serde_json::from_value(r.perks_json.clone()).unwrap_or_default();
            let permissions: TierPermissions = r
                .permissions
                .clone()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            TierResponse {
                id: r.id,
                creator_user_id: r.creator_user_id,
                room_id: r.room_id,
                name: r.name,
                description: r.description,
                tier_level: r.tier_level,
                price_cents: r.price_cents,
                currency: r.currency,
                stripe_price_id: r.stripe_price_id,
                badge_url: r.badge_url,
                perks,
                needs_approval: r.needs_approval,
                permissions,
                active: r.is_active,
                created_at: r.created_at.to_rfc3339(),
            }
        })
        .collect();

    Ok(Json(TierListResponse { tiers }))
}

// ---------------------------------------------------------------------------
// POST /subscriptions -- Subscribe to a tier
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CreateSubscriptionRequest {
    pub tier_id: Uuid,
    /// The room the viewer subscribes from. Accepted and not used: the tier
    /// says which rooms the subscription is for.
    pub room_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateSubscriptionResponse {
    pub subscription_id: Uuid,
    /// `None` for a tier that costs nothing: it is active already.
    pub checkout_url: Option<String>,
    /// V047 sandbox marker: true when the subscriber is allowlisted and this
    /// checkout is simulated. Clients MUST badge it (banner/chip).
    #[serde(default)]
    pub is_mock: bool,
}

/// The subscriber's row for one (creator, room scope), whatever its status.
#[derive(Debug, sqlx::FromRow)]
struct ExistingSubRow {
    id: Uuid,
    status: String,
    cancel_at_period_end: bool,
    /// The last checkout's session id (`cs_`) until a payment activates the
    /// row, then the Stripe subscription id.
    stripe_subscription_id: Option<String>,
    /// The Stripe account the row's objects live on; `None` is the platform.
    stripe_account_id: Option<String>,
    is_mock: bool,
    /// The disconnect notice was sent for the row (`disconnect_notice_sent_at`).
    disconnected: bool,
    /// See [`ACCOUNT_DEAUTHORIZED_SQL`].
    account_deauthorized: bool,
    /// The row is stored under the scope asked for, not only its tier.
    in_scope: bool,
    /// Its last checkout is older than any checkout can be paid.
    checkout_is_over: bool,
    is_free: bool,
    tier_level: i32,
}

/// A condition on a subscription row aliased `s`: the creator disconnected
/// (deauthorized) the Stripe account the row lives on. Unpaid and ended rows
/// are never given the disconnect notice that live rows get, so this is how
/// their Stripe calls know the account is gone. Never true for a
/// platform-account row.
pub(crate) const ACCOUNT_DEAUTHORIZED_SQL: &str = "EXISTS (SELECT 1 FROM mm_creator_profiles p
                 WHERE p.stripe_account_id = s.stripe_account_id
                   AND p.stripe_deauthorized_at IS NOT NULL)";

/// Statuses that still hold (or are about to regain) access: a repeat
/// subscribe is refused while the row is in one of them. The entitlement
/// query decides actual access; this only decides "subscribe again or not".
fn is_live_subscription_status(status: &str) -> bool {
    matches!(status, "active" | "past_due")
}

fn already_subscribed(cancel_at_period_end: bool) -> MMError {
    MMError::api(
        ErrorCode::AlreadySubscribed,
        if cancel_at_period_end {
            "Already subscribed to this creator; the subscription is pending cancellation, resume it instead"
        } else {
            "Already subscribed to this creator"
        },
    )
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.is_unique_violation())
}

/// Ends every pending cancel whose period is over, as of its period end, and
/// returns how many rows it ended: all of them, or with `subscriber` only that
/// user's. Stripe also ends a real subscription then (its
/// `customer.subscription.deleted` finds nothing left to change), but a mock or
/// no-client row never gets that event, and without this would stay `active`:
/// refusing every new subscribe, and counted in lists and earnings, for good.
/// Access never depended on it (the gates read `current_period_end`).
pub async fn end_lapsed_cancellations(
    state: &SharedState,
    pool: &sqlx::PgPool,
    subscriber: Option<&str>,
) -> Result<usize, MMError> {
    end_lapsed(state, pool, subscriber, None).await
}

/// The one row `subscription_id`; run before a route decides anything from
/// the row's status.
async fn end_lapsed_cancellation(
    state: &SharedState,
    pool: &sqlx::PgPool,
    subscription_id: Uuid,
) -> Result<(), MMError> {
    end_lapsed(state, pool, None, Some(subscription_id)).await?;
    Ok(())
}

/// The shared UPDATE: lapsed pending cancels, narrowed by `subscriber` and/or
/// `subscription_id` when given.
async fn end_lapsed(
    state: &SharedState,
    pool: &sqlx::PgPool,
    subscriber: Option<&str>,
    subscription_id: Option<Uuid>,
) -> Result<usize, MMError> {
    let ended = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions
         SET status = 'cancelled', cancelled_at = current_period_end, updated_at = now()
         WHERE status IN ('active','past_due') AND cancel_at_period_end
           AND current_period_end <= now()
           AND ($1::text IS NULL OR subscriber_user_id = $1)
           AND ($2::uuid IS NULL OR id = $2)
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(subscriber)
    .bind(subscription_id)
    .fetch_all(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    for row in &ended {
        subscription_changed(state, row).await;
    }
    Ok(ended.len())
}

/// Ends the lapsed pending cancels (see [`end_lapsed_cancellations`]); mm-server
/// calls it every 5 minutes. A failed pass is logged and the next one tries again.
pub async fn sweep_lapsed_cancellations(state: &SharedState) {
    let Some(pool) = state.payments_pool() else {
        return;
    };
    match end_lapsed_cancellations(state, pool, None).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(ended = n, "ended lapsed pending cancellations"),
        Err(e) => tracing::warn!(error = %e, "lapsed cancellation sweep failed"),
    }
}

/// Before `row` is reused, close the Checkout Session its last attempt left
/// open, so that one and the new checkout cannot both be paid (two Stripe
/// subscriptions for one row). Best effort: a failure is logged and the new
/// checkout goes ahead. A sandbox row never calls Stripe, nor does a row on
/// an account its creator disconnected.
///
/// If the session was paid first: on an `incomplete` row its activation is on
/// the way, so the subscribe is a 409 `MM_ALREADY_SUBSCRIBED`; an ended row
/// never gets that activation, so the subscription the payment started is
/// cancelled at Stripe now (also best effort).
///
/// `true` when surely nothing can be paid or charged for it any more.
async fn close_previous_checkout(
    state: &SharedState,
    row: &ExistingSubRow,
) -> Result<bool, MMError> {
    let Some(session_id) = row.stripe_subscription_id.as_deref() else {
        return Ok(true);
    };
    if row.is_mock || row.disconnected || row.account_deauthorized {
        return Ok(row.is_mock || row.checkout_is_over || !session_id.starts_with("cs_"));
    }
    let account = row.stripe_account_id.as_deref();
    match expire_open_checkout(state, session_id, account).await {
        Ok(OpenCheckout::Closed) => Ok(true),
        Ok(OpenCheckout::Paid(_)) if row.status == "incomplete" => Err(already_subscribed(false)),
        Ok(OpenCheckout::Paid(Some(stripe_sub_id))) => {
            let cancelled = cancel_at_stripe_now(state, &stripe_sub_id, account).await;
            if let Err(e) = &cancelled {
                tracing::warn!(
                    subscription_id = %row.id,
                    stripe_subscription_id = %stripe_sub_id,
                    error = %e,
                    "Could not cancel the subscription an ended row's old checkout started"
                );
            }
            Ok(cancelled.is_ok())
        }
        Ok(OpenCheckout::Paid(None)) => {
            tracing::warn!(
                subscription_id = %row.id,
                checkout_session_id = %session_id,
                "An ended row's old checkout was paid but names no subscription"
            );
            Ok(false)
        }
        Err(e) => {
            tracing::warn!(
                subscription_id = %row.id,
                checkout_session_id = %session_id,
                error = %e,
                "Could not close the previous checkout; creating the new one anyway"
            );
            Ok(row.checkout_is_over)
        }
    }
}

/// Subscribe to a creator's tier. Creates a Stripe Checkout session in
/// subscription mode and returns the checkout URL. A tier that costs nothing
/// starts at once, without Stripe ([`start_free`]); 403 when its creator lets
/// people in, who ask first (`tier_requests`).
///
/// A viewer has at most one subscription row per (creator, room scope), and
/// the scope is the tier's: its room, or all of the creator's rooms for a
/// creator-wide tier. The room in the request changes nothing.
/// While it is live (`active` / `past_due`) a repeat subscribe is a 409
/// `MM_ALREADY_SUBSCRIBED`. Once it is `incomplete` (an abandoned checkout),
/// `cancelled` or `expired`, the same row is reused with a fresh checkout,
/// keeping its id. The checkout the row held before is expired at Stripe
/// first, on a best-effort basis ([`close_previous_checkout`]: if Stripe
/// cannot expire it, the new checkout is created anyway); if it was already
/// paid, an `incomplete` row answers 409 `MM_ALREADY_SUBSCRIBED` (its
/// activation is on the way).
pub async fn create_subscription(
    auth: AuthUser,
    from: FromGooglePlay,
    State(state): State<SharedState>,
    Json(req): Json<CreateSubscriptionRequest>,
) -> Result<Json<CreateSubscriptionResponse>, ApiError> {
    subscribe(auth, from, state, req.tier_id, None).await
}

/// [`create_subscription`] to `tier_id`; with `resumes`, on that ended row.
async fn subscribe(
    auth: AuthUser,
    from: FromGooglePlay,
    state: SharedState,
    tier_id: Uuid,
    resumes: Option<Uuid>,
) -> Result<Json<CreateSubscriptionResponse>, ApiError> {
    require_subscriptions(&state)?;
    let pool = payments_pool(&state)?;
    let user_id = auth.user_id.0.as_str();
    crate::creator::refuse_if_suspended(&state, user_id).await?;

    let tier = offered_tier(pool, tier_id).await?;
    crate::channels::refuse_if_blocked(pool, tier.room_id.as_deref()).await?;
    let is_free = tier.price_cents == 0;
    if !is_free {
        require_subscription_sale(&state, from)?;
    }

    // Platform-default tiers must be adopted by a creator before they can be
    // subscribed to. Use POST /creator/tiers/adopt/{platform_tier_id}.
    let creator_user_id = tier.creator_user_id.as_deref().ok_or_else(|| {
        MMError::api(
            ErrorCode::NotFound,
            "Cannot subscribe to a platform-default tier directly; the creator must adopt it first",
        )
    })?;

    refuse_closed_creator(&state, creator_user_id).await?;

    let db = db(&state);
    if is_free {
        if db.is_blocked_by(creator_user_id, user_id).await? {
            return Err(MMError::api(ErrorCode::PermissionDenied, "blocked by creator").into());
        }
        let held = held_rows(&state, pool, &tier, creator_user_id, user_id, resumes).await?;
        if let Some(row) = held.iter().find(|row| is_live_subscription_status(&row.status)) {
            return Err(already_subscribed(row.cancel_at_period_end).into());
        }
        // `enter_free` says so for certain. Here it is said before anything is closed at Stripe.
        if tier.needs_approval {
            return Err(ask_first().into());
        }
        return Ok(Json(join_free(&state, pool, &tier, user_id, &held, Door::Open).await?));
    }
    let (creator, stripe_account_id) = who_is_paid(db, creator_user_id).await?;

    // V047 sandbox: allowlisted users run against the mock provider on this
    // same server (real entitlement path, simulated money). Flag-read
    // failure → real provider (fail closed toward real money).
    // The creator onboarding gates above apply unchanged; a sandboxed
    // subscriber never skips them.
    let mock_user = db
        .mock_payments_enabled(&auth.user_id.0)
        .await
        .unwrap_or(false);

    // The tier says how far the subscription reaches: a room's own tier is for
    // that room, a creator-wide one for all of the creator's rooms. The room
    // the request names only says where the viewer was. Scoping the row by it
    // sold one creator-wide tier twice: in two rooms, or once with a room (a
    // locked stream) and once without (Android's subscribe sheet).
    let scope = tier.room_id.as_deref();

    let held = held_rows(&state, pool, &tier, creator_user_id, user_id, resumes).await?;
    if let Some(row) = held.iter().find(|row| is_live_subscription_status(&row.status)) {
        return Err(already_subscribed(row.cancel_at_period_end).into());
    }
    for row in &held {
        close_previous_checkout(&state, row).await?;
    }
    let existing = held.first();
    // The reused row moves to the tier's scope, unless another ended row has
    // that place already.
    let scope_is_free = !held.iter().skip(1).any(|row| row.in_scope);

    // An ended or never-completed row (incomplete / cancelled / expired) is
    // reused: same id, fresh checkout. The id is stable so the checkout
    // metadata, the return pages and the mock settle path all name the row
    // the viewer already has.
    let subscription_id = existing.map_or_else(Uuid::new_v4, |row| row.id);
    let mut metadata = std::collections::HashMap::with_capacity(5);
    metadata.insert("subscription_id".to_owned(), subscription_id.to_string());
    metadata.insert("subscriber_user_id".to_owned(), user_id.to_owned());
    metadata.insert("creator_user_id".to_owned(), creator_user_id.to_owned());
    metadata.insert("tier_id".to_owned(), tier.id.to_string());
    if let Some(room_id) = scope {
        metadata.insert("mm_room_id".to_owned(), room_id.to_owned());
    }

    // Calculate platform fee.
    let fees = calculate_fees(tier.price_cents, creator.platform_fee_pct);

    // The creator's charge mode and, in direct mode, the account every Stripe
    // object of this checkout lives on. The sandbox never touches Stripe.
    let direct_account: Option<String> = if mock_user {
        None
    } else {
        match crate::stripe_accounts::creator_payment_account(pool, creator_user_id).await? {
            Some(acct) if acct.mode == ChargeMode::Direct => acct.account_id,
            _ => None,
        }
    };
    let price_id = if mock_user {
        tier.stripe_price_id.clone()
    } else {
        Some(
            crate::stripe_accounts::ensure_tier_price_for(
                &state,
                tier.id,
                &tier.name,
                tier.price_cents,
                &tier.currency,
                direct_account.as_deref(),
            )
            .await?,
        )
    };
    let automatic_tax = match direct_account.as_deref() {
        Some(account) => creator_tax_active_bounded(&state, account).await,
        None => false,
    };

    let cfg = state.config();
    let base_url = cfg
        .server
        .public_url
        .as_deref()
        .unwrap_or("https://localhost:6167");
    let registry = payment_registry(&state)?;

    // §0 per-flow branch (mirrors the donation flow above): NO single
    // resolve_provider. A sandboxed user resolves to the concrete "mock"
    // provider name; everyone else resolves to "stripe". The registry call
    // below is unchanged apart from the name it is given.
    let provider_name: &str = if mock_user { "mock" } else { "stripe" };

    let checkout_resp = registry
        .create_checkout(
            provider_name,
            CheckoutRequest {
                mode: CheckoutMode::Subscription,
                amount_cents: Some(tier.price_cents),
                currency: tier.currency.clone(),
                creator_account_id: stripe_account_id,
                platform_fee_cents: Some(fees.platform_fee_cents),
                success_url: return_pages::checkout_success_url(
                    base_url,
                    CheckoutKind::Subscription,
                    subscription_id,
                ),
                cancel_url: return_pages::checkout_cancel_url(
                    base_url,
                    CheckoutKind::Subscription,
                    subscription_id,
                ),
                metadata,
                price_id,
                charge_mode: if direct_account.is_some() {
                    ChargeMode::Direct
                } else {
                    ChargeMode::Destination
                },
                automatic_tax,
            },
        )
        .await
        .map_err(|e| MMError::Stripe(e.to_string()))?;

    // The row waits in status 'incomplete' for the checkout. current_period_end
    // is a placeholder 1 month out; the webhook (or mock settle) sets the
    // real one when the checkout completes.
    let period_end = chrono::Utc::now() + chrono::Duration::days(30);
    if existing.is_some() {
        // Reuse. Everything that described the previous attempt is reset:
        // the new checkout session id (the webhook matches on it), the tier
        // asked for now with its scope, and is_mock in BOTH directions (V047
        // tags at write time; the provider of THIS checkout decides). The old
        // receipt goes
        // too: a late refund of the old invoice must not find this row by its
        // last_invoice_id, the first match handle_charge_revoked tries.
        //
        // Guarded on the reusable statuses: if a concurrent checkout made the
        // row live since the lookup above, that is a 409, not an overwrite.
        let reused = sqlx::query_scalar::<_, Uuid>(
            "UPDATE mm_subscriptions
             SET tier_id = $2,
                 room_id = CASE WHEN $8 THEN $7 ELSE room_id END,
                 status = 'incomplete',
                 stripe_subscription_id = $3,
                 current_period_end = $4,
                 is_mock = $5,
                 is_free = false,
                 stripe_account_id = $6,
                 cancelled_at = NULL,
                 cancel_at_period_end = false,
                 disconnect_notice_sent_at = NULL,
                 last_invoice_id = NULL,
                 last_invoice_url = NULL,
                 updated_at = now()
             WHERE id = $1 AND status IN ('incomplete', 'cancelled', 'expired')
             RETURNING id",
        )
        .bind(subscription_id)
        .bind(tier.id)
        .bind(&checkout_resp.session_id)
        .bind(period_end)
        .bind(mock_user)
        .bind(direct_account.as_deref())
        .bind(scope)
        .bind(scope_is_free)
        .fetch_optional(pool)
        .await
        // Another subscribe took this scope since the lookup above.
        .map_err(|e| {
            if is_unique_violation(&e) {
                already_subscribed(false)
            } else {
                MMError::Database(e.to_string())
            }
        })?;
        if reused.is_none() {
            return Err(already_subscribed(false).into());
        }
    } else {
        sqlx::query(
            "INSERT INTO mm_subscriptions
                (id, subscriber_user_id, creator_user_id, room_id, tier_id, status,
                 stripe_subscription_id, current_period_end, created_at, is_mock,
                 stripe_account_id)
             VALUES ($1, $2, $3, $4, $5, 'incomplete', $6, $7, now(), $8, $9)",
        )
        .bind(subscription_id)
        .bind(user_id)
        .bind(creator_user_id)
        .bind(scope)
        .bind(tier.id)
        .bind(&checkout_resp.session_id)
        .bind(period_end)
        // V047: tagged at WRITE time; mock rows must never reach real disbursement.
        .bind(mock_user)
        .bind(direct_account.as_deref())
        .execute(pool)
        .await
        // Two first subscribes racing past the lookup: the loser hits the
        // V025 unique index. That is the same answer as a live row, never 500.
        .map_err(|e| {
            if is_unique_violation(&e) {
                already_subscribed(false)
            } else {
                MMError::Database(e.to_string())
            }
        })?;
    }

    // Asked at the beginning as well. But a block stops the subscriptions it finds, and while this
    // one was being prepared there was none to find. Nobody is to pay for it now.
    if let Err(blocked) = crate::channels::refuse_if_blocked(pool, tier.room_id.as_deref()).await {
        stop_for_closed_account(&state, subscription_id).await?;
        return Err(blocked.into());
    }

    // Sandbox auto_settle (V047+settle): same instant-completion path as
    // donations. Flag-read failure → manual settle only (fail closed).
    if mock_user
        && db
            .mock_auto_settle(user_id)
            .await
            .unwrap_or(false)
    {
        settle_mock_subscription(&state, subscription_id, &auth, true).await?;
    }

    Ok(Json(CreateSubscriptionResponse {
        subscription_id,
        checkout_url: Some(checkout_resp.checkout_url),
        // V047 client visibility: sandboxed users MUST badge this.
        is_mock: mock_user,
    }))
}

/// Whom a payment for a tier goes to: a creator who is set up to take money, with their Stripe
/// account.
async fn who_is_paid(
    db: &dyn Database,
    creator: &str,
) -> Result<(mm_db::models::CreatorProfile, String), MMError> {
    let refused = |why| MMError::api(ErrorCode::CreatorNotOnboarded, why);
    let profile = db
        .get_creator_profile(creator)
        .await?
        .ok_or_else(|| refused("Creator has not completed onboarding"))?;
    if !profile.onboarding_complete {
        return Err(refused("Creator has not completed Stripe onboarding"));
    }
    let account = profile
        .stripe_account_id
        .clone()
        .ok_or_else(|| refused("Creator has no Stripe account"))?;
    Ok((profile, account))
}

/// A tier that somebody can subscribe to. The Spectator level (0) says what everybody may do.
async fn offered_tier(pool: &PgPool, tier_id: Uuid) -> Result<TierRow, MMError> {
    sqlx::query_as::<_, TierRow>(
        "SELECT id, creator_user_id, room_id, name, description, tier_level, price_cents, currency,
                stripe_price_id, perks_json, needs_approval, is_active, created_at
         FROM mm_subscription_tiers
         WHERE id = $1 AND is_active = true AND tier_level > 0",
    )
    .bind(tier_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?
    .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Tier not found or inactive"))
}

/// What somebody has or had where `tier` counts.
///
/// One row per (subscriber, creator, room scope): V025's unique index covers EVERY status, so a
/// repeat subscribe must never INSERT blindly. Looked up BEFORE the provider call, so a refusal
/// leaves no checkout session behind. Older rows count by their tier's scope too: they can hold
/// a creator-wide tier under the room it was bought in, or a room's tier under none. A new
/// subscription reuses the first: the row a resume names, then the row of this very scope.
async fn held_rows(
    state: &SharedState,
    pool: &PgPool,
    tier: &TierRow,
    creator_user_id: &str,
    user_id: &str,
    resumes: Option<Uuid>,
) -> Result<Vec<ExistingSubRow>, MMError> {
    let mut held = sqlx::query_as::<_, ExistingSubRow>(&format!(
        "SELECT s.id, s.status, s.cancel_at_period_end, s.stripe_subscription_id,
                s.stripe_account_id, s.is_mock,
                s.disconnect_notice_sent_at IS NOT NULL AS disconnected,
                {ACCOUNT_DEAUTHORIZED_SQL} AS account_deauthorized,
                COALESCE(s.room_id, '') = COALESCE($3, '') AS in_scope,
                s.updated_at < now() - make_interval(secs => {CHECKOUT_SESSION_MAX_AGE_SECS}) AS checkout_is_over,
                s.is_free, t.tier_level
         FROM mm_subscriptions s
         JOIN mm_subscription_tiers t ON t.id = s.tier_id
         WHERE s.subscriber_user_id = $1
           AND s.creator_user_id = $2
           AND COALESCE($3, '') IN (COALESCE(s.room_id, ''), COALESCE(t.room_id, ''))
         ORDER BY (s.id = $4) IS TRUE DESC,
                  (COALESCE(s.room_id, '') = COALESCE($3, '')) DESC, s.updated_at DESC"
    ))
    .bind(user_id)
    .bind(creator_user_id)
    .bind(tier.room_id.as_deref())
    .bind(resumes)
    .fetch_all(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    for row in &mut held {
        // A pending cancel past its period end has ended, so it no longer
        // blocks a new subscribe.
        end_lapsed_cancellation(state, pool, row.id).await?;
        row.status = sqlx::query_scalar("SELECT status FROM mm_subscriptions WHERE id = $1")
            .bind(row.id)
            .fetch_one(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
    }
    Ok(held)
}

/// Gives `who` the free `tier`, on the first of the ended rows they have there, or on a new one.
async fn join_free(
    state: &SharedState,
    pool: &PgPool,
    tier: &TierRow,
    who: &str,
    held: &[ExistingSubRow],
    door: Door,
) -> Result<CreateSubscriptionResponse, MMError> {
    // It needs no checkout, and leaves no trace of the last one: paid afterwards, Stripe would
    // charge for something nothing here knows of.
    let mut all_closed = true;
    for row in held {
        all_closed &= close_previous_checkout(state, row).await?;
    }
    if !all_closed {
        return Err(MMError::api(
            ErrorCode::PaymentFailed,
            "An earlier payment for this creator is still open and could not be closed; try again",
        ));
    }
    // The same for a subscription that has ended here, and that Stripe may still know.
    for row in held.iter().filter(|r| !(r.is_mock || r.disconnected || r.account_deauthorized)) {
        if let Some(id) = &row.stripe_subscription_id {
            cancel_at_stripe_now(state, id, row.stripe_account_id.as_deref()).await?;
        }
    }
    let on = held.first().map(|row| Reuse {
        id: row.id,
        moves: !held.iter().skip(1).any(|row| row.in_scope),
        closed_checkout: row.stripe_subscription_id.as_deref(),
    });
    start_free(state, pool, tier, who, on, door).await
}

/// The creator of the free tier has said yes to `who`. Whoever has another free tier of theirs is
/// moved to it. The name of the tier.
pub(crate) async fn let_in(
    state: &SharedState,
    tier_id: Uuid,
    who: &str,
) -> Result<String, MMError> {
    let pool = payments_pool(state)?;
    let tier = offered_tier(pool, tier_id).await?;
    let creator = tier
        .creator_user_id
        .as_deref()
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Tier not found or inactive"))?;
    refuse_closed_creator(state, creator).await?;
    crate::channels::refuse_if_blocked(pool, tier.room_id.as_deref()).await?;
    if crate::closed_accounts::is_closed(pool, who).await? {
        return Err(MMError::api(ErrorCode::NotFound, "Their account is closed"));
    }
    if mm_db::moderation_db::is_user_suspended(pool, who)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
    {
        return Err(MMError::api(ErrorCode::PermissionDenied, "Their account is suspended"));
    }
    let held = held_rows(state, pool, &tier, creator, who, None).await?;
    match held.iter().find(|row| is_live_subscription_status(&row.status)) {
        None => {
            join_free(state, pool, &tier, who, &held, Door::LetIn).await?;
        }
        Some(row) if row.is_free && row.tier_level >= tier.tier_level => {
            return Err(MMError::api(
                ErrorCode::AlreadySubscribed,
                "They have a tier of yours already that opens as much or more",
            ));
        }
        Some(row) if row.is_free => {
            move_free(state, pool, row.id, tier.id, who, Door::LetIn).await?;
        }
        Some(_) => {
            return Err(MMError::api(
                ErrorCode::AlreadySubscribed,
                "They pay for another tier of yours; a free one would take that away",
            ));
        }
    }
    Ok(tier.name)
}

/// The creator ends a free subscription to them. `false`: there is none with this id.
pub(crate) async fn take_out(
    state: &SharedState,
    creator: &str,
    subscription_id: Uuid,
) -> Result<bool, MMError> {
    let ended = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions SET status = 'cancelled', cancelled_at = now(), updated_at = now()
         WHERE id = $1 AND creator_user_id = $2 AND is_free AND status = 'active'
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(subscription_id)
    .bind(creator)
    .fetch_optional(payments_pool(state)?)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if let Some(row) = &ended {
        subscription_changed(state, row).await;
    }
    Ok(ended.is_some())
}

/// How far ahead the end of a free subscription stands, as if it were paid every month: whoever
/// asks about access looks at it.
const FREE_PERIOD: chrono::Duration = chrono::Duration::days(30);

/// The ended row a free subscription starts on.
struct Reuse<'a> {
    id: Uuid,
    /// It moves to the rooms of the tier.
    moves: bool,
    /// What it held of Stripe when that was closed. With anything else in it, another subscribe
    /// was faster and has given out a checkout.
    closed_checkout: Option<&'a str>,
}

/// How somebody comes into a free tier.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Door {
    /// By themselves: only when it is open to anybody.
    Open,
    /// The creator has said yes to their request.
    LetIn,
}

/// The one door into a free tier, for whatever subscription is written in `tx`. It holds the tier
/// until then: [`delete_tier`] either comes first, and then the tier is not found, or ends what
/// starts here as well. The request is used up here, with those for tiers below. Somebody who took
/// it back, or whom the creator blocked meanwhile, has none, and is not let in.
async fn enter_free(
    tx: &mut sqlx::PgConnection,
    tier_id: Uuid,
    who: &str,
    door: Door,
) -> Result<(), MMError> {
    let (creator, level, needs_approval): (String, i32, bool) = sqlx::query_as(
        "SELECT creator_user_id, tier_level, needs_approval FROM mm_subscription_tiers
          WHERE id = $1 AND is_active AND creator_user_id IS NOT NULL FOR SHARE",
    )
    .bind(tier_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?
    .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Tier not found or inactive"))?;
    if needs_approval && door == Door::Open {
        return Err(ask_first());
    }
    let asked: Vec<Uuid> = sqlx::query_scalar(
        "DELETE FROM mm_tier_requests r USING mm_subscription_tiers t
          WHERE t.id = r.tier_id AND r.subscriber_user_id = $1 AND r.creator_user_id = $2
            AND t.tier_level <= $3
          RETURNING r.tier_id",
    )
    .bind(who)
    .bind(&creator)
    .bind(level)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if door == Door::Open {
        return Ok(());
    }
    if !asked.contains(&tier_id) {
        return Err(MMError::api(ErrorCode::NotFound, "There is no such request"));
    }
    // Somebody can ask at the very moment they are blocked, and then the request stays.
    let is_blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mm_creator_blocks
                         WHERE creator_user_id = $1 AND blocked_user_id = $2)",
    )
    .bind(&creator)
    .bind(who)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if is_blocked {
        return Err(MMError::api(ErrorCode::PermissionDenied, "You have blocked them"));
    }
    Ok(())
}

fn ask_first() -> MMError {
    MMError::api(ErrorCode::PermissionDenied, "The creator lets people into this tier; ask to join")
}

/// Moves a running free subscription of `who` to another free tier.
async fn move_free(
    state: &SharedState,
    pool: &PgPool,
    subscription_id: Uuid,
    tier_id: Uuid,
    who: &str,
    door: Door,
) -> Result<(), MMError> {
    let mut tx = pool.begin().await.map_err(|e| MMError::Database(e.to_string()))?;
    enter_free(&mut tx, tier_id, who, door).await?;
    let row = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions SET tier_id = $2, let_in = $3, updated_at = now()
         WHERE id = $1 AND is_free AND status = 'active'
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(subscription_id)
    .bind(tier_id)
    .bind(door == Door::LetIn)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?
    .ok_or_else(changed_meanwhile)?;
    tx.commit().await.map_err(|e| MMError::Database(e.to_string()))?;
    subscription_changed(state, &row).await;
    Ok(())
}

fn changed_meanwhile() -> MMError {
    MMError::api(ErrorCode::InvalidRequest, "Subscription changed meanwhile; try again")
}

/// Start a subscription to a tier that costs nothing. Nobody has to confirm it, so it is active
/// with this answer. Without `reuse` it is a new row.
async fn start_free(
    state: &SharedState,
    pool: &PgPool,
    tier: &TierRow,
    subscriber: &str,
    reuse: Option<Reuse<'_>>,
    door: Door,
) -> Result<CreateSubscriptionResponse, MMError> {
    let is_new = reuse.is_none();
    let subscription_id = reuse.as_ref().map_or_else(Uuid::new_v4, |row| row.id);
    let mut tx = pool.begin().await.map_err(|e| MMError::Database(e.to_string()))?;
    enter_free(&mut tx, tier.id, subscriber, door).await?;
    let period_end = chrono::Utc::now() + FREE_PERIOD;
    let start = match reuse {
        // As for a new checkout: nothing of the last attempt stays, or a late event of Stripe
        // would find this row.
        Some(Reuse { moves, closed_checkout, .. }) => sqlx::query_as::<_, SubscriptionChangeRow>(
            "UPDATE mm_subscriptions
             SET tier_id = $2,
                 room_id = CASE WHEN $5 THEN $3 ELSE room_id END,
                 status = 'active',
                 is_free = true,
                 let_in = $7,
                 is_mock = false,
                 current_period_end = $4,
                 stripe_subscription_id = NULL,
                 stripe_account_id = NULL,
                 cancelled_at = NULL,
                 cancel_at_period_end = false,
                 disconnect_notice_sent_at = NULL,
                 last_invoice_id = NULL,
                 last_invoice_url = NULL,
                 updated_at = now()
             WHERE id = $1 AND status IN ('incomplete', 'cancelled', 'expired')
               AND stripe_subscription_id IS NOT DISTINCT FROM $6::text
             RETURNING id, subscriber_user_id, creator_user_id",
        )
        .bind(subscription_id)
        .bind(tier.id)
        .bind(tier.room_id.as_deref())
        .bind(period_end)
        .bind(moves)
        .bind(closed_checkout)
        .bind(door == Door::LetIn),
        None => sqlx::query_as::<_, SubscriptionChangeRow>(
            "INSERT INTO mm_subscriptions
                (id, subscriber_user_id, creator_user_id, room_id, tier_id, status, is_free,
                 current_period_end, let_in)
             VALUES ($1, $5, $6, $3, $2, 'active', true, $4, $7)
             RETURNING id, subscriber_user_id, creator_user_id",
        )
        .bind(subscription_id)
        .bind(tier.id)
        .bind(tier.room_id.as_deref())
        .bind(period_end)
        .bind(subscriber)
        .bind(tier.creator_user_id.as_deref())
        .bind(door == Door::LetIn),
    };
    let started = start.fetch_optional(&mut *tx).await.map_err(|e| {
        // Another subscribe was faster.
        if is_unique_violation(&e) { already_subscribed(false) } else { MMError::Database(e.to_string()) }
    })?;
    // Nothing is written then, and a request still waits.
    let Some(row) = started else {
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM mm_subscriptions WHERE id = $1")
            .bind(subscription_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
        return Err(match status.as_deref() {
            Some(status) if is_live_subscription_status(status) => already_subscribed(false),
            _ => changed_meanwhile(),
        });
    };
    tx.commit().await.map_err(|e| MMError::Database(e.to_string()))?;
    state.metrics.subscriptions_active.inc();
    subscription_changed(state, &row).await;
    // Only the first time: leaving and coming back costs nothing and would ring on the
    // creator's screen again and again. That screen is in the broadcast: whom the creator has let
    // in is nobody else's business.
    if is_new && door == Door::Open {
        crate::overlay::queue_subscription_event(state, &row.creator_user_id, &row.subscriber_user_id)
            .await;
    }
    Ok(CreateSubscriptionResponse { subscription_id, checkout_url: None, is_mock: false })
}

/// The creator has blocked `who`: what they have for nothing, or ask for, ends. What is paid for
/// stays theirs; the block itself keeps them out of the broadcasts.
pub(crate) async fn end_free_of_blocked(
    state: &SharedState,
    creator: &str,
    who: &str,
) -> Result<(), MMError> {
    // The request first: whoever is let in at this moment is in the list below.
    sqlx::query("DELETE FROM mm_tier_requests WHERE creator_user_id = $1 AND subscriber_user_id = $2")
        .bind(creator)
        .bind(who)
        .execute(&state.db_pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    let ended = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions SET status = 'cancelled', cancelled_at = now(), updated_at = now()
         WHERE creator_user_id = $1 AND subscriber_user_id = $2 AND is_free AND status = 'active'
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(creator)
    .bind(who)
    .fetch_all(&state.db_pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    for row in &ended {
        subscription_changed(state, row).await;
    }
    Ok(())
}

/// The next month of every free subscription begins by itself, a day before the last one is over;
/// mm-server calls it every 5 minutes. A failed pass is logged and the next one tries again.
pub async fn renew_free_subscriptions(state: &SharedState) {
    let Some(pool) = state.payments_pool() else {
        return;
    };
    let renewed = sqlx::query(
        "UPDATE mm_subscriptions SET current_period_end = $1, updated_at = now()
         WHERE is_free AND status = 'active' AND NOT cancel_at_period_end
           AND current_period_end < now() + interval '1 day'",
    )
    .bind(chrono::Utc::now() + FREE_PERIOD)
    .execute(pool)
    .await;
    match renewed.map(|done| done.rows_affected()) {
        Ok(0) => {}
        Ok(n) => tracing::info!(renewed = n, "free subscriptions go on"),
        Err(e) => tracing::warn!(error = %e, "free subscriptions could not be renewed"),
    }
}

// ---------------------------------------------------------------------------
// DELETE /subscriptions/{id} -- Cancel subscription
// ---------------------------------------------------------------------------

/// Cancel the caller's subscription.
///
/// - `active`: access lasts to the end of the period already paid. Stripe is
///   told to cancel at period end (for a real `sub_` id, when there is a
///   Stripe client), then the row records the pending cancel
///   (`cancel_at_period_end`); its status stays `active` until the period
///   ends. A second cancel while one is pending changes nothing. Resume
///   undoes it. If Stripe has already ended the subscription (404, or
///   `canceled`), no event will come to end the row, so it ends now
///   locally, like `past_due`.
///   A free one ends now: nothing was paid for the days that are left.
/// - `past_due`: ends now, at Stripe and locally (`cancelled`).
/// - `incomplete` (never paid): its Checkout Session is expired at Stripe
///   first, so it can no longer be paid; if it was paid a moment earlier,
///   the Stripe subscription that payment started is cancelled now (an ended
///   row is never activated). A row that holds Stripe's own `incomplete`
///   subscription (`sub_`) has that cancelled at Stripe now. Then the row
///   ends now, unless a subscribe reused it meanwhile with a new checkout
///   (400, try again). A sandbox row, or one on an account its creator
///   disconnected (below), makes no Stripe call.
///   Whenever the row ends now, if a webhook changes it while the cancel
///   runs: already ended is 204 (its end time kept); otherwise 400, try
///   again.
/// - `cancelled` or `expired`: 400, it has already ended.
/// - A subscription whose creator disconnected its Stripe account makes no
///   Stripe call: `active` is already ending at its period end (204, nothing
///   changes), and `past_due` and `incomplete` end now, here only. An
///   `incomplete` row counts as disconnected once its account is (the
///   creator's `stripe_deauthorized_at`).
///
/// If Stripe refuses the call or cannot be reached, the answer is 402
/// `MM_PAYMENT_FAILED` and nothing changes locally.
pub async fn cancel_subscription(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(subscription_id): Path<Uuid>,
) -> Result<axum::http::StatusCode, ApiError> {
    require_subscriptions(&state)?;
    let pool = payments_pool(&state)?;
    let user_id = auth.user_id.0.as_str();
    let sub = load_owned_sub(&state, pool, subscription_id, user_id).await?;
    cancel(&state, pool, subscription_id, &sub).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Stop a subscription because an account on one side of it is closed (`closed_accounts`), as
/// the subscriber's own cancel does; one that has ended is fine. Also while payments are
/// switched off here: what was sold before still runs at Stripe.
///
/// Without a Stripe client a subscription that Stripe knows is an error and stays as it is.
/// Ended here alone, nobody would see that Stripe goes on charging it. Only when its creator
/// disconnected the Stripe account it lives on is there nothing else to be done.
pub(crate) async fn stop_for_closed_account(
    state: &SharedState,
    subscription_id: Uuid,
) -> Result<Stopped, MMError> {
    let pool = &state.db_pool;
    end_lapsed_cancellation(state, pool, subscription_id).await?;
    let Some(sub) = read_sub(pool, subscription_id).await? else {
        return Ok(Stopped::ForGood);
    };
    if !matches!(sub.status.as_str(), "active" | "past_due" | "incomplete") {
        return Ok(Stopped::ForGood);
    }
    let known_to_stripe = !sub.is_mock
        && sub
            .stripe_subscription_id
            .as_deref()
            .is_some_and(|id| id.starts_with("sub_") || id.starts_with("cs_"));
    let lost = sub.disconnected || sub.account_deauthorized;
    if known_to_stripe && !lost && state.stripe_client.is_none() {
        return Err(MMError::Internal(
            "there is no Stripe key to stop it with; cancel it in the Stripe dashboard".to_owned(),
        ));
    }
    match cancel(state, pool, subscription_id, &sub).await {
        Ok(()) if known_to_stripe && lost => Ok(Stopped::OnlyHere),
        Ok(()) => Ok(Stopped::ForGood),
        // The creator may have connected another account since, and then nothing here says
        // that this one was disconnected.
        Err(_) if !lost && stripe_account_is_lost(state, sub.stripe_account_id.as_deref()).await => {
            let sub = OwnedSubRow { disconnected: true, account_deauthorized: true, ..sub };
            cancel(state, pool, subscription_id, &sub).await?;
            Ok(Stopped::OnlyHere)
        }
        Err(e) => Err(e),
    }
}

/// Stop a subscription because its channel was blocked, as [`stop_for_closed_account`] does, but nobody
/// loses what they have paid for. `None`: it has just been paid, and Stripe's word that says so is still
/// on its way. It does not renew, and it has to be stopped here as well when that word is in.
pub(crate) async fn stop_for_blocked_channel(
    state: &SharedState,
    subscription_id: Uuid,
) -> Result<Option<Stopped>, MMError> {
    let sub = read_sub(&state.db_pool, subscription_id).await?;
    if let Some(sub) = sub.filter(|s| s.status == "incomplete" && !s.is_mock && !s.disconnected && !s.account_deauthorized)
        && let Some(session) = sub.stripe_subscription_id.as_deref().filter(|id| id.starts_with("cs_"))
    {
        let account = sub.stripe_account_id.as_deref();
        match expire_open_checkout(state, session, account).await {
            Ok(OpenCheckout::Paid(Some(paid))) => {
                if renew_no_more(state, &paid, account).await? {
                    return Ok(None);
                }
            }
            Ok(_) => {}
            Err(_) if stripe_account_is_lost(state, account).await => {}
            Err(e) => return Err(e),
        }
    }
    stop_for_closed_account(state, subscription_id).await.map(Some)
}

/// Ends the subscription at Stripe with the period that is paid. `false`: it has ended there already.
async fn renew_no_more(state: &SharedState, stripe_sub_id: &str, account: Option<&str>) -> Result<bool, MMError> {
    let Some(client) = client_for_account(state, account)? else { return Ok(false) };
    let id: stripe::SubscriptionId = stripe_sub_id
        .parse()
        .map_err(|_| MMError::Internal(format!("Invalid subscription id {stripe_sub_id}")))?;
    match stripe::Subscription::retrieve(&client, &id, &[]).await {
        Ok(now) if now.status == stripe::SubscriptionStatus::Canceled => return Ok(false),
        Ok(now) if now.cancel_at_period_end => return Ok(true),
        Ok(_) => {}
        Err(e) if stripe_not_found(&e) => return Ok(false),
        Err(e) => return Err(stripe_call_error(e)),
    }
    let params = stripe::UpdateSubscription { cancel_at_period_end: Some(true), ..Default::default() };
    stripe::Subscription::update(&client, &id, params).await.map_err(stripe_call_error)?;
    Ok(true)
}

/// How [`stop_for_closed_account`] went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stopped {
    /// Nobody is charged for it any more, once the paid period is over.
    ForGood,
    /// It ends here, but on a Stripe account that this server can no longer reach. Whether
    /// Stripe goes on charging it is not known.
    OnlyHere,
}

/// Does Stripe say that the creator's account `account` is not connected to this platform any
/// more? Only its clear answer counts, not a failure.
async fn stripe_account_is_lost(state: &SharedState, account: Option<&str>) -> bool {
    let (Some(platform), Some(Ok(id))) =
        (&state.stripe_client, account.map(|a| a.parse::<stripe::AccountId>()))
    else {
        return false;
    };
    matches!(
        stripe::Account::retrieve(platform, &id, &[]).await,
        Err(stripe::StripeError::Stripe(refused))
            if refused.http_status == 403 && refused.code == Some(stripe::ErrorCode::AccountInvalid)
    )
}

/// The cancel itself, for [`cancel_subscription`]: whoever may do it was checked before.
async fn cancel(
    state: &SharedState,
    pool: &sqlx::PgPool,
    subscription_id: Uuid,
    sub: &OwnedSubRow,
) -> Result<(), MMError> {
    match sub.status.as_str() {
        "active" if sub.is_free => {
            end_subscription_now(state, pool, subscription_id, "active", None).await?;
        }
        "active" if sub.cancel_at_period_end => {}
        "active" => {
            if !sub.disconnected
                && let (Some(stripe_id), Some(client)) = (
                    &sub.stripe_subscription_id,
                    client_for_account(state, sub.stripe_account_id.as_deref())?,
                )
                && stripe_id.starts_with("sub_")
            {
                let client = &client;
                let sid: stripe::SubscriptionId = stripe_id.parse().map_err(|_| {
                    MMError::Internal(format!("Invalid subscription id {stripe_id}"))
                })?;
                let ended_at_stripe = match stripe::Subscription::retrieve(client, &sid, &[]).await
                {
                    Ok(current) => current.status == stripe::SubscriptionStatus::Canceled,
                    Err(e) if stripe_not_found(&e) => true,
                    Err(e) => return Err(stripe_call_error(e)),
                };
                if ended_at_stripe {
                    tracing::info!(
                        subscription_id = %subscription_id,
                        stripe_subscription_id = %stripe_id,
                        "Stripe already ended the subscription; ending it locally"
                    );
                    end_subscription_now(state, pool, subscription_id, "active", None).await?;
                    return Ok(());
                }
                let params = stripe::UpdateSubscription {
                    cancel_at_period_end: Some(true),
                    ..Default::default()
                };
                stripe::Subscription::update(client, &sid, params)
                    .await
                    .map_err(stripe_call_error)?;
            }
            let pending = sqlx::query_as::<_, SubscriptionChangeRow>(
                "UPDATE mm_subscriptions SET cancel_at_period_end = true, updated_at = now()
                 WHERE id = $1 AND status = 'active'
                 RETURNING id, subscriber_user_id, creator_user_id",
            )
            .bind(subscription_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            if let Some(row) = pending {
                subscription_changed(state, &row).await;
            }
        }
        "past_due" | "incomplete" => {
            // A past_due row's stored period end may be stale while Stripe
            // still retries the open invoice, so it ends now, at Stripe too.
            if sub.status == "past_due"
                && !sub.disconnected
                && let Some(stripe_id) = &sub.stripe_subscription_id
            {
                cancel_at_stripe_now(state, stripe_id, sub.stripe_account_id.as_deref())
                    .await?;
            }
            // An unpaid row's checkout stays payable until it expires; paid
            // after this cancel, Stripe would bill a subscription no row
            // tracks. A row that holds Stripe's own `incomplete`
            // subscription (a sync stored it) has it cancelled instead, or
            // Stripe goes on with it. A failure leaves the row as it is, to
            // try again.
            if sub.status == "incomplete"
                && !sub.is_mock
                && !sub.disconnected
                && !sub.account_deauthorized
                && let Some(stripe_id) = &sub.stripe_subscription_id
            {
                let account = sub.stripe_account_id.as_deref();
                if stripe_id.starts_with("sub_") {
                    cancel_at_stripe_now(state, stripe_id, account).await?;
                } else {
                    match expire_open_checkout(state, stripe_id, account).await? {
                        OpenCheckout::Closed => {}
                        OpenCheckout::Paid(Some(stripe_sub_id)) => {
                            cancel_at_stripe_now(state, &stripe_sub_id, account).await?;
                        }
                        OpenCheckout::Paid(None) => tracing::warn!(
                            subscription_id = %subscription_id,
                            checkout_session_id = %stripe_id,
                            "The cancelled checkout was paid but names no subscription"
                        ),
                    }
                }
            }
            // An unpaid row is ended only while it still holds what was
            // closed above.
            let holding =
                (sub.status == "incomplete").then_some(sub.stripe_subscription_id.as_deref());
            end_subscription_now(state, pool, subscription_id, &sub.status, holding).await?;
        }
        // cancelled, expired: already ended.
        _ => {
            return Err(MMError::api(ErrorCode::InvalidAmount, "Subscription already cancelled"));
        }
    }

    Ok(())
}

/// End the subscription now (`cancelled`), guarded on the status the cancel
/// read (`from_status`): a webhook can settle or end the row between that
/// read and this write. With `holding` (an unpaid row), the row must also
/// still hold the Stripe id the cancel read and closed (`Some(None)`: none):
/// a subscribe can reuse the row meanwhile and store a new checkout, which
/// can still be paid, so that row is not ended. If it ended meanwhile, there
/// is nothing left to do and its end time stays; any other change is a 400,
/// try again.
async fn end_subscription_now(
    state: &SharedState,
    pool: &sqlx::PgPool,
    subscription_id: Uuid,
    from_status: &str,
    holding: Option<Option<&str>>,
) -> Result<(), MMError> {
    let cancelled = sqlx::query_as::<_, SubscriptionChangeRow>(
        "UPDATE mm_subscriptions SET status = 'cancelled', cancelled_at = now(), updated_at = now()
         WHERE id = $1 AND status = $2
           AND (NOT $3 OR stripe_subscription_id IS NOT DISTINCT FROM $4::text)
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(subscription_id)
    .bind(from_status)
    .bind(holding.is_some())
    .bind(holding.flatten())
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if let Some(row) = cancelled {
        subscription_changed(state, &row).await;
        return Ok(());
    }
    let current: Option<String> =
        sqlx::query_scalar("SELECT status FROM mm_subscriptions WHERE id = $1")
            .bind(subscription_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
    if matches!(current.as_deref(), Some("cancelled" | "expired")) {
        return Ok(());
    }
    Err(MMError::api(
        ErrorCode::InvalidRequest,
        "Subscription changed while cancelling; try again",
    ))
}

// ---------------------------------------------------------------------------
// POST /subscriptions/{id}/resume -- Undo a pending cancel, or restart
// POST /subscriptions/{id}/change-tier -- Switch tier (Stripe prorates)
// ---------------------------------------------------------------------------

#[derive(Debug, sqlx::FromRow)]
struct OwnedSubRow {
    subscriber_user_id: String,
    creator_user_id: String,
    tier_id: Uuid,
    /// The room its tier is for; `None` is all of the creator's rooms.
    tier_room_id: Option<String>,
    status: String,
    cancel_at_period_end: bool,
    stripe_subscription_id: Option<String>,
    /// The Stripe account the subscription lives on; `None` is the platform.
    stripe_account_id: Option<String>,
    /// Its creator disconnected that account (`disconnect_notice_sent_at`):
    /// no Stripe call is made about the subscription any more.
    disconnected: bool,
    /// A sandbox row: no Stripe call is ever made about it.
    is_mock: bool,
    /// Nobody pays for it.
    is_free: bool,
    /// See [`ACCOUNT_DEAUTHORIZED_SQL`].
    account_deauthorized: bool,
}

async fn read_sub(pool: &sqlx::PgPool, subscription_id: Uuid) -> Result<Option<OwnedSubRow>, MMError> {
    sqlx::query_as::<_, OwnedSubRow>(&format!(
        "SELECT s.subscriber_user_id, s.creator_user_id, s.tier_id,
                t.room_id AS tier_room_id, s.status,
                s.cancel_at_period_end, s.stripe_subscription_id, s.stripe_account_id,
                s.disconnect_notice_sent_at IS NOT NULL AS disconnected, s.is_mock, s.is_free,
                {ACCOUNT_DEAUTHORIZED_SQL} AS account_deauthorized
         FROM mm_subscriptions s
         JOIN mm_subscription_tiers t ON t.id = s.tier_id
         WHERE s.id = $1"
    ))
    .bind(subscription_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))
}

/// No new payment to a creator whose Matrix account is closed. `onboarding_complete` cannot
/// say it: Stripe's events set that one.
pub(crate) async fn refuse_closed_creator(state: &SharedState, creator: &str) -> Result<(), MMError> {
    if crate::closed_accounts::is_closed(&state.db_pool, creator).await? {
        return Err(MMError::api(
            ErrorCode::CreatorNotOnboarded,
            "This creator's account is closed",
        ));
    }
    Ok(())
}

/// The caller's subscription: 404 when there is none, 403 when it is someone
/// else's. Once ownership is checked, a pending cancel past its period end is
/// ended (`end_lapsed_cancellation`) and the row read again, so the status
/// returned is current.
async fn load_owned_sub(
    state: &SharedState,
    pool: &sqlx::PgPool,
    subscription_id: Uuid,
    user_id: &str,
) -> Result<OwnedSubRow, ApiError> {
    let read = || async {
        read_sub(pool, subscription_id)
            .await?
            .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Subscription not found"))
    };
    let sub = read().await?;
    if sub.subscriber_user_id != user_id {
        return Err(MMError::api(ErrorCode::Forbidden, "Not your subscription").into());
    }
    end_lapsed_cancellation(state, pool, subscription_id).await?;
    Ok(read().await?)
}

#[derive(Debug, Serialize)]
pub struct ResumeSubscriptionResponse {
    pub subscription_id: Uuid,
    /// Set when the subscription had already ended and a fresh web
    /// checkout was created instead (web checkout only, TWITCH-71).
    pub checkout_url: Option<String>,
    pub resumed: bool,
}

/// Resume a subscription. With a pending cancellation (cancel_at_period_end)
/// the flag simply clears — access never lapses. Already ended, it starts a
/// fresh subscription to the same tier through the normal web checkout.
pub async fn resume_subscription(
    auth: AuthUser,
    from: FromGooglePlay,
    State(state): State<SharedState>,
    Path(subscription_id): Path<Uuid>,
) -> Result<Json<ResumeSubscriptionResponse>, ApiError> {
    require_subscriptions(&state)?;
    let pool = payments_pool(&state)?;
    let user_id = auth.user_id.0.as_str();
    let sub = load_owned_sub(&state, pool, subscription_id, user_id).await?;

    if matches!(sub.status.as_str(), "active" | "past_due") {
        if sub.disconnected {
            return Err(MMError::api(
                ErrorCode::InvalidRequest,
                "This creator's payments are disconnected; the subscription can't be resumed",
            )
            .into());
        }
        if !sub.cancel_at_period_end {
            return Err(MMError::api(
                ErrorCode::InvalidRequest,
                "subscription is not pending cancellation",
            )
            .into());
        }
        refuse_closed_creator(&state, &sub.creator_user_id).await?;
        crate::creator::refuse_if_suspended(&state, user_id).await?;
        crate::channels::refuse_if_blocked(pool, sub.tier_room_id.as_deref()).await?;
        // Clear the pending cancel at Stripe too, when we can reach it.
        if let (Some(stripe_id), Some(client)) = (
            &sub.stripe_subscription_id,
            client_for_account(&state, sub.stripe_account_id.as_deref())?,
        ) && stripe_id.starts_with("sub_")
        {
            let sid: stripe::SubscriptionId = stripe_id
                .parse()
                .map_err(|_| MMError::Stripe("Invalid subscription ID format".to_string()))?;
            let mut params = stripe::UpdateSubscription::default();
            params.cancel_at_period_end = Some(false);
            stripe::Subscription::update(&client, &sid, params)
                .await
                .map_err(|e| MMError::Stripe(e.to_string()))?;
        }
        let row = sqlx::query_as::<_, SubscriptionChangeRow>(
            "UPDATE mm_subscriptions SET cancel_at_period_end = false, updated_at = now()
             WHERE id = $1
             RETURNING id, subscriber_user_id, creator_user_id",
        )
        .bind(subscription_id)
        .fetch_one(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
        subscription_changed(&state, &row).await;
        return Ok(Json(ResumeSubscriptionResponse {
            subscription_id,
            checkout_url: None,
            resumed: true,
        }));
    }

    if !matches!(sub.status.as_str(), "cancelled" | "expired") {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "subscription cannot be resumed in its current state",
        )
        .into());
    }

    // Ended: start again on the same tier via the standard create path —
    // a new checkout on this very row, so the subscription id the client
    // holds stays valid.
    let created = subscribe(auth, from, state, sub.tier_id, Some(subscription_id)).await?;
    Ok(Json(ResumeSubscriptionResponse {
        subscription_id: created.0.subscription_id,
        checkout_url: created.0.checkout_url,
        resumed: true,
    }))
}

#[derive(Debug, Deserialize)]
pub struct ChangeTierRequest {
    pub tier_id: Uuid,
}

/// Change tier. Stripe prorates the swap; locally the tier follows at once
/// (the subscription.updated webhook re-syncs the same value). The new
/// tier must be the same creator's, active, and for the same rooms: moving
/// between a room's own tiers and the creator-wide ones is another
/// subscription. So is moving between a tier for money and a free one: a free
/// subscription has nothing at Stripe, where the difference would be charged.
pub async fn change_subscription_tier(
    auth: AuthUser,
    from: FromGooglePlay,
    State(state): State<SharedState>,
    Path(subscription_id): Path<Uuid>,
    Json(req): Json<ChangeTierRequest>,
) -> Result<Json<Value>, ApiError> {
    require_subscriptions(&state)?;
    let pool = payments_pool(&state)?;
    let user_id = auth.user_id.0.as_str();
    let sub = load_owned_sub(&state, pool, subscription_id, user_id).await?;
    if !sub.is_free {
        require_subscription_sale(&state, from)?;
    }
    if !matches!(sub.status.as_str(), "active" | "past_due") {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "only an active subscription can change tier",
        )
        .into());
    }
    crate::creator::refuse_if_suspended(&state, user_id).await?;
    if sub.disconnected {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "This creator's payments are disconnected; the subscription can't change tier",
        )
        .into());
    }
    refuse_closed_creator(&state, &sub.creator_user_id).await?;
    crate::channels::refuse_if_blocked(pool, sub.tier_room_id.as_deref()).await?;
    let tier = sqlx::query_as::<_, TierRow>(
        "SELECT id, creator_user_id, room_id, name, description, tier_level, price_cents, currency,
                stripe_price_id, perks_json, needs_approval, is_active, created_at
         FROM mm_subscription_tiers
         WHERE id = $1 AND is_active = true AND tier_level > 0",
    )
    .bind(req.tier_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?
    .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Tier not found or inactive"))?;
    if tier.price_cents > 0 {
        require_subscription_sale(&state, from)?;
    }
    if tier.creator_user_id.as_deref() != Some(sub.creator_user_id.as_str()) {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "tier belongs to a different creator",
        )
        .into());
    }
    if tier.id == sub.tier_id {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "already on that tier",
        )
        .into());
    }
    if tier.room_id != sub.tier_room_id {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "that tier is for other rooms than this subscription; subscribe to it instead",
        )
        .into());
    }
    if sub.is_free != (tier.price_cents == 0) {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "one of the two tiers is free and the other is not; cancel this subscription and subscribe to the other tier",
        )
        .into());
    }

    // Swap the price at Stripe (it prorates); skip when there is nothing
    // real to talk to (mock/synthetic ids), the DB swap below still lands.
    // Everything runs on the subscription's own account, so the target price
    // is ensured there (a row from before a reconnect keeps its old account,
    // or the platform's).
    if let (Some(stripe_id), Some(client)) = (
        &sub.stripe_subscription_id,
        client_for_account(&state, sub.stripe_account_id.as_deref())?,
    ) && stripe_id.starts_with("sub_")
    {
        let price_id = crate::stripe_accounts::ensure_tier_price_for(
            &state,
            tier.id,
            &tier.name,
            tier.price_cents,
            &tier.currency,
            sub.stripe_account_id.as_deref(),
        )
        .await?;
        let sid: stripe::SubscriptionId = stripe_id
            .parse()
            .map_err(|_| MMError::Stripe("Invalid subscription ID format".to_string()))?;
        let current = stripe::Subscription::retrieve(&client, &sid, &[])
            .await
            .map_err(|e| MMError::Stripe(e.to_string()))?;
        let item_id = current
            .items
            .data
            .first()
            .map(|i| i.id.clone())
            .ok_or_else(|| MMError::Stripe("subscription has no items".to_string()))?;
        let mut params = stripe::UpdateSubscription::default();
        params.items = Some(vec![stripe::UpdateSubscriptionItems {
            id: Some(item_id.as_str().to_owned()),
            price: Some(price_id.clone()),
            ..Default::default()
        }]);
        // The params struct's proration enum is not the crate-root
        // re-export; build it from its wire value so the type is inferred.
        params.proration_behavior =
            Some(serde_json::from_value(json!("create_prorations")).expect("proration enum"));
        stripe::Subscription::update(&client, &sid, params)
            .await
            .map_err(|e| MMError::Stripe(e.to_string()))?;
    }

    if sub.is_free {
        move_free(&state, pool, subscription_id, tier.id, user_id, Door::Open).await?;
    } else {
        let row = sqlx::query_as::<_, SubscriptionChangeRow>(
            "UPDATE mm_subscriptions SET tier_id = $2, updated_at = now()
             WHERE id = $1 AND NOT is_free
             RETURNING id, subscriber_user_id, creator_user_id",
        )
        .bind(subscription_id)
        .bind(tier.id)
        .fetch_optional(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(changed_meanwhile)?;
        subscription_changed(&state, &row).await;
    }
    Ok(Json(json!({
        "subscription_id": subscription_id,
        "tier_id": tier.id,
        "tier_name": tier.name,
        "tier_level": tier.tier_level,
    })))
}

// ---------------------------------------------------------------------------
// GET /subscriptions -- List own subscriptions
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct SubscriptionResponse {
    pub id: Uuid,
    pub creator_user_id: String,
    pub tier_id: Uuid,
    pub tier_name: Option<String>,
    pub tier_level: Option<i32>,
    pub status: String,
    pub current_period_end: Option<String>,
    pub created_at: String,
    // Self-service (TWITCH-73): price, pending-cancellation state, and the
    // newest receipt link, so apps can render a manage page without Stripe.
    pub price_cents: Option<i64>,
    pub currency: Option<String>,
    pub cancel_at_period_end: bool,
    /// The creator disconnected the Stripe account the subscription is billed
    /// on (`disconnect_notice_sent_at`). It ends like a cancelled one, but
    /// cannot be resumed, and Stripe goes on charging unless the subscriber
    /// had cancelled before.
    pub creator_payments_disconnected: bool,
    /// When it ended. After a refund, a dispute or a cancel with a failed
    /// payment that is before `current_period_end`, which stays as it was.
    /// `None` while it has not ended, and for `expired`.
    pub cancelled_at: Option<String>,
    /// Hosted invoice URL of the newest paid/failed invoice, when any.
    pub receipt_url: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SubscriptionListResponse {
    pub subscriptions: Vec<SubscriptionResponse>,
}

/// List the authenticated user's subscriptions.
pub async fn list_subscriptions(
    auth: AuthUser,
    from: FromGooglePlay,
    State(state): State<SharedState>,
) -> Result<Json<SubscriptionListResponse>, ApiError> {
    require_subscriptions(&state)?;
    let pool = payments_pool(&state)?;
    let user_id = auth.user_id.0.as_str();
    // The page of an invoice that is not paid asks for the money: no receipt, a sale. Only while
    // the subscription is active the newest one is paid; an ended one can have ended for that.
    let pays_here = sells_to(&state.config(), from);

    // A pending cancel past its period end reads `cancelled`, not `active`.
    end_lapsed_cancellations(&state, pool, Some(user_id)).await?;

    let rows = sqlx::query_as::<_, SubscriptionWithTierRow>(
        "SELECT s.id, s.creator_user_id, s.tier_id, s.status,
                s.current_period_end, s.created_at,
                s.cancel_at_period_end, s.last_invoice_url, s.cancelled_at,
                s.disconnect_notice_sent_at IS NOT NULL AS disconnected,
                t.name AS tier_name, t.tier_level, t.price_cents, t.currency
         FROM mm_subscriptions s
         LEFT JOIN mm_subscription_tiers t ON t.id = s.tier_id
         WHERE s.subscriber_user_id = $1
         ORDER BY s.created_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    let subs = rows
        .into_iter()
        .map(|r| SubscriptionResponse {
            id: r.id,
            creator_user_id: r.creator_user_id,
            tier_id: r.tier_id,
            tier_name: r.tier_name,
            tier_level: r.tier_level,
            receipt_url: r.last_invoice_url.filter(|_| pays_here || r.status == "active"),
            status: r.status,
            current_period_end: r.current_period_end.map(|dt| dt.to_rfc3339()),
            created_at: r.created_at.to_rfc3339(),
            price_cents: r.price_cents,
            currency: r.currency,
            cancel_at_period_end: r.cancel_at_period_end,
            creator_payments_disconnected: r.disconnected,
            cancelled_at: r.cancelled_at.map(|dt| dt.to_rfc3339()),
        })
        .collect();

    Ok(Json(SubscriptionListResponse {
        subscriptions: subs,
    }))
}

// ---------------------------------------------------------------------------
// GET /subscriptions/check -- Check entitlement
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CheckEntitlementQuery {
    pub creator_user_id: String,
}

#[derive(Debug, Serialize)]
pub struct CheckEntitlementResponse {
    pub entitled: bool,
    pub tier_level: Option<i32>,
    pub tier_name: Option<String>,
    pub expires_at: Option<String>,
}

/// Check whether the authenticated user has an active subscription to a creator.
///
/// Uses the cached `EntitlementService` for fast lookups.
pub async fn check_entitlement(
    auth: AuthUser,
    State(state): State<SharedState>,
    Query(query): Query<CheckEntitlementQuery>,
) -> Result<Json<CheckEntitlementResponse>, ApiError> {
    require_subscriptions(&state)?;
    let ent_svc = entitlement_service(&state)?;
    let user_id = auth.user_id.0.as_str();

    let entitlement = ent_svc.check(user_id, &query.creator_user_id).await;

    match entitlement {
        Some(ent) => Ok(Json(CheckEntitlementResponse {
            entitled: true,
            tier_level: Some(ent.tier_level),
            tier_name: Some(ent.tier_name),
            expires_at: Some(ent.expires_at.to_rfc3339()),
        })),
        None => Ok(Json(CheckEntitlementResponse {
            entitled: false,
            tier_level: None,
            tier_name: None,
            expires_at: None,
        })),
    }
}

// ---------------------------------------------------------------------------
// Internal row types for subscription queries
// ---------------------------------------------------------------------------

#[derive(Debug, sqlx::FromRow)]
struct TierRow {
    id: Uuid,
    creator_user_id: Option<String>,
    room_id: Option<String>,
    name: String,
    description: Option<String>,
    tier_level: i32,
    price_cents: i64,
    currency: String,
    stripe_price_id: Option<String>,
    perks_json: serde_json::Value,
    /// V027 permission blob. `#[sqlx(default)]` so the SELECTs that don't
    /// fetch this column (update/delete ownership checks) still parse;
    /// missing → JSON null → all-false TierPermissions downstream.
    #[sqlx(default)]
    permissions: Option<serde_json::Value>,
    #[sqlx(default)]
    badge_url: Option<String>,
    /// The creator lets people in (`tier_requests`). Never left out of a SELECT: a read without it
    /// fails, and does not take a private tier for an open one.
    needs_approval: bool,
    is_active: bool,
    created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, sqlx::FromRow)]
struct SubscriptionWithTierRow {
    id: Uuid,
    creator_user_id: String,
    tier_id: Uuid,
    status: String,
    current_period_end: Option<chrono::DateTime<chrono::Utc>>,
    created_at: chrono::DateTime<chrono::Utc>,
    tier_name: Option<String>,
    tier_level: Option<i32>,
    #[sqlx(default)]
    price_cents: Option<i64>,
    #[sqlx(default)]
    currency: Option<String>,
    #[sqlx(default)]
    cancel_at_period_end: bool,
    #[sqlx(default)]
    last_invoice_url: Option<String>,
    cancelled_at: Option<chrono::DateTime<chrono::Utc>>,
    disconnected: bool,
}

// ---------------------------------------------------------------------------
// Content Gates
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CreateGateRequest {
    pub content_type: String,
    pub content_id: String,
    pub min_tier_level: i32,
    pub preview_seconds: Option<i32>,
}

#[derive(Debug, Serialize)]
pub struct GateResponse {
    pub id: uuid::Uuid,
    pub content_type: String,
    pub content_id: String,
    pub creator_user_id: String,
    pub min_tier_level: i32,
    pub preview_seconds: i32,
}

/// Refuse a caller who does not host the stream or recording a gate belongs to: 404
/// when there is no such content (or no such content type), 403 when somebody else
/// hosts it.
///
/// Compared with the content's own host, never with the gate's `creator_user_id`: a
/// row can name the wrong creator, and the host must still be able to correct it.
async fn require_content_host(
    db: &dyn Database,
    caller: &UserId,
    content_type: &str,
    content_id: &str,
) -> Result<(), ApiError> {
    let host = match content_type {
        "stream" => db
            .get_stream(&StreamId(content_id.to_string()))
            .await?
            .map(|s| s.host_user_id),
        "recording" => db.get_recording(content_id).await?.map(|r| r.host_user_id),
        _ => None,
    };
    match host {
        None => Err(MMError::api(ErrorCode::NotFound, "content not found").into()),
        Some(host) if host == caller.0 => Ok(()),
        Some(_) => Err(MMError::api(
            ErrorCode::PermissionDenied,
            "only the host can change this gate",
        )
        .into()),
    }
}

/// `POST /gates` -- create or replace the gate of a stream or recording. Host only.
pub async fn create_gate(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<CreateGateRequest>,
) -> Result<Json<GateResponse>, ApiError> {
    require_subscriptions(&state)?;
    let db = db(&state);

    // M5: Validate gate parameters
    mm_core::validation::validate_tier_level(req.min_tier_level)?;
    mm_core::validation::validate_preview_seconds(req.preview_seconds.unwrap_or(120))?;

    require_content_host(db, &auth.user_id, &req.content_type, &req.content_id).await?;

    let gate = db
        .create_content_gate(
            &req.content_type,
            &req.content_id,
            &auth.user_id.0,
            req.min_tier_level,
            req.preview_seconds.unwrap_or(120),
        )
        .await?;
    crate::catalogue::on_gate_changed(&state, &req.content_id).await;

    Ok(Json(GateResponse {
        id: gate.id,
        content_type: gate.content_type,
        content_id: gate.content_id,
        creator_user_id: gate.creator_user_id,
        min_tier_level: gate.min_tier_level,
        preview_seconds: gate.preview_seconds,
    }))
}

pub async fn get_gate(
    State(state): State<SharedState>,
    Path((content_type, content_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_subscriptions(&state)?;
    let db = db(&state);

    match db.get_content_gate(&content_type, &content_id).await? {
        Some(gate) => Ok(Json(serde_json::json!({
            "id": gate.id,
            "content_type": gate.content_type,
            "content_id": gate.content_id,
            "creator_user_id": gate.creator_user_id,
            "min_tier_level": gate.min_tier_level,
            "preview_seconds": gate.preview_seconds,
        }))),
        None => Ok(Json(serde_json::json!({"gate": null}))),
    }
}

/// `DELETE /gates/{content_type}/{content_id}` -- remove a gate. Host only.
pub async fn delete_gate(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path((content_type, content_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_subscriptions(&state)?;
    let db = db(&state);
    require_content_host(db, &auth.user_id, &content_type, &content_id).await?;
    db.delete_content_gate(&content_type, &content_id).await?;
    crate::catalogue::on_gate_changed(&state, &content_id).await;
    Ok(Json(serde_json::json!({"ok": true})))
}

// ---------------------------------------------------------------------------
// Route builders
// ---------------------------------------------------------------------------

/// Authenticated monetization routes (nested under `/_mm/client/v1/`).
// ---------------------------------------------------------------------------
// POST /_mm/client/v1/mock/settle -- settle a SANDBOX payment manually.
//
// Completes the mock loop the clients drive: a mock donation/subscription
// stays pending/incomplete until this endpoint (or auto_settle) flips it,
// running the REAL entitlement side-effects on the mock-tagged row.
//
// Guards (all fail closed):
//  * the row must exist AND carry `is_mock` — real rows are refused with
//    MM_FORBIDDEN, and the activation UPDATE itself carries `AND is_mock`
//    so no code path here can settle real money, even if the pre-check
//    were bypassed;
//  * the caller must own the row (donor/subscriber) or be a Synapse admin;
//  * already-settled rows are returned as-is (idempotent).
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct MockSettleRequest {
    pub donation_id: Option<Uuid>,
    pub subscription_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct MockSettleResponse {
    pub kind: String,
    pub id: Uuid,
    pub status: String,
    /// True when this settle happened automatically at create time because
    /// the sandbox user has auto_settle on.
    pub auto: bool,
}

pub async fn settle_mock_payment(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<MockSettleRequest>,
) -> Result<Json<MockSettleResponse>, ApiError> {
    match (req.donation_id, req.subscription_id) {
        (Some(id), None) => {
            let donation = settle_mock_donation(&state, id, &auth, false).await?;
            Ok(Json(MockSettleResponse {
                kind: "donation".to_owned(),
                id,
                status: donation.status.clone(),
                auto: false,
            }))
        }
        (None, Some(id)) => {
            let status = settle_mock_subscription(&state, id, &auth, false).await?;
            Ok(Json(MockSettleResponse {
                kind: "subscription".to_owned(),
                id,
                status,
                auto: false,
            }))
        }
        _ => Err(MMError::api(
            ErrorCode::InvalidAmount,
            "Exactly one of donation_id / subscription_id is required",
        )
        .into()),
    }
}

/// Settle one mock donation: flip to succeeded + run the real entitlement
/// side-effects + audit. `auto` marks create-time auto_settle (audit only).
async fn settle_mock_donation(
    state: &SharedState,
    donation_id: Uuid,
    auth: &AuthUser,
    auto: bool,
) -> Result<Donation, MMError> {
    let db = db(state);
    let row = db
        .get_donation(donation_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Donation not found"))?;
    if !row.is_mock {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "mock settle refuses real (non-mock) rows",
        ));
    }
    authorize_mock_settle(state, auth, &row.donor_user_id).await?;

    if row.status == DonationStatus::Succeeded.as_str() {
        return Ok(row);
    }
    // By the row's own id: the simulated provider counts its session ids from 0 after every
    // start, so an older tip can have the same one. Of several requests at the same time only
    // the one that moves the row goes on from here, so a tip is announced once.
    let moved = sqlx::query_as::<_, Donation>(
        "UPDATE mm_donations
         SET status = 'succeeded', stripe_payment_intent_id = 'mock_settle'
         WHERE id = $1 AND status = 'pending' AND is_mock
         RETURNING id, stream_id, donor_user_id, recipient_user_id, amount_cents,
                   currency, message, tier, pin_duration_secs, stripe_session_id,
                   stripe_payment_intent_id, status, idempotency_key, created_at, bolt11, payment_hash, is_mock,
                   stripe_account_id",
    )
    .bind(donation_id)
    .fetch_optional(payments_pool(state)?)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    let Some(settled) = moved else {
        return Ok(db.get_donation(donation_id).await?.unwrap_or(row));
    };
    spawn_donation_side_effects(state, settled.clone());
    db.record_audit_event(
        if auto {
            "payments_mock.auto_settle"
        } else {
            "payments_mock.settle"
        },
        Some(&settled.donor_user_id),
        serde_json::json!({
            "kind": "donation",
            "donation_id": donation_id.to_string(),
        }),
    )
    .await?;
    Ok(settled)
}

/// Settle one mock subscription: flip incomplete→active + caches + audit.
/// The activation UPDATE carries `AND is_mock` — structural, not just the
/// pre-check above.
async fn settle_mock_subscription(
    state: &SharedState,
    subscription_id: Uuid,
    auth: &AuthUser,
    auto: bool,
) -> Result<String, MMError> {
    let pool = payments_pool(state)?;
    let row: Option<SubscriptionChangeRow> = sqlx::query_as(
        "SELECT id, subscriber_user_id, creator_user_id, room_id
         FROM mm_subscriptions WHERE id = $1",
    )
    .bind(subscription_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    let row = row.ok_or_else(|| MMError::api(ErrorCode::NotFound, "Subscription not found"))?;
    // Explicit mock refusal (mirrors the donation path); the UPDATE below
    // repeats it structurally with `AND is_mock`.
    let flagged: bool = sqlx::query_scalar("SELECT is_mock FROM mm_subscriptions WHERE id = $1")
        .bind(subscription_id)
        .fetch_one(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    if !flagged {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "mock settle refuses real (non-mock) rows",
        ));
    }
    authorize_mock_settle(state, auth, &row.subscriber_user_id).await?;

    let period_end = chrono::Utc::now() + chrono::Duration::days(30);
    let activated: Option<SubscriptionChangeRow> = sqlx::query_as(
        "UPDATE mm_subscriptions
         SET status = 'active', current_period_end = $2, updated_at = now()
         WHERE id = $1 AND status = 'incomplete' AND is_mock
         RETURNING id, subscriber_user_id, creator_user_id",
    )
    .bind(subscription_id)
    .bind(period_end)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    match activated {
        Some(change) => {
            tracing::info!(
                subscription_id = %subscription_id,
                subscriber = %change.subscriber_user_id,
                "Mock subscription settled to active"
            );
            state.metrics.subscriptions_active.inc();
            subscription_changed(state, &change).await;
            db(state)
                .record_audit_event(
                    if auto {
                        "payments_mock.auto_settle"
                    } else {
                        "payments_mock.settle"
                    },
                    Some(&change.subscriber_user_id),
                    serde_json::json!({
                        "kind": "subscription",
                        "subscription_id": subscription_id.to_string(),
                    }),
                )
                .await?;
            Ok("active".to_owned())
        }
        // Either already settled or (is_mock flipped off concurrently —
        // impossible via API, but read the row rather than assume).
        None => {
            let status: String = sqlx::query_scalar(
                "SELECT status FROM mm_subscriptions WHERE id = $1",
            )
            .bind(subscription_id)
            .fetch_one(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            Ok(status)
        }
    }
}

/// Row owner or Synapse admin (fail closed). Note the is_mock refusal happens
/// in the caller BEFORE this runs — ownership is checked only for mock rows.
async fn authorize_mock_settle(
    state: &SharedState,
    auth: &AuthUser,
    owner_user_id: &str,
) -> Result<(), MMError> {
    let caller = auth.user_id.0.as_str();
    if caller == owner_user_id {
        return Ok(());
    }
    let admin = crate::admin::check_synapse_admin(state, caller)
        .await
        .unwrap_or(false);
    if !admin {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "only the row owner or a server admin can settle mock payments",
        ));
    }
    Ok(())
}

/// Fake Lightning invoice for sandbox users: `(bolt11, payment_hash)`.
/// Plainly unpayable on any real network (the `lnmock` prefix no real wallet
/// parses), with the amount + a hash fragment embedded for traceability.
/// Settlement never goes through the lightning-proof path (no preimage can
/// match a random hash) — only the mock settle endpoint / auto_settle flip
/// the mock-tagged row. `sats` are those the donor has seen; without them the invoice looks
/// as it always did.
fn mock_lightning_invoice(amount_cents: i64, sats: Option<i64>) -> (String, String) {
    let fake_hash = format!(
        "{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    );
    let sats = sats.map(|sats| format!("s{sats}")).unwrap_or_default();
    let fake_bolt11 = format!("{MOCK_INVOICE}{amount_cents}{sats}h{}pp", &fake_hash[..16]);
    (fake_bolt11, fake_hash)
}

const MOCK_INVOICE: &str = "lnmock1sandbox";

/// The sats an invoice asks for: what a wallet will pay, whoever wrote it. `None` when it
/// names no amount or no whole number of sats.
fn invoice_sats(bolt11: &str) -> Option<i64> {
    if let Some(mock) = bolt11.strip_prefix(MOCK_INVOICE) {
        let (amount, _) = mock.split_once('h')?;
        return match amount.split_once('s') {
            Some((_, sats)) => sats.parse().ok(),
            None => amount.parse().ok().map(usd_cents_to_sats),
        };
    }
    let msat = mm_payment::bolt11::invoice_amount_msat(bolt11).ok()??;
    if msat % 1_000 == 0 {
        i64::try_from(msat / 1_000).ok()
    } else {
        None
    }
}

pub fn mock_routes(state: SharedState) -> axum::Router {
    axum::Router::new()
        .route("/mock/settle", axum::routing::post(settle_mock_payment))
        .with_state(state)
}

pub fn routes(state: SharedState) -> axum::Router {
    use axum::routing::{delete, get, post, put};

    axum::Router::new()
        // Phase 7a: Donations
        .route("/creator/onboard", post(creator_onboard))
        .route("/creator/profile", get(get_creator_profile))
        .route("/creator/profile", put(update_creator_profile))
        .route("/donations", post(create_donation))
        .route("/donations/{id}/lightning-proof", post(submit_lightning_proof))
        .route("/lightning/rate", get(lightning_rate::get_lightning_rate))
        .route("/streams/{stream_id}/donations", get(get_donation_feed))
        // Phase 7b: Subscriptions
        .route("/creator/tiers", post(create_tier))
        .route("/creator/tiers/{tier_id}", put(update_tier))
        .route("/creator/tiers/{tier_id}", delete(delete_tier))
        .route("/creators/{creator_id}/tiers", get(list_creator_tiers))
        .route("/creators/{user_id}/profile", get(get_public_creator_profile))
        .route("/subscriptions", post(create_subscription))
        .route("/subscriptions", get(list_subscriptions))
        .route("/subscriptions/check", get(check_entitlement))
        .route("/subscriptions/{id}", delete(cancel_subscription))
        .route("/subscriptions/{id}/resume", post(resume_subscription))
        .route(
            "/subscriptions/{id}/change-tier",
            post(change_subscription_tier),
        )
        // Content gates
        .route("/gates", post(create_gate))
        .route("/gates/{content_type}/{content_id}", get(get_gate))
        .route("/gates/{content_type}/{content_id}", delete(delete_gate))
        .with_state(state)
}

/// Webhook routes (unauthenticated, nested under `/_mm/webhooks/`).
pub fn webhook_routes(state: SharedState) -> axum::Router {
    use axum::routing::post;

    axum::Router::new()
        .route("/stripe", post(stripe_webhook))
        .route("/stripe/connect", post(stripe_connect_webhook))
        .with_state(state)
}

#[cfg(test)]
mod lightning_error_tests {
    use super::*;

    fn heard(error: LnurlError) -> String {
        match lightning_invoice_error("sats@wallet.example", error) {
            MMError::Api { code: ErrorCode::PaymentFailed, message, .. } => message,
            other => panic!("not a failed payment: {other:?}"),
        }
    }

    #[test]
    fn a_reason_the_donor_can_act_on_is_given() {
        let amount = LnurlError::AmountOutOfRange { amount_msat: 7_500_000, min_msat: 10_000_001, max_msat: 50_000_999 };
        assert_eq!(heard(amount), "this Lightning Address takes between 10001 and 50000 sats");
        assert_eq!(
            heard(LnurlError::CommentTooLong { len: 150, max_allowed: 40 }),
            "the message is too long for this Lightning Address (at most 40 characters)"
        );
        assert_eq!(heard(LnurlError::InvalidAddress("detail-7f3a".into())), "this Lightning Address is not valid");
    }

    #[test]
    fn what_the_server_saw_at_the_address_is_not() {
        for error in [
            LnurlError::Network("detail-7f3a".into()),
            LnurlError::Remote("detail-7f3a".into()),
            LnurlError::InvalidMetadata("detail-7f3a".into()),
        ] {
            assert_eq!(heard(error), "this Lightning Address did not answer correctly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stripe's own 4xx answers are permanent (402 to API callers), except
    /// a 429 and an auth refusal (401, 403: a rolled or restricted key that
    /// an operator can fix); those, a 5xx and a transport failure are worth
    /// a retry. A request mm-core cannot build fails the same way every
    /// time: permanent.
    #[tokio::test]
    async fn stripe_call_errors_are_classified_by_status() {
        let answered = |http_status: u16| {
            stripe_call_error(stripe::StripeError::Stripe(stripe::RequestError {
                http_status,
                ..Default::default()
            }))
        };
        let assert_permanent = |e: MMError, what: &str| {
            assert!(
                matches!(
                    e,
                    MMError::Api {
                        code: ErrorCode::PaymentFailed,
                        ..
                    }
                ),
                "{what}: {e:?}"
            );
            assert!(!is_retryable_webhook_error(&e), "{what}");
        };
        for permanent in [400, 402, 404] {
            assert_permanent(answered(permanent), &permanent.to_string());
        }
        for retryable in [401, 403, 429, 500, 503] {
            let e = answered(retryable);
            assert!(matches!(e, MMError::Stripe(_)), "{retryable}: {e:?}");
            assert!(is_retryable_webhook_error(&e), "{retryable}");
        }
        let e = stripe_call_error(stripe::StripeError::Timeout);
        assert!(is_retryable_webhook_error(&e), "{e:?}");
        assert!(!is_retryable_webhook_error(&MMError::Internal("bad payload".into())));

        assert_permanent(
            stripe_call_error(stripe::StripeError::UnsupportedVersion),
            "UnsupportedVersion",
        );
        // A form that is not a map or struct cannot be encoded; the client
        // fails before sending anything (nothing listens on port 9).
        let client = stripe::Client::from_url("http://127.0.0.1:9/", "sk_test_unbuildable");
        let unbuildable = client
            .post_form::<serde_json::Value, _>("subscriptions/sub_test", 5_u32)
            .await
            .expect_err("a bare number is no form");
        assert!(
            matches!(unbuildable, stripe::StripeError::QueryStringSerialize(_)),
            "{unbuildable:?}"
        );
        assert_permanent(stripe_call_error(unbuildable), "QueryStringSerialize");
    }

    /// A proxy in front of Stripe can answer a 5xx with a page that is not
    /// Stripe's error JSON. async-stripe reports that as `JSONSerialize`
    /// (the status is lost), and it is worth a retry like any other 5xx.
    #[tokio::test]
    async fn a_gateway_error_page_is_retryable() {
        let app = axum::Router::new().fallback(|| async {
            (
                axum::http::StatusCode::BAD_GATEWAY,
                "<html><body>502 Bad Gateway</body></html>",
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = stripe::Client::from_url(format!("http://{addr}/").as_str(), "sk_test_gw");
        let sid: stripe::SubscriptionId = "sub_test_gateway".parse().unwrap();

        let e = stripe::Subscription::retrieve(&client, &sid, &[])
            .await
            .expect_err("a gateway page is no subscription");

        assert!(matches!(e, stripe::StripeError::JSONSerialize(_)), "{e:?}");
        let e = stripe_call_error(e);
        assert!(matches!(e, MMError::Stripe(_)), "{e:?}");
        assert!(is_retryable_webhook_error(&e));
    }

    /// `server.public_url` in the badge_url tests.
    const PUBLIC_URL: Option<&str> = Some("https://mm.example");

    /// A valid badge object name: 64 lowercase hex digits and an extension.
    fn badge_name() -> String {
        format!("{}.png", "ab".repeat(32))
    }

    #[test]
    fn badge_url_accepts_empty_or_https_only() {
        let uploaded = format!(
            "https://mm.example/_mm/client/v1/media/badges/{}",
            badge_name()
        );
        for ok in ["", uploaded.as_str(), "https://cdn.example:8443/b.gif?v=1"] {
            assert!(validate_badge_url(ok, PUBLIC_URL).is_ok(), "{ok:?}");
        }
        for bad in [
            "http://mm.example/a.png",
            "data:image/png;base64,AAAA",
            "javascript:alert(1)",
            "https://",
            " https://mm.example/a.png",
            "https://mm.example/a.png\n",
            "https://mm.example/a b.png",
            "HTTPS://mm.example/a.png",
            "//mm.example/a.png",
            "a.png",
        ] {
            let e = validate_badge_url(bad, PUBLIC_URL).unwrap_err();
            assert!(
                matches!(
                    e,
                    MMError::Api {
                        code: ErrorCode::InvalidRequest,
                        ..
                    }
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn badge_url_is_capped_at_2048_chars() {
        let base = "https://mm.example/"; // 19 chars
        assert!(validate_badge_url(&format!("{base}{}", "a".repeat(2048 - 19)), None).is_ok());
        assert!(validate_badge_url(&format!("{base}{}", "a".repeat(2049 - 19)), None).is_err());
    }

    /// The apps load a badge from any path or port on this server's host, Synapse's media
    /// included, so there only an uploaded badge image may be a tier's badge_url.
    #[test]
    fn badge_url_on_this_servers_host_must_be_an_uploaded_badge() {
        let badge = format!("/_mm/client/v1/media/badges/{}", badge_name());
        let synapse = "/_matrix/media/v3/download/mm.example/abc";
        let refused = |url: &str, public_url: Option<&str>| {
            matches!(
                validate_badge_url(url, public_url),
                Err(MMError::Api { code: ErrorCode::InvalidRequest, message, .. })
                    if message == BADGE_NOT_UPLOADED_HERE
            )
        };

        for url in [
            format!("https://mm.example{badge}"),
            // Foreign hosts, one of them only ending like ours.
            format!("https://cdn.example{synapse}"),
            format!("https://notmm.example{synapse}"),
        ] {
            assert!(validate_badge_url(&url, PUBLIC_URL).is_ok(), "{url}");
        }
        for url in [
            format!("https://mm.example{synapse}"),
            format!("https://mm.example:8448{synapse}"),
            format!("https://mm.example:443{synapse}"),
            format!("https://MM.Example{synapse}"),
            format!("https://mm.example{badge}?x=1"),
            format!("https://mm.example{badge}?"),
            format!("https://mm.example{badge}#x"),
            "https://mm.example/_mm/client/v1/media/badges/a.png".to_owned(),
            format!("https://mm.example/_mm/client/v1/media/badges/../../../..{synapse}"),
        ] {
            assert!(refused(&url, PUBLIC_URL), "{url}");
        }

        // Under a public_url with a path, uploaded badges live below that path.
        let under_path = format!("https://mm.example/mm{badge}");
        assert!(validate_badge_url(&under_path, Some("https://mm.example/mm/")).is_ok());
        let at_root = format!("https://mm.example{badge}");
        assert!(refused(&at_root, Some("https://mm.example/mm")));
        // public_url's scheme does not matter.
        let other = format!("https://mm.example{synapse}");
        assert!(refused(&other, Some("http://mm.example")));
        // Without a public_url host there is no same-host rule.
        for public_url in [None, Some(""), Some("not a url"), Some("mailto:x")] {
            assert!(
                validate_badge_url(&other, public_url).is_ok(),
                "{public_url:?}"
            );
        }
    }

    #[test]
    fn donation_request_defaults_to_stripe() {
        let json = r#"{"stream_id": "s1", "amount_cents": 500}"#;
        let req: CreateDonationRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.payment_provider, "stripe");
    }

    #[test]
    fn donation_request_accepts_lightning() {
        let json = r#"{"stream_id": "s1", "amount_cents": 500, "payment_provider": "lightning"}"#;
        let req: CreateDonationRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.payment_provider, "lightning");
    }

    #[test]
    fn donation_response_stripe_omits_invoice_field() {
        let resp = CreateDonationResponse {
            donation_id: Uuid::new_v4(),
            checkout_url: "https://checkout.stripe.com/pay/cs_test_abc".to_owned(),
            invoice: None,
            tier: "bronze".to_owned(),
            pin_duration_secs: 60,
            is_mock: false,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(
            !json.contains("invoice"),
            "Stripe response must NOT contain `invoice` field for backward compatibility"
        );
    }

    #[test]
    fn update_request_accepts_null_to_clear() {
        let req: UpdateCreatorProfileRequest = serde_json::from_str("{}").unwrap();
        assert!(req.lightning_address.is_none());

        let req: UpdateCreatorProfileRequest =
            serde_json::from_str(r#"{"lightning_address": null}"#).unwrap();
        assert!(req.lightning_address.is_none());
    }

    #[test]
    fn update_request_accepts_address() {
        let req: UpdateCreatorProfileRequest =
            serde_json::from_str(r#"{"lightning_address": "alice@phoenix.acinq.co"}"#).unwrap();
        assert_eq!(
            req.lightning_address.as_deref(),
            Some("alice@phoenix.acinq.co")
        );
    }

    #[test]
    fn creator_profile_response_omits_lightning_when_unset() {
        let value = serde_json::to_value(CreatorProfileResponse {
            id: Uuid::new_v4(),
            user_id: "@alice:example.com".to_owned(),
            display_name: "Alice".to_owned(),
            onboarding_complete: false,
            platform_fee_pct: 0.10,
            lightning_address: None,
            created_at: "2026-04-26T00:00:00Z".to_owned(),
            stripe: None,
            server_mode: None,
        })
        .unwrap();
        assert!(value.get("lightning_address").is_none());
    }

    #[test]
    fn creator_profile_response_includes_lightning_when_set() {
        let value = serde_json::to_value(CreatorProfileResponse {
            id: Uuid::new_v4(),
            user_id: "@alice:example.com".to_owned(),
            display_name: "Alice".to_owned(),
            onboarding_complete: true,
            platform_fee_pct: 0.10,
            lightning_address: Some("alice@phoenix.acinq.co".to_owned()),
            created_at: "2026-04-26T00:00:00Z".to_owned(),
            stripe: None,
            server_mode: None,
        })
        .unwrap();
        assert_eq!(
            value["lightning_address"].as_str(),
            Some("alice@phoenix.acinq.co")
        );
    }

    #[test]
    fn donation_response_lightning_includes_invoice() {
        let resp = CreateDonationResponse {
            donation_id: Uuid::new_v4(),
            checkout_url: "lnbc500m1pwabcdef...".to_owned(),
            invoice: Some(LightningInvoice {
                bolt11: "lnbc500m1pwabcdef...".to_owned(),
                payment_hash: "abc123def456".to_owned(),
                qr_data_url: None,
                amount_sats: None,
            }),
            tier: "gold".to_owned(),
            pin_duration_secs: 300,
            is_mock: true,
        };
        let value = serde_json::to_value(&resp).unwrap();
        assert_eq!(
            value["invoice"]["bolt11"].as_str().unwrap(),
            "lnbc500m1pwabcdef..."
        );
        assert_eq!(
            value["invoice"]["payment_hash"].as_str().unwrap(),
            "abc123def456"
        );
        // qr_data_url omitted when None
        assert!(value["invoice"].get("qr_data_url").is_none());
        // V047: sandbox marker round-trips so clients can badge it.
        assert_eq!(value["is_mock"].as_bool(), Some(true));
    }

    #[test]
    fn mock_lightning_invoice_is_plainly_fake() {
        let (bolt11, hash) = super::mock_lightning_invoice(500, None);
        assert!(
            bolt11.starts_with("lnmock1sandbox500h"),
            "fake invoice must carry the unpayable lnmock prefix + amount: {bolt11}"
        );
        assert!(
            !bolt11.starts_with("lnbc")
                && !bolt11.starts_with("lntb")
                && !bolt11.starts_with("lnbr"),
            "fake invoice must not parse as a real-network BOLT11: {bolt11}"
        );
        assert_eq!(hash.len(), 64, "payment hash must be 64 hex chars");
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        // Uniqueness: two invoices never share a hash (no preimage can be
        // reused across mock donations).
        let (_, hash2) = super::mock_lightning_invoice(500, None);
        assert_ne!(hash, hash2);
    }

    #[test]
    fn the_sats_of_a_simulated_invoice_are_read_from_it() {
        assert_eq!(
            invoice_sats(&mock_lightning_invoice(500, None).0),
            Some(7_500)
        );
        assert_eq!(
            invoice_sats(&mock_lightning_invoice(500, Some(10_185)).0),
            Some(10_185)
        );
        for none in [
            "",
            "lnmock1sandbox",
            "lnmock1sandboxh",
            "lnmock1sandbox5sh",
            "lnbc2500u1junk",
        ] {
            assert_eq!(invoice_sats(none), None, "{none}");
        }
    }

    #[test]
    fn subscription_response_real_path_defaults_to_not_mock() {
        let resp = CreateSubscriptionResponse {
            subscription_id: Uuid::new_v4(),
            checkout_url: Some("https://checkout.stripe.com/pay/cs_test_sub".to_owned()),
            is_mock: false,
        };
        let value = serde_json::to_value(&resp).unwrap();
        assert_eq!(value["is_mock"].as_bool(), Some(false));
    }

    /// Each delivery in flight holds two pooled connections (its claim and
    /// one for the handler), so webhooks get at most a quarter of the pool
    /// in slots: never fewer than one, never more than the default pool's four.
    #[test]
    fn webhook_slots_fit_the_pool() {
        assert_eq!(
            webhook_slots_for(20),
            4,
            "the default pool keeps four slots"
        );
        assert_eq!(webhook_slots_for(100), 4, "a large pool is capped at four");
        assert_eq!(webhook_slots_for(16), 4);
        assert_eq!(webhook_slots_for(12), 3);
        assert_eq!(webhook_slots_for(8), 2);
        assert_eq!(webhook_slots_for(7), 1);
        assert_eq!(webhook_slots_for(5), 1, "a small pool gets fewer slots");
        assert_eq!(webhook_slots_for(4), 1);
        assert_eq!(webhook_slots_for(1), 1, "at least one slot");
        assert_eq!(webhook_slots_for(0), 1, "at least one slot");
    }
}
