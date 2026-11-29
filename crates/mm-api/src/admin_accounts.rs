//! Admin API for streamers' prepaid accounts (media path module 2): list the accounts, read
//! one with its newest ledger entries, put money in or correct it, and set the two
//! per-streamer controls (the keep-active flag and the streamer's own minus allowance).
//!
//! All four handlers begin with `auth.require_admin()`: the demo role sees no account at all.
//!
//! This is money. The ledger is append-only and its invariants live in the schema
//! (`mm_db::wallet_db`); this module never updates or deletes a ledger row and never writes
//! a balance. A correction is a new entry. Every entry carries who made it and why, is keyed
//! `admin:{request_id}` so the same request twice is one entry, and writes one audit row.
//!
//! The figures shown are the ones the credit rules use (`PgCreditSource` and
//! `mm_core::fleet::credit`), whether or not billing is enabled: this page is how an
//! operator sees balances before switching billing on.

use std::collections::HashMap;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use mm_core::config_handle::ConfigHandle;
use mm_core::fleet::credit::{Account, CreditSettings, floor_minor, may_start_stream, standing};
use mm_db::wallet_db::{
    ChargeOutcome, LedgerEntry, OperatorEntry, PgWalletDb, Wallet, WalletError, lock_account,
    open_account, update_keep_active, update_minus_allowance,
};
use mm_fleet::credit_source::{AccountQuote, CreditSource, PgCreditSource};
use mm_fleet::providers_db as pdb;
use mm_matrix::client::HomeserverClient;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::credit_gate::{minutes_left, rules_in_force, standing_name};
use crate::error::ApiError;
use crate::middleware::AdminAuth;

/// The most accounts the list returns.
const LIST_LIMIT: i64 = 500;
/// The most ledger entries the detail returns.
const DETAIL_ENTRIES: i64 = 50;
/// The largest amount one operator entry may move, either way.
const MAX_ENTRY_MINOR: i64 = 100_000_000;
/// The largest minus allowance an operator may give one streamer.
const MAX_ALLOWANCE_MINOR: i64 = 1_000_000_000;

#[derive(Clone)]
struct AccountsState {
    pool: PgPool,
    config: ConfigHandle,
    hs: Option<HomeserverClient>,
}

pub fn routes(pool: PgPool, config: ConfigHandle, hs: Option<HomeserverClient>) -> Router {
    Router::new()
        .route("/streamer-accounts", get(list_accounts))
        .route(
            "/streamer-accounts/{user_id}",
            get(get_account).patch(patch_account),
        )
        .route("/streamer-accounts/{user_id}/entries", post(post_entry))
        .with_state(AccountsState { pool, config, hs })
}

// ---- errors ---------------------------------------------------------------------------

pub enum AccountsApiError {
    BadRequest(String),
    NotFound(&'static str),
    Conflict { code: &'static str, message: String },
    Admin(ApiError),
    Db(String),
}

impl From<sqlx::Error> for AccountsApiError {
    fn from(e: sqlx::Error) -> Self {
        AccountsApiError::Db(e.to_string())
    }
}

impl From<ApiError> for AccountsApiError {
    fn from(e: ApiError) -> Self {
        AccountsApiError::Admin(e)
    }
}

impl From<WalletError> for AccountsApiError {
    fn from(e: WalletError) -> Self {
        match e {
            WalletError::InsufficientFunds { .. } => AccountsApiError::Conflict {
                code: "MM_INSUFFICIENT_BALANCE",
                message: "the adjustment would take the ledger below zero".into(),
            },
            WalletError::CurrencyMismatch {
                wallet, attempted, ..
            } => AccountsApiError::Conflict {
                code: "MM_CURRENCY_MISMATCH",
                message: format!(
                    "the account is held in {wallet}, not in the server's currency {attempted}"
                ),
            },
            WalletError::NoWallet { .. } => AccountsApiError::NotFound(NO_ACCOUNT),
            WalletError::Db(m) => AccountsApiError::Db(m),
        }
    }
}

const NO_ACCOUNT: &str = "no account for this user";
const NO_ACCOUNT_FOR_A_DEBIT: &str =
    "no account for this user; a first entry must be a deposit or a positive adjustment";

impl IntoResponse for AccountsApiError {
    fn into_response(self) -> Response {
        match self {
            AccountsApiError::BadRequest(m) => (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "MM_INVALID_REQUEST", "message": m})),
            )
                .into_response(),
            AccountsApiError::NotFound(m) => (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "MM_NOT_FOUND", "message": m})),
            )
                .into_response(),
            AccountsApiError::Conflict { code, message } => (
                StatusCode::CONFLICT,
                Json(json!({"error": code, "message": message})),
            )
                .into_response(),
            AccountsApiError::Admin(e) => e.into_response(),
            AccountsApiError::Db(e) => {
                tracing::error!(error = %e, "streamer accounts db error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "MM_INTERNAL", "message": "database error"})),
                )
                    .into_response()
            }
        }
    }
}

