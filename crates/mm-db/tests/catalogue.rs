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

/// The exporting server's name in the `list_since` calls: no test row has this
/// origin, so only the gates that apply to every origin (feed provenance, suspended
/// hosts) act on them.
const EXPORTER: &str = "exporter.catalogue-test";

/// The database can hold the rows of every test that ran before, oldest first in a list, so no
/// list here may stop at a page.
const ALL: i64 = 100_000;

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
    let rows = catalog_db::list_since(&pool, EXPORTER, since, ALL)
        .await
        .expect("list");
    let mine: Vec<_> = rows.iter().filter(|r| r.origin_server == origin).collect();
    assert_eq!(mine.len(), 2);

    // Upsert replaces in place (no duplicate).
    let mut changed = entry(&origin, "s1", "live");
    changed.title = Some("Changed".to_string());
    catalog_db::upsert_entry(&pool, &changed)
        .await
        .expect("re-upsert");
    let rows = catalog_db::list_since(&pool, EXPORTER, since, ALL)
        .await
        .expect("list 2");
    let mine: Vec<_> = rows.iter().filter(|r| r.origin_server == origin).collect();
    assert_eq!(mine.len(), 2);
    assert!(mine.iter().any(|r| r.title.as_deref() == Some("Changed")));

    // Tombstone removes exactly one.
    catalog_db::tombstone(&pool, &origin, "live", "s1")
        .await
        .expect("tombstone");
    let rows = catalog_db::list_since(&pool, EXPORTER, since, ALL)
        .await
        .expect("list 3");
    assert_eq!(rows.iter().filter(|r| r.origin_server == origin).count(), 1);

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
        EXPORTER,
        chrono::Utc::now() - chrono::Duration::days(2),
        ALL,
    )
    .await
    .expect("list 4");
    let mine: Vec<_> = rows.iter().filter(|r| r.origin_server == origin).collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].kind, "vod");
}

#[tokio::test]
async fn search_finds_by_title_host_and_typo() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let origin = format!("search-{}.test", uuid::Uuid::new_v4().simple());

    // Local live and vod rows show only while their room is a listed channel (C1),
    // and a local live row only while its stream is discoverable and not E2EE.
    catalog_db::upsert_entry(&pool, &catalog_db::room_entry(&origin, "!room:test", "Channel"))
        .await
        .expect("channel");
    let live_id = format!("s1-{origin}");
    insert_listed_stream(&pool, &live_id).await;
    let mut live = entry(&origin, &live_id, "live");
    live.title = Some("Morning Piano Practice".to_string());
    live.host_user_id = Some(format!("@pianist:{origin}"));
    catalog_db::upsert_entry(&pool, &live).await.expect("live");
    let vod_id = format!("r9-{origin}");
    insert_ready_recording(&pool, &vod_id).await;
    let mut mature = entry(&origin, &vod_id, "vod");
    mature.title = Some("Late Night Piano".to_string());
    mature.host_user_id = Some(format!("@pianist:{origin}"));
    mature.content_rating = "mature".to_string();
    catalog_db::upsert_entry(&pool, &mature).await.expect("vod");

    // Exact-ish text finds the live entry first.
    let hits = catalog_db::search(
        &pool, &origin, "piano", None, None, None, None, "@viewer:test", false, 10, 0,
    )
    .await
    .expect("search piano");
    assert_eq!(hits.len(), 1, "mature hidden by default: {hits:?}");
    assert_eq!(hits[0].resource_id, live_id);

    // Mature appears only with explicit opt-in.
    let hits = catalog_db::search(
        &pool, &origin, "piano", None, None, None, None, "@viewer:test", true, 10, 0,
    )
    .await
    .expect("search piano mature");
    assert_eq!(hits.len(), 2);

    // Two-character typo still finds the creator (trigram path).
    let hits = catalog_db::search(
        &pool, &origin, "pianost", None, None, None, None, "@viewer:test", false, 10, 0,
    )
    .await
    .expect("search typo");
    assert!(
        hits.iter().any(|h| h.resource_id == live_id),
        "typo search missed: {hits:?}"
    );

    // S4 (test-level): a remote-origin row is searchable here, and its
    // tombstone removes it again — the two-server acceptance shape. Remote
    // rows arrive through catalogue sync, with the provenance the peer set.
    let remote = format!("remote-{}.test", uuid::Uuid::new_v4().simple());
    let mut r = entry(&remote, "rs1", "live");
    r.title = Some("Remote Piano Night".to_string());
    r.host_user_id = Some(format!("@pianist:{remote}"));
    catalog_db::upsert_entry(&pool, &r).await.expect("remote upsert");
    let hits = catalog_db::search(
        &pool, &origin, "piano", None, None, None, None, "@someone-else:test", false, 10, 0,
    )
    .await
    .expect("search remote");
    assert!(
        hits.iter().any(|h| h.origin_server == remote),
        "remote row not searchable: {hits:?}"
    );
    catalog_db::tombstone(&pool, &remote, "live", "rs1")
        .await
        .expect("remote tombstone");
    let hits = catalog_db::search(
        &pool, &origin, "Remote Piano", None, None, None, None, "@someone-else:test", false, 10, 0,
    )
    .await
    .expect("search after tombstone");
    assert!(
        !hits.iter().any(|h| h.origin_server == remote),
        "tombstoned remote row leaked: {hits:?}"
    );

    // A blocked creator disappears for the blocked requester.
    sqlx::query(
        "INSERT INTO mm_creator_blocks (creator_user_id, blocked_user_id) VALUES ($1, $2)",
    )
    .bind(format!("@pianist:{origin}"))
    .bind("@viewer:test")
    .execute(&pool)
    .await
    .expect("block");
    let hits = catalog_db::search(
        &pool, &origin, "piano", None, None, None, None, "@viewer:test", true, 10, 0,
    )
    .await
    .expect("search blocked");
    assert!(hits.is_empty(), "blocked creator leaked: {hits:?}");
    drop_stream(&pool, &live_id).await;
    drop_recording(&pool, &vod_id).await;
}

