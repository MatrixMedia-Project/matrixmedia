//! Overlay tokens + event queue (V074, TWITCH-58/59): hash-only storage,
//! rotation/revocation resolution, kind-filtered cursor reads.
//! Runs against PostgreSQL (`MM_DATABASE_URL`).

use std::sync::OnceLock;

use sqlx::PgPool;
use tokio::sync::Mutex;

use mm_db::overlay_db;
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

fn creator(tag: &str) -> String {
    format!("@ov-{tag}-{}:test", uuid::Uuid::new_v4().simple())
}

#[tokio::test]
async fn token_lifecycle_resolve_rotate_revoke() {
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let c = creator("life");

    // No token yet.
    assert!(overlay_db::get_for_creator(&pool, &c).await.unwrap().is_none());
    assert!(overlay_db::resolve_token(&pool, &overlay_db::generate_token().plaintext)
        .await
        .unwrap()
        .is_none());

    // Create: plaintext resolves, hash-only row is stored.
    let tok = overlay_db::generate_token();
    assert!(overlay_db::is_well_formed(&tok.plaintext));
    let row = overlay_db::upsert_token(&pool, &c, &tok, Some("!room:test"))
        .await
        .unwrap();
    assert_eq!(row.creator_user_id, c);
    assert_eq!(row.room_id.as_deref(), Some("!room:test"));
    let resolved = overlay_db::resolve_token(&pool, &tok.plaintext)
        .await
        .unwrap()
        .expect("fresh token resolves");
    assert_eq!(resolved.creator_user_id, c);

    // The raw token is not what is stored: resolving with the hash fails.
    assert!(overlay_db::resolve_token(&pool, &tok.token_hash)
        .await
        .unwrap()
        .is_none());

    // Rotation: old plaintext dies, new one resolves.
    let tok2 = overlay_db::generate_token();
    overlay_db::upsert_token(&pool, &c, &tok2, None).await.unwrap();
    assert!(overlay_db::resolve_token(&pool, &tok.plaintext)
        .await
        .unwrap()
        .is_none());
    assert!(overlay_db::resolve_token(&pool, &tok2.plaintext)
        .await
        .unwrap()
        .is_some());

    // Revoke: resolution stops; revoke is idempotent.
    assert!(overlay_db::revoke(&pool, &c).await.unwrap());
    assert!(overlay_db::resolve_token(&pool, &tok2.plaintext)
        .await
        .unwrap()
        .is_none());
    assert!(overlay_db::revoke(&pool, &c).await.unwrap());
    assert!(!overlay_db::revoke(&pool, &creator("ghost")).await.unwrap());
}

#[tokio::test]
async fn config_update_and_event_cursor() {
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let c = creator("cfg");
    let tok = overlay_db::generate_token();
    overlay_db::upsert_token(&pool, &c, &tok, None).await.unwrap();

    assert!(overlay_db::update_config(
        &pool,
        &c,
        Some("tip,test"),
        Some(&serde_json::json!({"theme": "gold", "min_amount_cents": 100})),
        Some(Some("!chan:test")),
    )
    .await
    .unwrap());
    let row = overlay_db::get_for_creator(&pool, &c)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.kinds, "tip,test");
    assert_eq!(row.settings["theme"], "gold");
    assert_eq!(row.room_id.as_deref(), Some("!chan:test"));
    assert!(!overlay_db::update_config(&pool, &creator("ghost"), Some("tip"), None, None)
        .await
        .unwrap());

    // Events: cursor + kind filter + creator isolation.
    let other = creator("other");
    let p = serde_json::json!({"donor_display_name": "Bob", "amount_cents": 500});
    let id1 = overlay_db::append_event(&pool, &c, "tip", &p).await.unwrap();
    let _id2 = overlay_db::append_event(&pool, &c, "subscription", &p)
        .await
        .unwrap();
    let id3 = overlay_db::append_event(&pool, &c, "tip", &p).await.unwrap();
    overlay_db::append_event(&pool, &other, "tip", &p).await.unwrap();

    let tips = overlay_db::events_after(&pool, &c, 0, &["tip"], 10)
        .await
        .unwrap();
    assert_eq!(tips.iter().map(|e| e.id).collect::<Vec<_>>(), vec![id1, id3]);
    let after = overlay_db::events_after(&pool, &c, id1, &["tip", "subscription"], 10)
        .await
        .unwrap();
    assert_eq!(after.len(), 2);
    assert_eq!(overlay_db::latest_event_id(&pool, &c).await.unwrap(), id3);
    assert_eq!(
        overlay_db::latest_event_id(&pool, &creator("none")).await.unwrap(),
        0
    );
}