type R<T> = Result<T, AccountsApiError>;

fn bad(message: impl Into<String>) -> AccountsApiError {
    AccountsApiError::BadRequest(message.into())
}

fn body<T>(b: Result<Json<T>, JsonRejection>, shape: &str) -> R<T> {
    b.map(|Json(v)| v)
        .map_err(|_| AccountsApiError::BadRequest(format!("the body must be {shape}")))
}

/// A Matrix user id, checked before it reaches any query or log line.
fn check_user_id(user_id: &str) -> R<()> {
    let ok = user_id.starts_with('@')
        && user_id.contains(':')
        && user_id.len() <= 255
        && !user_id.chars().any(|c| c.is_control() || c.is_whitespace());
    if ok {
        Ok(())
    } else {
        Err(bad(
            "user_id must be a Matrix user id such as @name:example.org",
        ))
    }
}

// ---- views ----------------------------------------------------------------------------

#[derive(Serialize)]
pub struct AccountView {
    pub user_id: String,
    pub currency: String,
    /// The position: the ledger less what is owed and what is accruing.
    pub balance_minor: i64,
    pub ledger_minor: i64,
    pub unbilled_minor: i64,
    pub accruing_minor: i64,
    pub burn_minor_per_hour: i64,
    pub minutes_left: Option<u32>,
    pub keep_active: bool,
    pub minus_allowance_minor: Option<i64>,
    /// How far below zero the account may go; `None` = no limit.
    pub effective_allowance_minor: Option<i64>,
    /// `served`, `in_allowance`, `allowance_ended`, or `unknown` when the account could not
    /// be priced.
    pub standing: String,
    pub can_go_live: bool,
    /// Whether the credit rules are in force (billing on, ladder mode not `observe`).
    /// When false, `standing` and `can_go_live` say what the rules would decide; the
    /// go-live gate lets every stream start.
    pub enforced: bool,
    pub live_streams: i64,
    pub updated_at: String,
}

#[derive(Serialize)]
pub struct EntryView {
    pub id: i64,
    pub kind: String,
    pub amount_minor: i64,
    pub note: Option<String>,
    pub actor: Option<String>,
    pub broadcast_id: Option<String>,
    pub created_at: String,
}

impl From<LedgerEntry> for EntryView {
    fn from(e: LedgerEntry) -> Self {
        EntryView {
            id: e.id,
            kind: e.kind,
            amount_minor: e.amount_minor,
            note: e.note,
            actor: e.actor,
            broadcast_id: e.broadcast_id,
            created_at: e.created_at.to_rfc3339(),
        }
    }
}

#[derive(Serialize)]
pub struct AccountDetail {
    pub account: AccountView,
    /// The newest 50, newest first.
    pub entries: Vec<EntryView>,
}