fn unique_origin(prefix: &str) -> String {
    format!("{prefix}-{}.test", uuid::Uuid::new_v4().simple())
}

/// The `mm_streams` row (in a room of its own) a local live catalogue row needs to
/// pass the visibility gate: ended (nothing else sees it as live), discoverable, not
/// E2EE. The gate reads the switches, not the status.
/// Idempotent: a fixture id reused by another test finds its rows already there.
async fn insert_listed_stream(pool: &PgPool, id: &str) -> i64 {
    let room: i64 = sqlx::query_scalar(
        "INSERT INTO mm_rooms (matrix_room_id) VALUES ($1)
         ON CONFLICT (matrix_room_id) DO UPDATE SET matrix_room_id = EXCLUDED.matrix_room_id
         RETURNING id",
    )
    .bind(format!("!room-{id}:test"))
    .fetch_one(pool)
    .await
    .expect("room row");
    sqlx::query(
        "INSERT INTO mm_streams (id, room_id, host_user_id, media_type, status, discoverable, e2ee_enabled)
         VALUES ($1, $2, '@host:test', 'video', 'ended', TRUE, FALSE)
         ON CONFLICT (id) DO UPDATE SET discoverable = TRUE, e2ee_enabled = FALSE",
    )
    .bind(id)
    .bind(room)
    .execute(pool)
    .await
    .expect("stream row");
    room
}

/// The recording a local vod catalogue row `rec` needs to pass the visibility gate:
/// `ready`, not hidden, of a listed stream (`vs-{rec}`, see [`insert_listed_stream`]).
/// Idempotent like it.
async fn insert_ready_recording(pool: &PgPool, rec: &str) {
    let stream = format!("vs-{rec}");
    let room = insert_listed_stream(pool, &stream).await;
    sqlx::query(
        "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type, storage_key, hidden)
         VALUES ($1, $2, $3, '@host:test', 'ready', 'video', 'k', FALSE)
         ON CONFLICT (id) DO UPDATE SET status = 'ready', hidden = FALSE, stream_id = EXCLUDED.stream_id",
    )
    .bind(rec)
    .bind(&stream)
    .bind(room)
    .execute(pool)
    .await
    .expect("recording row");
}

