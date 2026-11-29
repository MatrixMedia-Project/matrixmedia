//! The prepaid broadcaster wallet (WS-D, design §17).
//!
//! V035 pushes every money invariant it can into the schema — the balance is
//! maintained by a trigger, the overdraft limit is a CHECK, the ledger is
//! append-only, and idempotency is a UNIQUE constraint. **This module deliberately
//! does not re-implement any of them.** It reports what the database refused and
//! why, in terms a caller can act on, because the alternative is two copies of one
//! rule that can disagree.
//!
//! What it does add is the distinction the schema cannot express: a **replayed**
//! charge is a *success*, not a failure. A biller that treats its own retry as an
//! error either stops retrying — losing revenue — or charges twice.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use mm_core::error::MMError;

/// Why a money movement was refused. The variants exist because the caller does
/// something different for each, which is the only reason to distinguish errors.
#[derive(Debug, thiserror::Error)]
pub enum WalletError {
    /// The charge would take the balance past the credit limit. **Not an error in
    /// the system** — it is the answer to "can this broadcast afford to continue",
    /// and the demotion ladder is what acts on it.
    #[error("insufficient funds: charging {requested_minor} would breach the credit limit for {user_id}")]
    InsufficientFunds {
        user_id: String,
        requested_minor: i64,
    },

    #[error("no wallet for {user_id}")]
    NoWallet { user_id: String },

    /// A charge in a currency the wallet does not hold. Always a bug — the rate card
    /// and the wallet must agree before a charge is attempted, never after.
    #[error("currency mismatch: {attempted} charged against a {wallet} wallet for {user_id}")]
    CurrencyMismatch {
        user_id: String,
        wallet: String,
        attempted: String,
    },

    #[error("database error: {0}")]
    Db(String),
}

impl From<WalletError> for MMError {
    fn from(e: WalletError) -> Self {
        MMError::Database(e.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wallet {
    pub user_id: String,
    pub currency: String,
    pub balance_minor: i64,
    pub credit_limit_minor: i64,
    pub updated_at: DateTime<Utc>,
    /// An operator flag on the account (V067). Off until an operator sets it.
    pub keep_active: bool,
    /// How far below zero this account may run (V067). `None` = the server-wide
    /// setting applies.
    pub minus_allowance_minor: Option<i64>,
}

impl Wallet {
    /// How much can still be spent before the credit limit stops us.
    ///
    /// This, not `balance_minor`, is what the planner's gate and the demotion ladder
    /// should compare against: a wallet at zero with a credit limit can still pay,
    /// and a wallet in credit whose limit is already breached cannot.
    pub fn spendable_minor(&self) -> i64 {
        self.balance_minor + self.credit_limit_minor
    }
}

/// The two ledger entries an operator makes by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorEntry {
    /// Money paid in: always positive.
    Deposit,
    /// A correction either way: never zero.
    Adjustment,
}

/// One ledger row, as an operator reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerEntry {
    pub id: i64,
    pub kind: String,
    /// Signed: deposits, refunds and upward adjustments add; charges subtract.
    pub amount_minor: i64,
    pub note: Option<String>,
    /// Who made a deposit or an adjustment (V067). `None` for charges, refunds
    /// and rows written before V067.
    pub actor: Option<String>,
    pub broadcast_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// The columns `get` and `list` read, in the order of [`WalletRow`].
const WALLET_COLUMNS: &str = "user_id, currency, balance_minor, credit_limit_minor, updated_at, \
                              keep_active, minus_allowance_minor";

type WalletRow = (String, String, i64, i64, DateTime<Utc>, bool, Option<i64>);

fn wallet_from_row(
    (
        user_id,
        currency,
        balance_minor,
        credit_limit_minor,
        updated_at,
        keep_active,
        minus_allowance_minor,
    ): WalletRow,
) -> Wallet {
    Wallet {
        user_id,
        currency,
        balance_minor,
        credit_limit_minor,
        updated_at,
        keep_active,
        minus_allowance_minor,
    }
}

/// What a charge did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargeOutcome {
    /// The ledger gained a row and the balance moved.
    Applied,
    /// This idempotency key had already been charged. **A success**: the money moved
    /// exactly once, which is what the caller asked for.
    AlreadyApplied,
}

#[derive(Clone)]
pub struct PgWalletDb {
    pool: PgPool,
}

impl PgWalletDb {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn create_wallet(
        &self,
        user_id: &str,
        currency: &str,
        credit_limit_minor: i64,
    ) -> Result<(), WalletError> {
        insert_wallet(&self.pool, user_id, currency, credit_limit_minor)
            .await
            .map_err(|e| WalletError::Db(e.to_string()))
    }

