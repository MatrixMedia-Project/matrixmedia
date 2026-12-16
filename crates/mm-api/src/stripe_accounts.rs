//! A creator's Stripe account and charge mode.
//!
//! In direct mode every Stripe object for a creator's sale lives on the
//! creator's own connected account, and each call carries that account in the
//! `Stripe-Account` header. A creator keeps the mode they onboarded with, so
//! the mode is read from their profile; the server-wide setting only decides
//! the mode of a *new* connection.

use mm_core::error::{ErrorCode, MMError};
use mm_db::models::SubscriptionTier;
use mm_payment::provider::ChargeMode;
use sqlx::{PgPool, Row, postgres::PgRow};

use crate::state::AppState;

/// What a creator's profile says about their Stripe connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatorPaymentAccount {
    pub user_id: String,
    /// The connected account sales go to now (`None` before onboarding).
    pub account_id: Option<String>,
    /// How `account_id` was connected. A NULL stored mode on a connected
    /// account is a pre-direct account, so it reads as `Destination`; a
    /// profile with no account at all reads as `Destination` too. Code that
    /// creates a NEW account must use [`server_charge_mode`], never this field.
    pub mode: ChargeMode,
    /// An account being connected to replace the current one, not yet active.
    pub pending_account_id: Option<String>,
    pub pending_mode: Option<ChargeMode>,
    /// The creator revoked MatrixMedia's access to their account at Stripe.
    pub deauthorized: bool,
    pub onboarding_complete: bool,
}

const COLUMNS: &str = "user_id, stripe_account_id, stripe_connect_mode, \
                       stripe_account_pending_id, stripe_pending_mode, \
                       stripe_deauthorized_at IS NOT NULL AS deauthorized, \
                       onboarding_complete";

fn from_row(row: &PgRow) -> Result<CreatorPaymentAccount, sqlx::Error> {
    let stored_mode: Option<String> = row.try_get("stripe_connect_mode")?;
    let pending_mode: Option<String> = row.try_get("stripe_pending_mode")?;
    Ok(CreatorPaymentAccount {
        user_id: row.try_get("user_id")?,
        account_id: row.try_get("stripe_account_id")?,
        mode: stored_mode
            .as_deref()
            .and_then(ChargeMode::parse)
            .unwrap_or(ChargeMode::Destination),
        pending_account_id: row.try_get("stripe_account_pending_id")?,
        pending_mode: pending_mode.as_deref().and_then(ChargeMode::parse),
        deauthorized: row.try_get("deauthorized")?,
        onboarding_complete: row.try_get("onboarding_complete")?,
    })
}

/// The creator's Stripe connection, or `None` when they have no profile.
pub async fn creator_payment_account(
    pool: &PgPool,
    user_id: &str,
) -> Result<Option<CreatorPaymentAccount>, MMError> {
    let row = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM mm_creator_profiles WHERE user_id = $1"
    ))
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    row.as_ref()
        .map(from_row)
        .transpose()
        .map_err(|e| MMError::Database(e.to_string()))
}

/// The creator whose current **or pending** account is `account_id`.
pub async fn creator_by_account(
    pool: &PgPool,
    account_id: &str,
) -> Result<Option<CreatorPaymentAccount>, MMError> {
    let row = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM mm_creator_profiles
          WHERE stripe_account_id = $1 OR stripe_account_pending_id = $1
          ORDER BY COALESCE(stripe_account_id = $1, false) DESC
          LIMIT 1"
    ))
    .bind(account_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    row.as_ref()
        .map(from_row)
        .transpose()
        .map_err(|e| MMError::Database(e.to_string()))
}

/// A Stripe client for calls on `account`: the platform client for `None`,
/// otherwise the same client with the `Stripe-Account` header set. `None` when
/// the server has no platform client or `account` is not a valid account id.
pub fn stripe_client_for(state: &AppState, account: Option<&str>) -> Option<stripe::Client> {
    let platform = state.stripe_client.as_ref()?;
    match account {
        None => Some(platform.clone()),
        Some(id) => match id.parse::<stripe::AccountId>() {
            Ok(id) => Some(platform.clone().with_stripe_account(id)),
            Err(_) => {
                tracing::warn!(account = id, "not a Stripe account id");
                None
            }
        },
    }
}

