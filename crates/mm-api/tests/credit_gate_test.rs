//! The go-live gate (`mm_api::credit_gate`) against a real database: the account's
//! position is read through `PgCreditSource` and the gate refuses a new stream for an
//! account below zero, but not for one at exactly zero.
//!
//! Every test holds one file-wide lock from before the migrations and the table wipe until
//! it ends. Without `MM_DATABASE_URL` they skip (and fail under `MM_REQUIRE_DB`).

use std::sync::OnceLock;

use chrono::Utc;
use mm_api::credit_gate::{start_decision_with, StartDecision};
use mm_core::config::Config;
use mm_core::fleet::ladder::LadderMode;
use mm_core::metrics_global::GO_LIVE_REFUSALS_TOTAL;
use mm_db::test_support::require_or_try_pool as try_pool;
use sqlx::PgPool;
use tokio::sync::{Mutex, MutexGuard};

const ALICE: &str = "@alice:example.org";
const BOB: &str = "@bob:example.org";

fn lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

/// Charging recorded as on, the way the meter's `sync_charging` leaves the single
/// `mm_billing_state` row once billing is switched on, so usage not yet charged is owed.
async fn charging_recorded(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO mm_billing_state (id, charging_since, stopped_at) VALUES (true, now(), NULL)
         ON CONFLICT (id) DO UPDATE SET charging_since = EXCLUDED.charging_since,
                                        stopped_at = EXCLUDED.stopped_at",
    )
    .execute(pool)
    .await
    .expect("charging recorded");
}

/// The lock, migrations and the money tables wiped; charging recorded as on.
async fn fresh() -> Option<(PgPool, MutexGuard<'static, ()>)> {
    let guard = lock().lock().await;
    let pool = try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL mm.ledger_maintenance = 'on'")
        .execute(&mut *tx)
        .await
        .unwrap();
    for t in [
        "mm_usage_events",
        "mm_wallet_transactions",
        "mm_rate_card",
        "mm_broadcaster_wallet",
    ] {
        sqlx::query(&format!("DELETE FROM {t}"))
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("wipe {t}: {e}"));
    }
    tx.commit().await.unwrap();
    charging_recorded(&pool).await;
    Some((pool, guard))
}

async fn wallet(pool: &PgPool, user: &str, deposit: i64) {
    let w = mm_db::wallet_db::PgWalletDb::new(pool.clone());
    w.create_wallet(user, "eur", 0).await.expect("wallet");
    if deposit > 0 {
        w.deposit(user, "eur", deposit, &format!("dep-{user}"))
            .await
            .expect("deposit");
    }
}

async fn price(pool: &PgPool, unit: &str, p: i64) {
    sqlx::query(
        "INSERT INTO mm_rate_card (version, currency, unit, price_minor) VALUES (1, 'eur', $1, $2)",
    )
    .bind(unit)
    .bind(p)
    .execute(pool)
    .await
    .expect("price");
}

/// Metered usage not yet charged.
async fn unrated_usage(pool: &PgPool, user: &str, unit: &str, milli: i64) {
    sqlx::query(
        "INSERT INTO mm_usage_events (user_id, broadcast_id, unit, quantity_milli, idempotency_key, occurred_at)
         VALUES ($1, 'b-gate', $2, $3, $4, now() - interval '5 minutes')",
    )
    .bind(user)
    .bind(unit)
    .bind(milli)
    .bind(format!("gate-{user}-{unit}"))
    .execute(pool)
    .await
    .expect("usage");
}

fn config(billing_enabled: bool, mode: LadderMode) -> Config {
    let mut cfg = Config::default();
    cfg.fleet.billing_enabled = billing_enabled;
    cfg.fleet.ladder_mode = mode;
    cfg.fleet.wallet_currency = "eur".into();
    cfg.fleet.credit_minus_allowance_minor = 0;
    cfg
}

#[tokio::test]
async fn an_account_below_zero_is_refused_and_one_at_zero_is_not() {
    let Some((pool, _guard)) = fresh().await else {
        return;
    };
    price(&pool, "egress_gb", 500).await;
    price(&pool, "relay_hour", 1200).await;
    // Alice deposited 100 and owes 500 for one metered GB: position -400.
    wallet(&pool, ALICE, 100).await;
    unrated_usage(&pool, ALICE, "egress_gb", 1000).await;
    // Bob holds exactly zero and owes nothing.
    wallet(&pool, BOB, 0).await;

    let degrade = config(true, LadderMode::Degrade);
    let now = Utc::now();
    assert_eq!(
        start_decision_with(Some(&pool), &degrade, ALICE, now).await,
        StartDecision::Refuse
    );
    assert_eq!(
        start_decision_with(Some(&pool), &degrade, BOB, now).await,
        StartDecision::Go { relays: false }
    );

    // The same account below zero is let through while only observing, or with billing off.
    assert_eq!(
        start_decision_with(Some(&pool), &config(true, LadderMode::Observe), ALICE, now).await,
        StartDecision::Go { relays: true }
    );
    assert_eq!(
        start_decision_with(Some(&pool), &config(false, LadderMode::Degrade), ALICE, now).await,
        StartDecision::Go { relays: true }
    );
}

/// A refused go-live is counted (and logged); a start let through is not. The file's lock
/// keeps the other tests here from moving the counter meanwhile.
#[tokio::test]
async fn only_a_refused_go_live_is_counted() {
    let Some((pool, _guard)) = fresh().await else {
        return;
    };
    price(&pool, "egress_gb", 500).await;
    price(&pool, "relay_hour", 1200).await;
    wallet(&pool, ALICE, 100).await;
    unrated_usage(&pool, ALICE, "egress_gb", 1000).await;
    wallet(&pool, BOB, 0).await;

    let refused = || GO_LIVE_REFUSALS_TOTAL.with_label_values(&["balance"]).get();
    let before = refused();
    let now = Utc::now();
    let degrade = config(true, LadderMode::Degrade);

    // Let through: Bob at zero, and Alice while observing or with billing off.
    start_decision_with(Some(&pool), &degrade, BOB, now).await;
    start_decision_with(Some(&pool), &config(true, LadderMode::Observe), ALICE, now).await;
    start_decision_with(Some(&pool), &config(false, LadderMode::Degrade), ALICE, now).await;
    assert_eq!(refused(), before, "a start that goes ahead is not a refusal");

    assert_eq!(
        start_decision_with(Some(&pool), &degrade, ALICE, now).await,
        StartDecision::Refuse
    );
    assert_eq!(refused(), before + 1, "the refusal is counted once");
}

#[tokio::test]
async fn an_account_that_cannot_be_priced_starts_on_the_core() {
    let Some((pool, _guard)) = fresh().await else {
        return;
    };
    // No rate card at all: the quote is an error, and the stream still starts.
    wallet(&pool, ALICE, 5000).await;
    assert_eq!(
        start_decision_with(Some(&pool), &config(true, LadderMode::Degrade), ALICE, Utc::now())
            .await,
        StartDecision::Go { relays: false }
    );
}
