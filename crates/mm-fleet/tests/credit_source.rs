//! An account's position and burn rate against a real database (media path module 2).
//!
//! The arithmetic is unit-tested in the module; this is for the SQL: which relay
//! periods are open, whose samples count as the user's, the egress window, the rate
//! card read and the backlog of usage not yet charged.

use std::sync::OnceLock;

use chrono::{DateTime, Duration, Utc};
use mm_fleet::credit_source::{CreditSource, PgCreditSource};
use sqlx::PgPool;
use tokio::sync::Mutex as AsyncMutex;

use mm_db::test_support::require_or_try_pool as try_pool;

const ALICE: &str = "@alice:example.org";
const BOB: &str = "@bob:example.org";

async fn ensure_migrations(pool: &PgPool) {
    static MIGRATIONS: OnceLock<AsyncMutex<bool>> = OnceLock::new();
    let cell = MIGRATIONS.get_or_init(|| AsyncMutex::new(false));
    let mut applied = cell.lock().await;
    if !*applied {
        mm_db::run_pg_migrations(pool)
            .await
            .expect("migrations should apply cleanly");
        *applied = true;
    }
}
fn file_lock() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}
async fn wipe(pool: &PgPool) {
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("SET LOCAL mm.ledger_maintenance = 'on'")
        .execute(&mut *tx)
        .await
        .expect("door");
    for t in [
        "mm_usage_events",
        "mm_wallet_transactions",
        "mm_rate_card",
        "mm_broadcaster_wallet",
        "mm_relay_usage_samples",
        "mm_fleet_desired",
        "mm_fleet_nodes",
        "mm_streams",
        "mm_rooms",
        "mm_billing_state",
    ] {
        sqlx::query(&format!("DELETE FROM {t}"))
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("wipe {t}: {e}"));
    }
    tx.commit().await.expect("commit");
}

/// Whole seconds, so a timestamp written to Postgres (microseconds) reads back equal.
fn now_s() -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(Utc::now().timestamp(), 0).unwrap()
}

