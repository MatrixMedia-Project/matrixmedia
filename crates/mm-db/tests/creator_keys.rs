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

use mm_db::creator_keys::{self, NewCreatorKey};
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

fn scopes(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn ingest_key(label: &str) -> NewCreatorKey {
    NewCreatorKey {
        label: label.into(),
        scopes: scopes(&["ingest.publish"]),
        default_room_id: Some("!room:test".into()),
        expires_at: None,
    }
}

/// Mint and store a key the way the create handler does.
async fn mint(
    pool: &PgPool,
    creator: &str,
    new: &NewCreatorKey,
) -> (creator_keys::CreatorKeyRow, ingest_db::GeneratedKey) {
    let key = creator_keys::generate_scoped_key(&new.scopes);
    let row = creator_keys::create_key(pool, creator, &key, new)
        .await
        .expect("create");
    (row, key)
}

async fn stored_hash(pool: &PgPool, id: uuid::Uuid) -> String {
    sqlx::query_scalar("SELECT key_hash FROM mm_creator_keys WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("stored hash")
}

async fn set_expires(pool: &PgPool, id: uuid::Uuid, interval: &str) {
    // Time travel by row edit, never by sleeping.
    sqlx::query(&format!(
        "UPDATE mm_creator_keys SET expires_at = now() + interval '{interval}' WHERE id = $1"
    ))
    .bind(id)
    .execute(pool)
    .await
    .expect("set expires_at");
}

#[tokio::test]
async fn create_and_list_store_only_the_hash() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let creator = "@ck-create:test";
    cleanup(&pool, creator).await;

    let (row, key) = mint(&pool, creator, &ingest_key("OBS bridge")).await;
    assert_eq!(row.creator_user_id, creator);
    assert_eq!(row.label, "OBS bridge");
    assert_eq!(row.scopes, scopes(&["ingest.publish"]));
    assert_eq!(row.default_room_id.as_deref(), Some("!room:test"));
    assert_eq!(row.key_prefix, key.plaintext[..16]);
    assert!(row.plugin_id.is_none() && row.revoked_at.is_none() && row.last_used_at.is_none());

    let analytics = NewCreatorKey {
        label: "Stats".into(),
        scopes: scopes(&["analytics.read"]),
        default_room_id: None,
        expires_at: None,
    };
    let (_, akey) = mint(&pool, creator, &analytics).await;
    assert!(akey.plaintext.starts_with("mm_key_"));

    // Hashed at rest: 64-hex SHA-256, and no column holds a plaintext.
    let stored = stored_hash(&pool, row.id).await;
    assert_eq!(stored, ingest_db::hash_key(&key.plaintext));
    assert_eq!(stored.len(), 64);
    let all: Vec<String> = sqlx::query(
        "SELECT concat_ws('|', id::text, creator_user_id, label, key_hash, key_prefix, scopes,
                default_room_id, plugin_id) AS v
         FROM mm_creator_keys WHERE creator_user_id = $1",
    )
    .bind(creator)
    .fetch_all(&pool)
    .await
    .expect("rows")
    .iter()
    .map(|r| r.get::<String, _>("v"))
    .collect();
    for v in &all {
        assert!(!v.contains(&key.plaintext) && !v.contains(&akey.plaintext));
    }

    // The list carries both, newest first, and never a hash.
    let list = creator_keys::list_for_creator(&pool, creator)
        .await
        .expect("list");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].label, "Stats");
    assert_eq!(list[1].id, row.id);
    let rendered = format!("{list:?}");
    assert!(!rendered.contains(&stored));
    assert!(!rendered.contains(&key.plaintext));

    cleanup(&pool, creator).await;
}