/// The mode a creator who connects now would get: the live
/// `monetization.stripe_connect_mode` setting. An unparseable value falls back
/// to `Direct`, so the operator's account never holds a creator's money by
/// accident.
pub fn server_charge_mode(state: &AppState) -> ChargeMode {
    let cfg = state.config();
    let raw = cfg.monetization.stripe_connect_mode.as_str();
    ChargeMode::parse(raw).unwrap_or_else(|| {
        tracing::warn!(value = raw, "unknown stripe_connect_mode; using direct");
        ChargeMode::Direct
    })
}

/// Log that an account is being created in destination mode. Called on every
/// onboarding that creates one (the startup log alone is easy to miss).
pub fn warn_destination_mode() {
    tracing::warn!(
        "Stripe destination mode: creators' money passes through this operator's Stripe account"
    );
}

/// Make `account_id` the creator's current account: store its mode, clear a
/// deauthorization, and reset `onboarding_complete` (a new account cannot take
/// charges until Stripe says so).
pub async fn set_current_account(
    pool: &PgPool,
    user_id: &str,
    account_id: &str,
    mode: ChargeMode,
) -> Result<(), MMError> {
    sqlx::query(
        "UPDATE mm_creator_profiles
            SET stripe_account_id = $2, stripe_connect_mode = $3,
                stripe_deauthorized_at = NULL, onboarding_complete = false,
                updated_at = now()
          WHERE user_id = $1",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(mode.as_str())
    .execute(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(())
}

/// Store `account_id` as the account being connected in place of the current
/// one. The current account keeps taking money until the pending one is
/// promoted (see `monetization::handle_account_updated`).
pub async fn set_pending_account(
    pool: &PgPool,
    user_id: &str,
    account_id: &str,
    mode: ChargeMode,
) -> Result<(), MMError> {
    sqlx::query(
        "UPDATE mm_creator_profiles
            SET stripe_account_pending_id = $2, stripe_pending_mode = $3,
                updated_at = now()
          WHERE user_id = $1",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(mode.as_str())
    .execute(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(())
}

/// The price id a tier gets when no Stripe client exists (mock provider) or a
/// destination-mode create failed: `price_` and the 32 hex digits of its id.
/// A subscription created while the tier had it keeps it after a real price
/// replaced it, so the subscription sync and the reconcile still accept it.
pub(crate) fn synthetic_price_id(tier_id: uuid::Uuid) -> String {
    format!("price_{}", tier_id.simple())
}

/// The tier a synthetic price id was made for ([`synthetic_price_id`]), if
/// `id` is one.
pub(crate) fn synthetic_price_tier(id: &str) -> Option<uuid::Uuid> {
    if !is_synthetic_price_id(id) {
        return None;
    }
    uuid::Uuid::parse_str(&id["price_".len()..]).ok()
}

/// Whether `id` is a synthetic placeholder: `price_` + exactly 32 lowercase hex.
fn is_synthetic_price_id(id: &str) -> bool {
    id.strip_prefix("price_").is_some_and(|hex| {
        hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// The Stripe Price for `tier` on `account` (`None` = the platform account).
///
/// Returns the stored price when there is a real one. Otherwise, with a Stripe
/// client, creates a monthly recurring Price on that account and stores it in
/// `mm_tier_prices`. A synthetic stored id is replaced as soon as a real
/// client exists. With no client at all (mock provider) the synthetic id comes
/// back.
///
/// A failed create is a refusal in direct mode (`account` is the creator's own
/// account and a synthetic id would never work there); in destination mode it
/// logs a WARN and keeps the synthetic id, as before direct charges.
pub async fn ensure_tier_price(
    state: &AppState,
    tier: &SubscriptionTier,
    account: Option<&str>,
) -> Result<String, MMError> {
    ensure_tier_price_for(
        state,
        tier.id,
        &tier.name,
        tier.price_cents,
        &tier.currency,
        account,
    )
    .await
}

/// [`ensure_tier_price`] for callers that hold the tier's columns, not a
/// `SubscriptionTier`.
pub async fn ensure_tier_price_for(
    state: &AppState,
    tier_id: uuid::Uuid,
    name: &str,
    price_cents: i64,
    currency: &str,
    account: Option<&str>,
) -> Result<String, MMError> {
    let Some(pool) = state.pg_pool.as_ref() else {
        return Ok(synthetic_price_id(tier_id));
    };
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT stripe_price_id FROM mm_tier_prices
          WHERE tier_id = $1 AND COALESCE(stripe_account_id, '') = COALESCE($2, '')",
    )
    .bind(tier_id)
    .bind(account)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if let Some(id) = stored.as_deref()
        && !is_synthetic_price_id(id)
    {
        return Ok(id.to_string());
    }
    let Some(client) = stripe_client_for(state, account) else {
        return Ok(stored.unwrap_or_else(|| synthetic_price_id(tier_id)));
    };

    let mut create = stripe::CreatePrice::new(currency.parse().unwrap_or(stripe::Currency::USD));
    create.unit_amount = Some(price_cents);
    create.recurring = Some(stripe::CreatePriceRecurring {
        interval: stripe::CreatePriceRecurringInterval::Month,
        ..Default::default()
    });
    create.product_data = Some(stripe::CreatePriceProductData {
        name: name.to_string(),
        ..Default::default()
    });
    // The key is fixed by what the price is, so two first checkouts racing
    // past the stored-row lookup get the same Price from Stripe, not two.
    let key = format!(
        "mm-tier-price-{tier_id}-{}-{price_cents}-{currency}-month",
        account.unwrap_or("platform")
    );
    let client = client.with_strategy(stripe::RequestStrategy::Idempotent(key));
    let price_id = match stripe::Price::create(&client, create).await {
        Ok(price) => {
            tracing::info!(
                tier_id = %tier_id,
                stripe_price_id = %price.id,
                "Created real Stripe Price for tier"
            );
            price.id.to_string()
        }
        Err(e) if account.is_some() => {
            tracing::warn!(tier_id = %tier_id, error = %e, "Failed to create the tier price on the creator's account");
            return Err(MMError::api(
                ErrorCode::PaymentFailed,
                "Could not create the tier price on your Stripe account",
            ));
        }
        Err(e) => {
            tracing::warn!(
                tier_id = %tier_id,
                error = %e,
                "Failed to create Stripe Price, using synthetic ID"
            );
            stored.unwrap_or_else(|| synthetic_price_id(tier_id))
        }
    };

    sqlx::query(
        "INSERT INTO mm_tier_prices (tier_id, stripe_account_id, stripe_price_id)
         VALUES ($1, $2, $3)
         ON CONFLICT (tier_id, (COALESCE(stripe_account_id, '')))
         DO UPDATE SET stripe_price_id = EXCLUDED.stripe_price_id",
    )
    .bind(tier_id)
    .bind(account)
    .bind(&price_id)
    .execute(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if account.is_none() {
        // The platform price is still mirrored in the tier's own column, which
        // the tier API responses and the sandbox checkout read. The
        // subscription sync, change tier and the reconcile read
        // `mm_tier_prices`.
        sqlx::query("UPDATE mm_subscription_tiers SET stripe_price_id = $1 WHERE id = $2")
            .bind(&price_id)
            .bind(tier_id)
            .execute(pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
    }
    Ok(price_id)
}

/// The slice of `GET /v1/tax/settings` that decides whether a creator's
/// subscriptions can be taxed.
#[derive(serde::Deserialize)]
struct TaxSettings {
    status: Option<String>,
    defaults: Option<TaxSettingsDefaults>,
}

#[derive(serde::Deserialize)]
struct TaxSettingsDefaults {
    tax_behavior: Option<String>,
}

/// Whether Stripe Tax is ready on the creator's account: settings `active`
/// and a default `tax_behavior` of `inclusive` or `exclusive` (a creator who
/// never chose one reads `inferred_by_currency` or nothing). Any error reads
/// as false, with a WARN: no tax is better than a refused checkout.
pub async fn creator_tax_active(state: &AppState, account: &str) -> bool {
    let Some(client) = stripe_client_for(state, Some(account)) else {
        return false;
    };
    match client.get::<TaxSettings>("/tax/settings").await {
        Ok(settings) => {
            settings.status.as_deref() == Some("active")
                && settings
                    .defaults
                    .and_then(|d| d.tax_behavior)
                    .is_some_and(|b| b == "inclusive" || b == "exclusive")
        }
        Err(e) => {
            tracing::warn!(account, error = %e, "Could not read the creator's Stripe tax settings");
            false
        }
    }
}