    pub async fn get(&self, user_id: &str) -> Result<Option<Wallet>, WalletError> {
        let row: Option<WalletRow> = sqlx::query_as(&format!(
            "SELECT {WALLET_COLUMNS} FROM mm_broadcaster_wallet WHERE user_id = $1"
        ))
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| WalletError::Db(e.to_string()))?;

        Ok(row.map(wallet_from_row))
    }

    /// Up to `limit` accounts, ordered by user id.
    pub async fn list(&self, limit: i64) -> Result<Vec<Wallet>, WalletError> {
        let rows: Vec<WalletRow> = sqlx::query_as(&format!(
            "SELECT {WALLET_COLUMNS} FROM mm_broadcaster_wallet ORDER BY user_id LIMIT $1"
        ))
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WalletError::Db(e.to_string()))?;

        Ok(rows.into_iter().map(wallet_from_row).collect())
    }

    /// Up to `limit` of the account's ledger rows, newest first.
    pub async fn entries(
        &self,
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<LedgerEntry>, WalletError> {
        #[allow(clippy::type_complexity)]
        let rows: Vec<(
            i64,
            String,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
            DateTime<Utc>,
        )> = sqlx::query_as(
            "SELECT id, kind, amount_minor, note, actor, broadcast_id, created_at
               FROM mm_wallet_transactions
              WHERE user_id = $1
              ORDER BY created_at DESC, id DESC
              LIMIT $2",
        )
        .bind(user_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WalletError::Db(e.to_string()))?;

        Ok(rows
            .into_iter()
            .map(
                |(id, kind, amount_minor, note, actor, broadcast_id, created_at)| LedgerEntry {
                    id,
                    kind,
                    amount_minor,
                    note,
                    actor,
                    broadcast_id,
                    created_at,
                },
            )
            .collect())
    }

    /// The ledger row stored under `idempotency_key`, with the account it belongs
    /// to. The key is unique across all accounts, so this is how a caller tells its
    /// own replay from a key reused for a different entry.
    pub async fn entry_by_key(
        &self,
        idempotency_key: &str,
    ) -> Result<Option<(String, LedgerEntry)>, WalletError> {
        #[allow(clippy::type_complexity)]
        let row: Option<(
            String,
            i64,
            String,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
            DateTime<Utc>,
        )> = sqlx::query_as(
            "SELECT user_id, id, kind, amount_minor, note, actor, broadcast_id, created_at
               FROM mm_wallet_transactions
              WHERE idempotency_key = $1",
        )
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| WalletError::Db(e.to_string()))?;

        Ok(row.map(
            |(user_id, id, kind, amount_minor, note, actor, broadcast_id, created_at)| {
                (
                    user_id,
                    LedgerEntry {
                        id,
                        kind,
                        amount_minor,
                        note,
                        actor,
                        broadcast_id,
                        created_at,
                    },
                )
            },
        ))
    }

    /// Set the account's keep-active flag. `Ok(false)` = there is no account.
    pub async fn set_keep_active(&self, user_id: &str, on: bool) -> Result<bool, WalletError> {
        update_keep_active(&self.pool, user_id, on).await
    }

    /// Set the account's own minus allowance; `None` returns it to the
    /// server-wide setting. A negative value is refused by the schema.
    /// `Ok(false)` = there is no account.
    pub async fn set_minus_allowance(
        &self,
        user_id: &str,
        minor: Option<i64>,
    ) -> Result<bool, WalletError> {
        update_minus_allowance(&self.pool, user_id, minor).await
    }

    /// A deposit or adjustment made by an operator, recording who (`actor`) and
    /// why (`note`). Opens the account if there is none (credit limit 0).
    ///
    /// Opening the account and writing the entry are one transaction: a refused or
    /// failed entry leaves no account behind, since an account row is what makes a
    /// streamer's usage billable.
    ///
    /// A deposit that is not positive and an adjustment of zero are refused here,
    /// before the database is touched. Everything else is the schema's call: a
    /// downward adjustment past the credit limit comes back as
    /// `InsufficientFunds`, and a replayed key as `AlreadyApplied`.
    #[allow(clippy::too_many_arguments)]
    pub async fn operator_entry(
        &self,
        user_id: &str,
        currency: &str,
        kind: OperatorEntry,
        amount_minor: i64,
        idempotency_key: &str,
        actor: &str,
        note: &str,
    ) -> Result<ChargeOutcome, WalletError> {
        let kind = match kind {
            OperatorEntry::Deposit if amount_minor <= 0 => {
                return Err(WalletError::Db(format!(
                    "deposit amount must be positive, got {amount_minor}"
                )));
            }
            OperatorEntry::Adjustment if amount_minor == 0 => {
                return Err(WalletError::Db(
                    "adjustment amount must not be zero".to_string(),
                ));
            }
            OperatorEntry::Deposit => "deposit",
            OperatorEntry::Adjustment => "adjustment",
        };
        let row = MovementRow {
            user_id,
            currency,
            kind,
            signed_amount_minor: amount_minor,
            idempotency_key,
            broadcast_id: None,
            note: Some(note),
            actor: Some(actor),
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| WalletError::Db(e.to_string()))?;
        if let Err(e) = insert_wallet(&mut *tx, user_id, currency, 0).await {
            return Err(WalletError::Db(e.to_string()));
        }
        // Any refusal rolls the account back with the entry, before `classify`
        // reads on the pool.
        let res = match insert_movement(&mut *tx, &row).await {
            Ok(()) => tx.commit().await,
            Err(e) => {
                if let Err(rb) = tx.rollback().await {
                    tracing::warn!(error = %rb, "wallet: rolling back a refused entry failed");
                }
                Err(e)
            }
        };
        treat_replay_as_success(match res {
            Ok(()) => Ok(ChargeOutcome::Applied),
            Err(e) => Err(self.classify(e, user_id, currency, amount_minor).await),
        })
    }

    pub async fn deposit(
        &self,
        user_id: &str,
        currency: &str,
        amount_minor: i64,
        idempotency_key: &str,
    ) -> Result<ChargeOutcome, WalletError> {
        self.movement(
            user_id,
            currency,
            "deposit",
            amount_minor,
            idempotency_key,
            None,
            None,
            None,
        )
        .await
    }

    /// Charge `amount_minor` (a **positive** number) against the wallet.
    ///
    /// Positive, because a caller that has to remember to pass a negative number
    /// will eventually forget, and the schema's sign constraint would then refuse
    /// what looked like a valid charge. The sign is applied here, once.
    pub async fn charge(
        &self,
        user_id: &str,
        currency: &str,
        amount_minor: i64,
        idempotency_key: &str,
        broadcast_id: Option<&str>,
    ) -> Result<ChargeOutcome, WalletError> {
        if amount_minor <= 0 {
            // A zero or negative "charge" is a caller bug, and passing it through
            // would either credit the wallet or write a meaningless ledger row.
            return Err(WalletError::Db(format!(
                "charge amount must be positive, got {amount_minor}"
            )));
        }
        self.movement(
            user_id,
            currency,
            "charge",
            -amount_minor,
            idempotency_key,
            broadcast_id,
            None,
            None,
        )
        .await
    }

    pub async fn refund(
        &self,
        user_id: &str,
        currency: &str,
        amount_minor: i64,
        idempotency_key: &str,
        broadcast_id: Option<&str>,
    ) -> Result<ChargeOutcome, WalletError> {
        self.movement(
            user_id,
            currency,
            "refund",
            amount_minor.abs(),
            idempotency_key,
            broadcast_id,
            None,
            None,
        )
        .await
    }

    /// The single path money moves through, so the error mapping exists once.
    #[allow(clippy::too_many_arguments)]
    async fn movement(
        &self,
        user_id: &str,
        currency: &str,
        kind: &str,
        signed_amount_minor: i64,
        idempotency_key: &str,
        broadcast_id: Option<&str>,
        note: Option<&str>,
        actor: Option<&str>,
    ) -> Result<ChargeOutcome, WalletError> {
        let row = MovementRow {
            user_id,
            currency,
            kind,
            signed_amount_minor,
            idempotency_key,
            broadcast_id,
            note,
            actor,
        };
        match insert_movement(&self.pool, &row).await {
            Ok(()) => Ok(ChargeOutcome::Applied),
            Err(e) => Err(self.classify(e, user_id, currency, signed_amount_minor).await),
        }
    }

    /// Turn a constraint violation into something the caller can act on.
    ///
    /// Matching on constraint NAMES rather than message text: the names are declared
    /// in V035 and will not change without someone editing that file, whereas
    /// PostgreSQL's wording is free to change between versions.
    async fn classify(
        &self,
        e: sqlx::Error,
        user_id: &str,
        currency: &str,
        amount: i64,
    ) -> WalletError {
        let constraint = e
            .as_database_error()
            .and_then(|d| d.constraint())
            .unwrap_or_default()
            .to_string();

        match constraint.as_str() {
            // A replay. The money moved exactly once, which is what was asked for —
            // so this is NOT an error, and is unwrapped by the caller below.
            "wallet_tx_idempotency_unique" => WalletError::Db("__replay__".into()),
            "wallet_within_credit_limit" => WalletError::InsufficientFunds {
                user_id: user_id.to_string(),
                requested_minor: amount,
            },
            "wallet_tx_currency_matches_wallet" => {
                // Read the wallet to say what it actually holds: "currency mismatch"
                // without both currencies is a message that sends someone to the
                // database anyway.
                let held = self
                    .get(user_id)
                    .await
                    .ok()
                    .flatten()
                    .map(|w| w.currency)
                    .unwrap_or_else(|| "<no wallet>".into());
                if held == "<no wallet>" {
                    WalletError::NoWallet {
                        user_id: user_id.to_string(),
                    }
                } else {
                    WalletError::CurrencyMismatch {
                        user_id: user_id.to_string(),
                        wallet: held,
                        attempted: currency.to_string(),
                    }
                }
            }
            _ => WalletError::Db(e.to_string()),
        }
    }
}

