//! Integration coverage for labelled scoped creator keys (V080).
//!
//! Exercises the V080 migration and `mm_db::creator_keys` against live
//! PostgreSQL: the same SQL the `creator::` labelled-key handlers and the
//! internal resolve handler run. Skips without `MM_DATABASE_URL`, fails loudly
//! with `MM_REQUIRE_DB` (via `mm_db::test_support`).
//!
//! Every test holds the file-wide [`lock`]: one of them re-executes V080 with
//! `sqlx::raw_sql`, which runs as one implicit transaction holding its DDL
//! locks to the end, and a parallel test touching the same tables deadlocks
//! (40P01) under full-suite load.

use mm_db::ingest_db;
use mm_db::test_support::require_or_try_pool as try_pool;
use sqlx::{PgPool, Row};
use std::sync::OnceLock;
use tokio::sync::Mutex;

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

fn lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

async fn cleanup(pool: &PgPool, creator: &str) {
    sqlx::query("DELETE FROM mm_creator_keys WHERE creator_user_id = $1")
        .bind(creator)
        .execute(pool)
        .await
        .expect("cleanup labelled keys");
    sqlx::query("DELETE FROM mm_ingest_keys WHERE creator_user_id = $1")
        .bind(creator)
        .execute(pool)
        .await
        .expect("cleanup primary key");
}

/// V080 re-runs cleanly (IF NOT EXISTS throughout) and never touches the
/// primary key table: a pre-existing `mm_ingest_keys` row keeps its count and
/// hash across two more applications of the migration.
#[tokio::test]
async fn v080_is_idempotent_and_leaves_primary_keys_untouched() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let creator = "@ck-v080:test";
    cleanup(&pool, creator).await;

    let primary = ingest_db::generate_key();
    ingest_db::upsert_key(&pool, creator, &primary, Some("!room:test"))
        .await
        .expect("primary key");

    let snapshot = |pool: PgPool| async move {
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_ingest_keys")
            .fetch_one(&pool)
            .await
            .expect("count primary keys");
        let hash: String =
            sqlx::query_scalar("SELECT key_hash FROM mm_ingest_keys WHERE creator_user_id = $1")
                .bind(creator)
                .fetch_one(&pool)
                .await
                .expect("primary hash");
        (count, hash)
    };
    let before = snapshot(pool.clone()).await;

    let v080 = include_str!("../migrations/V080__creator_keys.sql");
    for _ in 0..2 {
        sqlx::raw_sql(v080)
            .execute(&pool)
            .await
            .expect("V080 must re-run cleanly");
    }

    assert_eq!(snapshot(pool.clone()).await, before);
    assert_eq!(before.1, ingest_db::hash_key(&primary.plaintext));

    // The table V080 creates has no plaintext column, by design.
    let columns: Vec<String> = sqlx::query(
        "SELECT column_name::text AS c FROM information_schema.columns
         WHERE table_schema = 'public' AND table_name = 'mm_creator_keys'
         ORDER BY ordinal_position",
    )
    .fetch_all(&pool)
    .await
    .expect("columns")
    .iter()
    .map(|r| r.get::<String, _>("c"))
    .collect();
    assert_eq!(
        columns,
        [
            "id",
            "creator_user_id",
            "label",
            "key_hash",
            "key_prefix",
            "scopes",
            "default_room_id",
            "plugin_id",
            "created_at",
            "last_used_at",
            "expires_at",
            "revoked_at",
        ]
    );

    cleanup(&pool, creator).await;
}
