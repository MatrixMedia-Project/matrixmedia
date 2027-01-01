//! Role contract of the admin API, on the real admin router (`mm_api::admin_router`) and,
//! for the no-token contract, on the public `mm_api::client_router`, which nests the same
//! admin routes.
//!
//! The read-only demo role is an ALLOWLIST: it may call only what its dashboard pages
//! fetch plus a few deliberate demo endpoints; every other route answers it with the
//! `MM_FORBIDDEN` / "admin access required" error, checked before any feature or database
//! guard (so the answer is the same whether or not monetization / advertising are on).
//! The three ad read routes used to take no token at all.
//!
//! The router needs a full `AppState`, which in turn needs a real Postgres (the settings
//! service boots against it): the tests skip without `MM_DATABASE_URL`, and fail loudly
//! with `MM_REQUIRE_DB` set, like every other DB-backed test here. The state has no pg
//! pool for monetization and no ad engine, so an *admitted* caller meets a feature guard
//! (501) on those routes — that is how the tests tell "admitted" from "refused".

use std::collections::HashMap;
use std::sync::Arc;

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use mm_api::middleware::AuthConfig;
use mm_api::settings_service::{BootOptions, SettingsService};
use mm_api::state::{AppState, SharedState};
use mm_core::cache::TokenCache;
use mm_core::config::Config;
use mm_core::metrics::Metrics;
use mm_core::types::{RoomId, UserId};
use mm_db::{Database, PgDatabase};
use mm_db::test_support::require_or_try_pool;
use mm_matrix::appservice::AppserviceHandler;
use mm_matrix::client::HomeserverClient;
use mm_sfu::CircuitBreakerAdapter;
use mm_sfu::livekit::LiveKitAdapter;

const ADMIN_TOKEN: &str = "admin-token-0123456789abcdef0123456789abcdef";
const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";
/// Nothing listens on the discard port: every outbound call the allowed routes make
/// (homeserver, LiveKit) is refused at once instead of reaching a real service.
const DEAD: &str = "http://127.0.0.1:9";

/// What `ErrorCode::Forbidden` answers on the wire (`mm-api/src/error.rs`), for the demo
/// refusal and for a missing token alike; the two differ in the message.
const REFUSED: StatusCode = StatusCode::UNAUTHORIZED;

/// Which router the test server mounts. Both nest `admin::routes` under `/_mm/admin/v1`.
#[derive(Clone, Copy)]
enum Surface {
    /// The admin port: `mm_api::admin_router`, monetization off.
    Admin,
    /// The public client port: `mm_api::client_router`. The three ad reads were exposed here.
    Client,
}

async fn start() -> Option<String> {
    start_on(Surface::Admin).await
}

async fn start_on(surface: Surface) -> Option<String> {
    let pool = require_or_try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.expect("migrations");
    let database_url = std::env::var("MM_DATABASE_URL").expect("require_or_try_pool saw it");
    let db = PgDatabase::new(&database_url).await.expect("database");

    let mut config = Config::default();
    config.matrix.homeserver_url = DEAD.into();
    config.sfu.livekit_url = Some(DEAD.into());
    let settings = SettingsService::boot(
        db.pool().clone(),
        config.clone(),
        None,
        BootOptions::for_tests(),
        CancellationToken::new(),
    )
    .await
    .expect("settings boot");

    let hs_client = HomeserverClient::new(DEAD.into(), String::new(), "@bot:example.org".into());
    let db_pool = db.pool().clone();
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
        config_handle: settings.handle().clone(),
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
        admin_token: ADMIN_TOKEN.into(),
        hs_token: String::new(),
        matrix_homeserver_url: String::new(),
    };
    let router = match surface {
        Surface::Admin => mm_api::admin_router(state),
        Surface::Client => mm_api::client_router(state),
    }
    .layer(axum::Extension(auth));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Some(format!("http://{addr}/_mm/admin/v1"))
}

fn jwt(role: &str) -> String {
    mm_core::auth::issue_admin_session_token("@op:example.org", role, JWT_KEY).unwrap()
}

