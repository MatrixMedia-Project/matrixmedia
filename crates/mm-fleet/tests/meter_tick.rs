//! The meter tick: poll, record, and only then charge (WS-D, §17.5).
//!
//! `sweep_egress` and `rate_pending` each have their own tests. What this file is
//! for is the seam between them — the part that decides whether money moves, and
//! what is written off instead of charged when billing is switched on.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{Duration, Utc};
use mm_core::switch_client::SwitchClient;
use mm_db::metering_db::{ChargingChange, PgMeteringDb};
use mm_db::wallet_db::PgWalletDb;
use mm_fleet::meter_loop::meter_tick;
use mm_fleet::metering::MeteredNode;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;

use mm_db::test_support::require_or_try_pool as try_pool;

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

fn tick_lock() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

async fn wipe(pool: &PgPool) {
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("SET LOCAL mm.ledger_maintenance = 'on'")
        .execute(&mut *tx)
        .await
        .expect("maintenance door");
    for t in [
        "mm_egress_baseline",
        // Since when charging is on: left over from a previous test, it would make
        // the next billing-enabled tick `Unchanged` instead of `Started`.
        "mm_billing_state",
        "mm_usage_events",
        "mm_wallet_transactions",
        "mm_rate_card",
        "mm_broadcaster_wallet",
        // The GPU-minute sweep meters every transcode node in the table, including
        // ones another test binary (gpu_meter) left behind on the shared database.
        "mm_fleet_nodes",
        "mm_streams",
        "mm_rooms",
    ] {
        sqlx::query(&format!("DELETE FROM {t}"))
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("wipe {t}: {e}"));
    }
    tx.commit().await.expect("commit wipe");
}

/// A broadcast with a host and a funded wallet, so its bytes have a payer.
async fn billable_broadcast(pool: &PgPool, broadcast: &str, host: &str, deposit: i64) {
    let matrix_room_id = format!("!room-{broadcast}:hs");
    sqlx::query(
        "INSERT INTO mm_rooms (matrix_room_id) VALUES ($1)
         ON CONFLICT (matrix_room_id) DO NOTHING",
    )
    .bind(&matrix_room_id)
    .execute(pool)
    .await
    .expect("room");
    let room_id: i64 = sqlx::query_scalar("SELECT id FROM mm_rooms WHERE matrix_room_id = $1")
        .bind(&matrix_room_id)
        .fetch_one(pool)
        .await
        .expect("room id");
    sqlx::query(
        "INSERT INTO mm_streams (id, room_id, host_user_id, status)
         VALUES ($1, $2, $3, 'active') ON CONFLICT (id) DO NOTHING",
    )
    .bind(broadcast)
    .bind(room_id)
    .bind(host)
    .execute(pool)
    .await
    .expect("stream");

    let wallet = PgWalletDb::new(pool.clone());
    wallet.create_wallet(host, "eur", 0).await.expect("wallet");
    if deposit > 0 {
        wallet
            .deposit(host, "eur", deposit, &format!("dep-{host}"))
            .await
            .expect("deposit");
    }
}

/// A broadcast whose host has NO wallet: an Open-tier broadcaster (design §3.2).
async fn walletless_broadcast(pool: &PgPool, broadcast: &str, host: &str) {
    let matrix_room_id = format!("!room-{broadcast}:hs");
    sqlx::query(
        "INSERT INTO mm_rooms (matrix_room_id) VALUES ($1)
         ON CONFLICT (matrix_room_id) DO NOTHING",
    )
    .bind(&matrix_room_id)
    .execute(pool)
    .await
    .expect("room");
    let room_id: i64 = sqlx::query_scalar("SELECT id FROM mm_rooms WHERE matrix_room_id = $1")
        .bind(&matrix_room_id)
        .fetch_one(pool)
        .await
        .expect("room id");
    sqlx::query(
        "INSERT INTO mm_streams (id, room_id, host_user_id, status)
         VALUES ($1, $2, $3, 'active') ON CONFLICT (id) DO NOTHING",
    )
    .bind(broadcast)
    .bind(room_id)
    .bind(host)
    .execute(pool)
    .await
    .expect("stream");
}

