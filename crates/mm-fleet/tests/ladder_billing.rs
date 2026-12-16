//! The planner's quote against a real database: the transcoder it may order, the
//! platform-funded nodes it must not count, and the owed backlog it subtracts.
//!
//! (The demotion ladder's own per-broadcast quote used to be tested here too; the
//! ladder now judges an account by its position, tested in `credit_source.rs`.)

use std::sync::OnceLock;

use mm_fleet::runner::BillingSource;
use sqlx::PgPool;
use tokio::sync::Mutex;

use mm_db::test_support::require_or_try_pool as try_pool;

async fn setup(pool: &PgPool) {
    static M: OnceLock<Mutex<bool>> = OnceLock::new();
    let mut done = M.get_or_init(|| Mutex::new(false)).lock().await;
    if !*done {
        mm_db::run_pg_migrations(pool).await.expect("migrate");
        *done = true;
    }
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("SET LOCAL mm.ledger_maintenance = 'on'").execute(&mut *tx).await.expect("door");
    for t in [
        "mm_fleet_nodes", "mm_usage_events", "mm_wallet_transactions", "mm_rate_card",
        "mm_broadcaster_wallet", "mm_streams", "mm_rooms",
    ] {
        sqlx::query(&format!("DELETE FROM {t}")).execute(&mut *tx).await.expect("wipe");
    }
    tx.commit().await.expect("commit");
}

fn lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

/// A live broadcast that started `age_secs` ago, whose host has `deposit` in a wallet.
async fn broadcast(pool: &PgPool, id: &str, host: &str, age_secs: i64, deposit: i64) {
    let r = format!("!r-{id}:hs");
    sqlx::query("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1)").bind(&r).execute(pool).await.expect("room");
    let room: i64 = sqlx::query_scalar("SELECT id FROM mm_rooms WHERE matrix_room_id = $1")
        .bind(&r).fetch_one(pool).await.expect("room id");
    sqlx::query(
        "INSERT INTO mm_streams (id, room_id, host_user_id, status, started_at)
         VALUES ($1, $2, $3, 'active', now() - make_interval(secs => $4))",
    )
    .bind(id).bind(room).bind(host).bind(age_secs as f64)
    .execute(pool).await.expect("stream");
    let w = mm_db::wallet_db::PgWalletDb::new(pool.clone());
    w.create_wallet(host, "eur", 0).await.expect("wallet");
    if deposit > 0 {
        w.deposit(host, "eur", deposit, &format!("dep-{host}")).await.expect("deposit");
    }
}

async fn price(pool: &PgPool, unit: &str, p: i64) {
    sqlx::query("INSERT INTO mm_rate_card (version, currency, unit, price_minor) VALUES (1, 'eur', $1, $2)")
        .bind(unit).bind(p).execute(pool).await.expect("price");
}

async fn egress(pool: &PgPool, user: &str, broadcast: &str, milli: i64, secs_ago: i64, key: &str) {
    sqlx::query(
        "INSERT INTO mm_usage_events (user_id, broadcast_id, unit, quantity_milli, idempotency_key, occurred_at)
         VALUES ($1, $2, 'egress_gb', $3, $4, now() - make_interval(secs => $5))",
    )
    .bind(user).bind(broadcast).bind(milli).bind(key).bind(secs_ago as f64)
    .execute(pool).await.expect("usage");
}

macro_rules! pg_test {
    ($name:ident, $pool:ident, $body:block) => {
        #[tokio::test]
        async fn $name() {
            let Some($pool) = try_pool().await else {
                eprintln!(concat!("MM_DATABASE_URL not set — skipping ", stringify!($name)));
                return;
            };
            let _g = lock().lock().await;
            setup(&$pool).await;
            $body
        }
    };
}

// FR-314: the planner's quote prices the GPU it may be about to order — one
// transcoder over the horizon — so the balance gate can judge the projection WITH
// it. An hour at 4 per GPU-minute is 240. A card without `gpu_minute` quotes 0,
// which the planner reads as "may not order one".
pg_test!(the_planner_quote_prices_one_more_transcoder, pool, {
    use mm_fleet::wallet_billing::WalletBillingSource;

    broadcast(&pool, "b1", "@h:hs", 60, 10_000).await;
    price(&pool, "node_minute", 1).await;

    let q = WalletBillingSource::new(pool.clone(), "eur").quote("b1").await.expect("quote");
    assert_eq!(q.transcoder_cost_minor, 0, "no gpu_minute price: the GPU is unpriced");
    assert_eq!(q.projected_cost_minor, 60, "one fan-out hour, no transcoder");

    price(&pool, "gpu_minute", 4).await;
    let q = WalletBillingSource::new(pool.clone(), "eur").quote("b1").await.expect("quote");
    assert_eq!(q.transcoder_cost_minor, 240);
    assert_eq!(q.projected_cost_minor, 60, "the prospective GPU is NOT in the projection");
});

async fn transcoder(pool: &PgPool, id: &str, funding: &str) {
    sqlx::query(
        "INSERT INTO mm_fleet_nodes (mm_node_id, flavor, ownership, provider, state, destroy_deadline, funding)
         VALUES ($1, 'transcode', 'rented', 'dry-run', 'healthy', now() + interval '1 hour', $2)",
    )
    .bind(id)
    .bind(funding)
    .execute(pool)
    .await
    .expect("node");
}

// A platform-funded GPU is not the wallet's cost: the planner must not count it
// against what the wallet may order (design §4.3, F8).
pg_test!(a_platform_funded_transcoder_is_not_in_the_wallets_projection, pool, {
    use mm_fleet::wallet_billing::WalletBillingSource;

    broadcast(&pool, "b1", "@h:hs", 3_600, 100_000).await;
    price(&pool, "node_minute", 10).await;
    price(&pool, "gpu_minute", 50).await;
    price(&pool, "egress_gb", 9).await;
    transcoder(&pool, "bc-b1-transcode-0", "platform_ads").await;
    transcoder(&pool, "bc-b1-transcode-1", "wallet").await;

    let planner = WalletBillingSource::new(pool.clone(), "eur").quote("b1").await.expect("planner quote");
    // One wallet GPU over the 1-hour horizon at 50/min = 3 000, the ad-funded one adds
    // nothing, and the planner projects one phantom fan-out node (60 min × 10).
    assert_eq!(planner.projected_cost_minor, 3_000 + 600);
});

// Review A11: the planner's quote subtracts usage metered and not yet charged —
// otherwise the planner orders capacity on money already owed.
pg_test!(the_planner_quote_subtracts_the_unrated_backlog, pool, {
    use mm_fleet::wallet_billing::WalletBillingSource;

    broadcast(&pool, "b1", "@h:hs", 3_600, 10_000).await;
    price(&pool, "node_minute", 1).await;
    price(&pool, "egress_gb", 9).await;
    egress(&pool, "@h:hs", "b1", 5_000, 3_000, "old").await; // 5 GB, unrated

    let planner = WalletBillingSource::new(pool.clone(), "eur").quote("b1").await.expect("planner quote");
    assert_eq!(planner.available_balance_minor, 10_000 - 45);
});