/// A live stream hosted by `host` that started `age_secs` ago.
async fn stream(pool: &PgPool, id: &str, host: &str, age_secs: i64) {
    let room = format!("!r-{id}:example.org");
    sqlx::query("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(&room)
        .execute(pool)
        .await
        .expect("room");
    let room_id: i64 = sqlx::query_scalar("SELECT id FROM mm_rooms WHERE matrix_room_id = $1")
        .bind(&room)
        .fetch_one(pool)
        .await
        .expect("room id");
    sqlx::query(
        "INSERT INTO mm_streams (id, room_id, host_user_id, status, started_at)
         VALUES ($1, $2, $3, 'active', now() - make_interval(secs => $4))",
    )
    .bind(id)
    .bind(room_id)
    .bind(host)
    .bind(age_secs as f64)
    .execute(pool)
    .await
    .expect("stream");
}

async fn wallet(pool: &PgPool, user: &str, currency: &str, deposit: i64) {
    let w = mm_db::wallet_db::PgWalletDb::new(pool.clone());
    w.create_wallet(user, currency, 0).await.expect("wallet");
    if deposit > 0 {
        w.deposit(user, currency, deposit, &format!("dep-{user}"))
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

/// An unrated wallet usage row.
async fn usage(pool: &PgPool, user: &str, broadcast: &str, unit: &str, milli: i64, at: DateTime<Utc>, key: &str) {
    sqlx::query(
        "INSERT INTO mm_usage_events (user_id, broadcast_id, unit, quantity_milli, idempotency_key, occurred_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(user)
    .bind(broadcast)
    .bind(unit)
    .bind(milli)
    .bind(key)
    .bind(at)
    .execute(pool)
    .await
    .expect("usage");
}

/// A usage row written off because it was metered while billing was off.
async fn waived(pool: &PgPool, user: &str, broadcast: &str, unit: &str, milli: i64, at: DateTime<Utc>, key: &str) {
    sqlx::query(
        "INSERT INTO mm_usage_events
             (user_id, broadcast_id, unit, quantity_milli, idempotency_key, occurred_at,
              rated_at, rate_card_version, waived_reason)
         VALUES ($1, $2, $3, $4, $5, $6, now(), 1, 'billing_off')",
    )
    .bind(user)
    .bind(broadcast)
    .bind(unit)
    .bind(milli)
    .bind(key)
    .bind(at)
    .execute(pool)
    .await
    .expect("waived usage");
}

/// Charging recorded as on, the way the meter's `sync_charging` leaves the single
/// `mm_billing_state` row once billing is switched on: usage not yet charged is owed.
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

/// Billing switched off at `at`, the way `sync_charging` leaves the row then.
async fn billing_stopped_at(pool: &PgPool, at: DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO mm_billing_state (id, charging_since, stopped_at) VALUES (true, NULL, $1)
         ON CONFLICT (id) DO UPDATE SET charging_since = NULL, stopped_at = EXCLUDED.stopped_at",
    )
    .bind(at)
    .execute(pool)
    .await
    .expect("billing stopped");
}

async fn fanout_node(pool: &PgPool, id: &str, started: DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO mm_fleet_nodes (mm_node_id, flavor, ownership, provider, state, destroy_deadline, billing_started_at)
         VALUES ($1, 'fanout', 'rented', 'hetzner', 'healthy', now() + interval '1 hour', $2)",
    )
    .bind(id)
    .bind(started)
    .execute(pool)
    .await
    .expect("node");
}

async fn transcode_node(pool: &PgPool, id: &str, funding: &str) {
    sqlx::query(
        "INSERT INTO mm_fleet_nodes (mm_node_id, flavor, ownership, provider, state, destroy_deadline, billing_started_at, funding)
         VALUES ($1, 'transcode', 'rented', 'runpod', 'healthy', now() + interval '1 hour', now(), $2)",
    )
    .bind(id)
    .bind(funding)
    .execute(pool)
    .await
    .expect("transcode node");
}

async fn metered_to(pool: &PgPool, id: &str, at: DateTime<Utc>) {
    sqlx::query("UPDATE mm_fleet_nodes SET last_metered_at = $2 WHERE mm_node_id = $1")
        .bind(id)
        .bind(at)
        .execute(pool)
        .await
        .expect("meter clock");
}

async fn mark_gone(pool: &PgPool, id: &str, gone_at: DateTime<Utc>) {
    sqlx::query("UPDATE mm_fleet_nodes SET state = 'gone', gone_at = $2 WHERE mm_node_id = $1")
        .bind(id)
        .bind(gone_at)
        .execute(pool)
        .await
        .expect("gone");
}

async fn sample(pool: &PgPool, node: &str, broadcast: &str, at: DateTime<Utc>, viewers: i32) {
    sqlx::query(
        "INSERT INTO mm_relay_usage_samples (mm_node_id, broadcast_id, sampled_at, viewers)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(node)
    .bind(broadcast)
    .bind(at)
    .bind(viewers)
    .execute(pool)
    .await
    .expect("sample");
}

macro_rules! pg_test {
    ($name:ident, $pool:ident, $body:block) => {
        #[tokio::test]
        async fn $name() {
            let Some($pool) = try_pool().await else {
                eprintln!("MM_DATABASE_URL not set — skipping {}", stringify!($name));
                return;
            };
            let _guard = file_lock().lock().await;
            ensure_migrations(&$pool).await;
            wipe(&$pool).await;
            $body
        }
    };
}

pg_test!(a_user_without_a_wallet_has_no_account, pool, {
    price(&pool, "egress_gb", 100).await;
    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now_s())
        .await
        .expect("quote");
    assert_eq!(q, None);
});

// The worked example: 1000 paid in, 500 metered and not charged (2 GB of egress at
// 100, a quarter relay-hour at 1200), and 450 accruing on a relay whose period opened
// 30 minutes ago, where she drew 3 of the 4 viewer-samples.
pg_test!(a_quote_adds_up_ledger_owed_and_accruing, pool, {
    let now = now_s();
    charging_recorded(&pool).await;
    stream(&pool, "s-alice", ALICE, 3_600).await;
    stream(&pool, "s-bob", BOB, 3_600).await;
    wallet(&pool, ALICE, "eur", 1_000).await;
    // The relay_hour price is read through `read_rate_card`, from these rows.
    price(&pool, "egress_gb", 100).await;
    price(&pool, "relay_hour", 1_200).await;
    usage(&pool, ALICE, "s-alice", "egress_gb", 2_000, now - Duration::hours(2), "u-egress").await;
    usage(&pool, ALICE, "s-alice", "relay_hour", 250, now - Duration::hours(2), "u-relay").await;
    fanout_node(&pool, "relay-1", now - Duration::minutes(30)).await;
    sample(&pool, "relay-1", "s-alice", now - Duration::minutes(20), 3).await;
    sample(&pool, "relay-1", "s-bob", now - Duration::minutes(20), 1).await;

    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect("quote")
        .expect("an account");

    assert_eq!(q.currency, "eur");
    assert_eq!(q.ledger_minor, 1_000);
    assert_eq!(q.owed_minor, 500);
    assert_eq!(q.accruing_minor, 450);
    assert_eq!(q.account.position_minor, 50);
    assert!(!q.account.keep_active);
    assert_eq!(q.account.allowance_minor, None);
    assert_eq!(q.relay_hour_price_minor, Some(1_200));
});

// The wallet's operator decisions travel with the account.
pg_test!(the_account_carries_the_flag_and_own_allowance, pool, {
    wallet(&pool, ALICE, "eur", 1_000).await;
    price(&pool, "egress_gb", 100).await;
    let w = mm_db::wallet_db::PgWalletDb::new(pool.clone());
    assert!(w.set_keep_active(ALICE, true).await.expect("flag"));
    w.set_minus_allowance(ALICE, Some(250)).await.expect("allowance");

    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now_s())
        .await
        .expect("quote")
        .expect("an account");
    assert!(q.account.keep_active);
    assert_eq!(q.account.allowance_minor, Some(250));
    assert_eq!(q.account.position_minor, 1_000);
    assert_eq!(q.relay_hour_price_minor, None, "no relay_hour row on the card");
});

pg_test!(waived_usage_is_not_owed, pool, {
    let now = now_s();
    charging_recorded(&pool).await;
    stream(&pool, "s-alice", ALICE, 3_600).await;
    wallet(&pool, ALICE, "eur", 1_000).await;
    price(&pool, "egress_gb", 100).await;
    price(&pool, "relay_hour", 1_200).await;
    waived(&pool, ALICE, "s-alice", "egress_gb", 2_000, now - Duration::hours(2), "w-egress").await;
    waived(&pool, ALICE, "s-alice", "relay_hour", 250, now - Duration::hours(2), "w-relay").await;

    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect("quote")
        .expect("an account");
    assert_eq!(q.owed_minor, 0);
    assert_eq!(q.accruing_minor, 0);
    assert_eq!(q.account.position_minor, 1_000);
});

// Relays: in the last 10 minutes she drew 1 of 2 samples, half a relay-hour an hour
// at 1200 = 600. Egress: 0.5 GB in the last 10 minutes on her live stream (which is
// older than the window) is 3 GB an hour at 100 = 300.
pg_test!(the_burn_is_relay_share_plus_measured_egress, pool, {
    let now = now_s();
    stream(&pool, "s-alice", ALICE, 3_600).await;
    stream(&pool, "s-bob", BOB, 3_600).await;
    wallet(&pool, ALICE, "eur", 10_000).await;
    price(&pool, "egress_gb", 100).await;
    price(&pool, "relay_hour", 1_200).await;
    fanout_node(&pool, "relay-1", now - Duration::minutes(15)).await;
    sample(&pool, "relay-1", "s-alice", now - Duration::minutes(5), 1).await;
    sample(&pool, "relay-1", "s-bob", now - Duration::minutes(5), 1).await;
    usage(&pool, ALICE, "s-alice", "egress_gb", 500, now - Duration::minutes(5), "u-egress").await;

    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect("quote")
        .expect("an account");
    assert_eq!(q.burn_minor_per_hour, 900);
});

// A transcoder the wallet pays for burns an hour of GPU-minutes; one the platform pays
// for is not hers.
pg_test!(a_wallet_paid_transcoder_burns_an_hour_of_gpu_minutes, pool, {
    stream(&pool, "s-alice", ALICE, 3_600).await;
    wallet(&pool, ALICE, "eur", 10_000).await;
    price(&pool, "egress_gb", 100).await;
    price(&pool, "gpu_minute", 5).await;
    transcode_node(&pool, "bc-s-alice-transcode-0", "wallet").await;
    transcode_node(&pool, "bc-s-alice-transcode-1", "platform_ads").await;

    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now_s())
        .await
        .expect("quote")
        .expect("an account");
    assert_eq!(q.burn_minor_per_hour, 300);
});