async fn rate_card(pool: &PgPool, price: i64) {
    sqlx::query(
        "INSERT INTO mm_rate_card (version, currency, unit, price_minor)
         VALUES (1, 'eur', 'egress_gb', $1) ON CONFLICT DO NOTHING",
    )
    .bind(price)
    .execute(pool)
    .await
    .expect("rate card");
}

type FakeState = (Arc<Mutex<Value>>, Arc<Mutex<bool>>);

struct FakeSwitch {
    reading: Arc<Mutex<Value>>,
    #[allow(dead_code)]
    fail: Arc<Mutex<bool>>,
}

async fn fake_switch(initial: Value) -> (String, FakeSwitch) {
    let reading = Arc::new(Mutex::new(initial));
    let fail = Arc::new(Mutex::new(false));
    let app = Router::new()
        .route(
            "/api/egress",
            get(|State((reading, fail)): State<FakeState>| async move {
                if *fail.lock().unwrap() {
                    return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                }
                Ok(Json(reading.lock().unwrap().clone()))
            }),
        )
        .with_state((reading.clone(), fail.clone()));
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    (format!("http://{addr}"), FakeSwitch { reading, fail })
}

fn reading(epoch: &str, pairs: &[(&str, i64)]) -> Value {
    json!({
        "epoch": epoch,
        "since": "2023-11-14T22:13:20Z",
        "overhead_bytes_per_packet": 38,
        "sources": pairs.iter().map(|(s, b)| json!({"source": s, "bytes": b})).collect::<Vec<_>>(),
    })
}

fn node(id: &str, base: &str) -> MeteredNode {
    MeteredNode {
        mm_node_id: id.into(),
        client: Arc::new(SwitchClient::new(base)),
    }
}

async fn balance(pool: &PgPool, user: &str) -> i64 {
    PgWalletDb::new(pool.clone())
        .get(user)
        .await
        .expect("get")
        .expect("wallet")
        .balance_minor
}

/// Ledger rows of one user: the deposit, plus one per charge.
async fn ledger_rows(pool: &PgPool, user: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_wallet_transactions WHERE user_id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .expect("ledger rows")
}

/// Usage rows written off because billing was off.
async fn waived_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_usage_events WHERE waived_reason = 'billing_off'")
        .fetch_one(pool)
        .await
        .expect("waived rows")
}

/// Two gigabytes, as the switch would report them (decimal GB — FR-304).
const TWO_GB: i64 = 2_000_000_000;

macro_rules! pg_test {
    ($name:ident, $pool:ident, $body:block) => {
        #[tokio::test]
        async fn $name() {
            let Some($pool) = try_pool().await else {
                eprintln!(concat!("MM_DATABASE_URL not set — skipping ", stringify!($name)));
                return;
            };
            let _guard = tick_lock().lock().await;
            ensure_migrations(&$pool).await;
            wipe(&$pool).await;
            $body
        }
    };
}

// ── Billing disabled ─────────────────────────────────────────────────────────

// THE DEFAULT. Metering must record usage and charge nobody, because deploying a
// release must not start taking money.
pg_test!(with_billing_off_usage_is_recorded_and_no_money_moves, pool, {
    billable_broadcast(&pool, "b1", "@host:hs", 100_000).await;
    rate_card(&pool, 9).await; // A card EXISTS, and is still not permission to charge.
    let (base, sw) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();

    // First poll sets the baseline.
    meter_tick(&meter, &wallet, &nodes, false, 500, t0).await;
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB)]);
    let tick = meter_tick(&meter, &wallet, &nodes, false, 500, t0 + Duration::seconds(60)).await;

    assert_eq!(tick.sweep.events_written, 1, "the usage must be recorded");
    assert_eq!(tick.sweep.metered_bytes, vec![("origin".to_string(), TWO_GB)]);
    assert!(
        tick.rating.is_none(),
        "no rating pass at all — which is not the same as a pass that charged nothing"
    );
    assert_eq!(balance(&pool, "@host:hs").await, 100_000, "no money moved");
    assert_eq!(
        tick.unrated_backlog,
        Some(1),
        "and the usage waiting while billing is off must be countable"
    );
});