// ── Transaction-capable forms ────────────────────────────────────────────────
//
// For a caller that changes an account's controls together with rows of its own
// (an audit row) in one transaction. Each takes any executor: the pool, or
// `&mut *tx`.

/// Read the account and lock its row until the caller's transaction ends, so two
/// writers of the same account take turns. `None` = there is no account.
pub async fn lock_account(
    exec: impl sqlx::PgExecutor<'_>,
    user_id: &str,
) -> Result<Option<Wallet>, WalletError> {
    let row: Option<WalletRow> = sqlx::query_as(&format!(
        "SELECT {WALLET_COLUMNS} FROM mm_broadcaster_wallet WHERE user_id = $1 FOR UPDATE"
    ))
    .bind(user_id)
    .fetch_optional(exec)
    .await
    .map_err(|e| WalletError::Db(e.to_string()))?;
    Ok(row.map(wallet_from_row))
}

/// Open an account in `currency` with no credit limit, if there is none.
pub async fn open_account(
    exec: impl sqlx::PgExecutor<'_>,
    user_id: &str,
    currency: &str,
) -> Result<(), WalletError> {
    insert_wallet(exec, user_id, currency, 0)
        .await
        .map_err(|e| WalletError::Db(e.to_string()))
}

/// Set the keep-active flag. `Ok(false)` = there is no account.
pub async fn update_keep_active(
    exec: impl sqlx::PgExecutor<'_>,
    user_id: &str,
    on: bool,
) -> Result<bool, WalletError> {
    let res = sqlx::query(
        "UPDATE mm_broadcaster_wallet SET keep_active = $2, updated_at = now() WHERE user_id = $1",
    )
        .bind(user_id)
        .bind(on)
        .execute(exec)
        .await
        .map_err(|e| WalletError::Db(e.to_string()))?;
    Ok(res.rows_affected() > 0)
}

