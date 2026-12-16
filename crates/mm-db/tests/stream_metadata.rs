//! Integration coverage for discovery metadata (V069, tasks A1+A2).
//!
//! Exercises `update_stream_metadata` / `force_stream_rating` against
//! live PostgreSQL. No-ops (skips) when `MM_DATABASE_URL` is unset, per
//! the repo pattern.

use mm_core::types::{RoomId, StreamId, UserId};
use mm_db::test_support::require_or_try_pool as try_pool;
use mm_db::{Database, PgDatabase};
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

#[tokio::test]
async fn metadata_round_trip_normalised_tags_and_forced_rating() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let db = PgDatabase::from_pool(pool.clone());
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let room = db
        .get_or_create_room(&RoomId(format!("!meta-{tag}:hs")))
        .await
        .expect("create room");
    let host = UserId(format!("@meta-host-{tag}:hs"));
    let stream = db
        .create_stream(room.id, &host, Some("meta"), "video", None, None, "core")
        .await
        .expect("create stream");
    let id = StreamId(stream.id.clone());

    // Defaults from the migration: no category, general rating.
    assert_eq!(stream.content_rating, "general");
    assert!(stream.tags.is_empty());

    // Categories are seeded by V069 with stable slugs.
    let categories = db.get_categories().await.expect("categories");
    let music = categories
        .iter()
        .find(|c| c.slug.as_deref() == Some("music"))
        .expect("seeded music category");

    let tags = mm_db::models::normalise_tags(&[
        " Live ".to_string(),
        "live".to_string(),
        "Music".to_string(),
        "a".to_string(),
        "b".to_string(),
        "c".to_string(),
        "d".to_string(),
    ]);
    assert_eq!(tags, vec!["live", "music", "a", "b", "c"]);

    let changed = db
        .update_stream_metadata(
            &id,
            Some(music.id),
            tags.clone(),
            Some("en".to_string()),
            Some("mature".to_string()),
            None,
        )
        .await
        .expect("set metadata");
    assert!(!changed, "no switch in the edit: nothing changed");

    let loaded = db
        .get_stream(&id)
        .await
        .expect("load stream")
        .expect("stream exists");
    assert_eq!(loaded.category_id, Some(music.id));
    assert_eq!(loaded.tags, tags);
    assert_eq!(loaded.language.as_deref(), Some("en"));
    assert_eq!(loaded.content_rating, "mature");
    assert!(!loaded.rating_forced);

    // A moderator forces the rating; the creator can no longer change it.
    db.force_stream_rating(&id, "general")
        .await
        .expect("force rating");
    let err = db
        .update_stream_metadata(
            &id,
            Some(music.id),
            tags.clone(),
            Some("en".to_string()),
            Some("mature".to_string()),
            Some(false),
        )
        .await
        .expect_err("forced rating must refuse creator change");
    assert!(
        format!("{err:?}").contains("forced"),
        "unexpected error: {err:?}"
    );

    let loaded = db
        .get_stream(&id)
        .await
        .expect("reload stream")
        .expect("stream exists");
    assert_eq!(loaded.content_rating, "general");
    assert!(loaded.rating_forced);
    assert!(
        loaded.discoverable,
        "the refused update wrote nothing, the switch included"
    );

    // Non-rating fields still update under a forced rating, the unlist switch too.
    let changed = db
        .update_stream_metadata(&id, None, vec!["x".to_string()], None, None, Some(false))
        .await
        .expect("metadata without rating still updates");
    assert!(changed, "true -> false is a change");
    let loaded = db
        .get_stream(&id)
        .await
        .expect("reload stream 2")
        .expect("stream exists");
    assert_eq!(loaded.tags, vec!["x"]);
    assert!(!loaded.discoverable);

    // The stored value again: no change.
    let changed = db
        .update_stream_metadata(&id, None, vec!["x".to_string()], None, None, Some(false))
        .await
        .expect("same switch");
    assert!(!changed, "false -> false is no change");

    // `None` keeps the switch as it is.
    let changed = db
        .update_stream_metadata(&id, None, vec!["y".to_string()], None, None, None)
        .await
        .expect("metadata without the switch");
    assert!(!changed);
    let loaded = db
        .get_stream(&id)
        .await
        .expect("reload stream 3")
        .expect("stream exists");
    assert!(!loaded.discoverable, "None keeps the stored value");
}
