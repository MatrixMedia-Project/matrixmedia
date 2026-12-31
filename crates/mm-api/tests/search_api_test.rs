//! Search and categories answer on a server with payments off (SEARCH-4).
//!
//! `AppState::payments_pool` is `None` then; the catalogue reads `db_pool`.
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
use mm_sfu::{
    CreateRoomRequest, ParticipantInfo, ParticipantPermissions, RoomStats, SfuAdapter, SfuError,
    SfuRoom, SfuToken,
};

#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

/// An SFU that says yes to everything and reaches nothing, so `POST /streams` can run.
struct OkSfu;

#[async_trait::async_trait]
impl SfuAdapter for OkSfu {
    fn name(&self) -> &str {
        "ok-stub"
    }
    async fn health_check(&self) -> Result<(), SfuError> {
        Ok(())
    }
    async fn create_room(&self, req: CreateRoomRequest) -> Result<SfuRoom, SfuError> {
        Ok(SfuRoom {
            sfu_room_id: req.name.clone(),
            name: req.name,
            num_participants: 0,
        })
    }
    async fn delete_room(&self, _sfu_room_id: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn generate_token(
        &self,
        _room: &SfuRoom,
        _participant: &ParticipantInfo,
        _permissions: ParticipantPermissions,
    ) -> Result<SfuToken, SfuError> {
        Ok(SfuToken {
            token: "stub".into(),
            url: "ws://stub".into(),
        })
    }
    async fn remove_participant(&self, _room: &str, _participant: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn list_participants(&self, _room: &str) -> Result<Vec<ParticipantInfo>, SfuError> {
        Ok(Vec::new())
    }
    async fn room_stats(&self, room: &str) -> Result<RoomStats, SfuError> {
        Err(SfuError::RoomNotFound(room.to_string()))
    }
}

const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";
const ADMIN_TOKEN: &str = "admin-token-0123456789abcdef0123456789abcdef";
/// Nothing listens on the discard port, so no outbound call reaches a real service.
const DEAD: &str = "http://127.0.0.1:9";
/// The one peer allowed to call the federation endpoints.
const PEER: &str = "peer.search-test.example";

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
    start_with(per_minute, |_| {}).await
}

/// `start_with_search_limit`, with `tweak` applied to the config the server reads. It
/// runs after the settings boot, so the shared settings rows keep the base config.
async fn start_with(per_minute: u32, tweak: impl FnOnce(&mut Config)) -> Option<Server> {
    let pool = require_or_try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.expect("migrations");
    let database_url = std::env::var("MM_DATABASE_URL").expect("require_or_try_pool saw it");
    let db = PgDatabase::new(&database_url).await.expect("database");

    let (stub_hs, hs_url) = stub_homeserver::spawn().await;
    let mut config = Config::default();
    config.matrix.homeserver_url = hs_url.clone();
    config.sfu.livekit_url = Some(DEAD.into());
    config.server.search_rate_limit_per_minute = per_minute;
    // Moderation actions call the (stub) Synapse admin API; federation search answers PEER.
    config.matrix.synapse_admin_token = "syn-admin-test".into();
    config.federation.allow_list = vec![PEER.into()];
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
    tweak(&mut config);

    assert!(!config.monetization.enabled, "payments must be off for this test");
    let hs_client = HomeserverClient::new(hs_url, String::new(), "@bot:example.org".into());
    let db_pool = db.pool().clone();
    // The shared engine the hooks invalidate: tests read trending through it.
    let trending = Arc::new(mm_recommendations::TrendingEngine::new(
        pool.clone(),
        config.matrix.server_name.clone(),
    ));
    let state: SharedState = Arc::new(AppState {
        sfu: Box::new(OkSfu),
        appservice_handler: AppserviceHandler::new(hs_client.clone()),
        hs_client,
        db: Box::new(db),
        token_cache: TokenCache::default(),
        config_handle: ConfigHandle::new(config),
        settings,
        metrics: Metrics::new(),
        started_at: std::time::Instant::now(),
        payments_on: false,
        stripe_client: None,
        payment_registry: None,
        lnurl_client: mm_payment::lnurl::LnurlPayClient::new(),
        lightning_rate: mm_payment::rate::LightningRate::without_page(),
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
        db_pool,
        announcement_cache: Arc::new(moka::future::Cache::builder().max_capacity(1).build()),
        feed_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
        feed_limiter: mm_api::rate_limit::SignupRateLimiter::new(1800),
        search_limiter: mm_api::rate_limit::LiveQuotaLimiter::per_minute(
            per_minute,
        ),
        moderation_report_limiter: mm_api::rate_limit::SignupRateLimiter::new(10),
        stream_edit_limiter: mm_api::rate_limit::SignupRateLimiter::per_minute(
            mm_api::rate_limit::STREAM_EDITS_PER_MINUTE,
        ),
        permissions_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
        trending_engine: Some(trending),
        subscriber_notifier: None,
        media_storage: std::sync::Arc::new(mm_core::media::LocalStorage::new(
            std::env::temp_dir().join("mm-test-media"),
        )),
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
    // A local vod shows only while its channel's room row exists: hold off the channel syncs.
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let tag = Uuid::new_v4().simple().to_string();
    let title = format!("Payments Off Piano {tag}");
    let id = format!("rec-{tag}");
    let origin = Config::default().matrix.server_name.clone();
    let room = format!("!payoff_{tag}:test");
    let channel = mm_db::catalog_db::room_entry(&origin, &room, "Payments off channel");
    mm_db::catalog_db::upsert_entry(&server.pool, &channel).await.expect("channel");
    let entry = mm_db::models::CatalogueEntry {
        origin_server: origin,
        kind: "vod".to_string(),
        resource_id: id.clone(),
        room_id: Some(room),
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
    insert_vod_recording(&server.pool, &id, &format!("@host_{tag}:s")).await;

    let who = format!("@searcher_{tag}:s");
    let (status, body) = get(&server, &format!("/discover/search?q={tag}"), &who).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["id"], id.as_str(), "{body}");
    assert_eq!(body["results"][0]["title"], title.as_str(), "{body}");
    // Later test binaries (mm-db's catalogue tests search "piano" across every origin)
    // share this database: leave nothing behind.
    drop_tagged(&server.pool, &tag).await;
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

/// A listed channel: the local `kind=room` row the channel sync writes for it.
async fn seed_channel(pool: &PgPool, room: &str) {
    let origin = Config::default().matrix.server_name.clone();
    let entry = mm_db::catalog_db::room_entry(&origin, room, "A listed channel");
    mm_db::catalog_db::upsert_entry_if_changed(pool, &entry).await.expect("channel row");
}

#[tokio::test]
async fn ensure_creator_writes_once_and_refreshes_on_rename() {
    let _serial = SYNC_LOCK.lock().await;
    // The profile row supplies the name, so no homeserver lookup happens.
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let tag = Uuid::new_v4().simple().to_string();
    let user = format!("@streamer_{tag}:s");
    let room = format!("!streamer_{tag}:test");
    seed_channel(&server.pool, &room).await;
    sqlx::query(
        "INSERT INTO mm_creator_profiles (user_id, display_name, platform_fee_pct) VALUES ($1, 'First Name', 0)",
    )
    .bind(&user)
    .execute(&server.pool)
    .await
    .expect("profile");

    mm_api::catalogue::ensure_creator(&server.state, &user, &room).await;
    mm_api::catalogue::ensure_creator(&server.state, &user, &room).await;
    let ids = mm_db::catalog_db::local_ids(&server.pool, &origin, "creator").await.unwrap();
    assert_eq!(ids.iter().filter(|i| **i == user).count(), 1);
    assert_eq!(title_of(&server.pool, &user).await.as_deref(), Some("First Name"));

    sqlx::query("UPDATE mm_creator_profiles SET display_name='Second Name' WHERE user_id=$1")
        .bind(&user)
        .execute(&server.pool)
        .await
        .unwrap();
    mm_api::catalogue::ensure_creator(&server.state, &user, &room).await;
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

/// The bot's own state read answers 403 in a room the bot has not joined ("not in room,
/// and room previews are disabled"), so a public, unencrypted channel without the bot was
/// never catalogued. The Synapse admin Room Details API answers for any room, so it
/// decides when the bot cannot read and the admin token is set; a room neither can read
/// still stays out.
#[tokio::test]
async fn a_listed_channel_the_bot_has_not_joined_is_catalogued() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let tag = Uuid::new_v4().simple().to_string();
    let open = format!("!nobot_open_{tag}:test");
    let enc = format!("!nobot_enc_{tag}:test");
    let down = format!("!nobot_down_{tag}:test");
    for r in [&open, &enc, &down] {
        seed_mm_room(&server.pool, r).await;
        // The bot is in none of them.
        server.stub.answer_get(
            &format!("{r}/state/m.room.encryption/"),
            StatusCode::FORBIDDEN,
            serde_json::json!({ "errcode": "M_FORBIDDEN", "error": "not in room" }),
        );
    }
    server.stub.answer_post(
        "/publicRooms",
        StatusCode::OK,
        serde_json::json!({ "chunk": [
            { "room_id": open, "name": "Bot not joined", "join_rule": "public" },
            { "room_id": enc, "name": "Bot not joined, encrypted", "join_rule": "public" },
            { "room_id": down, "name": "Bot not joined, unreadable", "join_rule": "public" },
        ]}),
    );
    server.stub.answer_get(
        &format!("/_synapse/admin/v1/rooms/{open}"),
        StatusCode::OK,
        serde_json::json!({ "room_id": open, "encryption": null, "join_rules": "public" }),
    );
    server.stub.answer_get(
        &format!("/_synapse/admin/v1/rooms/{enc}"),
        StatusCode::OK,
        serde_json::json!({ "room_id": enc, "encryption": "m.megolm.v1.aes-sha2", "join_rules": "public" }),
    );
    server.stub.answer_get(
        &format!("/_synapse/admin/v1/rooms/{down}"),
        StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({ "errcode": "M_UNKNOWN" }),
    );

    let counts = mm_api::catalogue::sync_local_channels(&server.state, false)
        .await
        .unwrap();
    assert_eq!((counts.eligible, counts.written), (1, 1), "{counts:?}");
    assert_eq!(
        row_title(&server.pool, &origin, &open).await.as_deref(),
        Some("Bot not joined")
    );
    assert!(
        row_title(&server.pool, &origin, &enc).await.is_none(),
        "encrypted per the admin API"
    );
    assert!(
        row_title(&server.pool, &origin, &down).await.is_none(),
        "unreadable both ways: fail closed"
    );
    let asked_admin = server.stub.recorded().iter().any(|r| {
        r.method == "GET"
            && r.path
                .ends_with(&format!("/_synapse/admin/v1/rooms/{open}"))
    });
    assert!(asked_admin, "the admin Room Details API was asked");
}

/// Where the bot can read the room, its read of the current state decides even when the
/// admin Room Details answer (built from Synapse's room stats) says otherwise, and the
/// admin API is not asked at all.
#[tokio::test]
async fn the_bots_own_read_decides_whenever_it_answers() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let tag = Uuid::new_v4().simple().to_string();
    let enc = format!("!bot_says_enc_{tag}:test");
    let open = format!("!bot_says_open_{tag}:test");
    seed_mm_room(&server.pool, &enc).await;
    seed_mm_room(&server.pool, &open).await;
    // The bot sees an encryption event in `enc`; `open` has none (the stub's default 404).
    server.stub.answer_get(
        &format!("{enc}/state/m.room.encryption/"),
        StatusCode::OK,
        serde_json::json!({ "algorithm": "m.megolm.v1.aes-sha2" }),
    );
    // Stale admin answers that contradict the bot.
    server.stub.answer_get(
        &format!("/_synapse/admin/v1/rooms/{enc}"),
        StatusCode::OK,
        serde_json::json!({ "room_id": enc, "encryption": null, "join_rules": "public" }),
    );
    server.stub.answer_get(
        &format!("/_synapse/admin/v1/rooms/{open}"),
        StatusCode::OK,
        serde_json::json!({ "room_id": open, "encryption": "m.megolm.v1.aes-sha2", "join_rules": "public" }),
    );
    server.stub.answer_post(
        "/publicRooms",
        StatusCode::OK,
        serde_json::json!({ "chunk": [
            { "room_id": enc, "name": "Bot reads encrypted", "join_rule": "public" },
            { "room_id": open, "name": "Bot reads open", "join_rule": "public" },
        ]}),
    );

    let counts = mm_api::catalogue::sync_local_channels(&server.state, false)
        .await
        .unwrap();
    assert_eq!((counts.eligible, counts.written), (1, 1), "{counts:?}");
    assert_eq!(
        row_title(&server.pool, &origin, &open).await.as_deref(),
        Some("Bot reads open")
    );
    assert!(
        row_title(&server.pool, &origin, &enc).await.is_none(),
        "the bot's read says encrypted"
    );
    let asked_admin = server.stub.recorded().iter().any(|r| {
        r.path.ends_with(&format!("/_synapse/admin/v1/rooms/{enc}"))
            || r.path
                .ends_with(&format!("/_synapse/admin/v1/rooms/{open}"))
    });
    assert!(
        !asked_admin,
        "the admin API is asked only when the bot cannot read the room"
    );
}

/// Without the admin token the bot's read is the only source, as before: a room the bot
/// has not joined cannot be read and stays out.
#[tokio::test]
async fn without_the_admin_token_a_channel_the_bot_has_not_joined_stays_out() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start_with(60, |c| c.matrix.synapse_admin_token.clear()).await else {
        return;
    };
    let origin = Config::default().matrix.server_name.clone();
    let tag = Uuid::new_v4().simple().to_string();
    let open = format!("!nobot_notoken_{tag}:test");
    let joined = format!("!joined_notoken_{tag}:test");
    seed_mm_room(&server.pool, &open).await;
    seed_mm_room(&server.pool, &joined).await;
    server.stub.answer_get(
        &format!("{open}/state/m.room.encryption/"),
        StatusCode::FORBIDDEN,
        serde_json::json!({ "errcode": "M_FORBIDDEN", "error": "not in room" }),
    );
    // The admin API would say "not encrypted", but without the token it must not be asked.
    server.stub.answer_get(
        &format!("/_synapse/admin/v1/rooms/{open}"),
        StatusCode::OK,
        serde_json::json!({ "room_id": open, "encryption": null }),
    );
    server.stub.answer_post(
        "/publicRooms",
        StatusCode::OK,
        serde_json::json!({ "chunk": [
            { "room_id": open, "name": "Bot not joined", "join_rule": "public" },
            { "room_id": joined, "name": "Bot joined", "join_rule": "public" },
        ]}),
    );

    let counts = mm_api::catalogue::sync_local_channels(&server.state, false)
        .await
        .unwrap();
    assert_eq!((counts.eligible, counts.written), (1, 1), "{counts:?}");
    assert_eq!(
        row_title(&server.pool, &origin, &joined).await.as_deref(),
        Some("Bot joined")
    );
    assert!(
        row_title(&server.pool, &origin, &open).await.is_none(),
        "fail closed without the token"
    );
    let asked_admin = server
        .stub
        .recorded()
        .iter()
        .any(|r| r.path.contains("/_synapse/admin/v1/rooms/"));
    assert!(!asked_admin, "no admin call without the admin token");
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
    /// The listed channel the fixture's recordings are in: Matrix id and `mm_rooms.id`.
    room: String,
    room_pk: i64,
    /// The host's discoverable, ended stream (r1's stream).
    s1: String,
}

/// Make the stub's room directory list exactly `rooms`, each with a public join rule.
fn list_channels(server: &Server, rooms: &[&str]) {
    let chunk: Vec<Value> = rooms
        .iter()
        .map(|r| serde_json::json!({ "room_id": r, "name": format!("Channel {r}"), "join_rule": "public" }))
        .collect();
    server.stub.answer_post("/publicRooms", StatusCode::OK, serde_json::json!({ "chunk": chunk }));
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
    let room_id = format!("!rec_{tag}:test");
    let room: i64 =
        sqlx::query_scalar("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1) RETURNING id")
            .bind(&room_id)
            .fetch_one(pool)
            .await
            .unwrap();
    // The recordings' room is a listed public channel (C1): the directory lists it (the
    // channel sync at the start of a full reconcile keeps its row), and its room row exists
    // already for the scoped runs, which do not sync channels.
    list_channels(server, &[&room_id]);
    seed_channel(pool, &room_id).await;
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
    ReconcileFixture { tag, host, sus, r1, room: room_id, room_pk: room, s1 }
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
    let baseline = mm_db::catalog_db::eligible_recordings(
        &server.pool,
        &origin,
        mm_db::catalog_db::RowFilter::All,
    )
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
    // The host's stream is in a listed channel, so the lookup is what is tested.
    let channel = format!("!keep_{tag}:test");
    seed_channel(&server.pool, &channel).await;
    let room: i64 =
        sqlx::query_scalar("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1) RETURNING id")
            .bind(&channel)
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
    mm_api::catalogue::ensure_creator(&server.state, &other, &channel).await;
    mm_api::catalogue::ensure_creator(&server.state, &user, &channel).await;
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

#[tokio::test]
async fn placeholder_profile_name_gives_way_to_homeserver_name() {
    let _serial = SYNC_LOCK.lock().await;
    // Onboarding stores the MXID (client-sent, Stripe path) or the localpart
    // (Lightning path default) as the profile name; on stage 2026-12-06 that was
    // 38 of 48 creators, so search showed "@kai:steegler.com" instead of "Kai".
    let Some(server) = start().await else { return };
    let tag = Uuid::new_v4().simple().to_string();
    let mxid_user = format!("@mxidname_{tag}:s");
    let local_user = format!("@localname_{tag}:s");
    let channel = format!("!placeholder_{tag}:test");
    seed_channel(&server.pool, &channel).await;
    let room: i64 =
        sqlx::query_scalar("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1) RETURNING id")
            .bind(&channel)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    insert_stream(&server.pool, &format!("sp_{tag}"), room, &mxid_user, "ended", true, false).await;
    for (user, name) in [
        (mxid_user.clone(), mxid_user.clone()),
        (local_user.clone(), format!("localname_{tag}")),
    ] {
        sqlx::query(
            "INSERT INTO mm_creator_profiles (user_id, display_name, platform_fee_pct) VALUES ($1, $2, 0)",
        )
        .bind(&user)
        .bind(&name)
        .execute(&server.pool)
        .await
        .expect("profile");
    }
    server.stub.answer_get(
        "/displayname",
        StatusCode::OK,
        serde_json::json!({ "displayname": "Real Name" }),
    );

    // The reconcile writer.
    mm_api::catalogue::reconcile(
        &server.state,
        mm_api::catalogue::ReconcileScope::User(mxid_user.clone()),
        false,
    )
    .await
    .unwrap();
    assert_eq!(title_of(&server.pool, &mxid_user).await.as_deref(), Some("Real Name"));

    // The first-stream writer.
    mm_api::catalogue::ensure_creator(&server.state, &local_user, &channel).await;
    assert_eq!(title_of(&server.pool, &local_user).await.as_deref(), Some("Real Name"));

    for q in [
        "DELETE FROM mm_streams WHERE id LIKE $1",
        "DELETE FROM mm_rooms WHERE matrix_room_id LIKE $1",
        "DELETE FROM mm_public_catalogue WHERE resource_id LIKE $1",
        "DELETE FROM mm_creator_profiles WHERE user_id LIKE $1",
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

// ---- final-review fix wave ------------------------------------------------

/// The admin router on its own port; returns its `/_mm/admin/v1` base URL.
async fn spawn_admin(server: &Server) -> String {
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
    format!("http://{addr}/_mm/admin/v1")
}

/// Ids of the search results for `q`, as `who` sees them.
async fn search_ids(server: &Server, q: &str, who: &str) -> std::collections::HashSet<String> {
    let (status, body) = get(server, &format!("/discover/search?q={q}&limit=50"), who).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

async fn load_stream(pool: &PgPool, id: &str) -> mm_db::models::Stream {
    let row = sqlx::query("SELECT * FROM mm_streams WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("stream row");
    mm_db::models::Stream::from_pg_row(&row).expect("stream")
}

async fn insert_mm_room(pool: &PgPool, room: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1) RETURNING id")
        .bind(room)
        .fetch_one(pool)
        .await
        .expect("mm_rooms row")
}

/// The stream a directly seeded local live row needs to pass the visibility gate:
/// active, discoverable, not E2EE, in `room` (whose `mm_rooms` row is made here).
async fn insert_live_stream(pool: &PgPool, id: &str, room: &str, host: &str) {
    let pk = insert_mm_room(pool, room).await;
    insert_stream(pool, id, pk, host, "active", true, false).await;
}

/// The recording a directly seeded local vod row `rec` needs to pass the visibility
/// gate: `ready`, not hidden, of an ended, discoverable, non-E2EE stream (`vs-{rec}`,
/// in a room of its own). Ids contain `rec`, so `drop_tagged` removes them.
async fn insert_vod_recording(pool: &PgPool, rec: &str, host: &str) {
    let pk = insert_mm_room(pool, &format!("!vodroom-{rec}:test")).await;
    let stream = format!("vs-{rec}");
    insert_stream(pool, &stream, pk, host, "ended", true, false).await;
    insert_recording(pool, rec, &stream, pk, host, "ready", false).await;
}

/// A local catalogue row of `kind` (live or vod) for the tests to seed directly.
fn local_row(
    kind: &str,
    id: &str,
    room: Option<&str>,
    host: &str,
    title: &str,
) -> mm_db::models::CatalogueEntry {
    let origin = Config::default().matrix.server_name.clone();
    mm_db::models::CatalogueEntry {
        kind: kind.into(),
        resource_id: id.into(),
        room_id: room.map(str::to_string),
        host_user_id: Some(host.into()),
        title: Some(title.into()),
        category_slug: None,
        status: if kind == "live" { "live" } else { "available" }.into(),
        ..mm_db::catalog_db::category_entry(&origin, "unused", "unused")
    }
}

/// C1: a discoverable, non-E2EE stream's recording is catalogued only when its room is a
/// listed public channel. An encrypted room, an invite-only room and a room that left the
/// directory give no vod row, and their profile-less hosts no creator row — the startup
/// back-fill (`reconcile(All)`) included.
#[tokio::test]
async fn reconcile_catalogues_only_recordings_in_listed_channels() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let f = reconcile_fixture(&server).await;
    let pool = &server.pool;
    let enc = format!("!enc_{}:test", f.tag);
    let inv = format!("!inv_{}:test", f.tag);
    let gone = format!("!gone_{}:test", f.tag);
    server.stub.answer_post(
        "/publicRooms",
        StatusCode::OK,
        serde_json::json!({ "chunk": [
            { "room_id": f.room, "name": "Rec", "join_rule": "public" },
            { "room_id": enc, "name": "Encrypted", "join_rule": "public" },
            { "room_id": inv, "name": "Invite only", "join_rule": "invite" },
        ]}),
    );
    server.stub.answer_get(
        &format!("{enc}/state/m.room.encryption/"),
        StatusCode::OK,
        serde_json::json!({ "algorithm": "m.megolm.v1.aes-sha2" }),
    );
    // `gone` was a channel once: its stale room row must not let its recording through (the
    // channel sync runs before the eligibility reads).
    seed_channel(pool, &gone).await;
    let mut private_hosts = Vec::new();
    let mut private_recs = Vec::new();
    for (i, room) in [&enc, &inv, &gone].into_iter().enumerate() {
        let pk = insert_mm_room(pool, room).await;
        let host = format!("@private{i}_{}:s", f.tag);
        let stream = format!("sp{i}_{}", f.tag);
        let rec = format!("rp{i}_{}", f.tag);
        insert_stream(pool, &stream, pk, &host, "ended", true, false).await;
        insert_recording(pool, &rec, &stream, pk, &host, "ready", false).await;
        private_hosts.push(host);
        private_recs.push(rec);
    }

    let report =
        mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false)
            .await
            .unwrap();
    let only_r1 = std::collections::HashSet::from([f.r1.clone()]);
    assert_eq!(local_vods(pool, &origin, &f.tag).await, only_r1, "{report:?}");
    let creators = mm_db::catalog_db::local_ids(pool, &origin, "creator").await.unwrap();
    assert!(creators.contains(&f.host), "{report:?}");
    for host in &private_hosts {
        assert!(!creators.contains(host), "{host} has no stream in a listed channel");
    }
    assert!(
        !mm_db::catalog_db::local_ids(pool, &origin, "room").await.unwrap().contains(&gone),
        "the stale channel row is gone"
    );
    // A scoped run reads the same gate.
    for rec in &private_recs {
        mm_api::catalogue::reconcile(
            &server.state,
            mm_api::catalogue::ReconcileScope::Recording(rec.clone()),
            false,
        )
        .await
        .unwrap();
    }
    assert_eq!(local_vods(pool, &origin, &f.tag).await, only_r1);
    reconcile_cleanup(&server, &f).await;
}

/// C1, I2, M7: the stream-start hook writes a live row (and the host's creator row) only for
/// a stream in a listed channel whose host is not suspended. A room that is not a channel
/// (encrypted, invite-only, unlisted) or has MatrixMedia off gets nothing.
#[tokio::test]
async fn live_hook_catalogues_only_streams_in_listed_channels() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let channel = format!("!chan_{tag}:test");
    let private = format!("!priv_{tag}:test");
    let off = format!("!mmoff_{tag}:test");
    seed_channel(pool, &channel).await;
    sqlx::query(
        "INSERT INTO mm_room_config (matrix_room_id, mm_enabled, updated_by) VALUES ($1, false, 'test')",
    )
    .bind(&off)
    .execute(pool)
    .await
    .unwrap();
    let channel_pk = insert_mm_room(pool, &channel).await;
    let private_pk = insert_mm_room(pool, &private).await;
    let off_pk = insert_mm_room(pool, &off).await;
    // (case, matrix room, host, stream)
    let cases: Vec<(&str, String, String, String)> = [
        ("ok", &channel, channel_pk),
        ("priv", &private, private_pk),
        ("off", &off, off_pk),
        ("sus", &channel, channel_pk),
    ]
    .into_iter()
    .map(|(name, room, _)| {
        (name, room.clone(), format!("@live{name}_{tag}:s"), format!("sl{name}_{tag}"))
    })
    .collect();
    for ((_, _, host, stream), pk) in cases.iter().zip([channel_pk, private_pk, off_pk, channel_pk]) {
        insert_stream(pool, stream, pk, host, "active", true, false).await;
    }
    set_suspended(pool, &cases[3].2, true).await;

    for (_, room, _, stream) in &cases {
        let stream = load_stream(pool, stream).await;
        mm_api::catalogue::on_stream_started(&server.state, &stream, room).await;
    }

    let live = tagged(mm_db::catalog_db::local_ids(pool, &origin, "live").await.unwrap(), &tag);
    assert_eq!(live, std::collections::HashSet::from([cases[0].3.clone()]));
    let creators = mm_db::catalog_db::local_ids(pool, &origin, "creator").await.unwrap();
    assert!(creators.contains(&cases[0].2), "the channel's host gets a creator row");
    for (name, _, host, _) in &cases[1..] {
        assert!(!creators.contains(host), "{name}: no creator row");
    }
    // ensure_creator on its own applies the same gate.
    mm_api::catalogue::ensure_creator(&server.state, &cases[1].2, &private).await;
    mm_api::catalogue::ensure_creator(&server.state, &cases[3].2, &channel).await;
    let creators = mm_db::catalog_db::local_ids(pool, &origin, "creator").await.unwrap();
    assert!(!creators.contains(&cases[1].2) && !creators.contains(&cases[3].2));

    for q in [
        "DELETE FROM mm_streams WHERE id LIKE $1",
        "DELETE FROM mm_rooms WHERE matrix_room_id LIKE $1",
        "DELETE FROM mm_room_config WHERE matrix_room_id LIKE $1",
        "DELETE FROM mm_user_moderation WHERE user_id LIKE $1",
        "DELETE FROM mm_public_catalogue WHERE resource_id LIKE $1",
    ] {
        sqlx::query(q).bind(format!("%{tag}%")).execute(pool).await.unwrap();
    }
}

/// C1: search shows a local live or vod row only while its room is a listed channel; a
/// peer's rows are not gated by our channels.
#[tokio::test]
async fn search_shows_local_rows_only_while_their_channel_is_listed() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let room = format!("!gate_{tag}:test");
    let host = format!("@gatehost_{tag}:s");
    let vod = local_row("vod", &format!("vod-{tag}"), Some(&room), &host, "Gate vod");
    insert_vod_recording(pool, &vod.resource_id, &host).await;
    let live = local_row("live", &format!("live-{tag}"), Some(&room), &host, "Gate live");
    insert_live_stream(pool, &live.resource_id, &room, &host).await;
    let peer_room = format!("!p_{tag}:peer");
    let mut peer = local_row("vod", &format!("peervod-{tag}"), Some(&peer_room), &host, "Peer");
    peer.origin_server = PEER.into();
    for e in [&vod, &live, &peer] {
        mm_db::catalog_db::upsert_entry(pool, e).await.unwrap();
    }
    let who = format!("@viewer_{tag}:s");

    let ids = search_ids(&server, &tag, &who).await;
    assert!(!ids.contains(&vod.resource_id) && !ids.contains(&live.resource_id), "{ids:?}");
    assert!(ids.contains(&peer.resource_id), "peer rows are not gated: {ids:?}");

    seed_channel(pool, &room).await;
    let ids = search_ids(&server, &tag, &who).await;
    assert!(ids.contains(&vod.resource_id) && ids.contains(&live.resource_id), "{ids:?}");

    drop_tagged(pool, &tag).await;
}

/// C2: a deactivated user stays out of search: the action flags the user like a
/// suspension, so the next full reconcile does not bring their recordings or creator row
/// back. Driven through `POST /moderation/actions`.
#[tokio::test]
async fn deactivated_user_stays_out_after_reconcile() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let f = reconcile_fixture(&server).await;
    let all = || {
        mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false)
    };
    all().await.unwrap();
    let has_creator = || async {
        mm_db::catalog_db::local_ids(&server.pool, &origin, "creator")
            .await
            .unwrap()
            .contains(&f.host)
    };
    assert!(local_vods(&server.pool, &origin, &f.tag).await.contains(&f.r1));
    assert!(has_creator().await);

