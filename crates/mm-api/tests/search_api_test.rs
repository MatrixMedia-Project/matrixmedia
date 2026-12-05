//! Search and categories answer on a server with payments off (SEARCH-4).
//!
//! `AppState.pg_pool` is `None` without monetization; the catalogue reads `signup_pool`.
//! Needs a real Postgres: skips without `MM_DATABASE_URL`, fails loudly with `MM_REQUIRE_DB`.

use std::collections::HashMap;
use std::sync::Arc;

use reqwest::StatusCode;
use serde_json::Value;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use mm_api::middleware::AuthConfig;
use mm_api::settings_service::{BootOptions, SettingsService};
use mm_api::state::{AppState, SharedState};
use mm_core::cache::TokenCache;
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_core::metrics::Metrics;
use mm_db::test_support::require_or_try_pool;
use mm_db::PgDatabase;
use mm_matrix::appservice::AppserviceHandler;
use mm_matrix::client::HomeserverClient;
use mm_sfu::CircuitBreakerAdapter;
use mm_sfu::livekit::LiveKitAdapter;

#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";
const ADMIN_TOKEN: &str = "admin-token-0123456789abcdef0123456789abcdef";
/// Nothing listens on the discard port, so no outbound call reaches a real service.
const DEAD: &str = "http://127.0.0.1:9";

struct Server {
    base: String,
    pool: PgPool,
    state: SharedState,
    stub: Arc<stub_homeserver::StubHomeserver>,
}

async fn start() -> Option<Server> {
    start_with_search_limit(60).await
}

async fn start_with_search_limit(per_minute: u32) -> Option<Server> {
    let pool = require_or_try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.expect("migrations");
    let database_url = std::env::var("MM_DATABASE_URL").expect("require_or_try_pool saw it");
    let db = PgDatabase::new(&database_url).await.expect("database");

    let (stub_hs, hs_url) = stub_homeserver::spawn().await;
    let mut config = Config::default();
    config.matrix.homeserver_url = hs_url.clone();
    config.sfu.livekit_url = Some(DEAD.into());
    config.server.search_rate_limit_per_minute = per_minute;
    // The settings service imports its base config into the shared database, so boot it
    // with the plain config the other AppState tests use.
    let settings = SettingsService::boot(
        db.pool().clone(),
        config.clone(),
        None,
        BootOptions::for_tests(),
        CancellationToken::new(),
    )
    .await
    .expect("settings boot");

    assert!(!config.monetization.enabled, "payments must be off for this test");
    let hs_client = HomeserverClient::new(hs_url, String::new(), "@bot:example.org".into());
    let signup_pool = db.pool().clone();
    let state: SharedState = Arc::new(AppState {
        sfu: Box::new(CircuitBreakerAdapter::new(LiveKitAdapter::new(
            DEAD.into(),
            "key".into(),
            "secret".into(),
            None,
        ))),
        appservice_handler: AppserviceHandler::new(hs_client.clone()),
        hs_client,
        db: Box::new(db),
        token_cache: TokenCache::default(),
        config_handle: ConfigHandle::new(config),
        settings,
        metrics: Metrics::new(),
        started_at: std::time::Instant::now(),
        pg_pool: None,
        stripe_client: None,
        payment_registry: None,
        lnurl_client: mm_payment::lnurl::LnurlPayClient::new(),
        entitlement_service: None,
        redis: None,
        ad_engine: None,
        switch_pool: None,
        broadcast_servers: Arc::new(mm_api::broadcast_servers::SnapshotCell::new()),
        ad_switches: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        signup_limiter: mm_api::rate_limit::LiveQuotaLimiter::new(5),
        signup_avail_limiter: mm_api::rate_limit::SignupRateLimiter::new(60),
        synapse_admin: Arc::new(mm_core::synapse_admin::SynapseAdminClient::new(
            DEAD,
            String::new(),
        )),
        signup_pool,
        announcement_cache: Arc::new(moka::future::Cache::builder().max_capacity(1).build()),
        feed_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
        feed_limiter: mm_api::rate_limit::SignupRateLimiter::new(1800),
        search_limiter: mm_api::rate_limit::LiveQuotaLimiter::per_minute(
            per_minute,
        ),
        moderation_report_limiter: mm_api::rate_limit::SignupRateLimiter::new(10),
        permissions_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
        trending_engine: None,
    });

    let auth = AuthConfig {
        jwt_signing_key: JWT_KEY.into(),
        admin_token: ADMIN_TOKEN.into(),
        hs_token: String::new(),
        matrix_homeserver_url: String::new(),
    };
    let router = mm_api::client_router(state.clone()).layer(axum::Extension(auth));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Some(Server {
        base: format!("http://{addr}"),
        pool,
        state,
        stub: stub_hs,
    })
}