pg_test!(a_wallet_paid_transcoder_without_a_price_is_an_error, pool, {
    stream(&pool, "s-alice", ALICE, 3_600).await;
    wallet(&pool, ALICE, "eur", 10_000).await;
    price(&pool, "egress_gb", 100).await;
    transcode_node(&pool, "bc-s-alice-transcode-0", "wallet").await;

    let err = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now_s())
        .await
        .expect_err("a transcoder in use with no price");
    assert!(err.contains("gpu_minute"), "{err}");
});

pg_test!(measured_egress_without_a_price_is_an_error, pool, {
    let now = now_s();
    stream(&pool, "s-alice", ALICE, 3_600).await;
    wallet(&pool, ALICE, "eur", 10_000).await;
    price(&pool, "relay_hour", 1_200).await;
    usage(&pool, ALICE, "s-alice", "egress_gb", 500, now - Duration::minutes(5), "u-egress").await;

    let err = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect_err("egress measured with no price");
    assert!(err.contains("egress_gb"), "{err}");
});

pg_test!(relays_in_use_without_a_price_are_an_error, pool, {
    let now = now_s();
    stream(&pool, "s-alice", ALICE, 3_600).await;
    wallet(&pool, ALICE, "eur", 10_000).await;
    price(&pool, "egress_gb", 100).await;
    fanout_node(&pool, "relay-1", now - Duration::minutes(30)).await;
    sample(&pool, "relay-1", "s-alice", now - Duration::minutes(20), 3).await;

    let err = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect_err("relays serving her with no price");
    assert!(err.contains("relay_hour"), "{err}");
});