    let admin = spawn_admin(&server).await;
    let resp = reqwest::Client::new()
        .post(format!("{admin}/moderation/actions"))
        .bearer_auth(ADMIN_TOKEN)
        .json(&serde_json::json!({
            "action_type": "deactivate_user",
            "target_type": "user",
            "target_id": f.host,
            "reason": "test deactivation",
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    assert_eq!(status, StatusCode::OK, "{}", resp.text().await.unwrap_or_default());
    assert!(
        server.stub.recorded().iter().any(|r| r.path.contains("/_synapse/admin/v1/deactivate/")),
        "Synapse deactivation called"
    );
    assert!(!local_vods(&server.pool, &origin, &f.tag).await.contains(&f.r1));
    assert!(!has_creator().await);

    all().await.unwrap();
    assert!(
        !local_vods(&server.pool, &origin, &f.tag).await.contains(&f.r1),
        "reconcile must not bring a deactivated user's recording back"
    );
    assert!(!has_creator().await, "nor their creator row");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mm_moderation_actions
         WHERE action_type = 'deactivate_user' AND target_id = $1",
    )
    .bind(&f.host)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(audited, 1, "the action is in the audit log");
    reconcile_cleanup(&server, &f).await;
}

/// `(suspended, suspended_by, reason)` of the user's moderation row, if any.
async fn moderation_row(
    pool: &PgPool,
    user: &str,
) -> Option<(bool, Option<String>, Option<String>)> {
    sqlx::query_as(
        "SELECT suspended, suspended_by, reason FROM mm_user_moderation WHERE user_id = $1",
    )
    .bind(user)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn admin_deactivate(server: &Server, user: &str) -> StatusCode {
    let admin = spawn_admin(server).await;
    reqwest::Client::new()
        .post(format!(
            "{admin}/synapse/deactivate/{}",
            urlencoding::encode(user)
        ))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .unwrap()
        .status()
}

/// L2: the admin Synapse deactivate route flags the erased user like the moderation
/// action does and removes their catalogue rows; the next full reconcile brings nothing
/// back.
#[tokio::test]
async fn admin_synapse_deactivate_flags_the_user_and_removes_their_rows() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let f = reconcile_fixture(&server).await;
    let all = || {
        mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false)
    };
    all().await.unwrap();
    let has_creator = || async {
        mm_db::catalog_db::local_ids(&server.pool, &origin, "creator")
            .await
            .unwrap()
            .contains(&f.host)
    };
    assert!(
        local_vods(&server.pool, &origin, &f.tag)
            .await
            .contains(&f.r1)
    );
    assert!(has_creator().await);

    assert_eq!(admin_deactivate(&server, &f.host).await, StatusCode::OK);
    assert!(
        server
            .stub
            .recorded()
            .iter()
            .any(|r| r.path.contains("/_synapse/admin/v1/deactivate/")),
        "Synapse deactivation called"
    );
    // The static admin token has no identity: the moderation path's operator id.
    assert_eq!(
        moderation_row(&server.pool, &f.host).await,
        Some((
            true,
            Some(format!("@operator:{origin}")),
            Some("deactivated".to_string())
        ))
    );
    assert!(
        !local_vods(&server.pool, &origin, &f.tag)
            .await
            .contains(&f.r1)
    );
    assert!(!has_creator().await);

    all().await.unwrap();
    assert!(
        !local_vods(&server.pool, &origin, &f.tag)
            .await
            .contains(&f.r1),
        "reconcile must not bring a deactivated user's recording back"
    );
    assert!(!has_creator().await, "nor their creator row");
    reconcile_cleanup(&server, &f).await;
}

/// L2: when Synapse refuses the deactivation, nothing is flagged or removed.
#[tokio::test]
async fn admin_synapse_deactivate_failure_sets_nothing() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let f = reconcile_fixture(&server).await;
    mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false)
        .await
        .unwrap();
    server.stub.answer_post(
        &format!("/deactivate/{}", f.host),
        StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({ "errcode": "M_UNKNOWN", "error": "stub failure" }),
    );

    assert_eq!(
        admin_deactivate(&server, &f.host).await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(moderation_row(&server.pool, &f.host).await, None);
    assert!(
        local_vods(&server.pool, &origin, &f.tag)
            .await
            .contains(&f.r1)
    );
    assert!(
        mm_db::catalog_db::local_ids(&server.pool, &origin, "creator")
            .await
            .unwrap()
            .contains(&f.host)
    );
    reconcile_cleanup(&server, &f).await;
}