fn bearer(user: &str) -> String {
    mm_core::auth::issue_session_token(user, JWT_KEY).unwrap().0
}

async fn get(server: &Server, path: &str, who: &str) -> (StatusCode, Value) {
    let resp = reqwest::Client::new()
        .get(format!("{}/_mm/client/v1{path}", server.base))
        .bearer_auth(bearer(who))
        .send()
        .await
        .expect("request");
    let status = resp.status();
    (status, resp.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn search_works_with_payments_off() {
    let Some(server) = start().await else { return };
    let tag = Uuid::new_v4().simple().to_string();
    let title = format!("Payments Off Piano {tag}");
    let id = format!("rec-{tag}");
    let entry = mm_db::models::CatalogueEntry {
        origin_server: Config::default().matrix.server_name.clone(),
        kind: "vod".to_string(),
        resource_id: id.clone(),
        room_id: None,
        host_user_id: Some(format!("@host_{tag}:s")),
        title: Some(title.clone()),
        category_slug: None,
        tags: Vec::new(),
        language: None,
        content_rating: "general".to_string(),
        min_tier_level: None,
        status: "available".to_string(),
        thumbnail_hint: None,
        viewer_count: 0,
        provenance: "local".to_string(),
        updated_at: chrono::Utc::now(),
    };
    mm_db::catalog_db::upsert_entry(&server.pool, &entry).await.expect("seed");

    let who = format!("@searcher_{tag}:s");
    let (status, body) = get(&server, &format!("/discover/search?q={tag}"), &who).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["id"], id.as_str(), "{body}");
    assert_eq!(body["results"][0]["title"], title.as_str(), "{body}");
}

#[tokio::test]
async fn categories_work_with_payments_off() {
    let Some(server) = start().await else { return };
    let who = format!("@browser_{}:s", Uuid::new_v4().simple());
    let (status, body) = get(&server, "/discover/categories", &who).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn search_is_rate_limited_per_user() {
    let Some(server) = start_with_search_limit(5).await else { return };
    let tag = Uuid::new_v4().simple().to_string();
    let a = format!("@limit_a_{tag}:s");
    let b = format!("@limit_b_{tag}:s");
    // An empty query is limited too: the check runs before the early return.
    for i in 0..5 {
        let (status, body) = get(&server, "/discover/search?q=", &a).await;
        assert_eq!(status, StatusCode::OK, "call {i}: {body}");
    }
    let (status, body) = get(&server, "/discover/search?q=piano", &a).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "6th call: {body}");
    let (status, body) = get(&server, "/discover/search?q=piano", &b).await;
    assert_eq!(status, StatusCode::OK, "another user is unaffected: {body}");
}

async fn title_of(pool: &PgPool, user: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT title FROM mm_public_catalogue WHERE kind='creator' AND resource_id=$1",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn ensure_creator_writes_once_and_refreshes_on_rename() {
    // The profile row supplies the name, so no homeserver lookup happens.
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let user = format!("@streamer_{}:s", Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO mm_creator_profiles (user_id, display_name, platform_fee_pct) VALUES ($1, 'First Name', 0)",
    )
    .bind(&user)
    .execute(&server.pool)
    .await
    .expect("profile");

    mm_api::catalogue::ensure_creator(&server.state, &user).await;
    mm_api::catalogue::ensure_creator(&server.state, &user).await;
    let ids = mm_db::catalog_db::local_ids(&server.pool, &origin, "creator").await.unwrap();
    assert_eq!(ids.iter().filter(|i| **i == user).count(), 1);
    assert_eq!(title_of(&server.pool, &user).await.as_deref(), Some("First Name"));

    sqlx::query("UPDATE mm_creator_profiles SET display_name='Second Name' WHERE user_id=$1")
        .bind(&user)
        .execute(&server.pool)
        .await
        .unwrap();
    mm_api::catalogue::ensure_creator(&server.state, &user).await;
    assert_eq!(title_of(&server.pool, &user).await.as_deref(), Some("Second Name"));
}

#[tokio::test]
async fn sync_removes_unlisted_channel() {
    let _serial = SYNC_LOCK.lock().await;
    // The stub homeserver answers `{"chunk": []}`, so a stored channel is no longer listed.
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let room = format!("!gone_{}:test", Uuid::new_v4().simple());
    let entry = mm_db::catalog_db::room_entry(&origin, &room, "Gone");
    mm_db::catalog_db::upsert_entry_if_changed(&server.pool, &entry).await.unwrap();
    assert!(mm_db::catalog_db::local_ids(&server.pool, &origin, "room").await.unwrap().contains(&room));

    let dry = mm_api::catalogue::sync_local_channels(&server.state, true).await.unwrap();
    assert_eq!(dry.eligible, 0);
    assert!(dry.removed >= 1);
    assert!(
        mm_db::catalog_db::local_ids(&server.pool, &origin, "room").await.unwrap().contains(&room),
        "dry run must not remove"
    );

    let counts = mm_api::catalogue::sync_local_channels(&server.state, false).await.unwrap();
    assert!(counts.removed >= 1, "{counts:?}");
    assert!(!mm_db::catalog_db::local_ids(&server.pool, &origin, "room").await.unwrap().contains(&room));
    let tombstoned: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mm_catalogue_tombstones WHERE origin_server=$1 AND kind='room' AND resource_id=$2",
    )
    .bind(&origin)
    .bind(&room)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(tombstoned, 1);
}