// A relay that serves only other people needs no relay_hour price for her quote.
pg_test!(relays_serving_only_others_need_no_price, pool, {
    let now = now_s();
    stream(&pool, "s-alice", ALICE, 3_600).await;
    stream(&pool, "s-bob", BOB, 3_600).await;
    wallet(&pool, ALICE, "eur", 1_000).await;
    price(&pool, "egress_gb", 100).await;
    fanout_node(&pool, "relay-1", now - Duration::minutes(30)).await;
    sample(&pool, "relay-1", "s-bob", now - Duration::minutes(5), 4).await;

    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect("quote")
        .expect("an account");
    assert_eq!(q.accruing_minor, 0);
    assert_eq!(q.burn_minor_per_hour, 0);
    assert_eq!(q.account.position_minor, 1_000);
});

// Several of her streams on one relay add up; the open period starts at the meter
// clock when the clock is past the billing start, so samples before it (already
// metered) do not count; a gone relay and a relay with no samples add nothing.
pg_test!(open_periods_count_her_streams_from_the_meter_clock, pool, {
    let now = now_s();
    stream(&pool, "s-alice-1", ALICE, 7_200).await;
    stream(&pool, "s-alice-2", ALICE, 7_200).await;
    stream(&pool, "s-bob", BOB, 7_200).await;
    wallet(&pool, ALICE, "eur", 10_000).await;
    price(&pool, "egress_gb", 100).await;
    price(&pool, "relay_hour", 1_200).await;

    // Billing started 90 minutes ago, metered up to 30 minutes ago: a 30-minute open
    // period in which her two streams drew 1 + 2 of 4.
    fanout_node(&pool, "relay-1", now - Duration::minutes(90)).await;
    metered_to(&pool, "relay-1", now - Duration::minutes(30)).await;
    sample(&pool, "relay-1", "s-alice-1", now - Duration::minutes(40), 50).await; // before the clock
    sample(&pool, "relay-1", "s-alice-1", now - Duration::minutes(20), 1).await;
    sample(&pool, "relay-1", "s-alice-2", now - Duration::minutes(20), 2).await;
    sample(&pool, "relay-1", "s-bob", now - Duration::minutes(20), 1).await;

    // Gone: whatever it still holds is the meter's final window, not an open period.
    fanout_node(&pool, "relay-gone", now - Duration::minutes(30)).await;
    sample(&pool, "relay-gone", "s-alice-1", now - Duration::minutes(20), 9).await;
    mark_gone(&pool, "relay-gone", now - Duration::minutes(10)).await;

    // Open for an hour, nobody sampled: nothing of hers.
    fanout_node(&pool, "relay-empty", now - Duration::minutes(60)).await;

    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect("quote")
        .expect("an account");
    // 1_800_000 / 3600 = 500 milli, * 3 / 4 = 375 milli, at 1200 = 450.
    assert_eq!(q.accruing_minor, 450);
    assert_eq!(q.account.position_minor, 10_000 - 450);
    // No sample in the last 10 minutes: no relay burn.
    assert_eq!(q.burn_minor_per_hour, 0);
});

