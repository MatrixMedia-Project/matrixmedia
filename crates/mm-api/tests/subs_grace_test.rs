//! A failed renewal keeps access for the grace days, counted from the moment
//! the subscription went `past_due` (`mm_subscriptions.past_due_since`, owned
//! by a trigger), not from the period end Stripe moves forward on renewal.
//! Runs the three grace predicates (entitlement, tier gate, chat badges)
//! against Postgres; skipped without `MM_DATABASE_URL` like the other DB tests.

use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tokio::sync::Mutex;
use uuid::Uuid;

use mm_api::middleware::tier_gate;
use mm_core::permissions::TierPermissions;
use mm_db::badge_db;
use mm_db::test_support::require_or_try_pool as try_pool;
use mm_payment::entitlement::EntitlementService;

/// Every test holds this for its whole body: the migration runner re-applies
/// DDL, and DDL racing queries in one binary is the known 40P01 deadlock.
fn file_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

async fn ensure_migrations(pool: &PgPool) {
    static APPLIED: OnceLock<Mutex<bool>> = OnceLock::new();
    let mut applied = APPLIED.get_or_init(|| Mutex::new(false)).lock().await;
    if !*applied {
        mm_db::run_pg_migrations(pool).await.expect("migrations");
        *applied = true;
    }
}

struct Fixture {
    creator: String,
    subscriber: String,
    room: String,
    sub_id: Uuid,
}

/// A tier with full permissions plus one `active` subscription whose period
/// ends in 25 days (a freshly renewed month).
async fn fixture(pool: &PgPool) -> Fixture {
    let tag = Uuid::new_v4().simple().to_string();
    let creator = format!("@grace-creator-{tag}:test");
    let subscriber = format!("@grace-sub-{tag}:test");
    let room = format!("!grace-{tag}:test");
    let full = serde_json::to_value(TierPermissions::full_size_user_default()).unwrap();
    let tier_id: Uuid = sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, is_active)
         VALUES ($1, $2, 2, 'Gold', 999, 'usd', '[]'::jsonb, $3, true)
         RETURNING id",
    )
    .bind(&creator)
    .bind(&room)
    .bind(&full)
    .fetch_one(pool)
    .await
    .expect("seed tier");
    let sub_id: Uuid = sqlx::query_scalar(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status, current_period_end)
         VALUES ($1, $2, $3, $4, 'active', now() + interval '25 days')
         RETURNING id",
    )
    .bind(&subscriber)
    .bind(&creator)
    .bind(&room)
    .bind(tier_id)
    .fetch_one(pool)
    .await
    .expect("seed subscription");
    Fixture {
        creator,
        subscriber,
        room,
        sub_id,
    }
}

async fn cleanup(pool: &PgPool, f: &Fixture) {
    sqlx::query("DELETE FROM mm_subscriptions WHERE creator_user_id = $1")
        .bind(&f.creator)
        .execute(pool)
        .await
        .expect("cleanup subscriptions");
    sqlx::query("DELETE FROM mm_subscription_tiers WHERE creator_user_id = $1")
        .bind(&f.creator)
        .execute(pool)
        .await
        .expect("cleanup tiers");
}

async fn set_status(pool: &PgPool, f: &Fixture, status: &str) {
    sqlx::query("UPDATE mm_subscriptions SET status = $2, updated_at = now() WHERE id = $1")
        .bind(f.sub_id)
        .bind(status)
        .execute(pool)
        .await
        .expect("set status");
}

async fn past_due_since(pool: &PgPool, f: &Fixture) -> Option<DateTime<Utc>> {
    sqlx::query_scalar("SELECT past_due_since FROM mm_subscriptions WHERE id = $1")
        .bind(f.sub_id)
        .fetch_one(pool)
        .await
        .expect("read past_due_since")
}

