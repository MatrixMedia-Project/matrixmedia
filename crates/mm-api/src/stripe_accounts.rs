//! A creator's Stripe account and charge mode.
//!
//! In direct mode every Stripe object for a creator's sale lives on the
//! creator's own connected account, and each call carries that account in the
//! `Stripe-Account` header. A creator keeps the mode they onboarded with, so
//! the mode is read from their profile; the server-wide setting only decides
//! the mode of a *new* connection.

use mm_core::error::MMError;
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