async fn drop_recording(pool: &PgPool, rec: &str) {
    sqlx::query("DELETE FROM mm_recordings WHERE id = $1")
        .bind(rec)
        .execute(pool)
        .await
        .ok();
    drop_stream(pool, &format!("vs-{rec}")).await;
}

async fn drop_stream(pool: &PgPool, id: &str) {
    sqlx::query("DELETE FROM mm_streams WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .ok();
    sqlx::query("DELETE FROM mm_rooms WHERE matrix_room_id = $1")
        .bind(format!("!room-{id}:test"))
        .execute(pool)
        .await
        .ok();
}

fn test_stream(discoverable: bool, e2ee_enabled: bool) -> mm_db::models::Stream {
    mm_db::models::Stream {
        id: "stream-1".into(),
        room_id: 1,
        host_user_id: "@host:test".into(),
        media_type: "video".into(),
        title: Some("Stream title".into()),
        status: "active".into(),
        sfu_room_id: None,
        participant_count: 0,
        started_at: chrono::Utc::now(),
        ended_at: None,
        state_event_id: None,
        feed_started_event_id: None,
        e2ee_enabled,
        e2ee_algorithm: None,
        e2ee_key_id: None,
        e2ee_key_generation: None,
        min_tier_level: Some(2),
        ended_event_id: None,
        marker_generation: 1,
        link_access: "members".into(),
        paywall_price_sats: None,
        media_path: "core".into(),
        relays_stopped_at: None,
        category_id: None,
        tags: vec!["t".into()],
        language: Some("en".into()),
        content_rating: "general".into(),
        rating_forced: false,
        discoverable,
        allow_lightning_tips: true,
        paused_since: None,
        pause_reason: None,
    }
}

#[tokio::test]
async fn upsert_if_changed_skips_identical_rows() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let origin = unique_origin("ifchanged");

    let e = entry(&origin, "c1", "creator");
    assert!(catalog_db::upsert_entry_if_changed(&pool, &e).await.expect("first"));
    let t_after_first = chrono::Utc::now();
    assert!(
        !catalog_db::upsert_entry_if_changed(&pool, &e)
            .await
            .expect("second")
    );
    let rows = catalog_db::list_since(&pool, EXPORTER, t_after_first, ALL)
        .await
        .expect("list");
    assert!(
        !rows.iter().any(|r| r.origin_server == origin),
        "identical upsert must not bump updated_at"
    );

    let mut changed = e.clone();
    changed.title = Some("New title".into());
    assert!(catalog_db::upsert_entry_if_changed(&pool, &changed).await.expect("changed"));

    // R3: a None thumbnail never overwrites a stored one.
    let mut with_thumb = entry(&origin, "c2", "vod");
    with_thumb.thumbnail_hint = Some("t".into());
    assert!(catalog_db::upsert_entry_if_changed(&pool, &with_thumb).await.expect("thumb"));
    let mut no_thumb = with_thumb.clone();
    no_thumb.thumbnail_hint = None;
    assert!(
        !catalog_db::upsert_entry_if_changed(&pool, &no_thumb)
            .await
            .expect("none thumb")
    );
    let rows = catalog_db::list_since(
        &pool,
        EXPORTER,
        chrono::Utc::now() - chrono::Duration::minutes(5),
        ALL,
    )
    .await
    .expect("list 2");
    let row = rows
        .iter()
        .find(|r| r.origin_server == origin && r.resource_id == "c2")
        .expect("c2 row");
    assert_eq!(row.thumbnail_hint.as_deref(), Some("t"));
}