/// One account's view from its wallet row and its quote. A quote that failed (or found no
/// account) shows the ledger figure as the balance, zeros for the derived amounts and
/// `standing: "unknown"`; it never blocks a go-live, as the go-live gate never blocks on
/// our own failure.
fn account_view(
    w: &Wallet,
    quote: Option<&AccountQuote>,
    settings: &CreditSettings,
    enforced: bool,
    live_streams: i64,
) -> AccountView {
    let base = |account: &Account| AccountView {
        user_id: w.user_id.clone(),
        currency: w.currency.clone(),
        balance_minor: account.position_minor,
        ledger_minor: w.balance_minor,
        unbilled_minor: 0,
        accruing_minor: 0,
        burn_minor_per_hour: 0,
        minutes_left: None,
        keep_active: w.keep_active,
        minus_allowance_minor: w.minus_allowance_minor,
        effective_allowance_minor: floor_minor(account, settings),
        standing: "unknown".into(),
        can_go_live: true,
        enforced,
        live_streams,
        updated_at: w.updated_at.to_rfc3339(),
    };
    match quote {
        Some(q) => {
            let a = &q.account;
            AccountView {
                unbilled_minor: q.owed_minor,
                accruing_minor: q.accruing_minor,
                burn_minor_per_hour: q.burn_minor_per_hour,
                minutes_left: minutes_left(a, settings, q.burn_minor_per_hour),
                standing: standing_name(standing(a, settings)).into(),
                can_go_live: may_start_stream(a, settings),
                ..base(a)
            }
        }
        None => base(&Account {
            position_minor: w.balance_minor,
            keep_active: w.keep_active,
            allowance_minor: w.minus_allowance_minor,
        }),
    }
}

/// The quote for one account; a failure is logged once at warn level and read as none.
async fn quote_of(source: &PgCreditSource, user_id: &str) -> Option<AccountQuote> {
    match source.quote(user_id, Utc::now()).await {
        Ok(q) => q,
        Err(e) => {
            tracing::warn!(
                user_id = %user_id,
                error = %e,
                "streamer accounts: the account could not be priced; shown as unknown"
            );
            None
        }
    }
}