pg_test!(a_wallet_in_another_currency_is_an_error, pool, {
    wallet(&pool, ALICE, "usd", 1_000).await;
    price(&pool, "egress_gb", 100).await;

    let err = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now_s())
        .await
        .expect_err("a wallet in another currency");
    assert!(err.contains("usd") && err.contains("eur"), "{err}");
});

pg_test!(no_rate_card_is_an_error, pool, {
    wallet(&pool, ALICE, "eur", 1_000).await;

    let err = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now_s())
        .await
        .expect_err("no rate card");
    assert!(err.contains("no rate card"), "{err}");
});

// Fix round 1 (review I1). Once the meter has consumed her samples and written an
// unrated relay_hour row, there are no samples left to trip the relay check. Owed usage
// of a unit with no price must still be an error, never owed at zero.
pg_test!(unpaid_usage_of_a_unit_with_no_price_is_an_error, pool, {
    let now = now_s();
    charging_recorded(&pool).await;
    stream(&pool, "s-alice", ALICE, 3_600).await;
    wallet(&pool, ALICE, "eur", 1_000).await;
    price(&pool, "egress_gb", 100).await;
    usage(&pool, ALICE, "s-alice", "relay_hour", 250, now - Duration::hours(2), "u-relay").await;

    let err = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect_err("owed relay-hours with no price");
    assert!(err.contains("relay_hour"), "{err}");

    // The same account once the card prices relay-hours: owed at that price.
    price(&pool, "relay_hour", 1_200).await;
    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect("quote")
        .expect("an account");
    assert_eq!(q.owed_minor, 300);
    assert_eq!(q.accruing_minor, 0);
    assert_eq!(q.account.position_minor, 700);
});

// A unit the card struct does not know at all is unpriced too.
pg_test!(unpaid_usage_of_a_unit_the_card_does_not_know_is_an_error, pool, {
    let now = now_s();
    charging_recorded(&pool).await;
    stream(&pool, "s-alice", ALICE, 3_600).await;
    wallet(&pool, ALICE, "eur", 1_000).await;
    price(&pool, "egress_gb", 100).await;
    price(&pool, "storage_gb_month", 50).await;
    usage(&pool, ALICE, "s-alice", "storage_gb_month", 1_000, now - Duration::hours(2), "u-storage").await;

    let err = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect_err("owed usage of a unit the card struct does not price");
    assert!(err.contains("storage_gb_month"), "{err}");
});