/// Set the account's own minus allowance (`None` = the server-wide setting). A
/// negative value is refused by the schema. `Ok(false)` = there is no account.
pub async fn update_minus_allowance(
    exec: impl sqlx::PgExecutor<'_>,
    user_id: &str,
    minor: Option<i64>,
) -> Result<bool, WalletError> {
    let res =
        sqlx::query(
            "UPDATE mm_broadcaster_wallet SET minus_allowance_minor = $2, updated_at = now()
              WHERE user_id = $1",
        )
            .bind(user_id)
            .bind(minor)
            .execute(exec)
            .await
            .map_err(|e| WalletError::Db(e.to_string()))?;
    Ok(res.rows_affected() > 0)
}

/// Open an account if there is none; an existing one is left exactly as it is.
async fn insert_wallet(
    exec: impl sqlx::PgExecutor<'_>,
    user_id: &str,
    currency: &str,
    credit_limit_minor: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO mm_broadcaster_wallet (user_id, currency, credit_limit_minor)
         VALUES ($1, $2, $3)
         ON CONFLICT (user_id) DO NOTHING",
    )
    .bind(user_id)
    .bind(currency)
    .bind(credit_limit_minor)
    .execute(exec)
    .await?;
    Ok(())
}

/// One ledger row about to be written.
struct MovementRow<'a> {
    user_id: &'a str,
    currency: &'a str,
    kind: &'a str,
    signed_amount_minor: i64,
    idempotency_key: &'a str,
    broadcast_id: Option<&'a str>,
    note: Option<&'a str>,
    actor: Option<&'a str>,
}

/// The ledger insert, on the pool or inside a transaction. The schema's refusals
/// come back as the raw database error, for [`PgWalletDb::classify`] to name.
async fn insert_movement(
    exec: impl sqlx::PgExecutor<'_>,
    r: &MovementRow<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO mm_wallet_transactions
             (user_id, currency, kind, amount_minor, idempotency_key, broadcast_id, note, actor)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(r.user_id)
    .bind(r.currency)
    .bind(r.kind)
    .bind(r.signed_amount_minor)
    .bind(r.idempotency_key)
    .bind(r.broadcast_id)
    .bind(r.note)
    .bind(r.actor)
    .execute(exec)
    .await?;
    Ok(())
}

/// Wraps a movement so a replay reads as success.
///
/// Kept as a free function rather than folded into `movement`, because the
/// distinction is worth seeing at the call site: a biller that treats its own retry
/// as a failure either stops retrying, losing revenue, or charges twice.
pub fn treat_replay_as_success(
    r: Result<ChargeOutcome, WalletError>,
) -> Result<ChargeOutcome, WalletError> {
    match r {
        Err(WalletError::Db(msg)) if msg == "__replay__" => Ok(ChargeOutcome::AlreadyApplied),
        other => other,
    }
}