#[tokio::test]
async fn sync_with_a_chunkless_directory_reply_removes_nothing() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let room = format!("!keep_{}:test", Uuid::new_v4().simple());
    let entry = mm_db::catalog_db::room_entry(&origin, &room, "Keep");
    mm_db::catalog_db::upsert_entry_if_changed(&server.pool, &entry).await.unwrap();

    server.stub.answer_post("/publicRooms", StatusCode::OK, serde_json::json!({}));
    assert!(mm_api::catalogue::sync_local_channels(&server.state, false).await.is_err());
    assert!(
        mm_db::catalog_db::local_ids(&server.pool, &origin, "room").await.unwrap().contains(&room),
        "a reply without chunk must not remove rows"
    );
}

/// Catalogue syncs share one origin in one database: serialise the tests that run one.
static SYNC_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn seed_mm_room(pool: &PgPool, room: &str) {
    sqlx::query("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1)")
        .bind(room)
        .execute(pool)
        .await
        .expect("mm_rooms row");
}

async fn row_title(pool: &PgPool, origin: &str, room: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT title FROM mm_public_catalogue WHERE origin_server=$1 AND kind='room' AND resource_id=$2",
    )
    .bind(origin)
    .bind(room)
    .fetch_optional(pool)
    .await
    .unwrap()
    .flatten()
}