/// I1: the host's own delete and the admin delete remove the recording's vod row.
#[tokio::test]
async fn deleting_a_recording_removes_its_vod_row() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let f = reconcile_fixture(&server).await;
    let r8 = format!("r8_{}", f.tag);
    insert_recording(&server.pool, &r8, &f.s1, f.room_pk, &f.host, "ready", false).await;
    mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false)
        .await
        .unwrap();
    let vods = local_vods(&server.pool, &origin, &f.tag).await;
    assert!(vods.contains(&f.r1) && vods.contains(&r8), "{vods:?}");

    let resp = reqwest::Client::new()
        .delete(format!("{}/_mm/client/v1/recordings/{}", server.base, f.r1))
        .bearer_auth(bearer(&f.host))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!local_vods(&server.pool, &origin, &f.tag).await.contains(&f.r1), "host delete");
    assert!(tombstone_exists(&server.pool, &origin, "vod", &f.r1).await);

    let admin = spawn_admin(&server).await;
    let resp = reqwest::Client::new()
        .delete(format!("{admin}/recordings/{r8}"))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!local_vods(&server.pool, &origin, &f.tag).await.contains(&r8), "admin delete");
    reconcile_cleanup(&server, &f).await;
}

/// I1: search never returns a local vod whose recording is hidden or no longer ready, even
/// while its catalogue row is still there.
#[tokio::test]
async fn search_hides_a_vod_whose_recording_is_hidden_or_deleted() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let f = reconcile_fixture(&server).await;
    mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false)
        .await
        .unwrap();
    let who = format!("@viewer_{}:s", f.tag);
    assert!(search_ids(&server, &f.tag, &who).await.contains(&f.r1));

    set_hidden(&server.pool, &f.r1, true).await;
    assert!(local_vods(&server.pool, &origin, &f.tag).await.contains(&f.r1), "row still there");
    assert!(!search_ids(&server, &f.tag, &who).await.contains(&f.r1), "hidden recording");

    set_hidden(&server.pool, &f.r1, false).await;
    assert!(search_ids(&server, &f.tag, &who).await.contains(&f.r1));
    sqlx::query("UPDATE mm_recordings SET status = 'deleted' WHERE id = $1")
        .bind(&f.r1)
        .execute(&server.pool)
        .await
        .unwrap();
    assert!(!search_ids(&server, &f.tag, &who).await.contains(&f.r1), "deleted recording");
    reconcile_cleanup(&server, &f).await;
}

/// I3: a category page needs a signed-in user and lists only catalogued items, live first;
/// a stream that is not in the catalogue never shows.
#[tokio::test]
async fn category_page_lists_only_catalogued_items_to_signed_in_users() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let slug = format!("catpage-{tag}");
    insert_category(pool, &format!("Cat page {tag}"), Some(&slug)).await;
    let category_id: Uuid =
        sqlx::query_scalar("SELECT id FROM mm_content_categories WHERE slug = $1")
            .bind(&slug)
            .fetch_one(pool)
            .await
            .unwrap();
    let channel = format!("!catpage_{tag}:test");
    seed_channel(pool, &channel).await;
    let host = format!("@cathost_{tag}:s");
    let mut live = local_row("live", &format!("live-{tag}"), Some(&channel), &host, "Cat live");
    live.category_slug = Some(slug.clone());
    insert_live_stream(pool, &live.resource_id, &channel, &host).await;
    let mut vod = local_row("vod", &format!("vod-{tag}"), Some(&channel), &host, "Cat vod");
    vod.category_slug = Some(slug.clone());
    insert_vod_recording(pool, &vod.resource_id, &host).await;
    for e in [&vod, &live] {
        mm_db::catalog_db::upsert_entry(pool, e).await.unwrap();
    }
    // An active stream in the category that is not catalogued (a private room).
    let private = insert_mm_room(pool, &format!("!catpriv_{tag}:test")).await;
    let uncatalogued = format!("scat_{tag}");
    insert_stream(pool, &uncatalogued, private, &host, "active", true, false).await;
    sqlx::query("UPDATE mm_streams SET category_id = $2 WHERE id = $1")
        .bind(&uncatalogued)
        .bind(category_id)
        .execute(pool)
        .await
        .unwrap();

    let who = format!("@viewer_{tag}:s");
    let (status, body) = get(&server, &format!("/discover/categories/{slug}"), &who).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["category"]["slug"], slug.as_str(), "{body}");
    let items = body["items"].as_array().expect("items");
    let ids: Vec<&str> = items.iter().map(|i| i["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec![live.resource_id.as_str(), vod.resource_id.as_str()], "{body}");
    assert_eq!(items[0]["kind"], "live");
    assert_eq!(items[0]["live"], true);
    assert_eq!(items[0]["stream_id"], live.resource_id.as_str());
    assert_eq!(items[0]["host_user_id"], host.as_str());
    assert_eq!(items[1]["kind"], "vod");
    assert_eq!(items[1]["live"], false);

    let anon = reqwest::Client::new()
        .get(format!("{}/_mm/client/v1/discover/categories/{slug}", server.base))
        .send()
        .await
        .unwrap();
    assert!(
        matches!(anon.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "anonymous request: {}",
        anon.status()
    );

    for q in [
        "DELETE FROM mm_recordings WHERE id LIKE $1",
        "DELETE FROM mm_streams WHERE id LIKE $1",
        "DELETE FROM mm_rooms WHERE matrix_room_id LIKE $1",
        "DELETE FROM mm_public_catalogue WHERE resource_id LIKE $1",
        "DELETE FROM mm_content_categories WHERE slug LIKE $1",
    ] {
        sqlx::query(q).bind(format!("%{tag}%")).execute(pool).await.unwrap();
    }
}

/// M5: federation search never hands a peer a category (categories are local-only).
#[tokio::test]
async fn federation_search_never_returns_categories() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let word = format!("zzfedcat{}", Uuid::new_v4().simple());
    let category = mm_db::catalog_db::category_entry(&origin, &word, &word);
    let creator = mm_db::catalog_db::creator_entry(&origin, &format!("@{word}:s"), &word);
    for e in [&category, &creator] {
        mm_db::catalog_db::upsert_entry(&server.pool, e).await.unwrap();
    }
    let resp = reqwest::Client::new()
        .get(format!("{}/_mm/federation/v1/search?q={word}", server.base))
        .header("x-mm-origin-server", PEER)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let kinds: Vec<&str> =
        body.as_array().expect("array").iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"creator"), "{body}");
    assert!(!kinds.contains(&"category"), "{body}");
    sqlx::query("DELETE FROM mm_public_catalogue WHERE resource_id LIKE $1")
        .bind(format!("%{word}%"))
        .execute(&server.pool)
        .await
        .unwrap();
}

// ---- trending and discovery gates (L3) --------------------------------------

/// Stream ids `calculate_trending` returns, among those containing `tag`.
async fn trending_ids(pool: &PgPool, tag: &str) -> std::collections::HashSet<String> {
    let origin = Config::default().matrix.server_name.clone();
    let engine = mm_recommendations::TrendingEngine::new(pool.clone(), origin);
    let ids = engine
        .calculate_trending()
        .await
        .into_iter()
        .map(|t| t.stream_id)
        .collect();
    tagged(ids, tag)
}

/// One view of `stream` by each of `times` fans (one row per user, stream and action).
async fn interact(pool: &PgPool, stream: &str, times: usize) {
    for n in 0..times {
        sqlx::query(
            "INSERT INTO mm_user_interactions (user_id, stream_id, action_type)
             VALUES ($1, $2, 'view')",
        )
        .bind(format!("@fan{n}:s"))
        .bind(stream)
        .execute(pool)
        .await
        .expect("interaction");
    }
}

async fn drop_tagged(pool: &PgPool, tag: &str) {
    for q in [
        "DELETE FROM mm_recordings WHERE id LIKE $1",
        "DELETE FROM mm_user_interactions WHERE stream_id LIKE $1",
        "DELETE FROM mm_streams WHERE id LIKE $1",
        "DELETE FROM mm_rooms WHERE matrix_room_id LIKE $1",
        "DELETE FROM mm_user_moderation WHERE user_id LIKE $1",
        "DELETE FROM mm_public_catalogue WHERE resource_id LIKE $1",
    ] {
        sqlx::query(q)
            .bind(format!("%{tag}%"))
            .execute(pool)
            .await
            .unwrap();
    }
}

/// L3: a local live catalogue row reaches trending only while its room is a listed
/// channel, the same gate search applies.
#[tokio::test]
async fn trending_lists_a_local_live_row_only_while_its_channel_is_listed() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let tag = Uuid::new_v4().simple().to_string();
    let room = format!("!trendlive_{tag}:test");
    let live = local_row(
        "live",
        &format!("live-{tag}"),
        Some(&room),
        &format!("@h_{tag}:s"),
        "Live",
    );
    insert_live_stream(
        &server.pool,
        &live.resource_id,
        &room,
        &format!("@h_{tag}:s"),
    )
    .await;
    mm_db::catalog_db::upsert_entry(&server.pool, &live)
        .await
        .unwrap();

    let ids = trending_ids(&server.pool, &tag).await;
    assert!(!ids.contains(&live.resource_id), "{ids:?}");

    seed_channel(&server.pool, &room).await;
    let ids = trending_ids(&server.pool, &tag).await;
    assert!(ids.contains(&live.resource_id), "{ids:?}");
    drop_tagged(&server.pool, &tag).await;
}

/// L3: an interaction scores a stream only when the stream passes the live-row rule:
/// discoverable, not E2EE, its room a listed channel, host not suspended. Interactions
/// on a stream row that is gone are dropped.
#[tokio::test]
async fn trending_counts_interactions_only_for_streams_in_listed_channels() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let room = format!("!trendint_{tag}:test");
    let room_pk = insert_mm_room(pool, &room).await;
    let (host, sus) = (format!("@h_{tag}:s"), format!("@sus_{tag}:s"));
    let id = |name: &str| format!("{name}-{tag}");
    insert_stream(pool, &id("ok"), room_pk, &host, "active", true, false).await;
    insert_stream(pool, &id("e2ee"), room_pk, &host, "active", true, true).await;
    insert_stream(
        pool,
        &id("unlisted"),
        room_pk,
        &host,
        "active",
        false,
        false,
    )
    .await;
    insert_stream(pool, &id("sus"), room_pk, &sus, "active", true, false).await;
    set_suspended(pool, &sus, true).await;
    for name in ["ok", "e2ee", "unlisted", "sus", "gone"] {
        interact(pool, &id(name), 3).await;
    }

    let ids = trending_ids(pool, &tag).await;
    assert!(ids.is_empty(), "no channel row, nothing trends: {ids:?}");

    seed_channel(pool, &room).await;
    let ids = trending_ids(pool, &tag).await;
    assert_eq!(
        ids,
        std::collections::HashSet::from([id("ok")]),
        "only the stream in the channel"
    );
    drop_tagged(pool, &tag).await;
}

/// L3: related streams of the same category never include a gated row, and a gated
/// stream lends its category to nothing.
#[tokio::test]
async fn related_same_category_skips_gated_rows() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let tag = Uuid::new_v4().simple().to_string();
    let channel = format!("!relch_{tag}:test");
    let unlisted = format!("!relun_{tag}:test");
    seed_channel(pool, &channel).await;
    let channel_pk = insert_mm_room(pool, &channel).await;
    let unlisted_pk = insert_mm_room(pool, &unlisted).await;
    let slug = format!("cat-{tag}");
    let row = |kind: &str, id: &str, room: &str| mm_db::models::CatalogueEntry {
        category_slug: Some(slug.clone()),
        ..local_row(kind, id, Some(room), &format!("@h_{id}:s"), "Related")
    };
    // The streams whose related list is asked for: one in the channel, one not.
    let (seed, gated_seed) = (format!("seed-{tag}"), format!("gseed-{tag}"));
    insert_stream(
        pool,
        &seed,
        channel_pk,
        &format!("@h_{seed}:s"),
        "active",
        true,
        false,
    )
    .await;
    insert_stream(
        pool,
        &gated_seed,
        unlisted_pk,
        &format!("@h_{gated_seed}:s"),
        "active",
        true,
        false,
    )
    .await;
    let ok = format!("vodok-{tag}");
    insert_vod_recording(pool, &ok, &format!("@h_{ok}:s")).await;
    let gated = format!("vodgated-{tag}");
    let mut peer = row("vod", &format!("peerfeed-{tag}"), &format!("!p_{tag}:peer"));
    peer.origin_server = PEER.into();
    peer.provenance = "feed".into();
    for e in [
        &row("live", &seed, &channel),
        &row("live", &gated_seed, &unlisted),
        &row("vod", &ok, &channel),
        &row("vod", &gated, &unlisted),
        &peer,
    ] {
        mm_db::catalog_db::upsert_entry(pool, e).await.unwrap();
    }

    let service = mm_recommendations::DiscoveryService::new(
        pool.clone(),
        Arc::new(mm_recommendations::TrendingEngine::new(
            pool.clone(),
            origin.clone(),
        )),
        origin,
    );
    let related = |ids: Vec<mm_recommendations::discovery::DiscoveryItem>| {
        tagged(ids.into_iter().map(|i| i.stream_id).collect(), &tag)
    };
    let ids = related(service.related(&seed, 10).await);
    assert!(ids.contains(&ok), "{ids:?}");
    assert!(
        !ids.contains(&gated) && !ids.contains(&peer.resource_id),
        "{ids:?}"
    );
    let ids = related(service.related(&gated_seed, 10).await);
    assert!(
        !ids.contains(&ok),
        "a gated stream lends its category to nothing: {ids:?}"
    );
    drop_tagged(pool, &tag).await;
}