// A row of quantity 0 owes nothing, so an unpriced unit there is not in use.
pg_test!(an_empty_row_of_an_unpriced_unit_is_not_an_error, pool, {
    let now = now_s();
    // Charging is recorded, so the row is counted and reaches the price check. Without
    // this the quote counts no usage at all and the test would pass whatever that check does.
    charging_recorded(&pool).await;
    stream(&pool, "s-alice", ALICE, 3_600).await;
    wallet(&pool, ALICE, "eur", 1_000).await;
    price(&pool, "egress_gb", 100).await;
    usage(&pool, ALICE, "s-alice", "relay_hour", 0, now - Duration::hours(2), "u-relay").await;

    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect("quote")
        .expect("an account");
    assert_eq!(q.owed_minor, 0);
    assert_eq!(q.account.position_minor, 1_000);
});

// Final fix wave F1. Usage metered while billing is off is written off when billing is
// switched on; until the meter records the switch it must not count against anyone.
pg_test!(usage_that_will_be_written_off_is_not_owed, pool, {
    let now = now_s();
    stream(&pool, "s-alice", ALICE, 3_600).await;
    wallet(&pool, ALICE, "eur", 1_000).await;
    price(&pool, "egress_gb", 100).await;
    price(&pool, "relay_hour", 1_200).await;
    usage(&pool, ALICE, "s-alice", "egress_gb", 2_000, now - Duration::hours(2), "u-egress").await;
    usage(&pool, ALICE, "s-alice", "relay_hour", 250, now - Duration::hours(2), "u-relay").await;

    // No `mm_billing_state` row: billing never recorded as on.
    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect("quote")
        .expect("an account");
    assert_eq!(q.owed_minor, 0);
    assert_eq!(q.account.position_minor, q.ledger_minor);
    assert_eq!(q.account.position_minor, 1_000);
});

// Usage from a billing-on period that was never charged stays owed after billing is
// switched off; usage metered after the stop will be written off.
pg_test!(debt_from_before_the_last_stop_is_still_owed_while_billing_is_off, pool, {
    let now = now_s();
    let stop = now - Duration::hours(1);
    stream(&pool, "s-alice", ALICE, 7_200).await;
    wallet(&pool, ALICE, "eur", 1_000).await;
    price(&pool, "egress_gb", 100).await;
    billing_stopped_at(&pool, stop).await;
    usage(&pool, ALICE, "s-alice", "egress_gb", 2_000, stop - Duration::minutes(1), "u-before").await;
    usage(&pool, ALICE, "s-alice", "egress_gb", 3_000, stop + Duration::minutes(1), "u-after").await;

    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect("quote")
        .expect("an account");
    assert_eq!(q.owed_minor, 200, "only the row from before the stop");
    assert_eq!(q.account.position_minor, 800);
});

pg_test!(with_charging_recorded_all_unrated_usage_is_owed, pool, {
    let now = now_s();
    let stop = now - Duration::hours(1);
    stream(&pool, "s-alice", ALICE, 7_200).await;
    wallet(&pool, ALICE, "eur", 1_000).await;
    price(&pool, "egress_gb", 100).await;
    usage(&pool, ALICE, "s-alice", "egress_gb", 2_000, stop - Duration::minutes(1), "u-before").await;
    usage(&pool, ALICE, "s-alice", "egress_gb", 3_000, stop + Duration::minutes(1), "u-after").await;
    charging_recorded(&pool).await;

    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect("quote")
        .expect("an account");
    assert_eq!(q.owed_minor, 500, "both rows");
    assert_eq!(q.account.position_minor, 500);
});

// The "unit with no price" check is about what is counted: a row that will be written
// off is not in use.
pg_test!(an_unpriced_row_that_will_be_written_off_is_not_an_error, pool, {
    let now = now_s();
    stream(&pool, "s-alice", ALICE, 3_600).await;
    wallet(&pool, ALICE, "eur", 1_000).await;
    price(&pool, "egress_gb", 100).await;
    usage(&pool, ALICE, "s-alice", "relay_hour", 250, now - Duration::hours(2), "u-relay").await;

    let q = PgCreditSource::new(pool.clone(), "eur")
        .quote(ALICE, now)
        .await
        .expect("quote")
        .expect("an account");
    assert_eq!(q.owed_minor, 0);
    assert_eq!(q.account.position_minor, 1_000);
});
