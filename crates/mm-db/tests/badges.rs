//! Chat badge data (V075, TWITCH-63/64): active-tier lookup honours
//! status and period end; opt-out prefs round-trip and batch-filter.
//! Runs against PostgreSQL (`MM_DATABASE_URL`).

use std::sync::OnceLock;

use sqlx::PgPool;
use tokio::sync::Mutex;

use mm_db::badge_db;
use mm_db::test_support::require_or_try_pool as try_pool;

async fn ensure_migrations(pool: &PgPool) {
    static MIGRATIONS: OnceLock<Mutex<bool>> = OnceLock::new();
    let cell = MIGRATIONS.get_or_init(|| Mutex::new(false));
    let mut applied = cell.lock().await;
    if !*applied {
        mm_db::run_pg_migrations(pool)
            .await
            .expect("migrations should apply cleanly");
        *applied = true;
    }
}

fn uniq(tag: &str) -> String {
    format!("@bdg-{tag}-{}:test", uuid::Uuid::new_v4().simple())
}

async fn seed_tier(pool: &PgPool, creator: &str) -> uuid::Uuid {
    let tier_id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO mm_subscription_tiers (id, creator_user_id, name, price_cents, tier_level, badge_url)
         VALUES ($1, $2, 'Gold', 999, 3, 'https://example.com/gold.png')",
    )
    .bind(tier_id)
    .bind(creator)
    .execute(pool)
    .await
    .expect("seed tier");
    tier_id
}

async fn seed(pool: &PgPool, creator: &str, tier_id: uuid::Uuid, sub: &str, status: &str, period_end_offset_days: i64) {
    sqlx::query(
        "INSERT INTO mm_subscriptions (id, subscriber_user_id, creator_user_id, tier_id, status, current_period_end)
         VALUES ($1, $2, $3, $4, $5, now() + ($6 || ' days')::interval)",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(sub)
    .bind(creator)
    .bind(tier_id)
    .bind(status)
    .bind(period_end_offset_days.to_string())
    .execute(pool)
    .await
    .expect("seed subscription");
}

async fn cleanup(pool: &PgPool, creator: &str, users: &[&str]) {
    sqlx::query("DELETE FROM mm_subscriptions WHERE creator_user_id = $1")
        .bind(creator)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM mm_subscription_tiers WHERE creator_user_id = $1")
        .bind(creator)
        .execute(pool)
        .await
        .unwrap();
    for u in users {
        sqlx::query("DELETE FROM mm_badge_prefs WHERE user_id = $1")
            .bind(u)
            .execute(pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn active_badges_and_opt_out() {
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let creator = uniq("creator");
    let active = uniq("active");
    let cancelled = uniq("cancelled");
    let lapsed = uniq("lapsed");
    let other_creator = uniq("other");

    let tier = seed_tier(&pool, &creator).await;
    seed(&pool, &creator, tier, &active, "active", 30).await;
    seed(&pool, &creator, tier, &cancelled, "cancelled", 30).await;
    seed(&pool, &creator, tier, &lapsed, "active", -1).await; // period ran out
    let tier2 = seed_tier(&pool, &other_creator).await;
    seed(&pool, &other_creator, tier2, &active, "active", 30).await;

    let badges = badge_db::active_tier_badges(
        &pool,
        &creator,
        &[active.as_str(), cancelled.as_str(), lapsed.as_str()],
    )
    .await
    .unwrap();
    assert_eq!(badges.len(), 1, "only the live subscription badges: {badges:?}");
    assert_eq!(badges[0].subscriber_user_id, active);
    assert_eq!(badges[0].tier_name, "Gold");
    assert_eq!(badges[0].tier_level, 3);
    assert_eq!(badges[0].badge_url.as_deref(), Some("https://example.com/gold.png"));

    // Opt-out: default visible, hide, batch filter, restore.
    assert!(!badge_db::hides_tier_badge(&pool, &active).await.unwrap());
    badge_db::set_hide_tier_badge(&pool, &active, true).await.unwrap();
    assert!(badge_db::hides_tier_badge(&pool, &active).await.unwrap());
    assert_eq!(
        badge_db::hidden_users(&pool, &[active.as_str(), cancelled.as_str()])
            .await
            .unwrap(),
        vec![active.clone()]
    );
    badge_db::set_hide_tier_badge(&pool, &active, false).await.unwrap();
    assert!(!badge_db::hides_tier_badge(&pool, &active).await.unwrap());

    cleanup(&pool, &creator, &[active.as_str(), cancelled.as_str(), lapsed.as_str()]).await;
    cleanup(&pool, &other_creator, &[]).await;
}