// The backlog is the usage that switching billing on will write off, so it has to
// grow visibly rather than being discovered from the write-off.
pg_test!(the_backlog_grows_while_billing_is_off, pool, {
    billable_broadcast(&pool, "b1", "@host:hs", 100_000).await;
    let (base, sw) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();
    meter_tick(&meter, &wallet, &nodes, false, 500, t0).await;

    let mut seen = Vec::new();
    for i in 1..=3 {
        *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB * i)]);
        let tick =
            meter_tick(&meter, &wallet, &nodes, false, 500, t0 + Duration::seconds(60 * i)).await;
        seen.push(tick.unrated_backlog);
    }
    assert_eq!(seen, vec![Some(1), Some(2), Some(3)]);
});

// ── Turning billing on ───────────────────────────────────────────────────────

// Usage metered while billing was off is never charged (owner ruling): the tick that
// switches billing on writes the whole backlog off, this tick's own usage included,
// and charges nothing. Rewritten from the old rule, under which this tick charged
// all four intervals at once.
pg_test!(the_first_billed_tick_writes_off_the_whole_backlog, pool, {
    billable_broadcast(&pool, "b1", "@host:hs", 100_000).await;
    let (base, sw) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();

    meter_tick(&meter, &wallet, &nodes, false, 500, t0).await;
    for i in 1..=3 {
        *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB * i)]);
        meter_tick(&meter, &wallet, &nodes, false, 500, t0 + Duration::seconds(60 * i)).await;
    }
    assert_eq!(balance(&pool, "@host:hs").await, 100_000, "still untouched");

    // The operator sets a price and switches billing on.
    rate_card(&pool, 9).await;
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB * 4)]);
    let tick = meter_tick(&meter, &wallet, &nodes, true, 500, t0 + Duration::seconds(240)).await;

    assert_eq!(
        tick.charging,
        Some(ChargingChange::Started { waived_events: 4 }),
        "three backlogged intervals plus this tick's are written off"
    );
    let r = tick.rating.expect("billing on means a rating pass ran");
    assert_eq!(r.rated, 0, "nothing left to charge");
    assert_eq!(r.charged_minor, 0);
    assert_eq!(balance(&pool, "@host:hs").await, 100_000);
    assert_eq!(ledger_rows(&pool, "@host:hs").await, 1, "only the deposit");
    assert_eq!(tick.unrated_backlog, Some(0), "the queue must be empty after");
});

// The owner's rule end to end: what was metered while billing was off is written
// off when it is switched on, and only what is metered afterwards is charged.
pg_test!(usage_metered_while_billing_was_off_is_never_charged, pool, {
    let alice = "@alice:example.org";
    billable_broadcast(&pool, "b1", alice, 1000).await;
    rate_card(&pool, 9).await; // 2 GB at 9 per GB = 18.
    let (base, sw) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();
    let t2 = t0 + Duration::seconds(120);

    // The first poll only sets the baseline.
    meter_tick(&meter, &wallet, &nodes, false, 500, t0).await;

    // Tick 1, billing off, the switch reports bytes.
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB)]);
    let tick1 = meter_tick(&meter, &wallet, &nodes, false, 500, t0 + Duration::seconds(60)).await;
    assert_eq!(tick1.sweep.events_written, 1);
    assert_eq!(tick1.charging, Some(ChargingChange::Unchanged));
    assert!(tick1.rating.is_none());
    assert_eq!(tick1.unrated_backlog, Some(1), "the usage is recorded, unrated");
    assert_eq!(balance(&pool, alice).await, 1000);
    assert_eq!(waived_rows(&pool).await, 0, "billing off waives nothing yet");
    assert_eq!(ledger_rows(&pool, alice).await, 1, "only the deposit");

    // Tick 2, billing on, more bytes: tick 1's usage and this tick's are written off.
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB * 2)]);
    let tick2 = meter_tick(&meter, &wallet, &nodes, true, 500, t2).await;
    assert_eq!(tick2.sweep.events_written, 1);
    assert_eq!(
        tick2.charging,
        Some(ChargingChange::Started { waived_events: 2 })
    );
    assert_eq!(balance(&pool, alice).await, 1000, "nothing charged");
    assert_eq!(tick2.unrated_backlog, Some(0));
    assert_eq!(ledger_rows(&pool, alice).await, 1, "the write-off writes no ledger row");
    // Every waived row: reason 'billing_off', no transaction, rated at the switch-on
    // moment with the newest card version.
    let waived: Vec<(Option<i64>, i32, bool)> = sqlx::query_as(
        "SELECT transaction_id, rate_card_version, rated_at = $1
           FROM mm_usage_events WHERE waived_reason = 'billing_off' ORDER BY id",
    )
    .bind(t2)
    .fetch_all(&pool)
    .await
    .expect("waived rows");
    assert_eq!(waived, vec![(None, 1, true), (None, 1, true)]);
    let since: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT charging_since FROM mm_billing_state")
            .fetch_one(&pool)
            .await
            .expect("billing state");
    assert!(since.is_some(), "charging is on from now");

    // Tick 3, billing on, more bytes: this usage is charged.
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB * 3)]);
    let tick3 = meter_tick(&meter, &wallet, &nodes, true, 500, t0 + Duration::seconds(180)).await;
    assert_eq!(tick3.charging, Some(ChargingChange::Unchanged));
    assert_eq!(tick3.rating.expect("rating ran").rated, 1);
    assert_eq!(balance(&pool, alice).await, 1000 - 18);
    assert_eq!(waived_rows(&pool).await, 2, "nothing more is written off");
    assert_eq!(tick3.unrated_backlog, Some(0));
});

