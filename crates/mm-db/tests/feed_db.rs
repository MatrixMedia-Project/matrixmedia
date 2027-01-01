//! Integration tests for `mm_db::feed_db` against a live PostgreSQL.
//!
//! Mirrors the announcements integration-test scaffolding: each test gets a
//! PgPool from `MM_DATABASE_URL`, applies migrations once, and runs with a
//! process-global mutex so parallel tests don't observe each other's writes.

use serde_json::json;
use sqlx::PgPool;
use std::sync::OnceLock;
use tokio::sync::Mutex;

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

async fn truncate_feed_items(pool: &PgPool) {
    sqlx::query("DELETE FROM mm_feed_items")
        .execute(pool)
        .await
        .expect("delete all feed items");
}

fn feed_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Deterministic id derived from (user_id, event_id) — same shape we'll use
/// in production. Keeps the tests independent of internal helpers while
/// still giving the unique-constraint a real lever to push against.
fn deterministic_id(user_id: &str, event_id: &str) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(user_id.as_bytes());
    hasher.update(b"|");
    hasher.update(event_id.as_bytes());
    hasher.finalize().to_vec()
}

#[tokio::test]
async fn test_insert_feed_item_dedup() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping test_insert_feed_item_dedup");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = feed_lock().lock().await;
    truncate_feed_items(&pool).await;

    let user = "@alice:localhost";
    let event_id = "$evt-dedup-1";
    let id = deterministic_id(user, event_id);
    let payload = json!({"hello": "world"});

    mm_db::feed_db::insert_feed_item(
        &pool,
        &id,
        user,
        "!room:localhost",
        event_id,
        "broadcast.started",
        1_700_000_000_000,
        "matrix.localhost",
        &payload,
    )
    .await
    .expect("first insert should succeed");

    // Second insert with same id should be a no-op via ON CONFLICT DO NOTHING.
    mm_db::feed_db::insert_feed_item(
        &pool,
        &id,
        user,
        "!room:localhost",
        event_id,
        "broadcast.started",
        1_700_000_000_000,
        "matrix.localhost",
        &payload,
    )
    .await
    .expect("second insert must not error");

    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM mm_feed_items WHERE user_id = $1")
        .bind(user)
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(count.0, 1, "duplicate insert must not produce a second row");
}

#[tokio::test]
async fn test_feed_pagination_cursor_no_gap() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping test_feed_pagination_cursor_no_gap");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = feed_lock().lock().await;
    truncate_feed_items(&pool).await;

    let user = "@bob:localhost";
    let room = "!room-page:localhost";

    // Insert 5 rows with increasing ts. We page-2-then-3 and assert union == all.
    for i in 0..5 {
        let event_id = format!("$evt-page-{i}");
        let id = deterministic_id(user, &event_id);
        mm_db::feed_db::insert_feed_item(
            &pool,
            &id,
            user,
            room,
            &event_id,
            "broadcast.started",
            1_700_000_000_000 + (i as i64),
            "matrix.localhost",
            &json!({"i": i}),
        )
        .await
        .expect("insert");
    }

    // Page 1: limit 2.
    let page1 = mm_db::feed_db::get_feed_items(
        &pool,
        user,
        None,
        2,
        &[],
        None,
        &[],
    )
    .await
    .expect("page 1");
    assert_eq!(page1.items.len(), 2, "page 1 should return 2 items");
    let cursor1 = page1.next.expect("page 1 should have a next cursor");

    // Page 2 from cursor — expect the remaining 3 (limit 10 to be safe).
    let page2 = mm_db::feed_db::get_feed_items(
        &pool,
        user,
        Some(mm_db::feed_db::FeedCursor::decode(&cursor1).expect("decode cursor")),
        10,
        &[],
        None,
        &[],
    )
    .await
    .expect("page 2");
    assert_eq!(page2.items.len(), 3, "page 2 should return remaining 3 items");
    assert!(page2.next.is_none(), "no further pages expected");

    // Union must be all 5 distinct event_ids, no overlap.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for it in page1.items.iter().chain(page2.items.iter()) {
        assert!(seen.insert(it.event_id.clone()), "duplicate event across pages");
    }
    assert_eq!(seen.len(), 5, "union of pages must equal full set");
}