/// Active streams per host, for the given hosts only.
async fn live_streams(pool: &PgPool, user_ids: &[String]) -> sqlx::Result<HashMap<String, i64>> {
    if user_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT host_user_id, count(*) FROM mm_streams
          WHERE status = 'active' AND host_user_id = ANY($1)
          GROUP BY host_user_id",
    )
    .bind(user_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// The current view of one account; `None` when it has no account.
async fn current_view(st: &AccountsState, user_id: &str) -> R<Option<AccountView>> {
    let Some(w) = PgWalletDb::new(st.pool.clone()).get(user_id).await? else {
        return Ok(None);
    };
    let cfg = st.config.load();
    let source = PgCreditSource::new(st.pool.clone(), cfg.fleet.wallet_currency.clone());
    let quote = quote_of(&source, user_id).await;
    let live = live_streams(&st.pool, std::slice::from_ref(&w.user_id))
        .await?
        .get(&w.user_id)
        .copied()
        .unwrap_or(0);
    Ok(Some(account_view(
        &w,
        quote.as_ref(),
        &cfg.fleet.credit_settings(),
        rules_in_force(cfg.fleet.billing_enabled, cfg.fleet.ladder_mode),
        live,
    )))
}

/// The view answered after an applied entry, which never turns into an error: the money
/// is recorded, and a 500 would read as a failed entry. A part that cannot be read is
/// logged, and the answer is the same fallback a failed quote gets (the ledger figure,
/// zeros, `standing: "unknown"`). If even the wallet row cannot be read, every amount is
/// 0 and the standing `"unknown"`: the status says the entry is recorded, the standing
/// says these figures are not known.
async fn view_after_entry(st: &AccountsState, user_id: &str) -> AccountView {
    let cfg = st.config.load();
    let settings = cfg.fleet.credit_settings();
    let enforced = rules_in_force(cfg.fleet.billing_enabled, cfg.fleet.ladder_mode);
    let w = match PgWalletDb::new(st.pool.clone()).get(user_id).await {
        Ok(Some(w)) => w,
        other => {
            let error = match other {
                Err(e) => e.to_string(),
                _ => "no account row".to_string(),
            };
            tracing::warn!(
                user_id = %user_id,
                error = %error,
                "streamer accounts: the entry is recorded, but the account could not be read for the answer"
            );
            let unread = Wallet {
                user_id: user_id.to_string(),
                currency: cfg.fleet.wallet_currency.clone(),
                balance_minor: 0,
                credit_limit_minor: 0,
                updated_at: Utc::now(),
                keep_active: false,
                minus_allowance_minor: None,
            };
            return account_view(&unread, None, &settings, enforced, 0);
        }
    };
    let source = PgCreditSource::new(st.pool.clone(), cfg.fleet.wallet_currency.clone());
    let quote = quote_of(&source, user_id).await;
    match live_streams(&st.pool, std::slice::from_ref(&w.user_id)).await {
        Ok(live) => {
            let n = live.get(&w.user_id).copied().unwrap_or(0);
            account_view(&w, quote.as_ref(), &settings, enforced, n)
        }
        Err(e) => {
            tracing::warn!(
                user_id = %user_id,
                error = %e,
                "streamer accounts: the entry is recorded, but its live streams could not be counted"
            );
            account_view(&w, None, &settings, enforced, 0)
        }
    }
}

/// The view of an account that must exist (it was just written to).
async fn existing_view(st: &AccountsState, user_id: &str) -> R<AccountView> {
    current_view(st, user_id)
        .await?
        .ok_or_else(|| AccountsApiError::Db(format!("the account for {user_id} vanished")))
}

// ---- reads ----------------------------------------------------------------------------

async fn list_accounts(
    auth: AdminAuth,
    State(st): State<AccountsState>,
) -> R<Json<Vec<AccountView>>> {
    auth.require_admin()?;
    let wallets = PgWalletDb::new(st.pool.clone()).list(LIST_LIMIT).await?;
    let cfg = st.config.load();
    let settings = cfg.fleet.credit_settings();
    let enforced = rules_in_force(cfg.fleet.billing_enabled, cfg.fleet.ladder_mode);
    let source = PgCreditSource::new(st.pool.clone(), cfg.fleet.wallet_currency.clone());
    let ids: Vec<String> = wallets.iter().map(|w| w.user_id.clone()).collect();
    let live = live_streams(&st.pool, &ids).await?;
    let mut views = Vec::with_capacity(wallets.len());
    for w in &wallets {
        let quote = quote_of(&source, &w.user_id).await;
        let n = live.get(&w.user_id).copied().unwrap_or(0);
        views.push(account_view(w, quote.as_ref(), &settings, enforced, n));
    }
    Ok(Json(views))
}

async fn get_account(
    auth: AdminAuth,
    State(st): State<AccountsState>,
    Path(user_id): Path<String>,
) -> R<Json<AccountDetail>> {
    auth.require_admin()?;
    check_user_id(&user_id)?;
    let account = current_view(&st, &user_id)
        .await?
        .ok_or(AccountsApiError::NotFound(NO_ACCOUNT))?;
    let entries = PgWalletDb::new(st.pool.clone())
        .entries(&user_id, DETAIL_ENTRIES)
        .await?
        .into_iter()
        .map(EntryView::from)
        .collect();
    Ok(Json(AccountDetail { account, entries }))
}

// ---- entries --------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct EntryBody {
    pub kind: String,
    pub amount_minor: i64,
    pub note: String,
    pub request_id: Uuid,
}

/// A stored ledger row under this request's key: the same entry (a replay) or not.
fn same_entry(
    stored_user: &str,
    stored: &LedgerEntry,
    user_id: &str,
    kind: &str,
    amount: i64,
) -> bool {
    stored_user == user_id && stored.kind == kind && stored.amount_minor == amount
}

const REQUEST_ID_REUSED: &str = "this request id was already used for a different entry";

fn request_id_reused() -> AccountsApiError {
    AccountsApiError::Conflict {
        code: "MM_REQUEST_ID_REUSED",
        message: REQUEST_ID_REUSED.into(),
    }
}

/// The audit action for an entry kind.
fn audit_action(kind: OperatorEntry) -> &'static str {
    match kind {
        OperatorEntry::Deposit => "account.deposit",
        OperatorEntry::Adjustment => "account.adjustment",
    }
}