#[tokio::test]
async fn sync_writes_listed_channels_once_and_keeps_peer_rows() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let tag = Uuid::new_v4().simple().to_string();
    let good = format!("!good_{tag}:test");
    let off = format!("!off_{tag}:test");
    let broken = format!("!broken_{tag}:test");
    for r in [&good, &off, &broken] {
        seed_mm_room(&server.pool, r).await;
    }
    sqlx::query("INSERT INTO mm_room_config (matrix_room_id, mm_enabled, updated_by) VALUES ($1, false, '@a:s')")
        .bind(&off)
        .execute(&server.pool)
        .await
        .unwrap();
    // A peer's channel: other origin, provenance publicrooms.
    let peer_origin = format!("peer-{tag}.example");
    let peer_room = format!("!peer_{tag}:peer");
    let mut peer = mm_db::catalog_db::room_entry(&peer_origin, &peer_room, "Peer room");
    peer.provenance = "publicrooms".to_string();
    mm_db::catalog_db::upsert_entry_if_changed(&server.pool, &peer).await.unwrap();

    server.stub.answer_post(
        "/publicRooms",
        StatusCode::OK,
        serde_json::json!({ "chunk": [
            { "room_id": good, "name": "Good channel", "join_rule": "public" },
            { "room_id": off, "name": "Switched off" },
            { "room_id": broken, "name": "Unreadable" },
        ]}),
    );
    // `good` has no encryption event (the stub's default 404); `broken` errors.
    server.stub.answer_get(
        &format!("{broken}/state/m.room.encryption/"),
        StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({ "errcode": "M_UNKNOWN" }),
    );

    let first = mm_api::catalogue::sync_local_channels(&server.state, false).await.unwrap();
    assert_eq!((first.eligible, first.written, first.unchanged), (1, 1, 0), "{first:?}");
    assert_eq!(row_title(&server.pool, &origin, &good).await.as_deref(), Some("Good channel"));
    assert!(row_title(&server.pool, &origin, &off).await.is_none(), "disabled room");
    assert!(row_title(&server.pool, &origin, &broken).await.is_none(), "R4: fail closed");

    let second = mm_api::catalogue::sync_local_channels(&server.state, false).await.unwrap();
    assert_eq!((second.written, second.unchanged), (0, 1), "{second:?}");

    assert_eq!(
        row_title(&server.pool, &peer_origin, &peer_room).await.as_deref(),
        Some("Peer room"),
        "a peer's room row survives the sync"
    );
}

#[tokio::test]
async fn truncated_directory_read_removes_nothing() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let tag = Uuid::new_v4().simple().to_string();
    let keep = format!("!keep_trunc_{tag}:test");
    let seen = format!("!seen_{tag}:test");
    seed_mm_room(&server.pool, &seen).await;
    let entry = mm_db::catalog_db::room_entry(&origin, &keep, "Keep");
    mm_db::catalog_db::upsert_entry_if_changed(&server.pool, &entry).await.unwrap();

    // Every page claims there is another one.
    server.stub.answer_post(
        "/publicRooms",
        StatusCode::OK,
        serde_json::json!({ "chunk": [{ "room_id": seen, "name": "Seen" }], "next_batch": "more" }),
    );
    let counts = mm_api::catalogue::sync_local_channels_with_cap(&server.state, false, 1)
        .await
        .unwrap();
    assert_eq!(counts.removed, 0, "{counts:?}");
    assert_eq!(counts.written, 1, "rooms found are still written: {counts:?}");
    assert!(row_title(&server.pool, &origin, &keep).await.is_some(), "unseen row survives");
}

async fn insert_category(pool: &PgPool, name: &str, slug: Option<&str>) {
    sqlx::query("INSERT INTO mm_content_categories (name, slug) VALUES ($1, $2)")
        .bind(name)
        .bind(slug)
        .execute(pool)
        .await
        .expect("category row");
}

#[tokio::test]
async fn sync_categories_writes_slugged_skips_unslugged_removes_gone() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let tag = Uuid::new_v4().simple().to_string();
    let slugged = format!("cat-{tag}");
    let gone = format!("gone-{tag}");
    let bare = format!("Bare {tag}");
    insert_category(&server.pool, &format!("Slugged {tag}"), Some(&slugged)).await;
    insert_category(&server.pool, &bare, None).await;
    // A local category row whose category no longer exists.
    let stale = mm_db::catalog_db::category_entry(&origin, &gone, "Gone");
    mm_db::catalog_db::upsert_entry_if_changed(&server.pool, &stale).await.unwrap();

    let dry = mm_api::catalogue::sync_categories(&server.state, true).await.unwrap();
    assert!(dry.eligible >= 1 && dry.removed >= 1, "{dry:?}");
    assert_eq!((dry.written, dry.unchanged), (0, 0), "{dry:?}");
    let ids = mm_db::catalog_db::local_ids(&server.pool, &origin, "category").await.unwrap();
    assert!(!ids.contains(&slugged), "dry run writes nothing");
    assert!(ids.contains(&gone), "dry run removes nothing");

    let first = mm_api::catalogue::sync_categories(&server.state, false).await.unwrap();
    assert!(first.written >= 1 && first.removed >= 1, "{first:?}");
    let ids = mm_db::catalog_db::local_ids(&server.pool, &origin, "category").await.unwrap();
    assert!(ids.contains(&slugged));
    assert!(!ids.contains(&gone));
    assert!(!ids.iter().any(|i| i.contains(&tag) && i != &slugged), "no slug, no row");

    let second = mm_api::catalogue::sync_categories(&server.state, false).await.unwrap();
    assert_eq!((second.written, second.removed), (0, 0), "{second:?}");
    assert!(second.unchanged >= 1);

    sqlx::query("DELETE FROM mm_content_categories WHERE name LIKE $1")
        .bind(format!("%{tag}"))
        .execute(&server.pool)
        .await
        .unwrap();
}