#[tokio::test]
async fn test_mark_seen_idempotent() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping test_mark_seen_idempotent");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = feed_lock().lock().await;
    truncate_feed_items(&pool).await;

    let user = "@carol:localhost";
    let event_id = "$evt-seen";
    let id = deterministic_id(user, event_id);
    mm_db::feed_db::insert_feed_item(
        &pool,
        &id,
        user,
        "!room-seen:localhost",
        event_id,
        "post",
        1_700_000_000_000,
        "matrix.localhost",
        &json!({}),
    )
    .await
    .expect("insert");

    // First mark — sets seen_at.
    mm_db::feed_db::mark_seen(&pool, user, &[id.clone()])
        .await
        .expect("first mark_seen");
    // Second mark — must be a no-op (no error, no panic).
    mm_db::feed_db::mark_seen(&pool, user, &[id.clone()])
        .await
        .expect("second mark_seen idempotent");

    let row: (Option<i64>,) =
        sqlx::query_as("SELECT seen_at FROM mm_feed_items WHERE user_id = $1 AND id = $2")
            .bind(user)
            .bind(&id)
            .fetch_one(&pool)
            .await
            .expect("query seen_at");
    assert!(row.0.is_some(), "seen_at must be populated after mark_seen");
}

async fn card(pool: &PgPool, user: &str, room: &str, event_id: &str, kind: &str, ts: i64, payload: serde_json::Value) {
    mm_db::feed_db::insert_feed_item(
        pool,
        &deterministic_id(user, event_id),
        user,
        room,
        event_id,
        kind,
        ts,
        "hs",
        &payload,
    )
    .await
    .expect("insert card");
}

async fn cards_of(pool: &PgPool, user: &str, limit: i64) -> Vec<String> {
    mm_db::feed_db::get_feed_items(pool, user, None, limit, &[], None, &[])
        .await
        .expect("read feed")
        .items
        .into_iter()
        .map(|i| i.event_id)
        .collect()
}

/// A broadcast with both of its start events, as go-live leaves it.
async fn broadcast(pool: &PgPool, room: &str, host: &str, tag: &str) -> String {
    use mm_db::Database;
    let db = mm_db::PgDatabase::from_pool(pool.clone());
    let row = db
        .get_or_create_room(&mm_core::types::RoomId(room.to_string()))
        .await
        .expect("room");
    let stream = db
        .create_stream(row.id, &mm_core::types::UserId(host.to_string()), Some("live"), "video", None, None, "core")
        .await
        .expect("stream");
    let id = mm_core::types::StreamId(stream.id.clone());
    db.set_stream_state_event_id(&id, &format!("$start-{tag}")).await.expect("start id");
    db.set_stream_current_state_event_id(&id, &format!("$start-new-{tag}"))
        .await
        .expect("current start id");
    stream.id
}

/// The player refuses somebody the host has blocked, so the feed does not offer them the broadcast.
#[tokio::test]
async fn the_feed_leaves_out_a_host_who_has_blocked_the_reader() {
    use mm_db::Database;
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping the_feed_leaves_out_a_host_who_has_blocked_the_reader");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = feed_lock().lock().await;
    truncate_feed_items(&pool).await;
    let db = mm_db::PgDatabase::from_pool(pool.clone());

    let tag = uuid::Uuid::new_v4().simple().to_string();
    let (reader, other) = (format!("@reader-{tag}:hs"), format!("@other-{tag}:hs"));
    let (nova, kim) = (format!("@nova-{tag}:hs"), format!("@kim-{tag}:hs"));
    let room = format!("!r-{tag}:hs");
    let stream = broadcast(&pool, &room, &nova, &tag).await;
    for user in [&reader, &other] {
        card(&pool, user, &room, &format!("$live-{tag}"), "broadcast.started", 9, json!({"host": nova, "stream_id": stream})).await;
        card(&pool, user, &room, &format!("$rec-{tag}"), "recording.available", 8, json!({"host": nova, "stream_id": stream})).await;
        card(&pool, user, &room, &format!("$post-{tag}"), "post", 7, json!({"author": nova})).await;
        // As older servers wrote it: without the host.
        card(&pool, user, &room, &format!("$end-{tag}"), "broadcast.ended", 6, json!({"stream_id": stream})).await;
        card(&pool, user, &room, &format!("$kim1-{tag}"), "broadcast.started", 5, json!({"host": kim, "stream_id": "s-kim"})).await;
        card(&pool, user, &room, &format!("$kim2-{tag}"), "post", 4, json!({"author": kim})).await;
        // Of nobody the server knows.
        card(&pool, user, &room, &format!("$odd-{tag}"), "broadcast.ended", 3, json!({"stream_id": "gone"})).await;
    }
    assert_eq!(cards_of(&pool, &reader, 50).await.len(), 7);

    db.block_user(&nova, &reader).await.expect("block");
    db.block_user(&reader, &kim).await.expect("the other direction");
    let left: Vec<String> = ["kim1", "kim2", "odd"].iter().map(|e| format!("${e}-{tag}")).collect();
    assert_eq!(cards_of(&pool, &reader, 50).await, left, "whom the reader has blocked is for the apps to hide");
    assert_eq!(cards_of(&pool, &reader, 2).await, left[..2], "a page is full all the same");
    assert_eq!(cards_of(&pool, &other, 50).await.len(), 7, "nobody else misses anything");

    db.unblock_user(&nova, &reader).await.expect("unblock");
    assert_eq!(cards_of(&pool, &reader, 50).await.len(), 7, "all of it is there again");
}