/// One entry's audit row, written only if none exists yet for its request id.
///
/// The first attempt writes it after the money is recorded; if that insert failed, the
/// operator's retry (a replay) writes it here, and a normal replay finds it and writes
/// nothing. A transaction-scoped advisory lock on the request id serialises the check and
/// the insert, so a first attempt and a concurrent retry still make exactly one row.
#[allow(clippy::too_many_arguments)]
async fn audit_entry_once(
    pool: &PgPool,
    actor: &str,
    action: &str,
    user_id: &str,
    amount: i64,
    note: &str,
    request_id: Uuid,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("mm-admin-entry:{request_id}"))
        .execute(&mut *tx)
        .await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mm_fleet_ops_audit
                        WHERE action = $1 AND target = $2 AND detail->>'request_id' = $3)",
    )
    .bind(action)
    .bind(user_id)
    .bind(request_id.to_string())
    .fetch_one(&mut *tx)
    .await?;
    if !exists {
        pdb::append_audit(
            &mut *tx,
            &pdb::AuditEntry {
                actor,
                action,
                target: user_id,
                reason: None,
                detail: json!({
                    "amount_minor": amount,
                    "note": note,
                    "request_id": request_id,
                }),
            },
        )
        .await?;
    }
    tx.commit().await
}

/// The answer to a request whose key is already in the ledger: 201 with the current view
/// when it is the same entry, 409 when the id was used for a different one. The only
/// write is the entry's audit row, and only when it is missing (see [`audit_entry_once`]):
/// recorded as the stored entry's actor and note, which are what the ledger holds.
async fn answer_replay(
    st: &AccountsState,
    stored: Option<(String, LedgerEntry)>,
    user_id: &str,
    kind: OperatorEntry,
    amount: i64,
    request_id: Uuid,
) -> R<(StatusCode, Json<AccountView>)> {
    let Some((stored_user, entry)) = stored else {
        return Err(AccountsApiError::Db(
            "the ledger reported a replay but holds no row for its key".into(),
        ));
    };
    let kind_word = match kind {
        OperatorEntry::Deposit => "deposit",
        OperatorEntry::Adjustment => "adjustment",
    };
    if !same_entry(&stored_user, &entry, user_id, kind_word, amount) {
        return Err(request_id_reused());
    }
    audit_entry_once(
        &st.pool,
        entry.actor.as_deref().unwrap_or("unknown"),
        audit_action(kind),
        user_id,
        amount,
        entry.note.as_deref().unwrap_or(""),
        request_id,
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(view_after_entry(st, user_id).await),
    ))
}