#[tokio::test]
async fn upsert_clears_tombstone() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let origin = unique_origin("clrtomb");
    let epoch = chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).expect("epoch");
    let key = (origin.clone(), "vod".to_string(), "v1".to_string());

    catalog_db::upsert_entry(&pool, &entry(&origin, "v1", "vod")).await.expect("seed");
    catalog_db::tombstone(&pool, &origin, "vod", "v1").await.expect("tombstone");
    assert!(catalog_db::list_tombstones_since(&pool, epoch, ALL).await.expect("t1").contains(&key));
    assert!(catalog_db::upsert_entry_if_changed(&pool, &entry(&origin, "v1", "vod"))
        .await
        .expect("upsert if changed"));
    assert!(!catalog_db::list_tombstones_since(&pool, epoch, ALL).await.expect("t2").contains(&key));

    catalog_db::tombstone(&pool, &origin, "vod", "v1").await.expect("tombstone 2");
    assert!(catalog_db::list_tombstones_since(&pool, epoch, ALL).await.expect("t3").contains(&key));
    catalog_db::upsert_entry(&pool, &entry(&origin, "v1", "vod")).await.expect("upsert");
    assert!(!catalog_db::list_tombstones_since(&pool, epoch, ALL).await.expect("t4").contains(&key));
}

#[tokio::test]
async fn tombstone_host_removes_all_rows_of_user() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let origin = unique_origin("tombhost");
    let a = format!("@a:{origin}");
    let b = format!("@b:{origin}");
    let epoch = chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).expect("epoch");

    let mut live = entry(&origin, "s1", "live");
    live.host_user_id = Some(a.clone());
    let mut vod = entry(&origin, "r1", "vod");
    vod.host_user_id = Some(a.clone());
    let creator = catalog_db::creator_entry(&origin, &a, "Alice");
    let mut vod_b = entry(&origin, "r2", "vod");
    vod_b.host_user_id = Some(b.clone());
    for e in [&live, &vod, &creator, &vod_b] {
        catalog_db::upsert_entry(&pool, e).await.expect("seed");
    }

    let n = catalog_db::tombstone_host(&pool, &origin, &a).await.expect("tombstone_host");
    assert_eq!(n, 3);

    let rows = catalog_db::list_since(&pool, EXPORTER, epoch, ALL)
        .await
        .expect("list");
    let mine: Vec<_> = rows.iter().filter(|r| r.origin_server == origin).collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].resource_id, "r2");
    let tombs = catalog_db::list_tombstones_since(&pool, epoch, ALL).await.expect("tombs");
    assert_eq!(tombs.iter().filter(|t| t.0 == origin).count(), 3);
}

#[test]
fn vod_entry_respects_gates() {
    assert!(catalog_db::vod_entry("o", &test_stream(false, false), "r", None, None, "!r:o", None, None).is_none());
    assert!(catalog_db::vod_entry("o", &test_stream(true, true), "r", None, None, "!r:o", None, None).is_none());
    let e = catalog_db::vod_entry(
        "o",
        &test_stream(true, false),
        "r",
        Some("T"),
        Some(3),
        "!r:o",
        Some("music".into()),
        Some("th".into()),
    )
    .expect("entry");
    assert_eq!(e.kind, "vod");
    assert_eq!(e.status, "available");
    assert_eq!(e.provenance, "local");
    assert_eq!(e.title.as_deref(), Some("T"));
    // The recording's own tier, not the stream's (2).
    assert_eq!(e.min_tier_level, Some(3));
    assert_eq!(e.room_id.as_deref(), Some("!r:o"));
}

#[tokio::test]
async fn builders_and_local_ids() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let origin = unique_origin("builders");
    let c = catalog_db::creator_entry(&origin, "@u:x", "U");
    assert_eq!(
        (c.kind.as_str(), c.resource_id.as_str(), c.host_user_id.as_deref()),
        ("creator", "@u:x", Some("@u:x"))
    );
    let r = catalog_db::room_entry(&origin, "!r:x", "Room");
    assert_eq!(
        (r.kind.as_str(), r.room_id.as_deref(), r.host_user_id.as_deref()),
        ("room", Some("!r:x"), None)
    );
    let k = catalog_db::category_entry(&origin, "music", "Music");
    assert_eq!(
        (k.kind.as_str(), k.category_slug.as_deref(), k.title.as_deref()),
        ("category", Some("music"), Some("Music"))
    );
    for e in [&c, &r, &k] {
        catalog_db::upsert_entry(&pool, e).await.expect("seed");
    }
    let ids = catalog_db::local_ids(&pool, &origin, "creator").await.expect("ids");
    assert_eq!(ids.len(), 1);
    assert!(ids.contains("@u:x"));
}