// ---- task 10 fix round 1 ------------------------------------------------------

fn discovery_service(pool: &PgPool) -> mm_recommendations::DiscoveryService {
    let origin = Config::default().matrix.server_name.clone();
    mm_recommendations::DiscoveryService::new(
        pool.clone(),
        Arc::new(mm_recommendations::TrendingEngine::new(
            pool.clone(),
            origin.clone(),
        )),
        origin,
    )
}

/// Stream ids `related(stream)` returns, among those containing `tag`.
async fn related_ids(pool: &PgPool, stream: &str, tag: &str) -> std::collections::HashSet<String> {
    let items = discovery_service(pool).related(stream, 10).await;
    tagged(items.into_iter().map(|i| i.stream_id).collect(), tag)
}

/// F2: a `provenance='feed'` row, ours or a peer's, never reaches search, trending or
/// related, even in a room its origin lists as a channel. A peer row with another
/// provenance stays visible on all three.
#[tokio::test]
async fn feed_rows_never_reach_search_trending_or_related() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let channel = format!("!feedch_{tag}:test");
    seed_channel(pool, &channel).await;
    let channel_pk = insert_mm_room(pool, &channel).await;
    let peer_room = format!("!feedp_{tag}:peer");
    let slug = format!("cat-{tag}");
    let row =
        |id: &str, room: &str, origin: &str, provenance: &str| mm_db::models::CatalogueEntry {
            origin_server: origin.into(),
            provenance: provenance.into(),
            category_slug: Some(slug.clone()),
            ..local_row("live", id, Some(room), &format!("@h_{id}:s"), "Feed gate")
        };
    let origin = Config::default().matrix.server_name.clone();
    let seed = format!("seed-{tag}");
    insert_stream(
        pool,
        &seed,
        channel_pk,
        &format!("@h_{seed}:s"),
        "active",
        true,
        false,
    )
    .await;
    let (local_feed, peer_feed, peer_synced) = (
        format!("lfeed-{tag}"),
        format!("pfeed-{tag}"),
        format!("psync-{tag}"),
    );
    for e in [
        &row(&seed, &channel, &origin, "local"),
        &row(&local_feed, &channel, &origin, "feed"),
        &mm_db::catalog_db::room_entry(PEER, &peer_room, "Peer channel"),
        &row(&peer_feed, &peer_room, PEER, "feed"),
        &row(&peer_synced, &peer_room, PEER, "local"),
    ] {
        mm_db::catalog_db::upsert_entry(pool, e).await.unwrap();
    }

    let who = format!("@viewer_{tag}:s");
    for (surface, ids) in [
        ("search", search_ids(&server, &tag, &who).await),
        ("trending", trending_ids(pool, &tag).await),
        ("related", related_ids(pool, &seed, &tag).await),
    ] {
        assert!(
            !ids.contains(&local_feed) && !ids.contains(&peer_feed),
            "{surface}: {ids:?}"
        );
        assert!(ids.contains(&peer_synced), "{surface}: {ids:?}");
    }
    drop_tagged(pool, &tag).await;
}

/// F2: the catalogue sync export never hands a peer a `provenance='feed'` row.
#[tokio::test]
async fn federation_catalog_never_exports_feed_rows() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let tag = Uuid::new_v4().simple().to_string();
    let since = chrono::Utc::now() - chrono::Duration::seconds(5);
    let room = format!("!feedexp_{tag}:test");
    let host = format!("@h_{tag}:s");
    let mut feed = local_row("live", &format!("feed-{tag}"), Some(&room), &host, "Feed");
    feed.provenance = "feed".into();
    let local = local_row("live", &format!("local-{tag}"), Some(&room), &host, "Local");
    // The export applies the visibility gate: the local row needs its channel and stream.
    seed_channel(&server.pool, &room).await;
    insert_live_stream(&server.pool, &local.resource_id, &room, &host).await;
    for e in [&feed, &local] {
        mm_db::catalog_db::upsert_entry(&server.pool, e)
            .await
            .unwrap();
    }
    let resp = reqwest::Client::new()
        .get(format!("{}/_mm/federation/v1/catalog", server.base))
        .query(&[("since", since.to_rfc3339()), ("limit", "1000".to_string())])
        .header("x-mm-origin-server", PEER)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let ids: std::collections::HashSet<String> = body["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|e| e["resource_id"].as_str().unwrap().to_string())
        .collect();
    let ids = tagged(ids, &tag);
    assert!(ids.contains(&local.resource_id), "{body}");
    assert!(!ids.contains(&feed.resource_id), "{body}");
    drop_tagged(&server.pool, &tag).await;
}

/// F2: a local row the old feed mirror overwrote with `provenance='feed'` is hidden
/// until the startup reconcile rewrites it with the writer's provenance; then it is
/// searchable again.
#[tokio::test]
async fn reconcile_rewrites_a_feed_row_with_the_writers_provenance() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let f = reconcile_fixture(&server).await;
    let mut stale = local_row(
        "vod",
        &f.r1,
        Some(&f.room),
        &f.host,
        "Overwritten by the feed",
    );
    stale.provenance = "feed".into();
    mm_db::catalog_db::upsert_entry(&server.pool, &stale)
        .await
        .unwrap();
    let who = format!("@viewer_{}:s", f.tag);
    assert!(
        !search_ids(&server, &f.tag, &who).await.contains(&f.r1),
        "a feed row is hidden"
    );

    mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false)
        .await
        .unwrap();
    let provenance: String = sqlx::query_scalar(
        "SELECT provenance FROM mm_public_catalogue
         WHERE origin_server = $1 AND kind = 'vod' AND resource_id = $2",
    )
    .bind(&origin)
    .bind(&f.r1)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(provenance, "local");
    assert!(
        search_ids(&server, &f.tag, &who).await.contains(&f.r1),
        "visible again"
    );
    reconcile_cleanup(&server, &f).await;
}

/// A free tier of `host` that they let people into. What is for its level, or above, is theirs.
async fn lets_people_in(pool: &PgPool, host: &str, level: i32) {
    sqlx::query(
        "INSERT INTO mm_subscription_tiers (creator_user_id, tier_level, name, price_cents, needs_approval)
         VALUES ($1, $2, 'Family', 0, true)",
    )
    .bind(host)
    .bind(level)
    .execute(pool)
    .await
    .expect("a tier people are let into");
}

/// As the creator's default level is stored: beside the stream.
async fn set_stream_tier(pool: &PgPool, stream: &str, level: i32) {
    sqlx::query(
        "INSERT INTO mm_content_gates (content_type, content_id, creator_user_id, min_tier_level)
         SELECT 'stream', id, host_user_id, $2 FROM mm_streams WHERE id = $1",
    )
    .bind(stream)
    .bind(level)
    .execute(pool)
    .await
    .expect("a stream for a level");
}

/// Directory-room sends (`PUT …/rooms/{dir}/send/…feed.broadcast.{kind}…`) for `stream`.
fn directory_sends(server: &Server, dir: &str, kind: &str, stream: &str) -> usize {
    server
        .stub
        .recorded()
        .iter()
        .filter(|r| {
            r.method == "PUT"
                && r.path.contains(&format!("/rooms/{dir}/send/"))
                && r.path.contains(&format!("feed.broadcast.{kind}"))
                && r.body["stream_id"] == stream
        })
        .count()
}

/// F3: a stream is announced into the directory rooms (start and end) only when its
/// room is a listed channel; a stream in a room with no channel row is not.
#[tokio::test]
async fn directory_announces_only_streams_in_listed_channels() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let dir = format!("!dir_{tag}:test");
    let mut cfg = (*server.state.config()).clone();
    cfg.federation.directory_rooms = vec![dir.clone()];
    server.state.config_handle.store(cfg);
    let (channel, unlisted) = (format!("!dirch_{tag}:test"), format!("!dirun_{tag}:test"));
    seed_channel(pool, &channel).await;
    let (channel_pk, unlisted_pk) = (
        insert_mm_room(pool, &channel).await,
        insert_mm_room(pool, &unlisted).await,
    );
    let host = format!("@h_{tag}:s");
    let (listed, private) = (format!("listed-{tag}"), format!("private-{tag}"));
    insert_stream(pool, &listed, channel_pk, &host, "active", true, false).await;
    insert_stream(pool, &private, unlisted_pk, &host, "active", true, false).await;

    // For a level that costs money it is announced, for people the host lets in it is not.
    lets_people_in(pool, &host, 3).await;
    let (gold, family) = (format!("gold-{tag}"), format!("family-{tag}"));
    for (id, level) in [(&gold, 2), (&family, 3)] {
        insert_stream(pool, id, channel_pk, &host, "active", true, false).await;
        set_stream_tier(pool, id, level).await;
    }

    for (id, room) in
        [(&listed, &channel), (&private, &unlisted), (&gold, &channel), (&family, &channel)]
    {
        let stream = load_stream(pool, id).await;
        mm_api::directory_announce::announce_started(&server.state, &stream, room, None)
            .expect("spawned")
            .await
            .unwrap();
        mm_api::directory_announce::announce_ended(&server.state, &stream, 1000)
            .expect("spawned")
            .await
            .unwrap();
    }
    assert_eq!(directory_sends(&server, &dir, "started", &listed), 1);
    assert_eq!(directory_sends(&server, &dir, "ended", &listed), 1);
    assert_eq!(directory_sends(&server, &dir, "started", &private), 0);
    assert_eq!(directory_sends(&server, &dir, "ended", &private), 0);
    assert_eq!(directory_sends(&server, &dir, "started", &gold), 1);
    assert_eq!(directory_sends(&server, &dir, "started", &family), 0);
    assert_eq!(directory_sends(&server, &dir, "ended", &family), 0);
    drop_tagged(pool, &tag).await;
}

/// F4: related's same-creator streams pass the live-row rule: in a listed channel,
/// discoverable, not E2EE, host not suspended, and not only for people the host lets in.
#[tokio::test]
async fn related_same_creator_returns_only_catalogable_streams() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let (channel, unlisted) = (format!("!scch_{tag}:test"), format!("!scun_{tag}:test"));
    seed_channel(pool, &channel).await;
    let (channel_pk, unlisted_pk) = (
        insert_mm_room(pool, &channel).await,
        insert_mm_room(pool, &unlisted).await,
    );
    let host = format!("@h_{tag}:s");
    let id = |name: &str| format!("{name}-{tag}");
    insert_stream(pool, &id("seed"), channel_pk, &host, "active", true, false).await;
    insert_stream(pool, &id("ok"), channel_pk, &host, "active", true, false).await;
    insert_stream(
        pool,
        &id("unlisted-room"),
        unlisted_pk,
        &host,
        "active",
        true,
        false,
    )
    .await;
    insert_stream(pool, &id("e2ee"), channel_pk, &host, "active", true, true).await;
    insert_stream(
        pool,
        &id("undiscoverable"),
        channel_pk,
        &host,
        "active",
        false,
        false,
    )
    .await;
    lets_people_in(pool, &host, 3).await;
    insert_stream(pool, &id("family"), channel_pk, &host, "active", true, false).await;
    set_stream_tier(pool, &id("family"), 4).await;

    let ids = related_ids(pool, &id("seed"), &tag).await;
    assert_eq!(
        ids,
        std::collections::HashSet::from([id("ok")]),
        "only the catalogable stream"
    );

    set_suspended(pool, &host, true).await;
    let ids = related_ids(pool, &id("seed"), &tag).await;
    assert!(
        ids.is_empty(),
        "a suspended host's streams are not related: {ids:?}"
    );
    drop_tagged(pool, &tag).await;
}

// ---- SEARCH-14: unlist switch, stream edits reach search, browse, locked tier -------

/// `method /_mm/client/v1{path}` with a JSON body, as `who`.
async fn send_json(
    server: &Server,
    method: reqwest::Method,
    path: &str,
    who: &str,
    body: Value,
) -> (StatusCode, Value) {
    let resp = reqwest::Client::new()
        .request(method, format!("{}/_mm/client/v1{path}", server.base))
        .bearer_auth(bearer(who))
        .json(&body)
        .send()
        .await
        .expect("request");
    let status = resp.status();
    (status, resp.json().await.unwrap_or(Value::Null))
}

async fn stream_discoverable(pool: &PgPool, id: &str) -> bool {
    sqlx::query_scalar("SELECT discoverable FROM mm_streams WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("stream row")
}

/// SEARCH-3's missing half: an unlisted stream in a listed channel, whose host has no
/// creator profile, gives no live row and no creator row. The discoverable stream next to
/// it is the positive control: the same hook does write both rows for it.
#[tokio::test]
async fn unlisted_stream_gets_no_live_or_creator_row() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let channel = format!("!unl_{tag}:test");
    seed_channel(pool, &channel).await;
    let pk = insert_mm_room(pool, &channel).await;
    // No creator profile for either host: only a stream start could give them a row.
    let (unlisted_host, listed_host) = (format!("@unlisted_{tag}:s"), format!("@listed_{tag}:s"));
    let (unlisted, listed) = (format!("sunl_{tag}"), format!("slst_{tag}"));
    insert_stream(pool, &unlisted, pk, &unlisted_host, "active", false, false).await;
    insert_stream(pool, &listed, pk, &listed_host, "active", true, false).await;
    for id in [&unlisted, &listed] {
        let stream = load_stream(pool, id).await;
        mm_api::catalogue::on_stream_started(&server.state, &stream, &channel).await;
    }

    let live = tagged(
        mm_db::catalog_db::local_ids(pool, &origin, "live")
            .await
            .unwrap(),
        &tag,
    );
    assert_eq!(
        live,
        std::collections::HashSet::from([listed.clone()]),
        "only the listed stream"
    );
    let creators = mm_db::catalog_db::local_ids(pool, &origin, "creator")
        .await
        .unwrap();
    assert!(
        creators.contains(&listed_host),
        "positive control: the listed host has a row"
    );
    assert!(
        !creators.contains(&unlisted_host),
        "the unlisted stream's host has no row"
    );
    drop_tagged(pool, &tag).await;
}

/// `POST /streams` stores `discoverable`; leaving it out means listed.
#[tokio::test]
async fn create_stream_stores_discoverable_false() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let host = format!("@creator_{tag}:s");
    // Going live needs a joined room (SEARCH-18).
    server.stub.answer_get(
        &format!("/users/{host}/joined_rooms"),
        StatusCode::OK,
        serde_json::json!({ "joined_rooms": [format!("!create_unl_{tag}:test"), format!("!create_def_{tag}:test")] }),
    );
    let start_in = |room: String, discoverable: Option<bool>| {
        let mut body =
            serde_json::json!({ "room_id": room, "media_type": "video", "title": "S14" });
        if let Some(d) = discoverable {
            body["discoverable"] = Value::Bool(d);
        }
        body
    };

    let (status, body) = send_json(
        &server,
        reqwest::Method::POST,
        "/streams",
        &host,
        start_in(format!("!create_unl_{tag}:test"), Some(false)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let unlisted = body["stream_id"].as_str().expect("stream_id").to_string();
    assert!(
        !stream_discoverable(pool, &unlisted).await,
        "discoverable=false is stored"
    );

    let (status, body) = send_json(
        &server,
        reqwest::Method::POST,
        "/streams",
        &host,
        start_in(format!("!create_def_{tag}:test"), None),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let default = body["stream_id"].as_str().expect("stream_id").to_string();
    assert!(
        stream_discoverable(pool, &default).await,
        "omitted means listed"
    );

    // Leave nothing behind: the streams (uuid ids) are found through their rooms.
    let in_rooms = "(SELECT s.id FROM mm_streams s JOIN mm_rooms m ON m.id = s.room_id
                     WHERE m.matrix_room_id LIKE $1)";
    for q in [
        format!("DELETE FROM mm_participants WHERE stream_id IN {in_rooms}"),
        format!("DELETE FROM mm_public_catalogue WHERE resource_id IN {in_rooms}"),
        format!("DELETE FROM mm_streams WHERE id IN {in_rooms}"),
        "DELETE FROM mm_rooms WHERE matrix_room_id LIKE $1".to_string(),
    ] {
        sqlx::query(&q)
            .bind(format!("%{tag}%"))
            .execute(pool)
            .await
            .unwrap();
    }
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM mm_streams WHERE id = ANY($1))
              + (SELECT count(*) FROM mm_rooms WHERE matrix_room_id LIKE $2)",
    )
    .bind(vec![unlisted, default])
    .bind(format!("%{tag}%"))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(left, 0, "cleanup left rows behind");
}