// Each time billing is switched on, the usage metered since it was switched off is
// written off; what was metered while it was on stays owed. The cut is by when a row
// is written: the stop tick's own usage covers the interval up to the stop, while
// billing was still on, so it is owed (`occurred_at = stopped_at` is not waived).
pg_test!(switching_billing_off_and_on_again_writes_off_the_gap, pool, {
    let alice = "@alice:example.org";
    billable_broadcast(&pool, "b1", alice, 1000).await;
    rate_card(&pool, 9).await;
    let (base, sw) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();
    let at = |i: i64| t0 + Duration::seconds(60 * i);

    // On: nothing metered yet, so nothing to write off.
    let on = meter_tick(&meter, &wallet, &nodes, true, 500, at(0)).await;
    assert_eq!(on.charging, Some(ChargingChange::Started { waived_events: 0 }));
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB)]);
    let charged = meter_tick(&meter, &wallet, &nodes, true, 500, at(1)).await;
    assert_eq!(charged.charging, Some(ChargingChange::Unchanged));
    assert_eq!(balance(&pool, alice).await, 1000 - 18);

    // Off. The stop tick records the usage of the interval before it (billing on).
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB * 2)]);
    let off = meter_tick(&meter, &wallet, &nodes, false, 500, at(2)).await;
    assert_eq!(off.charging, Some(ChargingChange::Stopped));
    assert!(off.rating.is_none());
    let (since, stopped_at_stop): (Option<chrono::DateTime<Utc>>, bool) = sqlx::query_as(
        "SELECT charging_since, stopped_at = $1 FROM mm_billing_state",
    )
    .bind(at(2))
    .fetch_one(&pool)
    .await
    .expect("billing state");
    assert_eq!(since, None, "off clears charging_since");
    assert!(stopped_at_stop, "off records stopped_at = the stop tick");

    // Usage during the gap.
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB * 3)]);
    let gap = meter_tick(&meter, &wallet, &nodes, false, 500, at(3)).await;
    assert_eq!(gap.charging, Some(ChargingChange::Unchanged));
    assert_eq!(gap.unrated_backlog, Some(2));

    // On again: the gap row and this tick's are written off; the stop tick's row is
    // owed and charged by this tick's rating pass.
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB * 4)]);
    let again = meter_tick(&meter, &wallet, &nodes, true, 500, at(4)).await;
    assert_eq!(again.charging, Some(ChargingChange::Started { waived_events: 2 }));
    let waived_at: Vec<bool> = sqlx::query_scalar(
        "SELECT occurred_at > $1 FROM mm_usage_events
          WHERE waived_reason = 'billing_off' ORDER BY id",
    )
    .bind(at(2))
    .fetch_all(&pool)
    .await
    .expect("waived rows");
    assert_eq!(waived_at, vec![true, true], "only rows metered after the stop");
    let stop_row: (Option<String>, bool) = sqlx::query_as(
        "SELECT waived_reason, transaction_id IS NOT NULL FROM mm_usage_events
          WHERE occurred_at = $1",
    )
    .bind(at(2))
    .fetch_one(&pool)
    .await
    .expect("stop tick row");
    assert_eq!(stop_row, (None, true), "the stop tick's row is charged, not waived");
    assert_eq!(again.rating.expect("rating ran").rated, 1);
    assert_eq!(balance(&pool, alice).await, 1000 - 36, "the gap costs nothing");
    assert_eq!(again.unrated_backlog, Some(0));
    assert_eq!(waived_rows(&pool).await, 2);
    assert_eq!(ledger_rows(&pool, alice).await, 3, "the deposit and the two charges");
});