#[tokio::test]
async fn rotate_kills_the_old_hash_and_revives() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let creator = "@ck-rotate:test";
    cleanup(&pool, creator).await;

    let (row, k1) = mint(&pool, creator, &ingest_key("Phone")).await;
    let hit = creator_keys::resolve_labelled_key(&pool, &k1.plaintext)
        .await
        .expect("resolve")
        .expect("active key resolves");
    assert_eq!(hit.id, row.id);

    let k2 = creator_keys::generate_scoped_key(&row.scopes);
    let rotated = creator_keys::rotate_key(&pool, creator, row.id, &k2)
        .await
        .expect("rotate")
        .expect("owned row rotates");
    assert_eq!(rotated.id, row.id);
    assert_eq!(rotated.key_prefix, k2.plaintext[..16]);
    assert!(
        creator_keys::resolve_labelled_key(&pool, &k1.plaintext)
            .await
            .expect("resolve old")
            .is_none()
    );
    assert!(
        creator_keys::resolve_labelled_key(&pool, &k2.plaintext)
            .await
            .expect("resolve new")
            .is_some()
    );

    // Rotate clears a revocation and the last-used stamp.
    creator_keys::touch_labelled_last_used(&pool, row.id)
        .await
        .expect("touch");
    assert!(
        creator_keys::revoke_key(&pool, creator, row.id)
            .await
            .expect("revoke")
    );
    let k3 = creator_keys::generate_scoped_key(&row.scopes);
    let revived = creator_keys::rotate_key(&pool, creator, row.id, &k3)
        .await
        .expect("rotate revoked")
        .expect("owned");
    assert!(revived.revoked_at.is_none() && revived.last_used_at.is_none());
    assert!(
        creator_keys::resolve_labelled_key(&pool, &k3.plaintext)
            .await
            .expect("resolve")
            .is_some()
    );

    cleanup(&pool, creator).await;
}

#[tokio::test]
async fn revoke_is_idempotent_and_owner_scoped() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let creator = "@ck-revoke:test";
    let other = "@ck-revoke-other:test";
    cleanup(&pool, creator).await;
    cleanup(&pool, other).await;

    let (row, key) = mint(&pool, creator, &ingest_key("Bridge")).await;

    // Another creator can neither see, rotate nor revoke it.
    assert!(
        creator_keys::get_owned(&pool, other, row.id)
            .await
            .expect("get")
            .is_none()
    );
    let stolen = creator_keys::generate_scoped_key(&row.scopes);
    assert!(
        creator_keys::rotate_key(&pool, other, row.id, &stolen)
            .await
            .expect("rotate")
            .is_none()
    );
    assert!(
        !creator_keys::revoke_key(&pool, other, row.id)
            .await
            .expect("revoke")
    );
    assert!(
        !creator_keys::revoke_key(&pool, creator, uuid::Uuid::new_v4())
            .await
            .expect("revoke unknown")
    );
    assert_eq!(
        stored_hash(&pool, row.id).await,
        ingest_db::hash_key(&key.plaintext)
    );
    assert_eq!(
        creator_keys::get_owned(&pool, creator, row.id)
            .await
            .expect("get"),
        Some(row.clone())
    );

    assert!(
        creator_keys::revoke_key(&pool, creator, row.id)
            .await
            .expect("revoke")
    );
    assert!(
        creator_keys::revoke_key(&pool, creator, row.id)
            .await
            .expect("revoke again")
    );
    assert!(
        creator_keys::resolve_labelled_key(&pool, &key.plaintext)
            .await
            .expect("resolve")
            .is_none()
    );
    let listed = creator_keys::list_for_creator(&pool, creator)
        .await
        .expect("list");
    assert_eq!(listed.len(), 1, "revoked rows are retained");
    assert_eq!(listed[0].state(chrono::Utc::now()).as_str(), "revoked");

    cleanup(&pool, creator).await;
    cleanup(&pool, other).await;
}