// ---- reconcile ----------------------------------------------------------

struct ReconcileFixture {
    tag: String,
    host: String,
    sus: String,
    r1: String,
}

async fn insert_stream(
    pool: &PgPool,
    id: &str,
    room: i64,
    host: &str,
    status: &str,
    disc: bool,
    e2ee: bool,
) {
    sqlx::query(
        "INSERT INTO mm_streams (id, room_id, host_user_id, media_type, status, discoverable, e2ee_enabled)
         VALUES ($1, $2, $3, 'video', $4, $5, $6)",
    )
    .bind(id)
    .bind(room)
    .bind(host)
    .bind(status)
    .bind(disc)
    .bind(e2ee)
    .execute(pool)
    .await
    .expect("stream row");
}

async fn insert_recording(
    pool: &PgPool,
    id: &str,
    stream: &str,
    room: i64,
    host: &str,
    status: &str,
    hidden: bool,
) {
    sqlx::query(
        "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type, storage_key, hidden, title)
         VALUES ($1, $2, $3, $4, $5, 'video', 'k', $6, 'A recording')",
    )
    .bind(id)
    .bind(stream)
    .bind(room)
    .bind(host)
    .bind(status)
    .bind(hidden)
    .execute(pool)
    .await
    .expect("recording row");
}

async fn reconcile_fixture(server: &Server) -> ReconcileFixture {
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let tag = Uuid::new_v4().simple().to_string();
    let host = format!("@host_{tag}:s");
    let sus = format!("@sus_{tag}:s");
    let room: i64 =
        sqlx::query_scalar("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1) RETURNING id")
            .bind(format!("!rec_{tag}:test"))
            .fetch_one(pool)
            .await
            .unwrap();
    let (s1, s2, s3, s4) =
        (format!("s1_{tag}"), format!("s2_{tag}"), format!("s3_{tag}"), format!("s4_{tag}"));
    insert_stream(pool, &s1, room, &host, "ended", true, false).await;
    insert_stream(pool, &s2, room, &host, "ended", false, false).await;
    insert_stream(pool, &s3, room, &host, "ended", true, true).await;
    insert_stream(pool, &s4, room, &sus, "ended", true, false).await;
    let r1 = format!("r1_{tag}");
    insert_recording(pool, &r1, &s1, room, &host, "ready", false).await;
    insert_recording(pool, &format!("r2_{tag}"), &s1, room, &host, "ready", true).await;
    insert_recording(pool, &format!("r3_{tag}"), &s2, room, &host, "ready", false).await;
    insert_recording(pool, &format!("r4_{tag}"), &s3, room, &host, "ready", false).await;
    insert_recording(pool, &format!("r5_{tag}"), &s1, room, &host, "recording", false).await;
    insert_recording(pool, &format!("r6_{tag}"), &s4, room, &sus, "ready", false).await;
    sqlx::query("INSERT INTO mm_user_moderation (user_id, suspended) VALUES ($1, true)")
        .bind(&sus)
        .execute(pool)
        .await
        .unwrap();
    // A room with MatrixMedia turned off: its host has no profile and no other stream.
    let off_room: i64 =
        sqlx::query_scalar("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1) RETURNING id")
            .bind(format!("!off_{tag}:test"))
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO mm_room_config (matrix_room_id, mm_enabled, updated_by) VALUES ($1, false, 'test')")
        .bind(format!("!off_{tag}:test"))
        .execute(pool)
        .await
        .unwrap();
    let off_host = format!("@offhost_{tag}:s");
    insert_stream(pool, &format!("s5_{tag}"), off_room, &off_host, "ended", true, false).await;
    insert_recording(pool, &format!("r7_{tag}"), &format!("s5_{tag}"), off_room, &off_host, "ready", false).await;
    // Rows that must go: a vod whose recording is gone, and a live row whose stream ended.
    let sample = mm_db::catalog_db::category_entry(&origin, "x", "x");
    let mut vod = sample.clone();
    vod.kind = "vod".into();
    vod.resource_id = format!("r_deleted_{tag}");
    vod.host_user_id = Some(host.clone());
    mm_db::catalog_db::upsert_entry_if_changed(pool, &vod).await.unwrap();
    let mut live = sample;
    live.kind = "live".into();
    live.resource_id = s1.clone();
    live.status = "live".into();
    mm_db::catalog_db::upsert_entry_if_changed(pool, &live).await.unwrap();
    ReconcileFixture { tag, host, sus, r1 }
}