// REVIEW I1. Usage metered while billing was ON and left unrated because the wallet
// could not pay is a real debt. Switching billing off and on again must not forgive
// it: only the usage metered after the stop is written off.
pg_test!(debt_from_a_billing_on_period_survives_an_off_and_on_toggle, pool, {
    let alice = "@alice:example.org";
    billable_broadcast(&pool, "b1", alice, 5).await; // cannot pay 18
    rate_card(&pool, 9).await;
    let (base, sw) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();
    let at = |i: i64| t0 + Duration::seconds(60 * i);

    // On from the start, then usage the wallet cannot pay.
    let on = meter_tick(&meter, &wallet, &nodes, true, 500, at(0)).await;
    assert_eq!(on.charging, Some(ChargingChange::Started { waived_events: 0 }));
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB)]);
    let unpaid = meter_tick(&meter, &wallet, &nodes, true, 500, at(1)).await;
    assert_eq!(unpaid.rating.expect("rating ran").insufficient_funds, vec!["b1"]);
    // Off: the stop tick's own usage was metered while billing was on, too.
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB * 2)]);
    let off = meter_tick(&meter, &wallet, &nodes, false, 500, at(2)).await;
    assert_eq!(off.charging, Some(ChargingChange::Stopped));
    let owed: Vec<(Option<chrono::DateTime<Utc>>, Option<String>)> = sqlx::query_as(
        "SELECT rated_at, waived_reason FROM mm_usage_events ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .expect("rows");
    assert_eq!(owed, vec![(None, None), (None, None)], "the debt is unrated, not waived");

    // Usage in the gap.
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB * 3)]);
    meter_tick(&meter, &wallet, &nodes, false, 500, at(3)).await;

    // On again: exactly the gap's rows (the gap tick's and this tick's) are waived.
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB * 4)]);
    let again = meter_tick(&meter, &wallet, &nodes, true, 500, at(4)).await;
    assert_eq!(again.charging, Some(ChargingChange::Started { waived_events: 2 }));
    let on_period: Vec<(Option<chrono::DateTime<Utc>>, Option<String>)> = sqlx::query_as(
        "SELECT rated_at, waived_reason FROM mm_usage_events
          WHERE occurred_at <= $1 ORDER BY id",
    )
    .bind(at(2))
    .fetch_all(&pool)
    .await
    .expect("on-period rows");
    assert_eq!(on_period, vec![(None, None), (None, None)], "the debt is still owed");
    assert_eq!(balance(&pool, alice).await, 5);

    // A deposit, and the next billing-on tick charges the debt.
    wallet.deposit(alice, "eur", 1000, "dep-alice-2").await.expect("deposit");
    let paid = meter_tick(&meter, &wallet, &nodes, true, 500, at(5)).await;
    assert_eq!(paid.charging, Some(ChargingChange::Unchanged));
    assert_eq!(paid.rating.expect("rating ran").rated, 2);
    assert_eq!(balance(&pool, alice).await, 5 + 1000 - 36);
    let charged: Vec<bool> = sqlx::query_scalar(
        "SELECT transaction_id IS NOT NULL AND waived_reason IS NULL FROM mm_usage_events
          WHERE occurred_at <= $1 ORDER BY id",
    )
    .bind(at(2))
    .fetch_all(&pool)
    .await
    .expect("charged rows");
    assert_eq!(charged, vec![true, true], "both carry a transaction id");
    assert_eq!(paid.unrated_backlog, Some(0));
});

