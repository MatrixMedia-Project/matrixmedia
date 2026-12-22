//! `PATCH /_mm/admin/v1/settings` refuses settings under which no relay can ever be made, and
//! never gets in the way of correcting them.

use std::collections::BTreeMap;
use std::sync::Arc;

use mm_api::middleware::{AuthConfig, apply_middleware};
use mm_api::settings_service::{BootOptions, SettingsService};
use mm_core::config::{Config, FleetMode, MediaPath};
use mm_db::test_support::require_or_try_pool;
use mm_fleet::providers_db::{NewZone, ProviderInput};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const ADMIN_TOKEN: &str = "admin-token-0123456789abcdef0123456789abcdef";

/// The tests share one database, and the settings and providers in it.
static SERIAL: Mutex<()> = Mutex::const_new(());

struct Api {
    url: String,
    svc: Arc<SettingsService>,
}

async fn start(pool: &PgPool, base: Config) -> Api {
    let restart = CancellationToken::new();
    let opts = BootOptions::for_tests();
    let svc = SettingsService::boot(pool.clone(), base, None, opts, restart)
        .await
        .expect("boot");
    let auth = AuthConfig {
        jwt_signing_key: "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF".into(),
        admin_token: ADMIN_TOKEN.into(),
        hs_token: String::new(),
        matrix_homeserver_url: String::new(),
    };
    let router = apply_middleware(
        axum::Router::new().nest("/_mm/admin/v1", mm_api::admin_settings::routes(svc.clone())),
        svc.handle().clone(),
        auth,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/_mm/admin/v1/settings",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Api { url, svc }
}

impl Api {
    /// Saves `changes`; the status and, when refused, the message.
    async fn save(&self, changes: Value) -> (StatusCode, String) {
        let http = reqwest::Client::new();
        let get = http.get(&self.url).bearer_auth(ADMIN_TOKEN);
        let now: Value = get.send().await.unwrap().json().await.unwrap();
        let answer = http
            .patch(&self.url)
            .bearer_auth(ADMIN_TOKEN)
            .json(&json!({"changes": changes, "expected_rev": now["current_rev"]}))
            .send()
            .await
            .unwrap();
        let status = answer.status();
        let body: Value = answer.json().await.unwrap_or_default();
        let message = body["message"].as_str().unwrap_or_default().to_string();
        (status, message)
    }

    fn running(&self) -> (MediaPath, String) {
        let cfg = self.svc.handle().load();
        (
            cfg.fleet.media_path,
            cfg.fleet.create_backend_fanout.clone(),
        )
    }
}

fn provider(label: &str, kind: &str, purpose: &str, size: &str) -> ProviderInput {
    ProviderInput {
        label: label.into(),
        kind: kind.into(),
        purpose: purpose.into(),
        enabled: true,
        endpoint_display: "https://api.example".into(),
        account_display: None,
        image: "i".into(),
        gpu_image: "g".into(),
        transcode_image: None,
        max_gpu_nodes: 1,
        zones: vec![NewZone {
            zone: "z-1".into(),
            region: "eu".into(),
            sizes: BTreeMap::from([("fanout".to_string(), size.to_string())]),
        }],
    }
}

/// No saved settings, and two providers with a relay size: one whose relays serve viewers and
/// one with a Terraform module, so that neither is what a refusal here is about.
async fn database() -> Option<PgPool> {
    let pool = require_or_try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.expect("migrations");
    for sql in [
        "TRUNCATE mm_settings, mm_settings_audit",
        "UPDATE mm_settings_meta SET imported_at = NULL, restart_requested_rev = 0 WHERE id = 1",
        "DELETE FROM mm_fleet_requests",
        "DELETE FROM mm_fleet_provider_status",
        "DELETE FROM mm_fleet_provider_credentials",
        "DELETE FROM mm_fleet_provider_sizes",
        "DELETE FROM mm_fleet_provider_zones",
        "DELETE FROM mm_fleet_providers",
    ] {
        sqlx::query(sql).execute(&pool).await.expect(sql);
    }
    for p in [
        provider("relays", "hetzner", "relay", "cx23"),
        provider("module", "scaleway", "transcode", "DEV1-S"),
    ] {
        mm_fleet::providers_db::insert(&pool, &p).await.unwrap();
    }
    Some(pool)
}

/// Everything else relays need is in place.
fn ready() -> Config {
    let mut c = Config::default();
    c.fleet.mode = FleetMode::On;
    c.fleet.max_relay_nodes = 1;
    c.advertising.switch_auth_secret = "a-switch-secret".into();
    c
}

const RELAYS: &str = "relay_after_threshold";

#[tokio::test]
async fn relays_cannot_be_switched_on_while_nothing_makes_them() {
    let _one = SERIAL.lock().await;
    let Some(pool) = database().await else { return };
    let api = start(&pool, ready()).await;
    assert_eq!(api.running(), (MediaPath::Core, "terraform".into()));

    let (status, message) = api.save(json!({"fleet.media_path": RELAYS})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        message,
        "fleet.media_path = relay_after_threshold needs: fleet.create_backend_fanout must be api"
    );

    // Both together are fine: the check reads the value the request brings.
    let both = json!({"fleet.media_path": RELAYS, "fleet.create_backend_fanout": "api"});
    let (status, message) = api.save(both).await;
    assert_eq!(status, StatusCode::OK, "{message}");

    // And while relays are on, their maker stays.
    let back = json!({"fleet.create_backend_fanout": "terraform"});
    let (status, message) = api.save(back.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message.contains("fleet.media_path"), "{message}");
    assert_eq!(
        api.running(),
        (MediaPath::RelayAfterThreshold, "api".into())
    );

    let off = json!({"fleet.media_path": "core", "fleet.create_backend_fanout": "terraform"});
    let (status, message) = api.save(off).await;
    assert_eq!(status, StatusCode::OK, "{message}");
    let (status, message) = api.save(back).await;
    assert_eq!(status, StatusCode::OK, "no relays wanted: {message}");
}

/// The pair may have been saved before it was refused.
#[tokio::test]
async fn a_pair_saved_earlier_stops_neither_the_start_nor_any_correction() {
    let _one = SERIAL.lock().await;
    for fix in [
        json!({"fleet.create_backend_fanout": "api"}),
        json!({"fleet.media_path": "core"}),
    ] {
        let Some(pool) = database().await else { return };
        let api = start(&pool, ready()).await;
        let both = json!({"fleet.media_path": RELAYS, "fleet.create_backend_fanout": "api"});
        assert_eq!(api.save(both).await.0, StatusCode::OK);
        let changed = sqlx::query(
            "UPDATE mm_settings SET value_json = '\"terraform\"'
              WHERE key = 'fleet.create_backend_fanout'",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);

        let api = start(&pool, ready()).await;
        assert_eq!(
            api.running(),
            (MediaPath::RelayAfterThreshold, "terraform".into()),
            "it starts, and the values are left as they were saved"
        );
        let (status, message) = api.save(json!({"recording.retention_days": 5})).await;
        assert_eq!(status, StatusCode::OK, "an unrelated change: {message}");
        let (status, message) = api.save(fix.clone()).await;
        assert_eq!(status, StatusCode::OK, "{fix}: {message}");
    }
}