async fn reconcile_cleanup(server: &Server, f: &ReconcileFixture) {
    let like = format!("%{}%", f.tag);
    for q in [
        "DELETE FROM mm_recordings WHERE id LIKE $1",
        "DELETE FROM mm_streams WHERE id LIKE $1",
        "DELETE FROM mm_rooms WHERE matrix_room_id LIKE $1",
        "DELETE FROM mm_room_config WHERE matrix_room_id LIKE $1",
        "DELETE FROM mm_user_moderation WHERE user_id LIKE $1",
        "DELETE FROM mm_public_catalogue WHERE resource_id LIKE $1",
    ] {
        sqlx::query(q).bind(&like).execute(&server.pool).await.unwrap();
    }
}

fn tagged(ids: std::collections::HashSet<String>, tag: &str) -> std::collections::HashSet<String> {
    ids.into_iter().filter(|i| i.contains(tag)).collect()
}

async fn vod_updated_at(pool: &PgPool, id: &str) -> chrono::DateTime<chrono::Utc> {
    sqlx::query_scalar(
        "SELECT updated_at FROM mm_public_catalogue WHERE kind='vod' AND resource_id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn reconcile_backfills_only_eligible_and_is_idempotent() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let all = || mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false);
    // Other test binaries share this database and leave eligible items behind: settle them
    // first, so the counts below are this fixture's alone.
    all().await.unwrap();
    let f = reconcile_fixture(&server).await;

    let report = all().await.unwrap();
    let vods =
        tagged(mm_db::catalog_db::local_ids(&server.pool, &origin, "vod").await.unwrap(), &f.tag);
    assert_eq!(vods, std::collections::HashSet::from([f.r1.clone()]), "{report:?}");
    let creators = mm_db::catalog_db::local_ids(&server.pool, &origin, "creator").await.unwrap();
    assert!(creators.contains(&f.host));
    assert!(!creators.contains(&f.sus));
    assert!(
        !creators.iter().any(|c| c.starts_with("@offhost_") && c.contains(&f.tag)),
        "a host whose only stream is in an MM-off room gets no creator row"
    );
    let live =
        tagged(mm_db::catalog_db::local_ids(&server.pool, &origin, "live").await.unwrap(), &f.tag);
    assert!(live.is_empty(), "stale live row removed");
    assert_eq!(report.recordings.written, 1, "{report:?}");
    assert!(report.live_removed >= 1, "{report:?}");

    let before = vod_updated_at(&server.pool, &f.r1).await;
    let again = all().await.unwrap();
    assert_eq!(again.recordings.written, 0, "{again:?}");
    assert_eq!(again.recordings.unchanged, again.recordings.eligible, "{again:?}");
    assert_eq!(vod_updated_at(&server.pool, &f.r1).await, before);

    // Hiding the recording and re-running its scope removes its row.
    sqlx::query("UPDATE mm_recordings SET hidden = true WHERE id = $1")
        .bind(&f.r1)
        .execute(&server.pool)
        .await
        .unwrap();
    mm_api::catalogue::reconcile(
        &server.state,
        mm_api::catalogue::ReconcileScope::Recording(f.r1.clone()),
        false,
    )
    .await
    .unwrap();
    let vods =
        tagged(mm_db::catalog_db::local_ids(&server.pool, &origin, "vod").await.unwrap(), &f.tag);
    assert!(vods.is_empty());
    reconcile_cleanup(&server, &f).await;
}

#[tokio::test]
async fn reconcile_user_scope_touches_only_that_user() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let f = reconcile_fixture(&server).await;
    mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false)
        .await
        .unwrap();
    // A stale vod of ANOTHER user must survive a scoped run for the host.
    let mut other = mm_db::catalog_db::category_entry(&origin, "x", "x");
    other.kind = "vod".into();
    other.resource_id = format!("r_other_{}", f.tag);
    other.host_user_id = Some(f.sus.clone());
    mm_db::catalog_db::upsert_entry_if_changed(&server.pool, &other).await.unwrap();
    // And a stale vod of the host must go.
    let mut mine = other.clone();
    mine.resource_id = format!("r_mine_{}", f.tag);
    mine.host_user_id = Some(f.host.clone());
    mm_db::catalog_db::upsert_entry_if_changed(&server.pool, &mine).await.unwrap();
    mm_api::catalogue::reconcile(
        &server.state,
        mm_api::catalogue::ReconcileScope::User(f.host.clone()),
        false,
    )
    .await
    .unwrap();
    let vods =
        tagged(mm_db::catalog_db::local_ids(&server.pool, &origin, "vod").await.unwrap(), &f.tag);
    assert!(vods.contains(&other.resource_id), "other user's row untouched");
    assert!(!vods.contains(&mine.resource_id), "own stale row removed");
    assert!(vods.contains(&f.r1));
    reconcile_cleanup(&server, &f).await;
}