// REVIEW I2. The rater charges first and marks the event afterwards; if the mark
// failed, the event is unrated with its money already moved. The write-off must not
// mark it "given away": it stays unrated and the rating pass recovers it.
pg_test!(an_event_already_charged_is_never_marked_waived, pool, {
    let alice = "@alice:example.org";
    billable_broadcast(&pool, "b1", alice, 1000).await;
    rate_card(&pool, 9).await;
    let (base, sw) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();

    meter_tick(&meter, &wallet, &nodes, false, 500, t0).await;
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB)]);
    meter_tick(&meter, &wallet, &nodes, false, 500, t0 + Duration::seconds(60)).await;
    let usage_key: String = sqlx::query_scalar("SELECT idempotency_key FROM mm_usage_events")
        .fetch_one(&pool)
        .await
        .expect("usage key");
    // The charge an interrupted rating pass made, under the rater's own key.
    let charge_key = mm_fleet::rating::charge_idempotency_key(&usage_key);
    wallet
        .charge(alice, "eur", 18, &charge_key, Some("b1"))
        .await
        .expect("charge");
    assert_eq!(balance(&pool, alice).await, 1000 - 18);
    let tx_id: i64 =
        sqlx::query_scalar("SELECT id FROM mm_wallet_transactions WHERE idempotency_key = $1")
            .bind(&charge_key)
            .fetch_one(&pool)
            .await
            .expect("ledger row");

    // First switch-on: nothing was metered in this tick, and the charged event is
    // not written off.
    let on = meter_tick(&meter, &wallet, &nodes, true, 500, t0 + Duration::seconds(120)).await;
    assert_eq!(on.charging, Some(ChargingChange::Started { waived_events: 0 }));
    assert_eq!(waived_rows(&pool).await, 0);
    // The same tick's rating pass recovers it as already applied.
    assert_eq!(on.rating.expect("rating ran").recovered, 1);
    let row: (Option<String>, Option<i64>) =
        sqlx::query_as("SELECT waived_reason, transaction_id FROM mm_usage_events")
            .fetch_one(&pool)
            .await
            .expect("row");
    assert_eq!(row, (None, Some(tx_id)), "rated with its charge, not waived");
    assert_eq!(balance(&pool, alice).await, 1000 - 18, "and not charged twice");
    assert_eq!(on.unrated_backlog, Some(0));
});

// ── The order of the two halves ──────────────────────────────────────────────

// Sweep THEN rate, so this tick's own usage is charged this tick. The other order
// delays every charge by one interval for no benefit, which on a node torn down
// immediately after is a charge that never happens at all.
pg_test!(usage_recorded_this_tick_is_charged_this_tick, pool, {
    billable_broadcast(&pool, "b1", "@host:hs", 100_000).await;
    rate_card(&pool, 9).await;
    let (base, sw) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();

    meter_tick(&meter, &wallet, &nodes, true, 500, t0).await;
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB)]);
    let tick = meter_tick(&meter, &wallet, &nodes, true, 500, t0 + Duration::seconds(60)).await;

    assert_eq!(tick.sweep.events_written, 1);
    let r = tick.rating.expect("rating ran");
    assert_eq!(r.rated, 1, "the very usage this tick recorded");
    assert_eq!(r.charged_minor, 18);
    assert_eq!(tick.unrated_backlog, Some(0));
});

// ── Failure isolation across the seam ────────────────────────────────────────

// An empty wallet must not stop metering: the bytes are real and the debt is real,
// and a meter that stops when a wallet empties loses the record of what was owed.
pg_test!(an_empty_wallet_stops_the_charge_but_not_the_meter, pool, {
    billable_broadcast(&pool, "b1", "@broke:hs", 5).await;
    rate_card(&pool, 9).await;
    let (base, sw) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();

    meter_tick(&meter, &wallet, &nodes, true, 500, t0).await;
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB)]);
    let tick = meter_tick(&meter, &wallet, &nodes, true, 500, t0 + Duration::seconds(60)).await;

    assert_eq!(tick.sweep.events_written, 1, "the usage is still recorded");
    let r = tick.rating.expect("rating ran");
    assert_eq!(r.rated, 0);
    assert_eq!(r.insufficient_funds, vec!["b1"]);
    assert_eq!(balance(&pool, "@broke:hs").await, 5);
    assert_eq!(
        tick.unrated_backlog,
        Some(1),
        "the debt stays on the queue, to rate when the wallet is topped up"
    );
});