/// SEARCH-18: only a joined member of a real room goes live in it. A non-member, a
/// malformed room id and a failed membership lookup are all refused before anything is
/// stored (no room row, no stream); a member still starts as before.
#[tokio::test]
async fn going_live_needs_a_joined_room() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let host = format!("@golive_{tag}:s");
    let joined = format!("!golive_in_{tag}:test");
    let not_joined = format!("!golive_out_{tag}:test");
    server.stub.answer_get(
        &format!("/users/{host}/joined_rooms"),
        StatusCode::OK,
        serde_json::json!({ "joined_rooms": [joined.clone()] }),
    );
    let go_live = |room: &str| serde_json::json!({ "room_id": room, "media_type": "video", "title": "S18" });
    let rooms_like = |pool: PgPool, tag: String| async move {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM mm_rooms WHERE matrix_room_id LIKE $1")
            .bind(format!("%{tag}%"))
            .fetch_one(&pool)
            .await
            .unwrap()
    };

    // From here until the member's start, only membership lookups may reach the
    // homeserver: no bot login or invite, no room marker, no stream state.
    let seen_before = server.stub.recorded().len();

    // A room the host has not joined: refused, nothing stored.
    let (status, body) =
        send_json(&server, reqwest::Method::POST, "/streams", &host, go_live(&not_joined)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");
    assert_eq!(rooms_like(pool.clone(), tag.clone()).await, 0, "no room row for a refused start");

    // Not a room id at all (the empty id stage once accepted): 400.
    for bad in ["", "#alias:test", "!"] {
        let (status, body) =
            send_json(&server, reqwest::Method::POST, "/streams", &host, go_live(bad)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad:?}: {body}");
        assert_eq!(body["error"], "MM_INVALID_REQUEST", "{bad:?}: {body}");
    }

    // A failed membership lookup fails closed.
    let unknown = format!("@golive_err_{tag}:s");
    server.stub.answer_get(
        &format!("/users/{unknown}/joined_rooms"),
        StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({ "errcode": "M_UNKNOWN" }),
    );
    let (status, body) =
        send_json(&server, reqwest::Method::POST, "/streams", &unknown, go_live(&joined)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(
        body["message"].as_str().unwrap_or_default().contains("could not be checked"),
        "a failed lookup is not reported as \"join the room\": {body}"
    );
    assert_eq!(rooms_like(pool.clone(), tag.clone()).await, 0, "still nothing stored");
    let side_effects: Vec<String> = server.stub.recorded()[seen_before..]
        .iter()
        .filter(|r| !(r.method == "GET" && r.path.ends_with("/joined_rooms")))
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert!(side_effects.is_empty(), "refused starts reached Matrix: {side_effects:?}");

    // The joined room: starts as before.
    let (status, body) =
        send_json(&server, reqwest::Method::POST, "/streams", &host, go_live(&joined)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let in_rooms = "(SELECT s.id FROM mm_streams s JOIN mm_rooms m ON m.id = s.room_id
                     WHERE m.matrix_room_id LIKE $1)";
    for q in [
        format!("DELETE FROM mm_participants WHERE stream_id IN {in_rooms}"),
        format!("DELETE FROM mm_public_catalogue WHERE resource_id IN {in_rooms}"),
        format!("DELETE FROM mm_streams WHERE id IN {in_rooms}"),
        "DELETE FROM mm_rooms WHERE matrix_room_id LIKE $1".to_string(),
    ] {
        sqlx::query(&q)
            .bind(format!("%{tag}%"))
            .execute(pool)
            .await
            .unwrap();
    }
    assert_eq!(rooms_like(pool.clone(), tag.clone()).await, 0, "cleanup left rows behind");
}

/// SEARCH-19: an invalid `content_rating` is refused before anything is created. Before,
/// the 400 came after the stream row, the SFU room and the host participant existed, so
/// the room answered 409 to every later start until that orphan was ended.
#[tokio::test]
async fn an_invalid_rating_creates_nothing_and_does_not_block_the_room() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let host = format!("@rating_{tag}:s");
    let room = format!("!rating_{tag}:test");
    server.stub.answer_get(
        &format!("/users/{host}/joined_rooms"),
        StatusCode::OK,
        serde_json::json!({ "joined_rooms": [room.clone()] }),
    );
    let go_live = |rating: &str| {
        serde_json::json!({ "room_id": room, "media_type": "video", "title": "S19", "content_rating": rating })
    };

    let (status, body) =
        send_json(&server, reqwest::Method::POST, "/streams", &host, go_live("adult")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "MM_INVALID_REQUEST", "{body}");
    let (rooms, streams): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM mm_rooms WHERE matrix_room_id = $1),
                (SELECT count(*) FROM mm_streams WHERE host_user_id = $2)",
    )
    .bind(&room)
    .bind(&host)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((rooms, streams), (0, 0), "a refused rating stores nothing");

    // The room is not blocked: a valid start goes through (it would be 409 before).
    let (status, body) =
        send_json(&server, reqwest::Method::POST, "/streams", &host, go_live("mature")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let in_rooms = "(SELECT s.id FROM mm_streams s JOIN mm_rooms m ON m.id = s.room_id
                     WHERE m.matrix_room_id LIKE $1)";
    for q in [
        format!("DELETE FROM mm_participants WHERE stream_id IN {in_rooms}"),
        format!("DELETE FROM mm_public_catalogue WHERE resource_id IN {in_rooms}"),
        format!("DELETE FROM mm_streams WHERE id IN {in_rooms}"),
        "DELETE FROM mm_rooms WHERE matrix_room_id LIKE $1".to_string(),
    ] {
        sqlx::query(&q)
            .bind(format!("%{tag}%"))
            .execute(pool)
            .await
            .unwrap();
    }
}

/// SEARCH-18, fail-closed without an admin token: the start is refused with a message that
/// names the missing setting (not "join the room"), nothing is stored, and no Synapse call
/// is made at all.
#[tokio::test]
async fn going_live_without_an_admin_token_is_refused_with_the_reason() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start_with(60, |c| c.matrix.synapse_admin_token.clear()).await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let host = format!("@golive_notoken_{tag}:s");
    let room = format!("!golive_notoken_{tag}:test");
    let seen_before = server.stub.recorded().len();

    let (status, body) = send_json(
        &server,
        reqwest::Method::POST,
        "/streams",
        &host,
        serde_json::json!({ "room_id": room, "media_type": "video", "title": "S18" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");
    assert!(
        body["message"].as_str().unwrap_or_default().contains("MM_SYNAPSE_ADMIN_TOKEN"),
        "the message names the missing setting: {body}"
    );
    let rooms: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_rooms WHERE matrix_room_id = $1")
        .bind(&room)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(rooms, 0, "nothing stored");
    assert_eq!(server.stub.recorded().len(), seen_before, "no homeserver call at all");
}

/// SEARCH-18 for the WHIP default room: setting one the creator has not joined, or one that
/// is not a room id, is refused up front; a joined room is accepted.
#[tokio::test]
async fn an_ingest_default_room_must_be_a_joined_room() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let creator = format!("@ingest_{tag}:s");
    let joined = format!("!ingest_in_{tag}:test");
    server.stub.answer_get(
        &format!("/users/{creator}/joined_rooms"),
        StatusCode::OK,
        serde_json::json!({ "joined_rooms": [joined.clone()] }),
    );
    let create = |room: &str| serde_json::json!({ "default_room_id": room });

    let (status, body) = send_json(
        &server,
        reqwest::Method::POST,
        "/creator/me/ingest-key",
        &creator,
        create(&format!("!ingest_out_{tag}:test")),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "not joined: {body}");
    assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");

    let (status, body) =
        send_json(&server, reqwest::Method::POST, "/creator/me/ingest-key", &creator, create("not-a-room")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "malformed: {body}");

    let (status, body) =
        send_json(&server, reqwest::Method::POST, "/creator/me/ingest-key", &creator, create(&joined)).await;
    assert_eq!(status, StatusCode::CREATED, "joined: {body}");
    assert_eq!(body["default_room_id"], joined.as_str(), "{body}");

    // PUT keeps the same rule; null still clears.
    let (status, body) = send_json(
        &server,
        reqwest::Method::PUT,
        "/creator/me/ingest-key/default-room",
        &creator,
        serde_json::json!({ "default_room_id": format!("!ingest_out_{tag}:test") }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "PUT not joined: {body}");
    let (status, body) = send_json(
        &server,
        reqwest::Method::PUT,
        "/creator/me/ingest-key/default-room",
        &creator,
        serde_json::json!({ "default_room_id": null }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PUT null clears: {body}");

    sqlx::query("DELETE FROM mm_ingest_keys WHERE creator_user_id = $1")
        .bind(&creator)
        .execute(pool)
        .await
        .unwrap();
}

/// A listed channel with an active, discoverable stream whose live row the start hook
/// wrote. Drop with `drop_tagged(pool, &f.tag)`.
struct LiveFixture {
    tag: String,
    channel: String,
    host: String,
    stream: String,
}

async fn live_fixture(server: &Server) -> LiveFixture {
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let channel = format!("!live_{tag}:test");
    seed_channel(pool, &channel).await;
    let pk = insert_mm_room(pool, &channel).await;
    let host = format!("@livehost_{tag}:s");
    let stream = format!("slive_{tag}");
    insert_stream(pool, &stream, pk, &host, "active", true, false).await;
    let row = load_stream(pool, &stream).await;
    mm_api::catalogue::on_stream_started(&server.state, &row, &channel).await;
    assert!(
        live_ids(pool, &tag).await.contains(&stream),
        "fixture: the live row exists"
    );
    LiveFixture {
        tag,
        channel,
        host,
        stream,
    }
}

async fn live_ids(pool: &PgPool, tag: &str) -> std::collections::HashSet<String> {
    let origin = Config::default().matrix.server_name.clone();
    tagged(
        mm_db::catalog_db::local_ids(pool, &origin, "live")
            .await
            .unwrap(),
        tag,
    )
}

async fn patch_stream(server: &Server, stream: &str, who: &str, body: Value) {
    let (status, resp) = send_json(
        server,
        reqwest::Method::PATCH,
        &format!("/streams/{stream}"),
        who,
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
}

/// `PATCH /streams/{id}` as the host: unlisting removes the live row (with a tombstone, so
/// peers drop it too) and relisting brings it back. Checked on the table, not through
/// search, so the query-time gate cannot stand in for the hook.
#[tokio::test]
async fn patch_unlist_removes_live_row_and_relist_restores() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let pool = &server.pool;
    let f = live_fixture(&server).await;

    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": false }),
    )
    .await;
    assert!(!stream_discoverable(pool, &f.stream).await, "stored");
    assert!(
        !live_ids(pool, &f.tag).await.contains(&f.stream),
        "unlist removes the live row"
    );
    assert!(
        tombstone_exists(pool, &origin, "live", &f.stream).await,
        "peers learn of it"
    );

    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": true }),
    )
    .await;
    assert!(stream_discoverable(pool, &f.stream).await, "stored");
    assert!(
        live_ids(pool, &f.tag).await.contains(&f.stream),
        "relist restores the live row"
    );
    assert!(
        !tombstone_exists(pool, &origin, "live", &f.stream).await,
        "tombstone cleared"
    );
    drop_tagged(pool, &f.tag).await;
}

/// Relisting is the host's call (owner ruling 2026-12-06): a room manager (PL 50) may unlist
/// a stream and edit it, but `discoverable: true` on an unlisted stream is refused with
/// nothing stored. Resending the stored value either way (apps send their whole form) is
/// accepted, and the host can always relist.
#[tokio::test]
async fn room_manager_can_unlist_but_only_the_host_relists() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let f = live_fixture(&server).await;
    let manager = format!("@manager_{}:s", f.tag);
    server.stub.answer_get(
        "/state/m.room.power_levels/",
        StatusCode::OK,
        serde_json::json!({ "users": { manager.clone(): 50 } }),
    );
    // A manager is somebody who is in the room.
    server.stub.answer_get(
        &format!("/users/{manager}/joined_rooms"),
        StatusCode::OK,
        serde_json::json!({ "joined_rooms": [f.channel.clone()] }),
    );
    // The manager check reads the create event too (room v12 creators); a v10 room has
    // no privileged creators, so only the power levels above count.
    server.stub.answer_get(
        "/state/m.room.create/",
        StatusCode::OK,
        serde_json::json!({
            "type": "m.room.create",
            "sender": "@creator:s",
            "content": { "room_version": "10" },
        }),
    );

    // A manager resending the stored `true` with an edit: accepted, still listed.
    let title = format!("Manager edit {}", f.tag);
    patch_stream(
        &server,
        &f.stream,
        &manager,
        serde_json::json!({ "title": title, "discoverable": true }),
    )
    .await;
    assert!(stream_discoverable(pool, &f.stream).await, "still listed");

    // A manager unlists.
    patch_stream(
        &server,
        &f.stream,
        &manager,
        serde_json::json!({ "discoverable": false }),
    )
    .await;
    assert!(!stream_discoverable(pool, &f.stream).await, "unlisted");
    assert!(
        !live_ids(pool, &f.tag).await.contains(&f.stream),
        "unlist removes the live row"
    );

    // A manager may not relist; the title in the same PATCH is not stored either.
    let (status, body) = send_json(
        &server,
        reqwest::Method::PATCH,
        &format!("/streams/{}", f.stream),
        &manager,
        serde_json::json!({ "title": "should not stick", "discoverable": true }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");
    assert!(!stream_discoverable(pool, &f.stream).await, "still unlisted");
    assert!(
        !live_ids(pool, &f.tag).await.contains(&f.stream),
        "no live row"
    );
    let stored_title: Option<String> =
        sqlx::query_scalar("SELECT title FROM mm_streams WHERE id = $1")
            .bind(&f.stream)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(stored_title.as_deref(), Some(title.as_str()), "refused edit stored nothing");

    // Resending the stored `false` is accepted.
    patch_stream(
        &server,
        &f.stream,
        &manager,
        serde_json::json!({ "discoverable": false }),
    )
    .await;

    // The host relists.
    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": true }),
    )
    .await;
    assert!(stream_discoverable(pool, &f.stream).await, "relisted by the host");
    assert!(
        live_ids(pool, &f.tag).await.contains(&f.stream),
        "relist restores the live row"
    );
    drop_tagged(pool, &f.tag).await;
}

/// Every successful PATCH refreshes the live row: title, category, tags, language, rating.
#[tokio::test]
async fn patch_title_updates_live_row() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let pool = &server.pool;
    let f = live_fixture(&server).await;
    let slug = format!("patchcat-{}", f.tag);
    insert_category(pool, &format!("Patch cat {}", f.tag), Some(&slug)).await;
    let category_id: Uuid =
        sqlx::query_scalar("SELECT id FROM mm_content_categories WHERE slug = $1")
            .bind(&slug)
            .fetch_one(pool)
            .await
            .unwrap();
    let title = format!("Renamed {}", f.tag);

    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "title": title }),
    )
    .await;
    let row: (Option<String>,) = sqlx::query_as(
        "SELECT title FROM mm_public_catalogue WHERE origin_server=$1 AND kind='live' AND resource_id=$2",
    )
    .bind(&origin)
    .bind(&f.stream)
    .fetch_one(pool)
    .await
    .expect("live row");
    assert_eq!(
        row.0.as_deref(),
        Some(title.as_str()),
        "a title-only PATCH reaches the row"
    );

    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({
            "category_id": category_id,
            "tags": ["Jazz"],
            "language": "de",
            "content_rating": "mature",
        }),
    )
    .await;
    let row: (
        Option<String>,
        Option<String>,
        Vec<String>,
        Option<String>,
        String,
    ) = sqlx::query_as(
        "SELECT title, category_slug, tags, language, content_rating FROM mm_public_catalogue
         WHERE origin_server=$1 AND kind='live' AND resource_id=$2",
    )
    .bind(&origin)
    .bind(&f.stream)
    .fetch_one(pool)
    .await
    .expect("live row");
    assert_eq!(row.0.as_deref(), Some(title.as_str()));
    assert_eq!(row.1.as_deref(), Some(slug.as_str()));
    assert_eq!(row.2, vec!["jazz".to_string()]);
    assert_eq!(row.3.as_deref(), Some("de"));
    assert_eq!(row.4, "mature");
    drop_tagged(pool, &f.tag).await;
    sqlx::query("DELETE FROM mm_content_categories WHERE slug = $1")
        .bind(&slug)
        .execute(pool)
        .await
        .unwrap();
}