#[tokio::test]
async fn search_finds_category_by_name() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let origin = format!("cat-{}.test", uuid::Uuid::new_v4().simple());
    let word = format!("zzgenre{}", uuid::Uuid::new_v4().simple());
    let entry = catalog_db::category_entry(&origin, &word, &word);
    catalog_db::upsert_entry_if_changed(&pool, &entry).await.expect("category upsert");

    for kind in [None, Some("category")] {
        let hits = catalog_db::search(
            &pool, &origin, &word, kind, None, None, None, "@viewer:test", false, 10, 0,
        )
        .await
        .expect("search category");
        assert!(
            hits.iter().any(|h| h.kind == "category" && h.resource_id == word),
            "kind filter {kind:?} missed the category: {hits:?}"
        );
    }
}

#[tokio::test]
async fn search_skips_suspended_hosts() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let origin = unique_origin("susgate");
    let sus = format!("@sus:{origin}");
    catalog_db::upsert_entry(&pool, &catalog_db::room_entry(&origin, "!room:test", "Channel"))
        .await
        .expect("channel");
    let vod_id = format!("r1-{origin}");
    insert_ready_recording(&pool, &vod_id).await;
    let mut vod = entry(&origin, &vod_id, "vod");
    vod.title = Some("Zebracorn Tutorial".to_string());
    vod.host_user_id = Some(sus.clone());
    catalog_db::upsert_entry(&pool, &vod).await.expect("seed");
    let find = || {
        catalog_db::search(&pool, &origin, "zebracorn", None, None, None, None, "@viewer:test", false, 10, 0)
    };
    assert_eq!(find().await.expect("before").len(), 1);

    sqlx::query(
        "INSERT INTO mm_user_moderation (user_id, suspended) VALUES ($1, true)
         ON CONFLICT (user_id) DO UPDATE SET suspended = true",
    )
    .bind(&sus)
    .execute(&pool)
    .await
    .expect("suspend");
    assert!(find().await.expect("suspended").is_empty(), "suspended host never returned");

    sqlx::query("UPDATE mm_user_moderation SET suspended = false WHERE user_id = $1")
        .bind(&sus)
        .execute(&pool)
        .await
        .expect("unsuspend");
    assert_eq!(find().await.expect("after").len(), 1);

    sqlx::query("DELETE FROM mm_user_moderation WHERE user_id = $1").bind(&sus).execute(&pool).await.ok();
    sqlx::query("DELETE FROM mm_public_catalogue WHERE origin_server = $1").bind(&origin).execute(&pool).await.ok();
    drop_recording(&pool, &vod_id).await;
}