/// `POST /streamer-accounts/{user_id}/entries`.
///
/// The contract the dashboard relies on: a retry of the same submission MUST reuse its
/// `request_id`. The id is the entry's idempotency key (`admin:{request_id}`), so the same
/// id again is the same entry (201, nothing moved twice; a missing audit row is written),
/// the same id for a different entry is 409, and a NEW id is a new entry. A 201 means the
/// money is recorded, even when the figures in the answer could not all be read.
async fn post_entry(
    auth: AdminAuth,
    State(st): State<AccountsState>,
    Path(user_id): Path<String>,
    b: Result<Json<EntryBody>, JsonRejection>,
) -> R<(StatusCode, Json<AccountView>)> {
    auth.require_admin()?;
    check_user_id(&user_id)?;
    let b = body(
        b,
        "{kind: \"deposit\" | \"adjustment\", amount_minor, note, request_id}",
    )?;

    // Everything is checked here, before any database call.
    let kind = match b.kind.as_str() {
        "deposit" => OperatorEntry::Deposit,
        "adjustment" => OperatorEntry::Adjustment,
        _ => return Err(bad("kind must be \"deposit\" or \"adjustment\"")),
    };
    let amount = b.amount_minor;
    match kind {
        OperatorEntry::Deposit if amount <= 0 => {
            return Err(bad("a deposit must be above 0"));
        }
        OperatorEntry::Adjustment if amount == 0 => {
            return Err(bad("an adjustment must not be 0"));
        }
        _ => {}
    }
    if amount.unsigned_abs() > MAX_ENTRY_MINOR as u64 {
        return Err(bad(format!(
            "the amount must be at most {MAX_ENTRY_MINOR} either way"
        )));
    }
    let note = b.note.trim();
    if !(3..=500).contains(&note.chars().count()) {
        return Err(bad("a note saying why is required (3 to 500 characters)"));
    }
    if note
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(bad("the note contains characters that cannot be stored"));
    }

    let wallet = PgWalletDb::new(st.pool.clone());
    let key = format!("admin:{}", b.request_id);

    // A key already in the ledger: a replay, or an id reused for something else. Answered
    // before anything is written, so a reused id cannot open an account for another user.
    if let Some(stored) = wallet.entry_by_key(&key).await? {
        return answer_replay(&st, Some(stored), &user_id, kind, amount, b.request_id).await;
    }

    // The wallet layer opens the account before it writes the entry, and an account is what
    // makes a streamer's usage billable: a debit that would be refused must not leave one.
    if amount < 0 && wallet.get(&user_id).await?.is_none() {
        return Err(AccountsApiError::NotFound(NO_ACCOUNT_FOR_A_DEBIT));
    }

    let currency = st.config.load().fleet.wallet_currency.clone();
    let actor = auth.actor();
    let outcome = wallet
        .operator_entry(&user_id, &currency, kind, amount, &key, &actor, note)
        .await?;
    if outcome == ChargeOutcome::AlreadyApplied {
        // The same key landed between the check above and the write (a concurrent retry).
        let stored = wallet.entry_by_key(&key).await?;
        return answer_replay(&st, stored, &user_id, kind, amount, b.request_id).await;
    }

    // The money is recorded. The ledger row itself carries who, why, how much and the key;
    // the audit row is the operator log's copy of it.
    audit_entry_once(
        &st.pool,
        &actor,
        audit_action(kind),
        &user_id,
        amount,
        note,
        b.request_id,
    )
    .await
    .map_err(|e| {
        // The entry stands; the operator's retry is a replay, which writes the missing
        // audit row. Until then, say which ledger row has no audit copy.
        tracing::error!(
            user_id = %user_id,
            request_id = %b.request_id,
            error = %e,
            "streamer accounts: the entry is recorded but its audit row was not written"
        );
        AccountsApiError::from(e)
    })?;

    if let Some(hs) = &st.hs
        && let Err(e) = crate::account_notices::ensure_account_room(&st.pool, hs, &user_id).await
    {
        tracing::warn!(
            user_id = %user_id,
            error = %e,
            "streamer accounts: the entry is recorded, but the account room could not be made"
        );
    }

    Ok((
        StatusCode::CREATED,
        Json(view_after_entry(&st, &user_id).await),
    ))
}

// ---- patch ----------------------------------------------------------------------------

/// Absent = keep; `null` = clear; a number = set.
fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountPatch {
    pub keep_active: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub minus_allowance_minor: Option<Option<i64>>,
}

/// What a patch changes on an account as it stands now: a field equal to its current
/// value is not a change. A new account has the flag off and no allowance of its own.
struct PatchPlan {
    flag_now: bool,
    allowance_now: Option<i64>,
    flag_to: Option<bool>,
    allowance_to: Option<Option<i64>>,
}

impl PatchPlan {
    fn of(p: &AccountPatch, current: Option<&Wallet>) -> Self {
        let (flag_now, allowance_now) = current
            .map(|w| (w.keep_active, w.minus_allowance_minor))
            .unwrap_or((false, None));
        PatchPlan {
            flag_now,
            allowance_now,
            flag_to: p.keep_active.filter(|v| *v != flag_now),
            allowance_to: p.minus_allowance_minor.filter(|v| *v != allowance_now),
        }
    }

    fn is_empty(&self) -> bool {
        self.flag_to.is_none() && self.allowance_to.is_none()
    }
}