/// Unlisting an ended stream removes every one of its recordings from search at once;
/// relisting brings them back.
#[tokio::test]
async fn unlisting_an_ended_stream_removes_its_recordings() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let pool = &server.pool;
    let f = reconcile_fixture(&server).await;
    let r8 = format!("r8_{}", f.tag);
    insert_recording(pool, &r8, &f.s1, f.room_pk, &f.host, "ready", false).await;
    for rec in [&f.r1, &r8] {
        mm_api::catalogue::reconcile(
            &server.state,
            mm_api::catalogue::ReconcileScope::Recording(rec.clone()),
            false,
        )
        .await
        .unwrap();
    }
    let vods = local_vods(pool, &origin, &f.tag).await;
    assert!(
        vods.contains(&f.r1) && vods.contains(&r8),
        "fixture: {vods:?}"
    );

    patch_stream(
        &server,
        &f.s1,
        &f.host,
        serde_json::json!({ "discoverable": false }),
    )
    .await;
    let vods = local_vods(pool, &origin, &f.tag).await;
    assert!(
        !vods.contains(&f.r1) && !vods.contains(&r8),
        "unlist removes them: {vods:?}"
    );
    assert!(tombstone_exists(pool, &origin, "vod", &f.r1).await);
    assert!(tombstone_exists(pool, &origin, "vod", &r8).await);

    patch_stream(
        &server,
        &f.s1,
        &f.host,
        serde_json::json!({ "discoverable": true }),
    )
    .await;
    let vods = local_vods(pool, &origin, &f.tag).await;
    assert!(
        vods.contains(&f.r1) && vods.contains(&r8),
        "relist restores them: {vods:?}"
    );
    reconcile_cleanup(&server, &f).await;
}

/// Stream ids the server's shared trending engine serves (its 5-minute cache
/// included), among those containing `tag`.
async fn served_trending(server: &Server, tag: &str) -> std::collections::HashSet<String> {
    let engine = server
        .state
        .trending_engine
        .clone()
        .expect("the harness holds an engine");
    let ids = engine
        .get_trending(10_000)
        .await
        .into_iter()
        .map(|t| t.stream_id)
        .collect();
    tagged(ids, tag)
}

/// Trending drops an unlisted stream at once, although the read just before the PATCH
/// filled the cache with it.
#[tokio::test]
async fn trending_drops_an_unlisted_stream_at_once() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let f = live_fixture(&server).await;
    assert!(
        served_trending(&server, &f.tag).await.contains(&f.stream),
        "listed: it trends"
    );

    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": false }),
    )
    .await;
    assert!(
        !served_trending(&server, &f.tag).await.contains(&f.stream),
        "unlisted: gone now, not when the cache expires"
    );
    drop_tagged(&server.pool, &f.tag).await;
}

/// A moderation action reaches trending at once: a suspended host's stream drops out.
#[tokio::test]
async fn trending_drops_a_suspended_hosts_stream_at_once() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let f = live_fixture(&server).await;
    assert!(
        served_trending(&server, &f.tag).await.contains(&f.stream),
        "it trends"
    );

    set_suspended(&server.pool, &f.host, true).await;
    mm_api::catalogue::on_moderation(&server.state, "suspend_user", &f.host).await;
    assert!(
        !served_trending(&server, &f.tag).await.contains(&f.stream),
        "suspended: gone now"
    );
    drop_tagged(&server.pool, &f.tag).await;
}

/// The stream-end path reaches trending at once (`POST /streams/{id}/end` as the host).
#[tokio::test]
async fn trending_drops_an_ended_stream_at_once() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let f = live_fixture(&server).await;
    assert!(
        served_trending(&server, &f.tag).await.contains(&f.stream),
        "it trends"
    );

    let (status, body) = send_json(
        &server,
        reqwest::Method::POST,
        &format!("/streams/{}/end", f.stream),
        &f.host,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !live_ids(&server.pool, &f.tag).await.contains(&f.stream),
        "the end removed the row"
    );
    assert!(
        !served_trending(&server, &f.tag).await.contains(&f.stream),
        "ended: gone now"
    );
    drop_tagged(&server.pool, &f.tag).await;
}

async fn set_stream_flags(pool: &PgPool, id: &str, discoverable: bool, e2ee: bool) {
    sqlx::query("UPDATE mm_streams SET discoverable = $2, e2ee_enabled = $3 WHERE id = $1")
        .bind(id)
        .bind(discoverable)
        .bind(e2ee)
        .execute(pool)
        .await
        .unwrap();
}

/// Defence in depth: with its catalogue row still there, search (and trending) hide a
/// local live row whose stream is unlisted or E2EE, or has no stream row at all, and a
/// local vod row whose recording's stream is unlisted or E2EE. A paused stream stays.
#[tokio::test]
async fn gate_hides_local_live_row_whose_stream_is_unlisted() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let channel = format!("!gate14_{tag}:test");
    seed_channel(pool, &channel).await;
    let pk = insert_mm_room(pool, &channel).await;
    let host = format!("@gate14_{tag}:s");
    let (stream, orphan, ended) = (
        format!("sgate_{tag}"),
        format!("sorphan_{tag}"),
        format!("sended_{tag}"),
    );
    insert_stream(pool, &stream, pk, &host, "active", true, false).await;
    insert_stream(pool, &ended, pk, &host, "ended", true, false).await;
    let rec = format!("rgate_{tag}");
    insert_recording(pool, &rec, &ended, pk, &host, "ready", false).await;
    // Written directly: no writer hook runs, so only the query-time gate can hide them.
    for e in [
        local_row("live", &stream, Some(&channel), &host, "Gate live"),
        local_row("live", &orphan, Some(&channel), &host, "Orphan live"),
        local_row("vod", &rec, Some(&channel), &host, "Gate vod"),
    ] {
        mm_db::catalog_db::upsert_entry(pool, &e).await.unwrap();
    }
    let who = format!("@viewer_{tag}:s");

    let ids = search_ids(&server, &tag, &who).await;
    assert!(
        ids.contains(&stream) && ids.contains(&rec),
        "listed: shown {ids:?}"
    );
    assert!(
        !ids.contains(&orphan),
        "a live row without a stream row: fail closed {ids:?}"
    );
    assert!(
        trending_ids(pool, &tag).await.contains(&stream),
        "listed: trends"
    );

    // Paused: still `active`, and the gate does not read the status.
    sqlx::query("UPDATE mm_streams SET paused_since = now(), pause_reason = 'host' WHERE id = $1")
        .bind(&stream)
        .execute(pool)
        .await
        .unwrap();
    assert!(
        search_ids(&server, &tag, &who).await.contains(&stream),
        "paused stays visible"
    );

    for (discoverable, e2ee) in [(false, false), (true, true)] {
        set_stream_flags(pool, &stream, discoverable, e2ee).await;
        set_stream_flags(pool, &ended, discoverable, e2ee).await;
        let ids = search_ids(&server, &tag, &who).await;
        let case = format!("discoverable={discoverable} e2ee={e2ee}");
        assert!(!ids.contains(&stream), "{case}: live row hidden {ids:?}");
        assert!(!ids.contains(&rec), "{case}: vod row hidden {ids:?}");
        assert!(
            !trending_ids(pool, &tag).await.contains(&stream),
            "{case}: not trending"
        );
    }
    assert!(
        live_ids(pool, &tag).await.contains(&stream),
        "the rows are still there"
    );
    sqlx::query("DELETE FROM mm_recordings WHERE id = $1")
        .bind(&rec)
        .execute(pool)
        .await
        .unwrap();
    drop_tagged(pool, &tag).await;
}

/// `(kind, id)` of the results `who` gets for `/discover/search{query}`, among those
/// containing `tag`; asserts a 200.
async fn search_results(
    server: &Server,
    query: &str,
    who: &str,
    tag: &str,
) -> std::collections::HashSet<(String, String)> {
    let (status, body) = get(server, &format!("/discover/search{query}"), who).await;
    assert_eq!(status, StatusCode::OK, "{query}: {body}");
    body["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| {
            (
                r["kind"].as_str().unwrap().to_string(),
                r["id"].as_str().unwrap().to_string(),
            )
        })
        .filter(|(_, id)| id.contains(tag))
        .collect()
}

/// Browse: an empty or absent `q` lists rows when `type` or `category` is given (a
/// "Live now" list, a category page); with neither it still answers nothing.
#[tokio::test]
async fn browse_type_live_with_empty_query() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let channel = format!("!browse_{tag}:test");
    seed_channel(pool, &channel).await;
    let pk = insert_mm_room(pool, &channel).await;
    let host = format!("@browse_{tag}:s");
    let slug = format!("browse-{tag}");
    let (live_a, live_b, vod) = (
        format!("sba_{tag}"),
        format!("sbb_{tag}"),
        format!("vb_{tag}"),
    );
    for id in [&live_a, &live_b] {
        insert_stream(pool, id, pk, &host, "active", true, false).await;
    }
    // Titles without the tag: browse must find them without any text match.
    let mut in_category = local_row("live", &live_a, Some(&channel), &host, "Live A");
    in_category.category_slug = Some(slug.clone());
    let mut vod_row = local_row("vod", &vod, Some(&channel), &host, "A recording");
    insert_vod_recording(pool, &vod, &host).await;
    vod_row.category_slug = Some(slug.clone());
    for e in [
        in_category,
        local_row("live", &live_b, Some(&channel), &host, "Live B"),
        vod_row,
    ] {
        mm_db::catalog_db::upsert_entry(pool, &e).await.unwrap();
    }
    let who = format!("@viewer_{tag}:s");
    let pair = |k: &str, id: &str| (k.to_string(), id.to_string());

    for query in [
        "?type=live&limit=50",
        "?q=&type=live&limit=50",
        "?q=%20&type=live&limit=50",
    ] {
        assert_eq!(
            search_results(&server, query, &who, &tag).await,
            std::collections::HashSet::from([pair("live", &live_a), pair("live", &live_b)]),
            "{query}"
        );
    }
    assert_eq!(
        search_results(&server, &format!("?category={slug}"), &who, &tag).await,
        std::collections::HashSet::from([pair("live", &live_a), pair("vod", &vod)]),
        "category page"
    );
    assert_eq!(
        search_results(
            &server,
            &format!("?q=&type=vod&category={slug}"),
            &who,
            &tag
        )
        .await,
        std::collections::HashSet::from([pair("vod", &vod)]),
    );
    for query in ["", "?q=", "?q=&tag=x", "?type=&category="] {
        let (status, body) = get(&server, &format!("/discover/search{query}"), &who).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        assert_eq!(
            body,
            serde_json::json!({ "results": [], "next_cursor": null }),
            "{query}"
        );
    }
    drop_tagged(pool, &tag).await;
}

/// A tier-gated result is `locked` and says which tier opens it; a free one says none.
#[tokio::test]
async fn locked_result_carries_min_tier_level() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let channel = format!("!locked_{tag}:test");
    seed_channel(pool, &channel).await;
    let host = format!("@lockhost_{tag}:s");
    let mut gated = local_row(
        "vod",
        &format!("vgated_{tag}"),
        Some(&channel),
        &host,
        "Gated",
    );
    gated.min_tier_level = Some(3);
    let free = local_row(
        "vod",
        &format!("vfree_{tag}"),
        Some(&channel),
        &host,
        "Free",
    );
    for e in [&gated, &free] {
        mm_db::catalog_db::upsert_entry(pool, e).await.unwrap();
        insert_vod_recording(pool, &e.resource_id, &host).await;
    }

    let (status, body) = get(
        &server,
        &format!("/discover/search?q={tag}&limit=50"),
        &format!("@fan_{tag}:s"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result = |id: &str| {
        body["results"]
            .as_array()
            .expect("results")
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id} missing: {body}"))
    };
    let g = result(&gated.resource_id);
    assert_eq!(g["locked"], true, "{g}");
    assert_eq!(g["min_tier_level"], 3, "{g}");
    assert_eq!(
        g["room_id"],
        Value::Null,
        "a locked result hides its room: {g}"
    );
    let f = result(&free.resource_id);
    assert_eq!(f["locked"], false, "{f}");
    assert_eq!(f["min_tier_level"], Value::Null, "{f}");
    drop_tagged(pool, &tag).await;
}

/// Hosts have no subscription to themselves: their own tier-gated live and vod rows are
/// open to them and still name the tier. For somebody without one both stay locked.
#[tokio::test]
async fn own_gated_results_are_not_locked_for_their_host() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let channel = format!("!ownlock_{tag}:test");
    seed_channel(pool, &channel).await;
    let host = format!("@ownhost_{tag}:s");
    let live = format!("lown_{tag}");
    let vod = format!("vown_{tag}");
    insert_live_stream(pool, &live, &channel, &host).await;
    insert_vod_recording(pool, &vod, &host).await;
    for (kind, id) in [("live", &live), ("vod", &vod)] {
        let mut row = local_row(kind, id, Some(&channel), &host, "Own gated");
        row.min_tier_level = Some(3);
        mm_db::catalog_db::upsert_entry(pool, &row).await.unwrap();
    }

    let stranger = format!("@stranger_{tag}:s");
    for (who, locked, room) in [
        (&stranger, true, Value::Null),
        (&host, false, Value::from(channel.as_str())),
    ] {
        let path = format!("/discover/search?q={tag}&limit=50");
        let (status, body) = get(&server, &path, who).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for (kind, id) in [("live", &live), ("vod", &vod)] {
            let r = body["results"]
                .as_array()
                .expect("results")
                .iter()
                .find(|r| r["kind"] == kind && r["id"] == id.as_str())
                .unwrap_or_else(|| panic!("{kind} {id} missing for {who}: {body}"));
            assert_eq!(r["locked"], locked, "{kind} for {who}: {r}");
            assert_eq!(r["room_id"], room, "{kind} for {who}: {r}");
            assert_eq!(r["min_tier_level"], 3, "{kind} for {who}: {r}");
        }
    }
    drop_tagged(pool, &tag).await;
}

/// A stream that went live unlisted and is relisted mid-broadcast gets what a listed
/// start gives: its live row and, for a host with no creator profile, a creator row.
#[tokio::test]
async fn relisting_a_stream_started_unlisted_writes_live_and_creator_rows() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let origin = Config::default().matrix.server_name.clone();
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let channel = format!("!relist_{tag}:test");
    seed_channel(pool, &channel).await;
    let pk = insert_mm_room(pool, &channel).await;
    let host = format!("@relisthost_{tag}:s");
    let stream = format!("srelist_{tag}");
    insert_stream(pool, &stream, pk, &host, "active", false, false).await;
    let row = load_stream(pool, &stream).await;
    mm_api::catalogue::on_stream_started(&server.state, &row, &channel).await;
    let creators = || async {
        mm_db::catalog_db::local_ids(pool, &origin, "creator")
            .await
            .unwrap()
    };
    assert!(
        live_ids(pool, &tag).await.is_empty(),
        "started unlisted: no live row"
    );
    assert!(
        !creators().await.contains(&host),
        "started unlisted: no creator row"
    );

    patch_stream(
        &server,
        &stream,
        &host,
        serde_json::json!({ "discoverable": true }),
    )
    .await;
    assert!(
        live_ids(pool, &tag).await.contains(&stream),
        "relisted: live row"
    );
    assert!(creators().await.contains(&host), "relisted: creator row");
    drop_tagged(pool, &tag).await;
}