#[derive(Clone, Copy)]
enum Payload {
    None,
    Json(&'static str),
    /// A multipart body with no parts — enough to get past the extractor.
    Multipart,
}

#[derive(Clone, Copy)]
struct Route {
    method: &'static str,
    path: &'static str,
    payload: Payload,
}

const fn get(path: &'static str) -> Route {
    Route {
        method: "GET",
        path,
        payload: Payload::None,
    }
}
const fn send(method: &'static str, path: &'static str, payload: Payload) -> Route {
    Route {
        method,
        path,
        payload,
    }
}

async fn call(base: &str, route: Route, token: Option<&str>) -> (StatusCode, Value) {
    let method = Method::from_bytes(route.method.as_bytes()).unwrap();
    let mut req = reqwest::Client::new().request(method, format!("{base}{}", route.path));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    req = match route.payload {
        Payload::None => req,
        Payload::Json(body) => req
            .header("content-type", "application/json")
            .body(body.to_string()),
        Payload::Multipart => req
            .header("content-type", "multipart/form-data; boundary=x")
            .body("--x--\r\n"),
    };
    let resp = tokio::time::timeout(std::time::Duration::from_secs(20), req.send())
        .await
        .unwrap_or_else(|_| panic!("{} {} timed out", route.method, route.path))
        .unwrap();
    let status = resp.status();
    let text = resp.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

/// A response body for a failure message: the first 160 characters, never a whole data set.
fn short(body: &Value) -> String {
    body.to_string().chars().take(160).collect()
}

fn is_demo_refusal(status: StatusCode, body: &Value) -> bool {
    status == REFUSED
        && body["error"] == "MM_FORBIDDEN"
        && body["message"] == "admin access required"
}

/// Reads the demo role must not make: they return real data. Paths are valid, so a
/// refusal can only come from the handler's own check.
fn denied_reads() -> Vec<Route> {
    vec![
        // Reads the dashboard's demo pages never fetch (ruling F15).
        get("/streams"),
        get("/streams/some-stream"),
        get("/recordings"),
        get("/donations"),
        get("/lightning-stats"),
        get("/subscriptions"),
        get("/content-gates"),
        get("/creators"),
        get("/platform/metrics-summary"),
        get("/platform/revenue"),
        get("/platform/federation"),
        get("/platform/deployment"),
        get("/ads"),
        get("/ads/some-ad/stats"),
        get("/ads/analytics"),
        get("/ads/some-ad/conversion"),
        get("/announcements"),
        // Reads that were already refused.
        get("/synapse/users"),
        get("/server-requests"),
        get("/moderation/reports"),
        get("/moderation/reports/5b1e7c2d-0000-4000-8000-0000000000aa"),
        get("/moderation/reports/5b1e7c2d-0000-4000-8000-0000000000aa/content"),
        get("/moderation/audit?target_type=stream&target_id=x"),
        get("/moderation/users/@someone:example.org"),
    ]
}

/// Writes, all already refused: pinned so the allowlist cannot loosen them. Bodies are
/// valid, so the refusal comes from the handler, not from a failed extractor.
fn denied_writes() -> Vec<Route> {
    vec![
        send("DELETE", "/streams/some-stream", Payload::None),
        send("DELETE", "/recordings/some-recording", Payload::None),
        send("POST", "/recordings/cleanup", Payload::None),
        send("POST", "/recordings/some-recording/captions/rerun", Payload::None),
        send(
            "PUT",
            "/donations/some-donation/status",
            Payload::Json(r#"{"status":"refunded"}"#),
        ),
        send("DELETE", "/content-gates/some-gate", Payload::None),
        send(
            "DELETE",
            "/rooms/!some-room:example.org/stream-permissions",
            Payload::None,
        ),
        send(
            "PUT",
            "/creators/@someone:example.org/onboarding",
            Payload::Json(r#"{"onboarding_complete":true}"#),
        ),
        send(
            "PUT",
            "/synapse/users/@someone:example.org",
            Payload::Json("{}"),
        ),
        send(
            "POST",
            "/synapse/deactivate/@someone:example.org",
            Payload::None,
        ),
        send("POST", "/ads", Payload::Json("{}")),
        send("PUT", "/ads/some-ad", Payload::Json("{}")),
        send("DELETE", "/ads/some-ad", Payload::None),
        send("POST", "/ads/some-ad/upload", Payload::Multipart),
        send("POST", "/ads/some-ad/conversion/retry", Payload::None),
        send("POST", "/ads/rerender", Payload::None),
        send(
            "POST",
            "/announcements",
            Payload::Json(r#"{"severity":"info","body":"x","expires_at":"2999-01-01T00:00:00Z"}"#),
        ),
        send("DELETE", "/announcements/1", Payload::None),
        send(
            "PUT",
            "/server-requests/some-request/status",
            Payload::Json(r#"{"status":"approved"}"#),
        ),
        send(
            "PUT",
            "/moderation/reports/5b1e7c2d-0000-4000-8000-0000000000aa/status",
            Payload::Json(r#"{"status":"open"}"#),
        ),
        send("POST", "/moderation/reports/sync", Payload::None),
        send("POST", "/moderation/reports/tell-test", Payload::None),
        send(
            "POST",
            "/moderation/actions",
            Payload::Json(r#"{"action_type":"takedown","target_type":"stream","target_id":"x"}"#),
        ),
    ]
}

/// Dashboard-settings writes (`admin_settings::routes`): admin-only inside the settings
/// module, so they are not in the demo tables, but they must refuse a request with no
/// token. `expected_rev` can never match, so even a request that got through would write
/// nothing.
fn settings_writes() -> Vec<Route> {
    vec![
        send(
            "PATCH",
            "/settings",
            Payload::Json(
                r#"{"changes":{"server.cors_origins":["https://a.example"]},"expected_rev":-1}"#,
            ),
        ),
        send("POST", "/settings/apply", Payload::None),
        send("POST", "/settings/test/s3", Payload::None),
    ]
}

fn denied_for_demo() -> Vec<Route> {
    let mut all = denied_reads();
    all.extend(denied_writes());
    all
}

/// What the demo role may call: the dashboard's three demo pages and the deliberate demo
/// endpoints, with the status each answers in this setup.
fn allowed_for_demo() -> Vec<(Route, StatusCode)> {
    vec![
        (get("/health"), StatusCode::OK),
        (get("/stats"), StatusCode::OK),
        (get("/system-health"), StatusCode::OK),
        (get("/auth-info"), StatusCode::OK),
        (get("/platform/config-full"), StatusCode::OK),
        (get("/settings"), StatusCode::OK),
        (get("/settings/audit"), StatusCode::OK),
        (get("/broadcast-servers"), StatusCode::OK),
        // An empty org name passes the extractor and fails the handler's own validation,
        // before anything is written.
        (
            send(
                "POST",
                "/server-requests",
                Payload::Json(
                    r#"{"org_name":"","contact_email":"a@b.c","region":"eu","instance_size":"s"}"#,
                ),
            ),
            StatusCode::BAD_REQUEST,
        ),
        // Login needs no token; the dead homeserver refuses, which is not a role refusal.
        (
            send(
                "POST",
                "/login",
                Payload::Json(r#"{"user_id":"@someone:example.org","password":"pw"}"#),
            ),
            REFUSED,
        ),
    ]
}

#[tokio::test]
async fn demo_is_refused_every_route_that_returns_real_data_or_acts() {
    let Some(base) = start().await else { return };
    let demo = jwt("demo");
    let mut wrong = vec![];
    for route in denied_for_demo() {
        let (status, body) = call(&base, route, Some(&demo)).await;
        if !is_demo_refusal(status, &body) {
            wrong.push(format!(
                "{} {} -> {status} {}",
                route.method,
                route.path,
                short(&body)
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "demo was not refused on:\n{}",
        wrong.join("\n")
    );
}

#[tokio::test]
async fn demo_still_reaches_what_its_pages_and_the_demo_endpoints_use() {
    let Some(base) = start().await else { return };
    let demo = jwt("demo");
    for (route, expected) in allowed_for_demo() {
        let (status, body) = call(&base, route, Some(&demo)).await;
        assert!(
            !is_demo_refusal(status, &body),
            "demo on {} {} must be admitted, got {status} {}",
            route.method,
            route.path,
            short(&body)
        );
        assert_eq!(
            status,
            expected,
            "{} {}: {}",
            route.method,
            route.path,
            short(&body)
        );
    }
    // The config stub is the whole point of that route for demo.
    let (_, body) = call(&base, get("/platform/config-full"), Some(&demo)).await;
    assert_eq!(body, json!({ "demo": true }));
}

#[tokio::test]
async fn an_admin_is_admitted_to_every_read_the_demo_role_is_refused() {
    let Some(base) = start().await else { return };
    // The static token and an admin session alike. What an admitted caller then meets
    // (a feature guard, a missing row, a failed upstream) is none of this test's business;
    // it must only be neither the demo refusal nor any refusal at all (`REFUSED` is also
    // what a rejected token answers, so an admin credential that stops working shows up
    // here). Reads only: an admin's writes would act on the database.
    let admins = [ADMIN_TOKEN.to_string(), jwt("admin")];
    for token in &admins {
        for route in denied_reads() {
            let (status, body) = call(&base, route, Some(token)).await;
            assert!(
                !is_demo_refusal(status, &body) && status != REFUSED,
                "admin on {} {} was refused: {status} {}",
                route.method,
                route.path,
                short(&body)
            );
        }
    }
    // Pin the three ad reads: no ad engine / pool here, so admitted means a feature guard.
    for token in &admins {
        for path in ["/ads", "/ads/some-ad/stats", "/ads/analytics"] {
            let (status, body) = call(&base, get(path), Some(token)).await;
            assert_eq!(
                status,
                StatusCode::NOT_IMPLEMENTED,
                "GET {path}: {}",
                short(&body)
            );
        }
    }
}

#[tokio::test]
async fn the_ad_reads_need_a_token_and_so_does_everything_but_login_and_auth_info() {
    let Some(base) = start().await else { return };

    // The finding: these three answered with NO token.
    let mut wrong = vec![];
    for path in ["/ads", "/ads/some-ad/stats", "/ads/analytics"] {
        let (status, body) = call(&base, get(path), None).await;
        if status != REFUSED || body["error"] != "MM_FORBIDDEN" || is_demo_refusal(status, &body) {
            wrong.push(format!(
                "GET {path} without a token -> {status} {}",
                short(&body)
            ));
        }
        let (status, body) = call(
            &base,
            get(path),
            Some("not-a-token-0123456789abcdef0123456789abcdef"),
        )
        .await;
        if status != REFUSED {
            wrong.push(format!(
                "GET {path} with a wrong token -> {status} {}",
                short(&body)
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "the ad reads are open:\n{}",
        wrong.join("\n")
    );

    // And nothing else is open: every other route refuses a request with no token.
    let open = ["/auth-info", "/login"];
    let routes = denied_for_demo()
        .into_iter()
        .chain(allowed_for_demo().into_iter().map(|(r, _)| r))
        .chain(settings_writes())
        .filter(|r| !open.contains(&r.path));
    let mut wrong = vec![];
    for route in routes {
        let (status, body) = call(&base, route, None).await;
        if status != REFUSED {
            wrong.push(format!(
                "{} {} -> {status} {}",
                route.method,
                route.path,
                short(&body)
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "no token was not refused on:\n{}",
        wrong.join("\n")
    );
}

/// The finding was on the PUBLIC router: `client_router` nests the admin routes too, so the
/// three ad reads answered anyone who could reach the client port. Same state, same
/// questions, other router.
#[tokio::test]
async fn the_ad_reads_need_a_token_on_the_public_client_router_too() {
    let Some(base) = start_on(Surface::Client).await else {
        return;
    };
    let mut wrong = vec![];
    for path in ["/ads", "/ads/analytics", "/ads/x/stats"] {
        let (status, body) = call(&base, get(path), None).await;
        if status != REFUSED || body["error"] != "MM_FORBIDDEN" || is_demo_refusal(status, &body) {
            wrong.push(format!(
                "GET {path} without a token on client_router -> {status} {}",
                short(&body)
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "the ad reads are open on the client router:\n{}",
        wrong.join("\n")
    );
}

/// The GPU provider routes (`admin_fleet_providers`) are on the admin router whether or not
/// monetization is on: it is off in the state here, and they
/// still answer. They follow the role contract: the demo role reads the structure and acts
/// on nothing, and no token reads nothing. Paths and bodies are valid, so every refusal
/// comes from the handler's own check.
#[tokio::test]
async fn the_gpu_provider_routes_follow_the_role_contract_with_monetization_off() {
    let Some(base) = start().await else { return };
    let demo = jwt("demo");
    let (status, body) = call(&base, get("/broadcast-servers/providers"), Some(&demo)).await;
    assert_eq!(status, StatusCode::OK, "{}", short(&body));
    assert_eq!(body["demo"], true, "{}", short(&body));
    for token in [jwt("admin"), ADMIN_TOKEN.to_string()] {
        let (status, body) = call(&base, get("/broadcast-servers/providers"), Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{}", short(&body));
        assert_eq!(body["demo"], false, "{}", short(&body));
    }

    let credential = r#"{"key_id":"ab12cd34ef567890","enc":"00","ciphertext":"00"}"#;
    let provider = r#"{"label":"x","kind":"runpod","enabled":true,"endpoint_display":"https://api.runpod.io/v2","account_display":null,"image":"i","gpu_image":"g","transcode_image":null,"max_gpu_nodes":1,"zones":[]}"#;
    let routes = [
        send(
            "POST",
            "/broadcast-servers/providers",
            Payload::Json(provider),
        ),
        send(
            "PUT",
            "/broadcast-servers/providers/order",
            Payload::Json(r#"{"ids":[]}"#),
        ),
        send(
            "PUT",
            "/broadcast-servers/providers/p-x",
            Payload::Json(provider),
        ),
        send("DELETE", "/broadcast-servers/providers/p-x", Payload::None),
        send(
            "PUT",
            "/broadcast-servers/providers/p-x/credential",
            Payload::Json(credential),
        ),
        send(
            "DELETE",
            "/broadcast-servers/providers/p-x/credential",
            Payload::None,
        ),
        send(
            "POST",
            "/broadcast-servers/providers/p-x/bench",
            Payload::Json(r#"{"result":"passed"}"#),
        ),
        send(
            "POST",
            "/broadcast-servers/providers/p-x/requests",
            Payload::Json(r#"{"kind":"test_connection"}"#),
        ),
        get("/broadcast-servers/requests/r-x"),
    ];
    let mut wrong = vec![];
    for route in routes {
        let (status, body) = call(&base, route, Some(&demo)).await;
        if !is_demo_refusal(status, &body) {
            wrong.push(format!(
                "demo {} {} -> {status} {}",
                route.method,
                route.path,
                short(&body)
            ));
        }
        let (status, body) = call(&base, route, None).await;
        if status != REFUSED {
            wrong.push(format!(
                "no token {} {} -> {status} {}",
                route.method,
                route.path,
                short(&body)
            ));
        }
    }
    let (status, body) = call(&base, get("/broadcast-servers/providers"), None).await;
    if status != REFUSED {
        wrong.push(format!(
            "no token GET /broadcast-servers/providers -> {status} {}",
            short(&body)
        ));
    }
    assert!(
        wrong.is_empty(),
        "role contract broken:\n{}",
        wrong.join("\n")
    );
}

/// The shape the dashboard's Overview reads (`/system-health`): pinned for the demo role
/// and for an admin alike. Values depend on what is reachable (nothing is, here), so only
/// the keys are asserted; `switch` and `pg_pool` are null in this state but must be there.
#[tokio::test]
async fn system_health_has_the_shape_the_dashboard_reads() {
    let Some(base) = start().await else { return };
    for token in [jwt("demo"), jwt("admin"), ADMIN_TOKEN.to_string()] {
        let (status, body) = call(&base, get("/system-health"), Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{}", short(&body));
        for key in ["status", "version", "uptime_seconds", "components"] {
            assert!(
                body.get(key).is_some(),
                "/system-health has no `{key}`: {}",
                short(&body)
            );
        }
        let components = body["components"]
            .as_object()
            .unwrap_or_else(|| panic!("components is not an object: {}", short(&body)));
        for key in ["database", "homeserver", "sfu", "switch", "pg_pool"] {
            assert!(
                components.contains_key(key),
                "/system-health components has no `{key}`: {}",
                short(&body)
            );
        }
        // No switch client and no pg pool in this state: present, but null.
        assert!(components["switch"].is_null(), "{}", short(&body));
        assert!(components["pg_pool"].is_null(), "{}", short(&body));
    }
}

/// The sidebar footer reads mm-core's build commit from `/health`, for the demo role and
/// an admin alike. The key is always present; `MM_BUILD_COMMIT` is unset here, so it is
/// null (an image built with the build arg answers a string).
#[tokio::test]
async fn health_reports_the_build_commit() {
    let Some(base) = start().await else { return };
    for token in [jwt("demo"), jwt("admin"), ADMIN_TOKEN.to_string()] {
        let (status, body) = call(&base, get("/health"), Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{}", short(&body));
        let commit = body
            .get("commit")
            .unwrap_or_else(|| panic!("/health has no `commit`: {}", short(&body)));
        assert!(
            commit.is_null() || commit.is_string(),
            "`commit` is neither null nor a string: {}",
            short(&body)
        );
    }
}

/// `POST /login` is public, and its failure used to read "homeserver unreachable: error
/// sending request for url (http://synapse:8008/...)": the internal homeserver URL, to
/// anyone. Here the homeserver is `DEAD`; the body must say so without naming it. (The
/// other failure paths are covered in `admin.rs`, against a stub homeserver.)
#[tokio::test]
async fn a_failed_login_does_not_name_the_internal_homeserver() {
    let Some(base) = start().await else { return };
    let route = send(
        "POST",
        "/login",
        Payload::Json(r#"{"user_id":"@someone:example.org","password":"pw"}"#),
    );
    let (status, body) = call(&base, route, None).await;
    assert_eq!(status, REFUSED, "{}", short(&body));
    assert_eq!(body["error"], "MM_FORBIDDEN", "{}", short(&body));
    assert_eq!(
        body["message"],
        "homeserver unreachable",
        "{}",
        short(&body)
    );
    let text = body.to_string();
    assert!(
        !text.contains(DEAD) && !text.contains("127.0.0.1"),
        "{text}"
    );
}

/// The dashboard's stream page loads one stream with `GET /streams/:id`. That path used to
/// answer only DELETE (force-stop), so the page got a 405 for every admin. It returns the
/// list's item shape, for an active stream and for an ended one, and 404 for an unknown id.
#[tokio::test]
async fn an_admin_reads_one_stream_by_id() {
    let Some(base) = start().await else { return };
    let database_url = std::env::var("MM_DATABASE_URL").expect("start() saw it");
    let db = PgDatabase::new(&database_url).await.expect("database");
    let room = db
        .get_or_create_room(&RoomId(format!("!admin-read-{}:localhost", uuid::Uuid::new_v4())))
        .await
        .expect("room");
    let stream = db
        .create_stream(
            room.id,
            &UserId("@host:localhost".into()),
            Some("Admin read"),
            "audio",
            None,
            None,
            "core",
        )
        .await
        .expect("stream");
    // `Route` paths are &'static str; a test can afford to leak one.
    let path: &'static str = Box::leak(format!("/streams/{}", stream.id).into_boxed_str());
    let admin = jwt("admin");

    let (status, body) = call(&base, get(path), Some(&admin)).await;
    assert_eq!(status, StatusCode::OK, "{}", short(&body));
    assert_eq!(body["stream_id"], stream.id.as_str(), "{}", short(&body));
    assert_eq!(body["host"], "@host:localhost");
    assert_eq!(body["title"], "Admin read");
    assert_eq!(body["media_type"], "audio");
    assert_eq!(body["status"], "active", "{}", short(&body));
    assert!(body["ended_at"].is_null(), "{}", short(&body));
    for key in ["room_id", "participant_count", "started_at"] {
        assert!(body.get(key).is_some(), "missing {key}: {}", short(&body));
    }
    // The static admin token works too (the dashboard's token login).
    let (status, _) = call(&base, get(path), Some(ADMIN_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);

    // Ended streams stay readable: the page is also where an operator looks after the fact.
    sqlx::query("UPDATE mm_streams SET status = 'ended', ended_at = now() WHERE id = $1")
        .bind(&stream.id)
        .execute(db.pool())
        .await
        .expect("end the stream");
    let (status, body) = call(&base, get(path), Some(&admin)).await;
    assert_eq!(status, StatusCode::OK, "{}", short(&body));
    assert_eq!(body["status"], "ended");
    assert!(body["ended_at"].is_string(), "{}", short(&body));

    let (status, _) = call(&base, get("/streams/no-such-stream"), Some(&admin)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