/// What is only for people whom its creator lets in is not for others to find, title and all. What
/// costs money is: whoever finds it can pay.
#[tokio::test]
async fn search_skips_what_is_only_for_people_let_in() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let origin = unique_origin("letin");
    let host = format!("@nova:{origin}");
    catalog_db::upsert_entry(&pool, &catalog_db::room_entry(&origin, "!room:test", "Channel"))
        .await
        .expect("channel");
    let id = |level: i32| format!("r{level}-{origin}");
    for level in [2, 3, 4] {
        insert_ready_recording(&pool, &id(level)).await;
        sqlx::query("UPDATE mm_recordings SET host_user_id = $2, min_tier_level = $3 WHERE id = $1")
            .bind(id(level))
            .bind(&host)
            .bind(level)
            .execute(&pool)
            .await
            .expect("a recording for a level");
        let mut vod = entry(&origin, &id(level), "vod");
        vod.title = Some("Wombat Dinner".to_string());
        vod.host_user_id = Some(host.clone());
        vod.min_tier_level = Some(level);
        catalog_db::upsert_entry(&pool, &vod).await.expect("seed");
    }
    // A broadcast with the creator's default level, which is stored beside it.
    let live_id = format!("live3-{origin}");
    insert_listed_stream(&pool, &live_id).await;
    sqlx::query("UPDATE mm_streams SET host_user_id = $2 WHERE id = $1")
        .bind(&live_id)
        .bind(&host)
        .execute(&pool)
        .await
        .expect("a broadcast of the host");
    sqlx::query(
        "INSERT INTO mm_content_gates (content_type, content_id, creator_user_id, min_tier_level)
         VALUES ('stream', $1, $2, 3)",
    )
    .bind(&live_id)
    .bind(&host)
    .execute(&pool)
    .await
    .expect("its level");
    let mut live = entry(&origin, &live_id, "live");
    live.title = Some("Wombat Dinner".to_string());
    live.host_user_id = Some(host.clone());
    catalog_db::upsert_entry(&pool, &live).await.expect("seed");
    let find = async || {
        let rows = catalog_db::search(
            &pool, &origin, "wombat", None, None, None, None, "@viewer:test", false, 10, 0,
        );
        let mut found: Vec<_> = rows.await.unwrap().into_iter().map(|r| r.resource_id).collect();
        found.sort();
        found
    };
    let all = [live_id.clone(), id(2), id(3), id(4)];
    assert_eq!(find().await, all);
    let tier: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers (creator_user_id, tier_level, name, price_cents, needs_approval)
         VALUES ($1, 3, 'Family', 0, true) RETURNING id",
    )
    .bind(&host)
    .fetch_one(&pool)
    .await
    .expect("tier");
    assert_eq!(find().await, [id(2)]);
    sqlx::query("UPDATE mm_subscription_tiers SET is_active = false WHERE id = $1")
        .bind(tier)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(find().await, [id(2)], "a removed tier does not open what was made for it");
    let open: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers (creator_user_id, tier_level, name, price_cents)
         VALUES ($1, 4, 'Anybody', 0) RETURNING id",
    )
    .bind(&host)
    .fetch_one(&pool)
    .await
    .expect("open tier");
    assert_eq!(find().await, all, "and an open one above it does");

    sqlx::query("DELETE FROM mm_subscription_tiers WHERE id IN ($1, $2)").bind(tier).bind(open).execute(&pool).await.ok();
    sqlx::query("DELETE FROM mm_content_gates WHERE content_id = $1").bind(&live_id).execute(&pool).await.ok();
    sqlx::query("DELETE FROM mm_public_catalogue WHERE origin_server = $1").bind(&origin).execute(&pool).await.ok();
    for level in [2, 3, 4] {
        drop_recording(&pool, &id(level)).await;
    }
    drop_stream(&pool, &live_id).await;
}

/// M9: tombstoning a key that has no row writes no tombstone (a stream that was never
/// catalogued must not be exported as deleted, and the table must not grow for it).
#[tokio::test]
async fn tombstone_of_a_missing_row_writes_nothing() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let origin = unique_origin("notomb");
    let epoch = chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).expect("epoch");

    catalog_db::tombstone(&pool, &origin, "live", "never-catalogued").await.expect("tombstone");
    let tombs = catalog_db::list_tombstones_since(&pool, epoch, ALL).await.expect("tombs");
    assert!(!tombs.iter().any(|t| t.0 == origin), "no row, no tombstone: {tombs:?}");

    // A row that exists is still tombstoned.
    catalog_db::upsert_entry(&pool, &entry(&origin, "s1", "live")).await.expect("seed");
    catalog_db::tombstone(&pool, &origin, "live", "s1").await.expect("tombstone 2");
    let tombs = catalog_db::list_tombstones_since(&pool, epoch, ALL).await.expect("tombs 2");
    assert_eq!(tombs.iter().filter(|t| t.0 == origin).count(), 1);
}