/// Whether each of the three consumers grants access right now.
async fn grants(pool: &PgPool, f: &Fixture) -> (bool, bool, bool) {
    // A fresh service per call: its L1 cache would otherwise answer from the
    // previous state.
    let entitled = EntitlementService::new(pool.clone(), None, None)
        .check(&f.subscriber, &f.creator)
        .await
        .is_some();
    let gated = tier_gate::resolve_with_pool(pool, &f.subscriber, &f.creator, &f.room)
        .await
        .can_send;
    let badged = !badge_db::active_tier_badges(pool, &f.creator, &[f.subscriber.as_str()])
        .await
        .expect("badges")
        .is_empty();
    (entitled, gated, badged)
}

#[tokio::test]
async fn grace_ends_three_days_after_the_failure() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping grace_ends_three_days_after_the_failure");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = file_lock().lock().await;
    let f = fixture(&pool).await;

    assert_eq!(grants(&pool, &f).await, (true, true, true), "active");

    // The period end is 25 days out, yet the failure just happened: still
    // inside the 3 days.
    set_status(&pool, &f, "past_due").await;
    assert!(past_due_since(&pool, &f).await.is_some());
    assert_eq!(grants(&pool, &f).await, (true, true, true), "fresh failure");

    // Just inside the window.
    sqlx::query("UPDATE mm_subscriptions SET past_due_since = now() - interval '2 days 23 hours' WHERE id = $1")
        .bind(f.sub_id)
        .execute(&pool)
        .await
        .expect("age inside");
    assert_eq!(grants(&pool, &f).await, (true, true, true), "inside grace");

    // Past 3 days: the 25 days left on the period no longer matter.
    sqlx::query("UPDATE mm_subscriptions SET past_due_since = now() - interval '3 days 1 minute' WHERE id = $1")
        .bind(f.sub_id)
        .execute(&pool)
        .await
        .expect("age past grace");
    assert_eq!(grants(&pool, &f).await, (false, false, false), "grace over");

    cleanup(&pool, &f).await;
}

#[tokio::test]
async fn past_due_since_survives_a_resync() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping past_due_since_survives_a_resync");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = file_lock().lock().await;
    let f = fixture(&pool).await;

    set_status(&pool, &f, "past_due").await;
    // Age it so a reset to now() would be visible even at clock resolution.
    sqlx::query(
        "UPDATE mm_subscriptions SET past_due_since = now() - interval '1 day' WHERE id = $1",
    )
    .bind(f.sub_id)
    .execute(&pool)
    .await
    .expect("age");
    let t1 = past_due_since(&pool, &f).await.expect("set on failure");

    // A second payment_failed / subscription.updated re-writes the status.
    set_status(&pool, &f, "past_due").await;
    sqlx::query("UPDATE mm_subscriptions SET status = 'past_due', current_period_end = now() + interval '30 days' WHERE id = $1")
        .bind(f.sub_id)
        .execute(&pool)
        .await
        .expect("resync");
    assert_eq!(
        past_due_since(&pool, &f).await,
        Some(t1),
        "grace not extended"
    );

    cleanup(&pool, &f).await;
}

#[tokio::test]
async fn a_second_failure_starts_a_new_grace() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping a_second_failure_starts_a_new_grace");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = file_lock().lock().await;
    let f = fixture(&pool).await;

    set_status(&pool, &f, "past_due").await;
    sqlx::query(
        "UPDATE mm_subscriptions SET past_due_since = now() - interval '2 days' WHERE id = $1",
    )
    .bind(f.sub_id)
    .execute(&pool)
    .await
    .expect("age");
    let t1 = past_due_since(&pool, &f).await.expect("first failure");

    set_status(&pool, &f, "active").await;
    assert_eq!(past_due_since(&pool, &f).await, None, "recovery clears it");

    set_status(&pool, &f, "past_due").await;
    let t2 = past_due_since(&pool, &f).await.expect("second failure");
    assert!(t2 > t1, "a new grace starts: {t2} vs {t1}");

    cleanup(&pool, &f).await;
}