#[tokio::test]
async fn backfill_dry_run_writes_nothing() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    // Other test binaries share this database: count what is eligible before the fixture.
    let baseline = mm_db::catalog_db::eligible_recordings(&server.pool, mm_db::catalog_db::RowFilter::All)
        .await
        .unwrap()
        .len() as u64;
    let f = reconcile_fixture(&server).await;
    let auth = AuthConfig {
        jwt_signing_key: JWT_KEY.into(),
        admin_token: ADMIN_TOKEN.into(),
        hs_token: String::new(),
        matrix_homeserver_url: String::new(),
    };
    let router = mm_api::admin_router(server.state.clone()).layer(axum::Extension(auth));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/_mm/admin/v1/catalogue/backfill"))
        .bearer_auth(ADMIN_TOKEN)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["dry_run"], true, "{body}");
    assert_eq!(body["recordings"]["eligible"], baseline + 1, "{body}");
    assert_eq!(body["recordings"]["written"], 0, "{body}");
    let vods =
        tagged(mm_db::catalog_db::local_ids(&server.pool, &origin, "vod").await.unwrap(), &f.tag);
    assert_eq!(vods.len(), 1, "only the stale row, still there");
    assert!(!vods.contains(&f.r1), "dry run writes nothing");
    reconcile_cleanup(&server, &f).await;
}

#[tokio::test]
async fn failed_name_lookup_keeps_stored_creator_title() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let tag = Uuid::new_v4().simple().to_string();
    let user = format!("@keeper_{tag}:s");
    let room: i64 =
        sqlx::query_scalar("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1) RETURNING id")
            .bind(format!("!keep_{tag}:test"))
            .fetch_one(&server.pool)
            .await
            .unwrap();
    insert_stream(&server.pool, &format!("sk_{tag}"), room, &user, "ended", true, false).await;
    let stored = mm_db::catalog_db::creator_entry(&origin, &user, "Kept Name");
    mm_db::catalog_db::upsert_entry_if_changed(&server.pool, &stored).await.unwrap();
    server.stub.answer_get("/displayname", StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({}));

    let report = mm_api::catalogue::reconcile(
        &server.state,
        mm_api::catalogue::ReconcileScope::User(user.clone()),
        false,
    )
    .await
    .unwrap();
    assert_eq!(report.creators.eligible, 1, "{report:?}");
    assert_eq!((report.creators.written, report.creators.removed), (0, 0), "{report:?}");
    assert_eq!(title_of(&server.pool, &user).await.as_deref(), Some("Kept Name"));

    // ensure_creator with a failing lookup writes nothing either.
    let other = format!("@fresh_{tag}:s");
    mm_api::catalogue::ensure_creator(&server.state, &other).await;
    mm_api::catalogue::ensure_creator(&server.state, &user).await;
    let ids = mm_db::catalog_db::local_ids(&server.pool, &origin, "creator").await.unwrap();
    assert!(!ids.contains(&other), "no row written on a failed lookup");
    assert_eq!(title_of(&server.pool, &user).await.as_deref(), Some("Kept Name"));

    for q in [
        "DELETE FROM mm_streams WHERE id LIKE $1",
        "DELETE FROM mm_rooms WHERE matrix_room_id LIKE $1",
        "DELETE FROM mm_public_catalogue WHERE resource_id LIKE $1",
    ] {
        sqlx::query(q).bind(format!("%{tag}%")).execute(&server.pool).await.unwrap();
    }
}