#[tokio::test]
async fn expired_is_not_resolved_and_not_counted() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let creator = "@ck-expired:test";
    cleanup(&pool, creator).await;

    let (a, ka) = mint(&pool, creator, &ingest_key("A")).await;
    let (b, _) = mint(&pool, creator, &ingest_key("B")).await;
    let (c, _) = mint(&pool, creator, &ingest_key("C")).await;
    set_expires(&pool, b.id, "1 hour").await;
    assert_eq!(
        creator_keys::count_active(&pool, creator)
            .await
            .expect("count"),
        3
    );

    set_expires(&pool, a.id, "-1 second").await;
    assert!(
        creator_keys::resolve_labelled_key(&pool, &ka.plaintext)
            .await
            .expect("resolve")
            .is_none()
    );
    creator_keys::revoke_key(&pool, creator, c.id)
        .await
        .expect("revoke");
    assert_eq!(
        creator_keys::count_active(&pool, creator)
            .await
            .expect("count"),
        1
    );

    let a_now = creator_keys::get_owned(&pool, creator, a.id)
        .await
        .expect("get")
        .expect("owned");
    assert_eq!(a_now.state(chrono::Utc::now()).as_str(), "expired");

    // The rotate UPDATE refuses an expired row in the same statement, so the
    // old hash survives and no dead-on-arrival key is minted.
    let before = stored_hash(&pool, a.id).await;
    let fresh = creator_keys::generate_scoped_key(&scopes(&["ingest.publish"]));
    assert!(
        creator_keys::rotate_key(&pool, creator, a.id, &fresh)
            .await
            .expect("rotate")
            .is_none(),
        "expired row must not rotate"
    );
    assert_eq!(stored_hash(&pool, a.id).await, before);

    cleanup(&pool, creator).await;
}

#[tokio::test]
async fn concurrent_rotates_leave_exactly_one_new_hash() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let creator = "@ck-race:test";
    cleanup(&pool, creator).await;

    let (row, old) = mint(&pool, creator, &ingest_key("Race")).await;
    let k1 = creator_keys::generate_scoped_key(&row.scopes);
    let k2 = creator_keys::generate_scoped_key(&row.scopes);
    let (r1, r2) = tokio::join!(
        creator_keys::rotate_key(&pool, creator, row.id, &k1),
        creator_keys::rotate_key(&pool, creator, row.id, &k2),
    );
    assert!(r1.expect("rotate 1").is_some() && r2.expect("rotate 2").is_some());

    let stored = stored_hash(&pool, row.id).await;
    let h1 = ingest_db::hash_key(&k1.plaintext);
    let h2 = ingest_db::hash_key(&k2.plaintext);
    assert!(
        stored == h1 || stored == h2,
        "final hash is one of the two new keys"
    );
    let resolving = [&old, &k1, &k2]
        .iter()
        .filter(|k| stored == ingest_db::hash_key(&k.plaintext))
        .count();
    assert_eq!(resolving, 1);
    assert!(
        creator_keys::resolve_labelled_key(&pool, &old.plaintext)
            .await
            .expect("resolve old")
            .is_none()
    );

    cleanup(&pool, creator).await;
}

#[tokio::test]
async fn touch_stamps_only_that_row() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let creator = "@ck-touch:test";
    cleanup(&pool, creator).await;

    let primary = ingest_db::generate_key();
    ingest_db::upsert_key(&pool, creator, &primary, Some("!room:test"))
        .await
        .expect("primary");
    let (a, _) = mint(&pool, creator, &ingest_key("A")).await;
    let (b, _) = mint(&pool, creator, &ingest_key("B")).await;

    creator_keys::touch_labelled_last_used(&pool, a.id)
        .await
        .expect("touch");

    let get = |id| {
        let pool = pool.clone();
        async move {
            creator_keys::get_owned(&pool, creator, id)
                .await
                .expect("get")
                .expect("owned")
        }
    };
    assert!(get(a.id).await.last_used_at.is_some());
    assert!(get(b.id).await.last_used_at.is_none());
    let primary_row = ingest_db::get_for_creator(&pool, creator)
        .await
        .expect("primary row")
        .expect("exists");
    assert!(primary_row.last_used_at.is_none());

    cleanup(&pool, creator).await;
}