// ---- SEARCH-14 fix round ------------------------------------------------------

/// The apps read the switch back: `GET /streams/{id}` and the PATCH response carry
/// `discoverable`.
#[tokio::test]
async fn stream_responses_carry_discoverable() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let pk = insert_mm_room(pool, &format!("!readback_{tag}:test")).await;
    let host = format!("@readback_{tag}:s");
    let stream = format!("sreadback_{tag}");
    insert_stream(pool, &stream, pk, &host, "active", false, false).await;

    let (status, body) = get(&server, &format!("/streams/{stream}"), &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["discoverable"], false, "{body}");

    let (status, body) = send_json(
        &server,
        reqwest::Method::PATCH,
        &format!("/streams/{stream}"),
        &host,
        serde_json::json!({ "discoverable": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["discoverable"], true, "the PATCH answer: {body}");
    let (_, body) = get(&server, &format!("/streams/{stream}"), &host).await;
    assert_eq!(body["discoverable"], true, "{body}");
    drop_tagged(pool, &tag).await;
}

/// A moderator-forced rating refuses only a PATCH that changes the rating. Resending the
/// stored rating (an app sending its whole form) still unlists and renames; a different
/// rating is refused and nothing of that PATCH is stored.
#[tokio::test]
async fn forced_rating_refuses_only_a_rating_change() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let f = live_fixture(&server).await;
    sqlx::query(
        "UPDATE mm_streams SET content_rating = 'mature', rating_forced = TRUE WHERE id = $1",
    )
    .bind(&f.stream)
    .execute(pool)
    .await
    .unwrap();
    let title = |id: String| async move {
        sqlx::query_scalar::<_, Option<String>>("SELECT title FROM mm_streams WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    };

    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "title": "Whole form", "content_rating": "mature", "discoverable": false }),
    )
    .await;
    assert!(
        !stream_discoverable(pool, &f.stream).await,
        "the same rating does not block"
    );
    assert_eq!(title(f.stream.clone()).await.as_deref(), Some("Whole form"));
    assert!(
        !live_ids(pool, &f.tag).await.contains(&f.stream),
        "unlisted"
    );

    let (status, body) = send_json(
        &server,
        reqwest::Method::PATCH,
        &format!("/streams/{}", f.stream),
        &f.host,
        serde_json::json!({ "title": "Changed", "content_rating": "general", "discoverable": true }),
    )
    .await;
    // `ErrorCode::Forbidden` answers 401 in this API (error.rs), as the refusal did before.
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");
    assert!(
        !stream_discoverable(pool, &f.stream).await,
        "nothing stored: the switch"
    );
    assert_eq!(
        title(f.stream.clone()).await.as_deref(),
        Some("Whole form"),
        "nor the title"
    );
    let rating: String = sqlx::query_scalar("SELECT content_rating FROM mm_streams WHERE id = $1")
        .bind(&f.stream)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(rating, "mature", "nor the rating");
    drop_tagged(pool, &f.tag).await;
}

/// The vod gate fails closed: a local vod row shows only while its recording exists, is
/// ready and visible, and its stream is listed and not E2EE. One whose recording row is
/// missing is hidden in search and in related's same-category list; trending (live only)
/// is unaffected.
#[tokio::test]
async fn gate_hides_a_local_vod_row_without_its_recording() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let tag = Uuid::new_v4().simple().to_string();
    let channel = format!("!vodgate_{tag}:test");
    seed_channel(pool, &channel).await;
    let host = format!("@vodgate_{tag}:s");
    let slug = format!("vodgate-{tag}");
    let (seed, ok, orphan) = (
        format!("sseed_{tag}"),
        format!("vok_{tag}"),
        format!("vorphan_{tag}"),
    );
    insert_live_stream(pool, &seed, &channel, &host).await;
    insert_vod_recording(pool, &ok, &host).await;
    let row = |kind: &str, id: &str| mm_db::models::CatalogueEntry {
        category_slug: Some(slug.clone()),
        ..local_row(kind, id, Some(&channel), &host, "Vod gate")
    };
    for e in [row("live", &seed), row("vod", &ok), row("vod", &orphan)] {
        mm_db::catalog_db::upsert_entry(pool, &e).await.unwrap();
    }

    let ids = search_ids(&server, &tag, &format!("@viewer_{tag}:s")).await;
    assert!(
        ids.contains(&ok),
        "a vod with its ready recording shows: {ids:?}"
    );
    assert!(!ids.contains(&orphan), "no recording row: hidden {ids:?}");
    let related = related_ids(pool, &seed, &tag).await;
    assert!(related.contains(&ok), "same category: {related:?}");
    assert!(
        !related.contains(&orphan),
        "same category hides it too: {related:?}"
    );
    assert_eq!(
        trending_ids(pool, &tag).await,
        std::collections::HashSet::from([seed.clone()]),
        "trending lists live streams only, as before"
    );
    drop_tagged(pool, &tag).await;
}

/// A full reconcile (startup, admin back-fill) drops trending's cache: a live row it
/// removes (its stream ended without the end path) leaves trending at once. A dry run
/// removes nothing and keeps the cache.
#[tokio::test]
async fn full_reconcile_drops_trending_cache() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let f = live_fixture(&server).await;
    // The full reconcile syncs channels first: keep this one listed.
    list_channels(&server, &[&f.channel]);
    assert!(
        served_trending(&server, &f.tag).await.contains(&f.stream),
        "it trends"
    );
    sqlx::query("UPDATE mm_streams SET status = 'ended', ended_at = now() WHERE id = $1")
        .bind(&f.stream)
        .execute(&server.pool)
        .await
        .unwrap();

    let all = |dry_run| {
        mm_api::catalogue::reconcile(
            &server.state,
            mm_api::catalogue::ReconcileScope::All,
            dry_run,
        )
    };
    all(true).await.unwrap();
    assert!(
        served_trending(&server, &f.tag).await.contains(&f.stream),
        "a dry run removes nothing and leaves the cache"
    );
    let report = all(false).await.unwrap();
    assert!(report.live_removed >= 1, "{report:?}");
    assert!(
        !live_ids(&server.pool, &f.tag).await.contains(&f.stream),
        "row removed"
    );
    assert!(
        !served_trending(&server, &f.tag).await.contains(&f.stream),
        "gone now, not when the cache expires"
    );
    drop_tagged(&server.pool, &f.tag).await;
}

// ---- SEARCH-14 review round ---------------------------------------------------

async fn creator_ids(pool: &PgPool) -> std::collections::HashSet<String> {
    let origin = Config::default().matrix.server_name.clone();
    mm_db::catalog_db::local_ids(pool, &origin, "creator")
        .await
        .unwrap()
}

/// The switch reaches the host's creator row: a listed stream gives a profile-less host
/// a creator row, an unlist removes it with the vod rows, and relisting an ENDED stream
/// brings both back (no live row: it ended).
#[tokio::test]
async fn unlist_removes_the_creator_row_and_relisting_an_ended_stream_restores_it() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let f = live_fixture(&server).await;
    let rec = format!("rcreator_{}", f.tag);
    let pk: i64 = sqlx::query_scalar("SELECT room_id FROM mm_streams WHERE id = $1")
        .bind(&f.stream)
        .fetch_one(pool)
        .await
        .unwrap();
    insert_recording(pool, &rec, &f.stream, pk, &f.host, "ready", false).await;
    mm_api::catalogue::reconcile(
        &server.state,
        mm_api::catalogue::ReconcileScope::Recording(rec.clone()),
        false,
    )
    .await
    .unwrap();
    let origin = Config::default().matrix.server_name.clone();
    assert!(
        creator_ids(pool).await.contains(&f.host),
        "listed: creator row"
    );
    assert!(
        local_vods(pool, &origin, &f.tag).await.contains(&rec),
        "listed: vod row"
    );

    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": false }),
    )
    .await;
    assert!(
        !creator_ids(pool).await.contains(&f.host),
        "unlisted: creator row gone"
    );
    assert!(
        !local_vods(pool, &origin, &f.tag).await.contains(&rec),
        "unlisted: vod row gone"
    );
    assert!(
        !live_ids(pool, &f.tag).await.contains(&f.stream),
        "unlisted: live row gone"
    );

    sqlx::query("UPDATE mm_streams SET status = 'ended', ended_at = now() WHERE id = $1")
        .bind(&f.stream)
        .execute(pool)
        .await
        .unwrap();
    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": true }),
    )
    .await;
    assert!(
        creator_ids(pool).await.contains(&f.host),
        "relisted (ended): creator row back"
    );
    assert!(
        local_vods(pool, &origin, &f.tag).await.contains(&rec),
        "relisted: vod row back"
    );
    assert!(
        !live_ids(pool, &f.tag).await.contains(&f.stream),
        "ended: no live row"
    );
    drop_tagged(pool, &f.tag).await;
}

/// Overlapping toggles end consistent: the refresh reads the stream as stored, not the
/// caller's copy. Two refreshes carrying a stale "listed" copy, with the stored switch
/// already off, leave no live, creator or vod row.
#[tokio::test]
async fn refresh_follows_the_stored_switch_not_the_callers_copy() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let f = live_fixture(&server).await;
    let stale = load_stream(pool, &f.stream).await;
    assert!(stale.discoverable);
    sqlx::query("UPDATE mm_streams SET discoverable = FALSE WHERE id = $1")
        .bind(&f.stream)
        .execute(pool)
        .await
        .unwrap();
    for switch in [
        mm_api::catalogue::SwitchEdit::Changed,
        mm_api::catalogue::SwitchEdit::Unchanged,
    ] {
        mm_api::catalogue::on_stream_changed(&server.state, &stale, &f.channel, switch).await;
    }
    assert!(
        !live_ids(pool, &f.tag).await.contains(&f.stream),
        "no live row"
    );
    assert!(!creator_ids(pool).await.contains(&f.host), "no creator row");
    drop_tagged(pool, &f.tag).await;
}

/// A PATCH that repeats the stored switch still runs the full refresh: if an earlier
/// cleanup was skipped (switch already off, rows still there), it repairs search.
#[tokio::test]
async fn patch_repeating_the_switch_repairs_a_skipped_cleanup() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let f = live_fixture(&server).await;
    assert!(
        creator_ids(pool).await.contains(&f.host),
        "fixture: creator row"
    );
    // The switch is off, but no refresh ran: the rows are still there.
    sqlx::query("UPDATE mm_streams SET discoverable = FALSE WHERE id = $1")
        .bind(&f.stream)
        .execute(pool)
        .await
        .unwrap();

    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": false }),
    )
    .await;
    assert!(
        !live_ids(pool, &f.tag).await.contains(&f.stream),
        "live row removed"
    );
    assert!(
        !creator_ids(pool).await.contains(&f.host),
        "creator row removed"
    );
    drop_tagged(pool, &f.tag).await;
}

/// Backstop: a full reconcile removes the live row of an active stream that is unlisted
/// (its own cleanup never ran).
#[tokio::test]
async fn full_reconcile_removes_the_live_row_of_an_unlisted_active_stream() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let f = live_fixture(&server).await;
    list_channels(&server, &[&f.channel]);
    sqlx::query("UPDATE mm_streams SET discoverable = FALSE WHERE id = $1")
        .bind(&f.stream)
        .execute(pool)
        .await
        .unwrap();
    mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, false)
        .await
        .unwrap();
    assert!(
        !live_ids(pool, &f.tag).await.contains(&f.stream),
        "live row removed"
    );
    drop_tagged(pool, &f.tag).await;
}

/// `(kind, id)` of the catalogue export (`GET /_mm/federation/v1/catalog`) a peer gets,
/// since a minute ago, among ids containing `tag`.
async fn exported(server: &Server, tag: &str) -> std::collections::HashSet<(String, String)> {
    let since = (chrono::Utc::now() - chrono::Duration::minutes(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let resp = reqwest::Client::new()
        .get(format!(
            "{}/_mm/federation/v1/catalog?since={since}&limit=1000",
            server.base
        ))
        .header("x-mm-origin-server", PEER)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    body["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|e| {
            (
                e["kind"].as_str().unwrap().to_string(),
                e["resource_id"].as_str().unwrap().to_string(),
            )
        })
        .filter(|(_, id)| id.contains(tag))
        .collect()
}

/// Backstop: the catalogue export never hands a peer a local live or vod row of an
/// unlisted stream, even while the rows are still there.
#[tokio::test]
async fn catalogue_export_leaves_out_rows_of_unlisted_streams() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let f = live_fixture(&server).await;
    let rec = format!("rexport_{}", f.tag);
    let pk: i64 = sqlx::query_scalar("SELECT room_id FROM mm_streams WHERE id = $1")
        .bind(&f.stream)
        .fetch_one(pool)
        .await
        .unwrap();
    insert_recording(pool, &rec, &f.stream, pk, &f.host, "ready", false).await;
    mm_api::catalogue::reconcile(
        &server.state,
        mm_api::catalogue::ReconcileScope::Recording(rec.clone()),
        false,
    )
    .await
    .unwrap();
    let pair = |k: &str, id: &str| (k.to_string(), id.to_string());
    let got = exported(&server, &f.tag).await;
    assert!(
        got.contains(&pair("live", &f.stream)) && got.contains(&pair("vod", &rec)),
        "{got:?}"
    );

    sqlx::query("UPDATE mm_streams SET discoverable = FALSE WHERE id = $1")
        .bind(&f.stream)
        .execute(pool)
        .await
        .unwrap();
    let got = exported(&server, &f.tag).await;
    assert!(
        !got.contains(&pair("live", &f.stream)),
        "live row not exported: {got:?}"
    );
    assert!(
        !got.contains(&pair("vod", &rec)),
        "vod row not exported: {got:?}"
    );
    drop_tagged(pool, &f.tag).await;
}

/// The stream-end path decides on the vod rows with the switch as stored, not with the
/// stream it was handed: a stream unlisted after that copy was read gets no vod row.
/// The listed stream next to it is the positive control.
#[tokio::test]
async fn stream_end_writes_no_vod_row_for_a_stream_unlisted_meanwhile() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let cfg = server.state.config();
    let ctx = mm_api::stream_lifecycle::EndContext::from_state(&server.state, &cfg);
    let (listed, unlisted) = (live_fixture(&server).await, live_fixture(&server).await);
    for f in [&listed, &unlisted] {
        let pk: i64 = sqlx::query_scalar("SELECT room_id FROM mm_streams WHERE id = $1")
            .bind(&f.stream)
            .fetch_one(pool)
            .await
            .unwrap();
        let rec = format!("rend_{}", f.tag);
        insert_recording(pool, &rec, &f.stream, pk, &f.host, "recording", false).await;
    }
    // Both copies are read while listed; one stream is unlisted before its end.
    let (listed_copy, unlisted_copy) = (
        load_stream(pool, &listed.stream).await,
        load_stream(pool, &unlisted.stream).await,
    );
    sqlx::query("UPDATE mm_streams SET discoverable = FALSE WHERE id = $1")
        .bind(&unlisted.stream)
        .execute(pool)
        .await
        .unwrap();
    for copy in [&listed_copy, &unlisted_copy] {
        mm_api::stream_lifecycle::end_and_finalise_stream(
            &ctx,
            copy,
            mm_api::stream_lifecycle::RecordingRelease::Publish,
        )
        .await
        .expect("end");
    }

    let rec_of = |f: &LiveFixture| format!("rend_{}", f.tag);
    assert!(
        local_vods(pool, &origin, &listed.tag)
            .await
            .contains(&rec_of(&listed)),
        "positive control: the listed stream's recording is catalogued"
    );
    assert!(
        !local_vods(pool, &origin, &unlisted.tag)
            .await
            .contains(&rec_of(&unlisted)),
        "the stream unlisted meanwhile gets no vod row"
    );
    for f in [&listed, &unlisted] {
        drop_tagged(pool, &f.tag).await;
    }
}