/// Rows of `local` and `remote` titled for `tag`: feed live and vod rows of both
/// origins in rooms each origin lists as a channel, plus a non-feed vod of each (the
/// local one with the ready recording the vod gate asks for).
async fn seed_feed_fixture(pool: &PgPool, local: &str, remote: &str, tag: &str) {
    insert_ready_recording(pool, "other-vod").await;
    for origin in [local, remote] {
        let room = format!("!feedgate_{tag}:{origin}");
        catalog_db::upsert_entry(pool, &catalog_db::room_entry(origin, &room, "Channel"))
            .await
            .expect("channel");
        for (id, kind, provenance) in [
            ("feed-live", "live", "feed"),
            ("feed-vod", "vod", "feed"),
            ("other-vod", "vod", "local"),
        ] {
            let mut e = entry(origin, id, kind);
            e.room_id = Some(room.clone());
            e.title = Some(format!("Quokkaflight {tag}"));
            e.host_user_id = Some(format!("@quokka:{origin}"));
            e.provenance = provenance.to_string();
            catalog_db::upsert_entry(pool, &e).await.expect("seed");
        }
    }
}

/// Drop what `seed_feed_fixture` wrote: both origins' rows and the local vod's
/// recording, stream and room.
async fn drop_origins(pool: &PgPool, origins: [&str; 2]) {
    for origin in origins {
        sqlx::query("DELETE FROM mm_public_catalogue WHERE origin_server = $1")
            .bind(origin)
            .execute(pool)
            .await
            .ok();
    }
    drop_recording(pool, "other-vod").await;
}

/// A `provenance='feed'` row never reaches search, ours or a peer's, even in a room
/// its origin lists as a channel: feed events carry no privacy flags. Rows with
/// another provenance stay visible.
#[tokio::test]
async fn search_never_returns_feed_rows() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let (local, remote) = (
        unique_origin("feedgate-local"),
        unique_origin("feedgate-peer"),
    );
    let tag = uuid::Uuid::new_v4().simple().to_string();
    seed_feed_fixture(&pool, &local, &remote, &tag).await;

    let found: std::collections::HashSet<(String, String)> = catalog_db::search(
        &pool,
        &local,
        &tag,
        None,
        None,
        None,
        None,
        "@viewer:test",
        false,
        50,
        0,
    )
    .await
    .expect("search")
    .into_iter()
    .map(|h| (h.origin_server, h.resource_id))
    .collect();
    for origin in [&local, &remote] {
        let key = |id: &str| (origin.to_string(), id.to_string());
        assert!(
            !found.contains(&key("feed-live")) && !found.contains(&key("feed-vod")),
            "{found:?}"
        );
        assert!(
            found.contains(&key("other-vod")),
            "other provenance stays: {found:?}"
        );
    }
    drop_origins(&pool, [&local, &remote]).await;
}

/// The catalogue sync export (`list_since`) never hands out a `provenance='feed'` row.
#[tokio::test]
async fn list_since_leaves_out_feed_rows() {
    let _g = lock().lock().await;
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let (local, remote) = (
        unique_origin("feedexp-local"),
        unique_origin("feedexp-peer"),
    );
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let since = chrono::Utc::now() - chrono::Duration::seconds(5);
    seed_feed_fixture(&pool, &local, &remote, &tag).await;

    let rows = catalog_db::list_since(&pool, EXPORTER, since, ALL)
        .await
        .expect("list");
    for origin in [&local, &remote] {
        let ids: std::collections::HashSet<&str> = rows
            .iter()
            .filter(|r| &r.origin_server == origin)
            .map(|r| r.resource_id.as_str())
            .collect();
        assert!(ids.contains("other-vod"), "{ids:?}");
        assert!(
            !ids.contains("feed-live") && !ids.contains("feed-vod"),
            "{ids:?}"
        );
    }
    drop_origins(&pool, [&local, &remote]).await;
}
