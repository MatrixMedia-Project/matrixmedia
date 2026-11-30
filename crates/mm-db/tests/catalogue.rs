//! Integration coverage for the public catalogue (V070, task C1).
//!
//! Exercises `mm_db::catalog_db` against live PostgreSQL. No-ops when
//! `MM_DATABASE_URL` is unset, per the repo pattern.

use mm_db::catalog_db;
use mm_db::models::CatalogueEntry;
use mm_db::test_support::require_or_try_pool as try_pool;
use sqlx::PgPool;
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

fn entry(origin: &str, id: &str, kind: &str) -> CatalogueEntry {
    CatalogueEntry {
        origin_server: origin.to_string(),
        kind: kind.to_string(),
        resource_id: id.to_string(),
        room_id: Some("!room:test".to_string()),
        host_user_id: Some("@host:test".to_string()),
        title: Some("Catalogue test".to_string()),
        category_slug: Some("music".to_string()),
        tags: vec!["live".to_string()],
        language: Some("en".to_string()),
        content_rating: "general".to_string(),
        min_tier_level: None,
        status: if kind == "live" { "live" } else { "available" }.to_string(),
        thumbnail_hint: None,
        viewer_count: 3,
        provenance: "local".to_string(),
        updated_at: chrono::Utc::now(),
    }
}

#[tokio::test]
async fn catalogue_upsert_tombstone_expire() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let origin = format!("catalogue-{}.test", uuid::Uuid::new_v4().simple());

    catalog_db::upsert_entry(&pool, &entry(&origin, "s1", "live"))
        .await
        .expect("upsert live");
    catalog_db::upsert_entry(&pool, &entry(&origin, "r1", "vod"))
        .await
        .expect("upsert vod");

    let since = chrono::Utc::now() - chrono::Duration::minutes(5);
    let rows = catalog_db::list_since(&pool, since, 100).await.expect("list");
    let mine: Vec<_> = rows.iter().filter(|r| r.origin_server == origin).collect();
    assert_eq!(mine.len(), 2);

    // Upsert replaces in place (no duplicate).
    let mut changed = entry(&origin, "s1", "live");
    changed.title = Some("Changed".to_string());
    catalog_db::upsert_entry(&pool, &changed).await.expect("re-upsert");
    let rows = catalog_db::list_since(&pool, since, 100).await.expect("list 2");
    let mine: Vec<_> = rows.iter().filter(|r| r.origin_server == origin).collect();
    assert_eq!(mine.len(), 2);
    assert!(mine.iter().any(|r| r.title.as_deref() == Some("Changed")));

    // Tombstone removes exactly one.
    catalog_db::tombstone(&pool, &origin, "live", "s1")
        .await
        .expect("tombstone");
    let rows = catalog_db::list_since(&pool, since, 100).await.expect("list 3");
    assert_eq!(
        rows.iter().filter(|r| r.origin_server == origin).count(),
        1
    );

    // Expire: a live row backdated past the TTL disappears, VOD stays.
    catalog_db::upsert_entry(&pool, &entry(&origin, "s2", "live"))
        .await
        .expect("upsert s2");
    sqlx::query(
        "UPDATE mm_public_catalogue SET updated_at = now() - interval '2 hours'
         WHERE origin_server = $1",
    )
    .bind(&origin)
    .execute(&pool)
    .await
    .expect("backdate");
    let expired = catalog_db::expire_live(&pool, 600).await.expect("expire");
    assert!(expired >= 1);
    let rows = catalog_db::list_since(
        &pool,
        chrono::Utc::now() - chrono::Duration::days(2),
        100,
    )
    .await
    .expect("list 4");
    let mine: Vec<_> = rows.iter().filter(|r| r.origin_server == origin).collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].kind, "vod");
}