/// Unlisting a live stream announces its end into the directory rooms, so the
/// "started" its go-live left there goes; a relist or a second unlist adds nothing.
#[tokio::test]
async fn unlisting_a_live_stream_announces_its_end_in_the_directory() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let f = live_fixture(&server).await;
    let dir = format!("!dir14_{}:test", f.tag);
    let mut cfg = (*server.state.config()).clone();
    cfg.federation.directory_rooms = vec![dir.clone()];
    server.state.config_handle.store(cfg);

    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": false }),
    )
    .await;
    assert_eq!(
        directory_sends(&server, &dir, "ended", &f.stream),
        1,
        "unlist: ended announced"
    );
    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": false }),
    )
    .await;
    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": true }),
    )
    .await;
    assert_eq!(
        directory_sends(&server, &dir, "ended", &f.stream),
        1,
        "nothing more"
    );
    drop_tagged(&server.pool, &f.tag).await;
}

/// The channel sync drops trending's cache when it removes a channel: the channel's
/// live stream leaves trending at once.
#[tokio::test]
async fn channel_sync_removal_drops_trending_cache() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let f = live_fixture(&server).await;
    assert!(
        served_trending(&server, &f.tag).await.contains(&f.stream),
        "it trends"
    );
    // The stub's directory lists nothing: the sync removes the channel.
    let counts = mm_api::catalogue::sync_local_channels(&server.state, false)
        .await
        .unwrap();
    assert!(counts.removed >= 1, "{counts:?}");
    assert!(
        !served_trending(&server, &f.tag).await.contains(&f.stream),
        "gone now, not when the cache expires"
    );
    drop_tagged(&server.pool, &f.tag).await;
}

/// A PATCH drops trending's cache only when the stored switch changes: resending the
/// stored value (apps send their whole form) keeps the cached list; a real change
/// drops it.
#[tokio::test]
async fn patch_drops_trending_cache_only_when_the_switch_changes() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let f = live_fixture(&server).await;
    assert!(
        served_trending(&server, &f.tag).await.contains(&f.stream),
        "cached with it"
    );
    // A second live stream appears after the cache was filled: only a fresh
    // computation can list it, so it shows whether the cache was dropped.
    let late = format!("slate_{}", f.tag);
    let pk: i64 = sqlx::query_scalar("SELECT room_id FROM mm_streams WHERE id = $1")
        .bind(&f.stream)
        .fetch_one(pool)
        .await
        .unwrap();
    insert_stream(pool, &late, pk, &f.host, "active", true, false).await;
    let channel = f.channel.clone();
    mm_db::catalog_db::upsert_entry(
        pool,
        &local_row("live", &late, Some(&channel), &f.host, "Late"),
    )
    .await
    .unwrap();

    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": true }),
    )
    .await;
    assert!(
        !served_trending(&server, &f.tag).await.contains(&late),
        "the same switch value kept the cached list"
    );

    patch_stream(
        &server,
        &f.stream,
        &f.host,
        serde_json::json!({ "discoverable": false }),
    )
    .await;
    let ids = served_trending(&server, &f.tag).await;
    assert!(
        ids.contains(&late) && !ids.contains(&f.stream),
        "a change dropped it: {ids:?}"
    );
    drop_tagged(pool, &f.tag).await;
}

// ---- users deactivated directly in Synapse -----------------------------------

/// The Synapse admin API path the reconcile asks about `user` (the stub matches the
/// decoded path).
fn synapse_user_path(user: &str) -> String {
    format!("/_synapse/admin/v2/users/{user}")
}

/// How many times the stub was asked about `user` through the Synapse admin API.
fn synapse_lookups(server: &Server, user: &str) -> usize {
    let path = synapse_user_path(user);
    server
        .stub
        .recorded()
        .iter()
        .filter(|r| r.method == "GET" && r.path == path)
        .count()
}

/// Make the stub's Synapse admin API say whether `user` is deactivated.
fn answer_deactivated(server: &Server, user: &str, deactivated: bool) {
    server.stub.answer_get(
        &synapse_user_path(user),
        StatusCode::OK,
        serde_json::json!({ "name": user, "admin": false, "deactivated": deactivated }),
    );
}

async fn reconcile_all(server: &Server, dry_run: bool) -> mm_api::catalogue::ReconcileReport {
    mm_api::catalogue::reconcile(&server.state, mm_api::catalogue::ReconcileScope::All, dry_run)
        .await
        .expect("reconcile")
}

struct DeactivationFixture {
    tag: String,
    host: String,
    rec: String,
    room_pk: i64,
}

/// A host whose MXID ends in `:{server_part}`, with an ended, discoverable stream in a
/// listed channel and a ready recording. The test server's name is empty, so `""` makes
/// a local user. One real full reconcile writes their creator and vod rows: the stub
/// answers the admin lookup with 404 (unknown: not deactivated) until a test says
/// otherwise.
async fn deactivation_fixture(server: &Server, server_part: &str) -> DeactivationFixture {
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let tag = Uuid::new_v4().simple().to_string();
    let host = format!("@dz_{tag}:{server_part}");
    let room_id = format!("!dz_{tag}:test");
    let room_pk = insert_mm_room(pool, &room_id).await;
    list_channels(server, &[&room_id]);
    seed_channel(pool, &room_id).await;
    let stream = format!("dzs_{tag}");
    insert_stream(pool, &stream, room_pk, &host, "ended", true, false).await;
    let rec = format!("dzr_{tag}");
    insert_recording(pool, &rec, &stream, room_pk, &host, "ready", false).await;

    reconcile_all(server, false).await;
    assert!(creator_ids(pool).await.contains(&host), "fixture: creator row written");
    assert!(local_vods(pool, &origin, &tag).await.contains(&rec), "fixture: vod row written");
    DeactivationFixture { tag, host, rec, room_pk }
}

/// A user deactivated straight in Synapse (not through MatrixMedia) is suspended by the
/// next reconcile, which removes their creator and vod rows with tombstones; search no
/// longer returns them, and a later run neither asks again nor counts them.
#[tokio::test]
async fn reconcile_suspends_a_creator_deactivated_in_synapse() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let f = deactivation_fixture(&server, "").await;
    let who = format!("@viewer_{}:s", f.tag);
    let found = search_ids(&server, &f.tag, &who).await;
    assert!(found.contains(&f.rec) && found.contains(&f.host), "before: {found:?}");

    answer_deactivated(&server, &f.host, true);
    let report = reconcile_all(&server, false).await;
    assert_eq!(report.deactivated_suspended, 1);
    assert_eq!(
        moderation_row(pool, &f.host).await,
        Some((true, Some("system".to_string()), Some("deactivated in Synapse".to_string())))
    );
    assert!(!creator_ids(pool).await.contains(&f.host), "creator row removed");
    assert!(!local_vods(pool, &origin, &f.tag).await.contains(&f.rec), "vod row removed");
    assert!(tombstone_exists(pool, &origin, "creator", &f.host).await);
    assert!(tombstone_exists(pool, &origin, "vod", &f.rec).await);
    let found = search_ids(&server, &f.tag, &who).await;
    assert!(!found.contains(&f.rec) && !found.contains(&f.host), "after: {found:?}");

    let asked = synapse_lookups(&server, &f.host);
    let report = reconcile_all(&server, false).await;
    assert_eq!(report.deactivated_suspended, 0, "already suspended: not counted again");
    assert_eq!(synapse_lookups(&server, &f.host), asked, "nor asked about again");
    assert!(!creator_ids(pool).await.contains(&f.host), "nothing came back");
    drop_tagged(pool, &f.tag).await;
}

/// A failed lookup (here a 500) keeps the user and their rows, and the reconcile still
/// succeeds.
#[tokio::test]
async fn reconcile_keeps_users_when_the_lookup_fails() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let f = deactivation_fixture(&server, "").await;

    server.stub.answer_get(
        &synapse_user_path(&f.host),
        StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({ "errcode": "M_UNKNOWN", "error": "stub failure" }),
    );
    let asked = synapse_lookups(&server, &f.host);
    let report = reconcile_all(&server, false).await;
    assert!(synapse_lookups(&server, &f.host) > asked, "the lookup was made");
    assert_eq!(report.deactivated_suspended, 0);
    assert_eq!(moderation_row(pool, &f.host).await, None, "nothing suspended");
    assert!(creator_ids(pool).await.contains(&f.host), "creator row kept");
    assert!(local_vods(pool, &origin, &f.tag).await.contains(&f.rec), "vod row kept");
    drop_tagged(pool, &f.tag).await;
}

/// A local user Synapse knows and reports active (200, `deactivated: false`) keeps their
/// rows: only `deactivated: true` suspends.
#[tokio::test]
async fn reconcile_keeps_a_user_synapse_reports_active() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let f = deactivation_fixture(&server, "").await;

    answer_deactivated(&server, &f.host, false);
    let asked = synapse_lookups(&server, &f.host);
    let report = reconcile_all(&server, false).await;
    assert_eq!(synapse_lookups(&server, &f.host), asked + 1, "the lookup was made");
    assert_eq!(report.deactivated_suspended, 0);
    assert_eq!(moderation_row(pool, &f.host).await, None, "nothing suspended");
    assert!(creator_ids(pool).await.contains(&f.host), "creator row kept");
    assert!(local_vods(pool, &origin, &f.tag).await.contains(&f.rec), "vod row kept");
    assert!(!tombstone_exists(pool, &origin, "creator", &f.host).await);
    drop_tagged(pool, &f.tag).await;
}

/// A failing Synapse stops the check after 3 consecutive failed lookups: the users left
/// are not asked about (a hung Synapse would otherwise hold a run for N/8 × 5 s), they
/// keep their rows, and the reconcile succeeds.
#[tokio::test]
async fn lookups_stop_after_three_consecutive_failures() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let f = deactivation_fixture(&server, "").await;
    let mut users = vec![f.host.clone()];
    for i in 0..19 {
        let user = format!("@dzb{i}_{}:", f.tag);
        let stream = format!("dzbs{i}_{}", f.tag);
        insert_stream(pool, &stream, f.room_pk, &user, "ended", true, false).await;
        users.push(user);
    }
    for user in &users {
        server.stub.answer_get(
            &synapse_user_path(user),
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "errcode": "M_UNKNOWN", "error": "stub failure" }),
        );
    }
    let total = |server: &Server| users.iter().map(|u| synapse_lookups(server, u)).sum::<usize>();
    let before = total(&server);

    let report = reconcile_all(&server, false).await;
    let asked = total(&server) - before;
    // 8 lookups start at once, and each of the first two results lets one more start.
    assert!((3..=10).contains(&asked), "{asked} of {} users asked about", users.len());
    assert_eq!(report.deactivated_suspended, 0);
    for user in &users {
        assert_eq!(moderation_row(pool, user).await, None, "nothing suspended: {user}");
    }
    assert!(creator_ids(pool).await.contains(&f.host), "creator row kept");
    assert!(local_vods(pool, &origin, &f.tag).await.contains(&f.rec), "vod row kept");
    drop_tagged(pool, &f.tag).await;
}

/// Without a Synapse admin token (self-hosters) the check is skipped: no lookup is made
/// and the rows stay.
#[tokio::test]
async fn reconcile_skips_the_check_without_an_admin_token() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start_with(60, |c| c.matrix.synapse_admin_token.clear()).await else {
        return;
    };
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let f = deactivation_fixture(&server, "").await;

    answer_deactivated(&server, &f.host, true);
    let report = reconcile_all(&server, false).await;
    assert!(
        !server.stub.recorded().iter().any(|r| r.path.contains("/_synapse/admin/v2/users/")),
        "no admin lookup without a token"
    );
    assert_eq!(report.deactivated_suspended, 0);
    assert_eq!(moderation_row(pool, &f.host).await, None, "nothing suspended");
    assert!(creator_ids(pool).await.contains(&f.host), "creator row kept");
    assert!(local_vods(pool, &origin, &f.tag).await.contains(&f.rec), "vod row kept");
    drop_tagged(pool, &f.tag).await;
}

/// A dry run counts the users a real run would suspend, and writes nothing.
#[tokio::test]
async fn dry_run_counts_but_does_not_suspend() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let f = deactivation_fixture(&server, "").await;

    answer_deactivated(&server, &f.host, true);
    let report = reconcile_all(&server, true).await;
    assert!(report.dry_run);
    assert_eq!(report.deactivated_suspended, 1);
    assert_eq!(moderation_row(pool, &f.host).await, None, "nothing suspended");
    assert!(creator_ids(pool).await.contains(&f.host), "creator row kept");
    assert!(local_vods(pool, &origin, &f.tag).await.contains(&f.rec), "vod row kept");
    assert!(!tombstone_exists(pool, &origin, "creator", &f.host).await);
    assert!(!tombstone_exists(pool, &origin, "vod", &f.rec).await);
    drop_tagged(pool, &f.tag).await;
}

/// A user-scoped reconcile (a PATCH carrying `discoverable`, an unsuspend) leaves a
/// moderator's suspension as it is, without asking Synapse, and suspends the user once
/// they are unsuspended while Synapse reports them deactivated.
#[tokio::test]
async fn user_scope_keeps_a_moderator_suspension_and_catches_an_unsuspended_one() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let f = deactivation_fixture(&server, "").await;
    let user_scope = || {
        mm_api::catalogue::reconcile(
            &server.state,
            mm_api::catalogue::ReconcileScope::User(f.host.clone()),
            false,
        )
    };
    answer_deactivated(&server, &f.host, true);

    mm_db::moderation_db::set_user_suspended(pool, &f.host, true, "@op:s", "spam")
        .await
        .unwrap();
    let asked = synapse_lookups(&server, &f.host);
    let report = user_scope().await.unwrap();
    assert_eq!(report.deactivated_suspended, 0);
    assert_eq!(synapse_lookups(&server, &f.host), asked, "a suspended user is not asked about");
    assert_eq!(
        moderation_row(pool, &f.host).await,
        Some((true, Some("@op:s".to_string()), Some("spam".to_string()))),
        "the moderator's suspension is kept"
    );

    mm_db::moderation_db::set_user_suspended(pool, &f.host, false, "@op:s", "appeal")
        .await
        .unwrap();
    let report = user_scope().await.unwrap();
    assert_eq!(report.deactivated_suspended, 1);
    assert_eq!(
        moderation_row(pool, &f.host).await,
        Some((true, Some("system".to_string()), Some("deactivated in Synapse".to_string())))
    );
    assert!(!creator_ids(pool).await.contains(&f.host), "creator row removed");
    assert!(!local_vods(pool, &origin, &f.tag).await.contains(&f.rec), "vod row removed");
    drop_tagged(pool, &f.tag).await;
}

/// Only users of this server are looked up: the local Synapse cannot speak for another
/// server's users. A local host in the same channel is the control: asked and suspended.
#[tokio::test]
async fn remote_mxids_are_not_checked() {
    let _serial = SYNC_LOCK.lock().await;
    let Some(server) = start().await else { return };
    let pool = &server.pool;
    let origin = Config::default().matrix.server_name.clone();
    let f = deactivation_fixture(&server, "remote.example").await;
    let local = format!("@dzlocal_{}:", f.tag);
    let local_stream = format!("dzls_{}", f.tag);
    insert_stream(pool, &local_stream, f.room_pk, &local, "ended", true, false).await;
    let local_rec = format!("dzlr_{}", f.tag);
    insert_recording(pool, &local_rec, &local_stream, f.room_pk, &local, "ready", false).await;

    answer_deactivated(&server, &f.host, true);
    answer_deactivated(&server, &local, true);
    let report = reconcile_all(&server, false).await;
    assert_eq!(synapse_lookups(&server, &f.host), 0, "the remote user is never asked about");
    assert_eq!(moderation_row(pool, &f.host).await, None, "nor suspended");
    assert!(creator_ids(pool).await.contains(&f.host), "their creator row stays");
    assert!(local_vods(pool, &origin, &f.tag).await.contains(&f.rec), "their vod row stays");

    assert_eq!(synapse_lookups(&server, &local), 1, "the local user is asked about");
    assert_eq!(report.deactivated_suspended, 1);
    assert!(moderation_row(pool, &local).await.is_some_and(|m| m.0), "and suspended");
    assert!(!local_vods(pool, &origin, &f.tag).await.contains(&local_rec));
    drop_tagged(pool, &f.tag).await;
}