async fn patch_account(
    auth: AdminAuth,
    State(st): State<AccountsState>,
    Path(user_id): Path<String>,
    b: Result<Json<AccountPatch>, JsonRejection>,
) -> R<Json<AccountView>> {
    auth.require_admin()?;
    check_user_id(&user_id)?;
    let p = body(b, "{keep_active?, minus_allowance_minor?: number | null}")?;
    if let Some(Some(v)) = p.minus_allowance_minor
        && !(0..=MAX_ALLOWANCE_MINOR).contains(&v)
    {
        return Err(bad(format!(
            "minus_allowance_minor must be between 0 and {MAX_ALLOWANCE_MINOR}, or null"
        )));
    }

    // One transaction: the account (if this opens it), each change and each change's audit
    // row commit together or not at all. The row lock makes two operators patching the same
    // account take turns, so each audit row's "from" is the value that was really there.
    let mut tx = st.pool.begin().await?;
    let mut current = lock_account(&mut *tx, &user_id).await?;
    let mut plan = PatchPlan::of(&p, current.as_ref());
    if plan.is_empty() {
        // Nothing changes, so nothing is written: not even an account for a new user.
        tx.rollback().await?;
        return match current {
            Some(_) => Ok(Json(existing_view(&st, &user_id).await?)),
            None => Err(AccountsApiError::NotFound(NO_ACCOUNT)),
        };
    }
    if current.is_none() {
        let currency = st.config.load().fleet.wallet_currency.clone();
        open_account(&mut *tx, &user_id, &currency).await?;
        // Ours, or one a concurrent request opened first: plan against what is there.
        current = lock_account(&mut *tx, &user_id).await?;
        if current.is_none() {
            return Err(AccountsApiError::Db(format!(
                "the account for {user_id} was opened but cannot be read"
            )));
        }
        plan = PatchPlan::of(&p, current.as_ref());
    }

    let actor = auth.actor();
    if let Some(to) = plan.flag_to {
        if !update_keep_active(&mut *tx, &user_id, to).await? {
            return Err(AccountsApiError::NotFound(NO_ACCOUNT));
        }
        pdb::append_audit(
            &mut *tx,
            &pdb::AuditEntry {
                actor: &actor,
                action: "account.keep_active",
                target: &user_id,
                reason: None,
                detail: json!({ "from": plan.flag_now, "to": to }),
            },
        )
        .await?;
    }
    if let Some(to) = plan.allowance_to {
        if !update_minus_allowance(&mut *tx, &user_id, to).await? {
            return Err(AccountsApiError::NotFound(NO_ACCOUNT));
        }
        pdb::append_audit(
            &mut *tx,
            &pdb::AuditEntry {
                actor: &actor,
                action: "account.allowance",
                target: &user_id,
                reason: None,
                detail: json!({ "from": plan.allowance_now, "to": to }),
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(Json(existing_view(&st, &user_id).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> CreditSettings {
        CreditSettings {
            notify_before_minutes: 15,
            notify_at_minor: vec![],
            minus_allowance_minor: 0,
            keep_active_threshold_minor: None,
        }
    }

    fn wallet(balance_minor: i64) -> Wallet {
        Wallet {
            user_id: "@alice:example.org".into(),
            currency: "eur".into(),
            balance_minor,
            credit_limit_minor: 0,
            updated_at: Utc::now(),
            keep_active: false,
            minus_allowance_minor: None,
        }
    }

    #[test]
    fn the_ledger_figure_is_the_wallet_rows_balance() {
        // A quote read a moment apart from the wallet row: the view's ledger figure is the
        // row's, the position is the quote's.
        let quote = AccountQuote {
            account: Account {
                position_minor: 700,
                keep_active: false,
                allowance_minor: None,
            },
            currency: "eur".into(),
            ledger_minor: 1100,
            owed_minor: 300,
            accruing_minor: 0,
            burn_minor_per_hour: 0,
            relay_hour_price_minor: None,
        };
        let v = account_view(&wallet(1000), Some(&quote), &settings(), false, 0);
        assert_eq!(v.ledger_minor, 1000);
        assert_eq!(v.balance_minor, 700);
        assert_eq!(v.unbilled_minor, 300);
        assert_eq!(v.standing, "served");
    }
}