// One unreachable node must not stop the other being metered OR the queue being
// charged — a single bad node costing the fleet's revenue is FR-305f's whole point.
pg_test!(one_unreachable_node_costs_only_its_own_revenue, pool, {
    billable_broadcast(&pool, "b1", "@a:hs", 100_000).await;
    billable_broadcast(&pool, "b2", "@b:hs", 100_000).await;
    rate_card(&pool, 9).await;
    let (base_a, sw_a) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let (base_b, sw_b) = fake_switch(reading("e1", &[("stream-b2", 0)])).await;
    // ORDER MATTERS, and it is the whole test. With the healthy node first, an
    // implementation that aborts the sweep on the first failure passes every
    // assertion below — it had already polled node-a by the time node-b failed. The
    // failing node goes first so that "node-b was metered" can only be true if the
    // failure was isolated.
    let nodes = vec![node("node-a", &base_a), node("node-b", &base_b)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();

    meter_tick(&meter, &wallet, &nodes, true, 500, t0).await;
    *sw_a.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB)]);
    *sw_b.reading.lock().unwrap() = reading("e1", &[("stream-b2", TWO_GB)]);
    // node-a is the one that breaks, and it is first in the list.
    *sw_a.fail.lock().unwrap() = true;

    let tick = meter_tick(&meter, &wallet, &nodes, true, 500, t0 + Duration::seconds(60)).await;

    assert_eq!(
        tick.sweep.polled,
        vec!["node-b"],
        "the node AFTER the failure must still be metered"
    );
    assert_eq!(tick.sweep.unreachable.len(), 1);
    assert_eq!(tick.sweep.unreachable[0].0, "node-a");
    let r = tick.rating.expect("rating ran");
    assert_eq!(r.rated, 1, "node-b's usage is charged regardless");
    assert_eq!(balance(&pool, "@b:hs").await, 100_000 - 18);
    assert_eq!(balance(&pool, "@a:hs").await, 100_000, "nothing metered, nothing charged");
});

// ── Metered bytes are for calibration, so they must not double-count ──────────

// A second poll of an unchanged counter must add nothing — no usage and no bytes.
// This is the no-delta path, not the de-duplication path: the baseline advanced with
// the first write, so there is nothing to re-derive. The UNIQUE-constraint path is
// tested at `record_interval` itself, in mm-db, which is where that guard lives.
pg_test!(a_replayed_tick_adds_no_metered_bytes, pool, {
    billable_broadcast(&pool, "b1", "@host:hs", 100_000).await;
    let (base, sw) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();

    meter_tick(&meter, &wallet, &nodes, false, 500, t0).await;
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB)]);
    let first = meter_tick(&meter, &wallet, &nodes, false, 500, t0 + Duration::seconds(60)).await;
    assert_eq!(first.sweep.metered_bytes, vec![("origin".to_string(), TWO_GB)]);

    // Same reading again: the baseline has advanced, so there is no delta at all.
    let second = meter_tick(&meter, &wallet, &nodes, false, 500, t0 + Duration::seconds(120)).await;
    assert_eq!(second.sweep.events_written, 0);
    assert!(
        second.sweep.metered_bytes.is_empty(),
        "a tick that wrote nothing must report no bytes: {:?}",
        second.sweep.metered_bytes
    );
    assert_eq!(second.unrated_backlog, Some(1), "still the one event");
});