async fn reactions_on(pool: &PgPool, event_id: &str) -> Vec<i32> {
    sqlx::query_scalar("SELECT reactions_count FROM mm_feed_items WHERE event_id = $1 ORDER BY user_id")
        .bind(event_id)
        .fetch_all(pool)
        .await
        .expect("counts")
}

/// The player reacts to the start of the broadcast and not to its feed event.
#[tokio::test]
async fn a_reaction_to_the_start_counts_on_every_card_of_the_broadcast() {
    use mm_db::feed_db::{count_stream_reaction, lookup_engagement_ref, uncount_stream_reaction, STREAM_REACTION};
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping a_reaction_to_the_start_counts_on_every_card_of_the_broadcast");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = feed_lock().lock().await;
    truncate_feed_items(&pool).await;

    let tag = uuid::Uuid::new_v4().simple().to_string();
    let (a, b) = (format!("@a-{tag}:hs"), format!("@b-{tag}:hs"));
    let nova = format!("@nova-{tag}:hs");
    let (room, follow, foreign) = (format!("!r-{tag}:hs"), format!("!f-{tag}:hs"), format!("!x-{tag}:hs"));
    let stream = broadcast(&pool, &room, &nova, &tag).await;
    sqlx::query("INSERT INTO mm_follow_rooms (follower_user_id, creator_user_id, room_id) VALUES ($1, $2, $3)")
        .bind(&b)
        .bind(&nova)
        .bind(&follow)
        .execute(&pool)
        .await
        .expect("follow room");
    let live = json!({"host": nova, "stream_id": stream});
    let names: Vec<String> = ["live", "told", "claims", "rec", "next"].iter().map(|e| format!("${e}-{tag}")).collect();
    card(&pool, &a, &room, &names[0], "broadcast.started", 9, live.clone()).await;
    card(&pool, &b, &room, &names[0], "broadcast.started", 9, live.clone()).await;
    card(&pool, &b, &follow, &names[1], "broadcast.started", 9, live.clone()).await;
    // Somebody else's room can claim the id of any broadcast.
    card(&pool, &a, &foreign, &names[2], "broadcast.started", 9, live.clone()).await;
    card(&pool, &a, &room, &names[3], "recording.available", 8, live.clone()).await;
    card(&pool, &a, &room, &names[4], "broadcast.started", 7, json!({"host": nova, "stream_id": "another"})).await;
    let start = format!("$start-{tag}");
    let react = |n: u32| format!("$react{n}-{tag}");

    assert_eq!(count_stream_reaction(&pool, &room, &react(1), &start).await.expect("count"), 3);
    // The second name of the same start.
    assert_eq!(count_stream_reaction(&pool, &room, &react(2), &format!("$start-new-{tag}")).await.expect("count"), 3);
    // The homeserver delivers it twice.
    assert_eq!(count_stream_reaction(&pool, &room, &react(1), &start).await.expect("count"), 0);
    assert_eq!(reactions_on(&pool, &names[0]).await, [2, 2]);
    assert_eq!(reactions_on(&pool, &names[1]).await, [2]);
    for other in &names[2..] {
        assert_eq!(reactions_on(&pool, other).await, [0], "{other}");
    }

    // A reaction from another room, and one to something else: nothing counts, and nothing stays behind.
    assert_eq!(count_stream_reaction(&pool, &foreign, &react(3), &start).await.expect("count"), 0);
    assert_eq!(count_stream_reaction(&pool, &room, &react(4), "$some-message").await.expect("count"), 0);
    for n in [3, 4] {
        assert!(lookup_engagement_ref(&pool, &react(n)).await.expect("ref").is_none());
    }

    let kept = lookup_engagement_ref(&pool, &react(1)).await.expect("ref").expect("the first one is known");
    assert_eq!((kept.kind.as_str(), kept.target_event_id.as_str()), (STREAM_REACTION, start.as_str()));
    for wanted in [1, 0, 0] {
        uncount_stream_reaction(&pool, &room, &start).await.expect("take back");
        assert_eq!(reactions_on(&pool, &names[0]).await, [wanted, wanted]);
    }
}