async fn tombstone_exists(pool: &PgPool, origin: &str, kind: &str, id: &str) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM mm_catalogue_tombstones
                        WHERE origin_server = $1 AND kind = $2 AND resource_id = $3)",
    )
    .bind(origin)
    .bind(kind)
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn local_vods(pool: &PgPool, origin: &str, tag: &str) -> std::collections::HashSet<String> {
    tagged(mm_db::catalog_db::local_ids(pool, origin, "vod").await.unwrap(), tag)
}

async fn set_suspended(pool: &PgPool, user: &str, suspended: bool) {
    sqlx::query(
        "INSERT INTO mm_user_moderation (user_id, suspended) VALUES ($1, $2)
         ON CONFLICT (user_id) DO UPDATE SET suspended = $2",
    )
    .bind(user)
    .bind(suspended)
    .execute(pool)
    .await
    .unwrap();
}

async fn set_hidden(pool: &PgPool, id: &str, hidden: bool) {
    sqlx::query("UPDATE mm_recordings SET hidden = $2 WHERE id = $1")
        .bind(id)
        .bind(hidden)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn moderation_hide_and_unhide_update_search() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let f = reconcile_fixture(&server).await;
    mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false)
        .await
        .unwrap();
    assert!(local_vods(&server.pool, &origin, &f.tag).await.contains(&f.r1));

    set_hidden(&server.pool, &f.r1, true).await;
    mm_api::catalogue::on_moderation(&server.state, "hide_recording", &f.r1).await;
    assert!(
        !local_vods(&server.pool, &origin, &f.tag).await.contains(&f.r1),
        "hidden recording leaves the catalogue"
    );
    assert!(tombstone_exists(&server.pool, &origin, "vod", &f.r1).await);

    set_hidden(&server.pool, &f.r1, false).await;
    mm_api::catalogue::on_moderation(&server.state, "unhide_recording", &f.r1).await;
    assert!(
        local_vods(&server.pool, &origin, &f.tag).await.contains(&f.r1),
        "unhidden recording is back"
    );
    assert!(!tombstone_exists(&server.pool, &origin, "vod", &f.r1).await, "tombstone cleared");

    // Actions with no catalogue effect never panic.
    mm_api::catalogue::on_moderation(&server.state, "force_stop_stream", "nope").await;
    reconcile_cleanup(&server, &f).await;
}

#[tokio::test]
async fn moderation_suspend_removes_creator_rows() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let f = reconcile_fixture(&server).await;
    mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false)
        .await
        .unwrap();
    let has_creator = || async {
        mm_db::catalog_db::local_ids(&server.pool, &origin, "creator")
            .await
            .unwrap()
            .contains(&f.host)
    };
    assert!(local_vods(&server.pool, &origin, &f.tag).await.contains(&f.r1));
    assert!(has_creator().await);

    set_suspended(&server.pool, &f.host, true).await;
    mm_api::catalogue::on_moderation(&server.state, "suspend_user", &f.host).await;
    assert!(
        !local_vods(&server.pool, &origin, &f.tag).await.contains(&f.r1),
        "suspended host's recording removed"
    );
    assert!(!has_creator().await, "suspended host's creator row removed");

    set_suspended(&server.pool, &f.host, false).await;
    mm_api::catalogue::on_moderation(&server.state, "unsuspend_user", &f.host).await;
    assert!(
        local_vods(&server.pool, &origin, &f.tag).await.contains(&f.r1),
        "unsuspended host's recording is back"
    );
    assert!(has_creator().await, "creator row is back");
    reconcile_cleanup(&server, &f).await;
}
