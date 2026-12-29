//! The host's "Allow Lightning tips" switch at go-live (V079): stored on the stream,
//! shown to viewers, and enforced by `POST /donations`.
//!
//! Needs a real Postgres: skips without `MM_DATABASE_URL`, fails loudly with `MM_REQUIRE_DB`.

use std::collections::HashMap;
use std::sync::Arc;

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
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
use mm_db::PgDatabase;
use mm_db::test_support::require_or_try_pool;
use mm_matrix::appservice::AppserviceHandler;
use mm_matrix::client::HomeserverClient;
use mm_payment::PaymentProviderRegistry;
use mm_payment::mock::MockProvider;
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
/// Nothing listens on the discard port, so no outbound call reaches a real service.
const DEAD: &str = "http://127.0.0.1:9";

struct Server {
    base: String,
    pool: PgPool,
    state: SharedState,
    stub: Arc<stub_homeserver::StubHomeserver>,
}

/// A server with donations on, backed by the mock payment provider.
async fn start() -> Option<Server> {
    let pool = require_or_try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.expect("migrations");
    let database_url = std::env::var("MM_DATABASE_URL").expect("require_or_try_pool saw it");
    let db = PgDatabase::new(&database_url).await.expect("database");

    let (stub_hs, hs_url) = stub_homeserver::spawn().await;
    let mut config = Config::default();
    config.matrix.homeserver_url = hs_url.clone();
    config.sfu.livekit_url = Some(DEAD.into());
    // Going live checks room membership with the (stub) Synapse admin API.
    config.matrix.synapse_admin_token = "syn-admin-test".into();
    // Boot the settings service with the plain config the other AppState tests use (it
    // imports its base config into the shared database), then switch donations on.
    let settings = SettingsService::boot(
        db.pool().clone(),
        config.clone(),
        None,
        BootOptions::for_tests(),
        CancellationToken::new(),
    )
    .await
    .expect("settings boot");
    config.monetization.enabled = true;
    config.monetization.donations_enabled = true;

    let mut payments = PaymentProviderRegistry::new();
    payments.register(Arc::new(MockProvider::new()));

    let hs_client = HomeserverClient::new(hs_url, String::new(), "@bot:example.org".into());
    let db_pool = db.pool().clone();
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
        payments_on: true,
        stripe_client: None,
        payment_registry: Some(Arc::new(payments)),
        // The wallet of these tests is on 127.0.0.1.
        lnurl_client: mm_payment::lnurl::LnurlPayClient::new_allowing_local(),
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
        search_limiter: mm_api::rate_limit::LiveQuotaLimiter::per_minute(60),
        moderation_report_limiter: mm_api::rate_limit::SignupRateLimiter::new(10),
        stream_edit_limiter: mm_api::rate_limit::SignupRateLimiter::per_minute(
            mm_api::rate_limit::STREAM_EDITS_PER_MINUTE,
        ),
        permissions_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
        trending_engine: None,
        subscriber_notifier: None,
        media_storage: std::sync::Arc::new(mm_core::media::LocalStorage::new(
            std::env::temp_dir().join("mm-test-media"),
        )),
    });

    let auth = AuthConfig {
        jwt_signing_key: JWT_KEY.into(),
        admin_token: String::new(),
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

async fn call(
    server: &Server,
    method: Method,
    path: &str,
    who: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let token = mm_core::auth::issue_session_token(who, JWT_KEY).unwrap().0;
    let mut request = reqwest::Client::new()
        .request(method, format!("{}/_mm/client/v1{path}", server.base))
        .bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("request");
    let status = response.status();
    (status, response.json().await.unwrap_or(Value::Null))
}

struct Live {
    host: String,
    room: String,
    stream_id: String,
}

/// A host with a creator profile goes live in a fresh room. `switch` is what the app
/// sends as `allow_lightning_tips`; `None` leaves it out, as apps before V079 do.
async fn go_live(server: &Server, switch: Option<bool>) -> Live {
    let tag = Uuid::new_v4().simple().to_string();
    let host = format!("@lntips_host_{tag}:s");
    let room = format!("!lntips_{tag}:test");
    server.stub.answer_get(
        &format!("/users/{host}/joined_rooms"),
        StatusCode::OK,
        json!({ "joined_rooms": [room.clone()] }),
    );
    server
        .state
        .db
        .create_creator_profile(&host, "Host", 0.0)
        .await
        .expect("creator profile");

    let mut body = json!({ "room_id": room, "media_type": "video", "title": "tips" });
    if let Some(allow) = switch {
        body["allow_lightning_tips"] = Value::Bool(allow);
    }
    let (status, body) = call(server, Method::POST, "/streams", &host, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let stream_id = body["stream_id"].as_str().expect("stream_id").to_string();
    Live {
        host,
        room,
        stream_id,
    }
}

/// A donor on the payments sandbox, so a tip the server accepts completes without
/// Stripe or a Lightning node.
async fn sandbox_donor(server: &Server) -> String {
    let donor = format!("@lntips_donor_{}:s", Uuid::new_v4().simple());
    server
        .state
        .db
        .set_mock_payments(&donor, true, false, "lightning_tips_test")
        .await
        .expect("sandbox donor");
    donor
}

/// `rail` is `payment_provider`; `None` leaves it out (the server defaults to card).
async fn tip(server: &Server, donor: &str, live: &Live, rail: Option<&str>) -> (StatusCode, Value) {
    let mut body = json!({ "stream_id": live.stream_id, "amount_cents": 500 });
    if let Some(rail) = rail {
        body["payment_provider"] = Value::from(rail);
    }
    call(server, Method::POST, "/donations", donor, Some(body)).await
}

/// What the two reads the apps use say about the stream.
async fn shown_to_viewers(server: &Server, live: &Live) -> (Value, Value) {
    let path = format!("/streams/{}", live.stream_id);
    let (status, one) = call(server, Method::GET, &path, &live.host, None).await;
    assert_eq!(status, StatusCode::OK, "{one}");
    let path = format!("/rooms/{}/streams", live.room);
    let (status, list) = call(server, Method::GET, &path, &live.host, None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    (
        one["allow_lightning_tips"].clone(),
        list["streams"][0]["allow_lightning_tips"].clone(),
    )
}

async fn donation_rows(pool: &PgPool, live: &Live) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_donations WHERE stream_id = $1")
        .bind(&live.stream_id)
        .fetch_one(pool)
        .await
        .expect("count donations")
}

async fn clean_up(pool: &PgPool, live: &Live, donor: &str) {
    for (query, key) in [
        ("DELETE FROM mm_donations WHERE stream_id = $1", &live.stream_id),
        ("DELETE FROM mm_participants WHERE stream_id = $1", &live.stream_id),
        ("DELETE FROM mm_public_catalogue WHERE resource_id = $1", &live.stream_id),
        ("DELETE FROM mm_streams WHERE id = $1", &live.stream_id),
        ("DELETE FROM mm_rooms WHERE matrix_room_id = $1", &live.room),
        ("DELETE FROM mm_creator_profiles WHERE user_id = $1", &live.host),
    ] {
        sqlx::query(query).bind(key).execute(pool).await.expect("clean up");
    }
    sqlx::query("DELETE FROM mm_mock_users WHERE user_id = $1")
        .bind(donor)
        .execute(pool)
        .await
        .expect("clean up");
}

#[tokio::test]
async fn a_host_who_turns_lightning_tips_off_gets_none() {
    let Some(server) = start().await else { return };
    let live = go_live(&server, Some(false)).await;
    let sandbox = sandbox_donor(&server).await;
    // Not on the sandbox: the refusal has to come before any provider is asked.
    let real = format!("@lntips_real_{}:s", Uuid::new_v4().simple());

    assert_eq!(
        shown_to_viewers(&server, &live).await,
        (Value::Bool(false), Value::Bool(false))
    );

    // Every spelling the route takes for Lightning. The sandbox donor matters: the
    // route sends them to the mock provider, which must not skip the host's choice.
    for donor in [&sandbox, &real] {
        for rail in ["lightning", "ln", "Lightning"] {
            let (status, body) = tip(&server, donor, &live, Some(rail)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{donor} {rail}: {body}");
            assert_eq!(body["error"], "MM_INVALID_PAYMENT_PROVIDER", "{body}");
        }
    }
    assert_eq!(donation_rows(&server.pool, &live).await, 0);

    // The switch is about Lightning only: card tips still go through.
    for rail in [Some("stripe"), None] {
        let (status, body) = tip(&server, &sandbox, &live, rail).await;
        assert_eq!(status, StatusCode::OK, "{rail:?}: {body}");
    }

    clean_up(&server.pool, &live, &sandbox).await;
}

#[tokio::test]
async fn lightning_tips_stay_on_unless_the_host_turns_them_off() {
    let Some(server) = start().await else { return };
    for switch in [None, Some(true)] {
        let live = go_live(&server, switch).await;
        let sandbox = sandbox_donor(&server).await;

        assert_eq!(
            shown_to_viewers(&server, &live).await,
            (Value::Bool(true), Value::Bool(true)),
            "{switch:?}"
        );
        let (status, body) = tip(&server, &sandbox, &live, Some("lightning")).await;
        assert_eq!(status, StatusCode::OK, "{switch:?}: {body}");
        assert!(body["invoice"]["bolt11"].is_string(), "{body}");

        clean_up(&server.pool, &live, &sandbox).await;
    }
}

const NO_ADDRESS_MESSAGE: &str =
    "This creator can't receive Lightning payments yet: they haven't added a Lightning Address.";

/// A wallet that answers the two LNURL-pay requests for any name: the metadata document,
/// then a real signed BOLT11 invoice for `amount_msat`. Returns the `name@host:port`
/// address to publish.
async fn lightning_address_wallet(amount_msat: u64) -> String {
    use bitcoin::hashes::Hash as _;
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};

    let secret = SecretKey::from_slice(&[0x42; 32]).unwrap();
    let invoice = InvoiceBuilder::new(Currency::BitcoinTestnet)
        .description("lightning-tips-test".to_string())
        .payment_hash(bitcoin::hashes::sha256::Hash::from_slice(&[0xAB; 32]).unwrap())
        .payment_secret(PaymentSecret([0x11; 32]))
        .current_timestamp()
        .min_final_cltv_expiry_delta(144)
        .amount_milli_satoshis(amount_msat)
        .build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &secret))
        .unwrap()
        .to_string();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let metadata = json!({
        "callback": format!("http://127.0.0.1:{port}/cb"),
        "maxSendable": 10_000_000_000u64,
        "minSendable": 1_000u64,
        "metadata": "[[\"text/plain\",\"Sats for the host\"]]",
        "tag": "payRequest",
        "commentAllowed": 200,
    });
    let router = axum::Router::new()
        .route(
            "/.well-known/lnurlp/{name}",
            axum::routing::get(move || {
                let metadata = metadata.clone();
                async move { axum::Json(metadata) }
            }),
        )
        .route(
            "/cb",
            axum::routing::get(move || {
                let body = json!({ "pr": invoice, "routes": [] });
                async move { axum::Json(body) }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("host@127.0.0.1:{port}")
}

async fn set_lightning_address(server: &Server, live: &Live, address: Option<&str>) {
    server
        .state
        .db
        .set_creator_lightning_address(&live.host, address)
        .await
        .expect("set the Lightning Address");
}

#[tokio::test]
async fn tip_without_address_is_refused() {
    let Some(server) = start().await else { return };
    let live = go_live(&server, None).await;
    // Not on the sandbox: a real donor asking for Lightning.
    let donor = format!("@lntips_real_{}:s", Uuid::new_v4().simple());

    // No address at all, then an empty one: the same refusal, and no row.
    for address in [None, Some("")] {
        set_lightning_address(&server, &live, address).await;
        for rail in ["lightning", "ln"] {
            let (status, body) = tip(&server, &donor, &live, Some(rail)).await;
            assert_eq!(
                status,
                StatusCode::PRECONDITION_FAILED,
                "{address:?} {rail}: {body}"
            );
            assert_eq!(body["error"], "MM_CREATOR_NOT_ONBOARDED", "{body}");
            assert_eq!(body["message"], NO_ADDRESS_MESSAGE, "{body}");
        }
    }
    assert_eq!(donation_rows(&server.pool, &live).await, 0);

    clean_up(&server.pool, &live, &donor).await;
}

#[tokio::test]
async fn tip_with_address_still_uses_lnurl() {
    let Some(server) = start().await else { return };
    let live = go_live(&server, None).await;
    let donor = format!("@lntips_real_{}:s", Uuid::new_v4().simple());
    // $5.00 is 7,500 sats at the fixed rate.
    let address = lightning_address_wallet(7_500_000).await;
    set_lightning_address(&server, &live, Some(&address)).await;

    let (status, body) = tip(&server, &donor, &live, Some("lightning")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let bolt11 = body["invoice"]["bolt11"].as_str().expect("an invoice");
    assert!(
        bolt11.starts_with("lntb"),
        "an invoice from the wallet: {bolt11}"
    );
    assert_eq!(body["is_mock"], false, "{body}");
    assert_eq!(donation_rows(&server.pool, &live).await, 1);

    clean_up(&server.pool, &live, &donor).await;
}