// Open-tier egress is the platform's cost, not nobody's (design §4.3, F5). It is
// written with payer 'platform_free', already rated, and never counted as a bill.
pg_test!(a_walletless_hosts_egress_is_recorded_as_platform_free_and_already_rated, pool, {
    walletless_broadcast(&pool, "b1", "@free:hs").await;
    let (base, sw) = fake_switch(reading("e1", &[("stream-b1", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();
    meter_tick(&meter, &wallet, &nodes, false, 500, t0).await;
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-b1", TWO_GB)]);
    let tick = meter_tick(&meter, &wallet, &nodes, false, 500, t0 + Duration::seconds(60)).await;

    assert_eq!(tick.sweep.events_written, 1);
    assert!(tick.sweep.unbillable.is_empty(), "a stream with a host is not unbillable");
    let (payer, rated, version, tx): (String, Option<chrono::DateTime<Utc>>, Option<i32>, Option<i64>) =
        sqlx::query_as(
            "SELECT payer, rated_at, rate_card_version, transaction_id
               FROM mm_usage_events WHERE broadcast_id = 'b1'",
        )
        .fetch_one(&pool)
        .await
        .expect("row");
    assert_eq!(payer, "platform_free");
    assert!(rated.is_some(), "written already rated");
    assert_eq!(version, Some(0), "no card exists, so provenance is 0");
    assert_eq!(tx, None);
    assert_eq!(tick.unrated_backlog, Some(0), "not a bill waiting to be sent");
});

// RF-5: a source whose broadcast does not exist at all stays unbillable, as today.
pg_test!(a_source_with_no_stream_row_is_still_unbillable, pool, {
    let (base, sw) = fake_switch(reading("e1", &[("stream-nope", 0)])).await;
    let nodes = vec![node("origin", &base)];
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    let t0 = Utc::now();
    meter_tick(&meter, &wallet, &nodes, false, 500, t0).await;
    *sw.reading.lock().unwrap() = reading("e1", &[("stream-nope", TWO_GB)]);
    let tick = meter_tick(&meter, &wallet, &nodes, false, 500, t0 + Duration::seconds(60)).await;
    assert_eq!(tick.sweep.events_written, 0);
    assert_eq!(tick.sweep.unbillable, vec!["stream-nope".to_string()]);
});

// ── GPU-minutes rate on the tick they are metered (FR-305i) ──────────────────

// The seam between the GPU sweep and the rater: a wallet transcoder's minutes are
// written AND charged by the same tick, so the ladder never judges a balance that
// is a tick behind the GPU it is paying for.
pg_test!(a_wallet_transcoders_minutes_are_metered_and_charged_in_one_tick, pool, {
    billable_broadcast(&pool, "b1", "@host:hs", 100_000).await;
    rate_card(&pool, 9).await;
    let gpu_price = 7;
    sqlx::query(
        "INSERT INTO mm_rate_card (version, currency, unit, price_minor)
         VALUES (1, 'eur', 'gpu_minute', $1) ON CONFLICT DO NOTHING",
    )
    .bind(gpu_price)
    .execute(&pool)
    .await
    .expect("gpu rate");
    let now = Utc::now();
    let meter = PgMeteringDb::new(pool.clone());
    let wallet = PgWalletDb::new(pool.clone());
    // Billing was switched on by an earlier tick, before the transcoder existed:
    // the tick that switches it on writes off what it meters itself.
    let on = meter_tick(&meter, &wallet, &[], true, 500, now - Duration::seconds(1)).await;
    assert_eq!(on.charging, Some(ChargingChange::Started { waived_events: 0 }));
    sqlx::query(
        "INSERT INTO mm_fleet_nodes (mm_node_id, flavor, ownership, provider, state, destroy_deadline, billing_started_at, funding)
         VALUES ('bc-b1-transcode-0', 'transcode', 'rented', 'dry-run', 'healthy', now() + interval '1 hour', $1, 'wallet')",
    )
    .bind(now - Duration::seconds(600))
    .execute(&pool)
    .await
    .expect("transcoder");

    let tick = meter_tick(&meter, &wallet, &[], true, 500, now).await;

    assert_eq!(tick.gpu.events_written, 1, "{:?}", tick.gpu.errors);
    let r = tick.rating.expect("billing on means a rating pass ran");
    assert!(r.rated >= 1, "{r:?}");
    let charge = mm_fleet::rating::charge_minor(10_000, gpu_price);
    assert!(charge > 0);
    assert_eq!(balance(&pool, "@host:hs").await, 100_000 - charge);
    assert_eq!(tick.unrated_backlog, Some(0));
});
