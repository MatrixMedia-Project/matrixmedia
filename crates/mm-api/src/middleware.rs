use axum::Router;
use axum::extract::{DefaultBodyLimit, FromRequestParts, OptionalFromRequestParts};
use axum::http::request::Parts;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderName, HeaderValue, Method};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;

use mm_core::auth::{MMSessionClaims, validate_session_token};
use mm_core::config_handle::ConfigHandle;
use mm_core::error::{ErrorCode, MMError};
use mm_core::types::UserId;

use mm_core::http::SendTimed;

use crate::error::ApiError;

/// Per-tier permission gate (resolution + enforcement helpers).
pub mod tier_gate;

/// Well-known custom headers allowed through CORS.
static IDEMPOTENCY_KEY: HeaderName = HeaderName::from_static("idempotency-key");
/// App identification header (ADR-0011, brief 2.5).
pub static X_MM_CLIENT: HeaderName = HeaderName::from_static("x-mm-client");
static X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

// ---------------------------------------------------------------------------
// Shared application state (carried via axum Extension or State)
// ---------------------------------------------------------------------------

/// Auth-related configuration shared across all extractors.
///
/// Cloned into each handler via `axum::extract::State<AppState>` or
/// `axum::extract::Extension<AuthConfig>`.
#[derive(Debug, Clone)]
pub struct AuthConfig {
    /// HS256 signing key for MM JWTs.
    pub jwt_signing_key: String,
    /// Bearer token for admin API endpoints.
    pub admin_token: String,
    /// Homeserver-issued token for appservice auth.
    pub hs_token: String,
    /// Homeserver URL used to validate Matrix-bearer tokens via
    /// `/_matrix/client/v3/account/whoami` when the bearer token is
    /// not a valid MM JWT. Allows clients that hold a Synapse-issued
    /// access token (every logged-in Matrix client) to call MM
    /// endpoints without first exchanging the token for an MM JWT.
    pub matrix_homeserver_url: String,
}

// ---------------------------------------------------------------------------
// AuthUser extractor (MM JWT)
// ---------------------------------------------------------------------------

/// Authenticated user extracted from a valid MM session JWT.
///
/// Use this as a handler parameter to require client authentication:
///
/// ```ignore
/// async fn my_handler(auth: AuthUser) -> impl IntoResponse {
///     println!("user: {}", auth.user_id);
/// }
/// ```
#[derive(Debug, Clone)]
pub struct AuthUser {
    /// The Matrix user ID from the token subject.
    pub user_id: UserId,
    /// The full decoded JWT claims.
    pub claims: MMSessionClaims,
}

impl<S: Send + Sync> FromRequestParts<S> for AuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        // Retrieve AuthConfig from extensions.
        let config = parts
            .extensions
            .get::<AuthConfig>()
            .ok_or_else(|| MMError::Internal("AuthConfig not configured".to_string()))?
            .clone();

        let token = extract_bearer_token(parts)?;

        // Stage 1: try MM JWT (fast path — no network round-trip).
        if let Ok(claims) = validate_session_token(&token, &config.jwt_signing_key) {
            auth_stage("jwt", "ok");
            return Ok(AuthUser {
                user_id: UserId(claims.sub.clone()),
                claims,
            });
        }

        // Stage 2: Matrix-bearer fallback. Every logged-in Matrix client
        // holds a Synapse-issued access token (`syt_...`). Validate via
        // `/_matrix/client/v3/account/whoami` and synthesize MM claims
        // from the returned MXID. This lets Production apps call MM
        // endpoints without a separate token-exchange step.
        let user_id = match validate_matrix_bearer(&token, &config.matrix_homeserver_url).await {
            Ok(u) => {
                auth_stage("matrix_bearer", "ok");
                u
            }
            Err(e) => {
                // A JWT that failed to validate also lands here, so a rejection is
                // attributed to the stage that actually got the last word.
                auth_stage("matrix_bearer", "rejected");
                return Err(e);
            }
        };
        let now: u64 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let claims = MMSessionClaims {
            sub: user_id.0.clone(),
            iss: "matrixmedia".to_string(),
            aud: "mm-api".to_string(),
            exp: now + 3600,
            iat: now,
            jti: format!("matrix-bearer-{now}"),
            room_id: None,
            role: None,
        };
        Ok(AuthUser { user_id, claims })
    }
}

/// Let handlers spell `auth: Option<AuthUser>`: a request that would fail
/// extraction (missing or invalid credential) yields `None` instead of a
/// 401, so one route can serve members and credential-in-body anonymous
/// callers (the fleet viewer proxy) with per-branch gates. This changes
/// nothing for handlers that keep spelling `auth: AuthUser`.
impl<S: Send + Sync> OptionalFromRequestParts<S> for AuthUser {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &S,
    ) -> Result<Option<Self>, Self::Rejection> {
        Ok(<Self as FromRequestParts<S>>::from_request_parts(parts, state)
            .await
            .ok())
    }
}

/// How long a successful whoami result is trusted.
///
/// The trade-off is revocation latency: a token invalidated on Synapse (logout,
/// admin action) keeps working here for at most this long. 60s bounds that tightly
/// while removing effectively all of the whoami traffic — the previous behaviour
/// made Synapse's whoami QPS scale 1:1 with MM's entire authenticated request rate.
const WHOAMI_CACHE_TTL_SECS: u64 = 60;

/// Cap on distinct cached tokens.
const WHOAMI_CACHE_CAPACITY: u64 = 10_000;

/// Process-wide cache of whoami results, keyed by a SHA-256 digest of the token
/// (`TokenCache` never stores the raw token).
///
/// This is a static rather than a field on `AppState` because the `AuthUser`
/// extractor is generic over `S` and deliberately ignores app state — threading
/// state into it would be a much larger refactor for no additional benefit, since
/// the cache is keyed purely by the token.
///
/// `TokenCache` was already in use on the OpenID/widget paths; this extends it to
/// the Matrix-bearer path, which is what every logged-in Production app actually hits.
static WHOAMI_CACHE: std::sync::OnceLock<mm_core::cache::TokenCache> = std::sync::OnceLock::new();

/// Record which auth stage settled a request. Both labels are fixed strings.
fn auth_stage(stage: &str, outcome: &str) {
    mm_core::metrics_global::AUTH_STAGE_TOTAL
        .with_label_values(&[stage, outcome])
        .inc();
}

fn whoami_cache() -> &'static mm_core::cache::TokenCache {
    WHOAMI_CACHE.get_or_init(|| {
        mm_core::cache::TokenCache::new(WHOAMI_CACHE_CAPACITY, WHOAMI_CACHE_TTL_SECS)
    })
}

/// Validate a Matrix-issued bearer token by calling the homeserver's
/// `/_matrix/client/v3/account/whoami` endpoint. Returns the MXID on
/// success; `InvalidToken` on any non-success response.
///
/// Results are cached for `WHOAMI_CACHE_TTL_SECS`. Only *successes* are cached —
/// a rejected token is re-checked every time, so a token that becomes valid is
/// picked up immediately and a bad one can never be cached into a false accept.
async fn validate_matrix_bearer(token: &str, homeserver_url: &str) -> Result<UserId, ApiError> {
    if homeserver_url.is_empty() {
        return Err(
            MMError::api(ErrorCode::InvalidToken, "matrix_homeserver_url not configured").into(),
        );
    }

    let hs = homeserver_url.to_string();

    // `TokenCache` reports no hit/miss itself, so infer it: the validate closure runs
    // ONLY on a miss. Reading the flag after the await is sound because the closure, if
    // it runs at all, is driven to completion inside `get_or_validate`.
    let missed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let missed_inner = missed.clone();

    let outcome = whoami_cache()
        .get_or_validate(token, move |tok| {
            missed_inner.store(true, std::sync::atomic::Ordering::Relaxed);
            async move { whoami_uncached(&tok, &hs).await.map(|u| u.0) }
        })
        .await;

    // Count the lookup BEFORE propagating a failure. Returning early here would skip the
    // counter on every rejected/errored token — so the hit ratio, which metrics_global
    // calls "the acceptance signal for the whoami cache", would read artificially high at
    // precisely the moment Synapse is rejecting or unreachable.
    let result = if missed.load(std::sync::atomic::Ordering::Relaxed) {
        "miss"
    } else {
        "hit"
    };
    mm_core::metrics_global::WHOAMI_CACHE_TOTAL
        .with_label_values(&[result])
        .inc();

    Ok(UserId(outcome?))
}

/// The actual network call. Separated so the cache wraps it cleanly.
async fn whoami_uncached(token: &str, homeserver_url: &str) -> Result<UserId, MMError> {
    let url = format!(
        "{}/_matrix/client/v3/account/whoami",
        homeserver_url.trim_end_matches('/')
    );
    // The shared client: one process-wide connection pool. This used to be
    // `reqwest::Client::new()` per request, so every authenticated call paid a
    // fresh TCP + TLS handshake and nothing was ever reused.
    let resp = mm_core::http::shared()
        .get(&url)
        .bearer_auth(token)
        // Tighter than the client-wide 30s default: auth sits in front of every request,
        // so a slow homeserver must fail fast rather than stall the whole API.
        .timeout(std::time::Duration::from_secs(5))
        .send_timed(mm_core::http::DEP_SYNAPSE)
        .await
        .map_err(|e| MMError::api(ErrorCode::InvalidToken, format!("whoami: {e}")))?;
    if !resp.status().is_success() {
        return Err(MMError::api(
            ErrorCode::InvalidToken,
            "matrix token rejected",
        ));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| MMError::api(ErrorCode::InvalidToken, format!("whoami parse: {e}")))?;
    let user_id = body
        .get("user_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| MMError::api(ErrorCode::InvalidToken, "whoami missing user_id"))?;
    Ok(UserId(user_id.to_string()))
}

// ---------------------------------------------------------------------------
// AdminAuth extractor
// ---------------------------------------------------------------------------

/// Role of an authenticated admin user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminRole {
    /// Full admin access -- can mutate state, view secrets, manage users.
    Admin,
    /// Read-only demo access -- can view stats and non-sensitive data.
    Demo,
}

/// Admin-authenticated request.
///
/// Authentication is attempted in two stages:
/// 1. Decode the bearer token as an MM JWT. If valid and carries a `role`
///    claim (`"admin"` or `"demo"`), accept with the corresponding role.
/// 2. Fall back to constant-time comparison with the legacy `admin_token`.
///    If it matches, the request is treated as full Admin.
/// 3. If both fail, refuse with `MM_FORBIDDEN`, which answers HTTP 401 (see
///    `status_for_code` in `error.rs`) — a missing or malformed header likewise.
#[derive(Debug, Clone)]
pub struct AdminAuth {
    /// The authenticated role.
    pub role: AdminRole,
    /// Matrix user ID from the JWT subject, if authenticated via JWT.
    pub user_id: Option<String>,
}

impl AdminAuth {
    /// The read-only demo role: sees structure, never values, and cannot act.
    pub fn is_demo(&self) -> bool {
        matches!(self.role, AdminRole::Demo)
    }

    /// Allow only the full admin role. The one place a handler that returns real data, or
    /// acts, says "not for demo"; call it first, before any feature or database guard, so
    /// the answer does not depend on what is configured. Fails closed: a role added later
    /// is refused here until it is named.
    pub fn require_admin(&self) -> Result<(), ApiError> {
        if matches!(self.role, AdminRole::Admin) {
            Ok(())
        } else {
            Err(MMError::api(ErrorCode::Forbidden, "admin access required").into())
        }
    }

    /// Recorded on every write: the Matrix ID for a JWT session, else the static token.
    pub fn actor(&self) -> String {
        self.user_id.clone().unwrap_or_else(|| "admin-token".to_string())
    }
}

impl<S: Send + Sync> FromRequestParts<S> for AdminAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let config = parts
            .extensions
            .get::<AuthConfig>()
            .ok_or_else(|| MMError::Internal("AuthConfig not configured".to_string()))?
            .clone();

        let token = extract_bearer_token(parts)?;

        // Stage 1: Try to decode as MM JWT with a role claim.
        if !config.jwt_signing_key.is_empty() {
            if let Ok(claims) = validate_session_token(&token, &config.jwt_signing_key) {
                if let Some(ref role_str) = claims.role {
                    let role = match role_str.as_str() {
                        "admin" => AdminRole::Admin,
                        "demo" => AdminRole::Demo,
                        _ => {
                            return Err(MMError::api(
                                ErrorCode::Forbidden,
                                format!("unknown admin role: {role_str}"),
                            )
                            .into());
                        }
                    };
                    return Ok(AdminAuth {
                        role,
                        user_id: Some(claims.sub),
                    });
                }
                // JWT is valid but has no role claim -- this is a client session
                // token, not an admin token. Fall through to legacy check.
            }
        }

        // Stage 2: Legacy static admin token (constant-time comparison).
        if config.admin_token.len() >= 32
            && constant_time_eq(token.as_bytes(), config.admin_token.as_bytes())
        {
            return Ok(AdminAuth {
                role: AdminRole::Admin,
                user_id: None,
            });
        }

        Err(MMError::api(ErrorCode::Forbidden, "invalid admin token").into())
    }
}

// ---------------------------------------------------------------------------
// AppserviceAuth extractor
// ---------------------------------------------------------------------------

/// Appservice-authenticated request.
///
/// Validates the `Authorization: Bearer <hs_token>` header using
/// constant-time comparison.
#[derive(Debug, Clone)]
pub struct AppserviceAuth;

impl<S: Send + Sync> FromRequestParts<S> for AppserviceAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let config = parts
            .extensions
            .get::<AuthConfig>()
            .ok_or_else(|| MMError::Internal("AuthConfig not configured".to_string()))?
            .clone();

        if config.hs_token.is_empty() {
            return Err(
                MMError::api(ErrorCode::Forbidden, "appservice auth is not configured").into(),
            );
        }

        let token = extract_bearer_token(parts)?;
        if !constant_time_eq(token.as_bytes(), config.hs_token.as_bytes()) {
            return Err(MMError::api(ErrorCode::Forbidden, "invalid appservice token").into());
        }

        Ok(AppserviceAuth)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Extract a bearer token from the `Authorization` header.
pub(crate) fn extract_bearer_token(parts: &Parts) -> Result<String, ApiError> {
    let header = parts
        .headers
        .get(AUTHORIZATION)
        .ok_or_else(|| MMError::api(ErrorCode::Forbidden, "missing Authorization header"))?
        .to_str()
        .map_err(|_| {
            MMError::api(
                ErrorCode::Forbidden,
                "invalid Authorization header encoding",
            )
        })?;

    let token = header
        .strip_prefix("Bearer ")
        .ok_or_else(|| {
            MMError::api(
                ErrorCode::Forbidden,
                "Authorization header must use Bearer scheme",
            )
        })?
        .to_string();

    if token.is_empty() {
        return Err(MMError::api(ErrorCode::Forbidden, "empty bearer token").into());
    }

    Ok(token)
}

/// Constant-time byte comparison to prevent timing attacks on token validation.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// CORS
// ---------------------------------------------------------------------------

/// Origins allowed while `server.cors_origins` is empty — development only.
const DEV_ORIGINS: [&str; 3] = [
    "http://localhost:3000",
    "http://localhost:5173",
    "http://localhost:8080",
];

/// Is `origin` allowed by `configured`? An empty list means the localhost dev defaults.
pub fn origin_allowed(configured: &[String], origin: &HeaderValue) -> bool {
    let Ok(origin) = origin.to_str() else { return false };
    if configured.is_empty() {
        DEV_ORIGINS.contains(&origin)
    } else {
        configured.iter().any(|o| o == origin)
    }
}

/// CORS whose allow-list is read from the live config on every request, so a dashboard
/// change to `server.cors_origins` applies without a restart.
fn build_cors(config: ConfigHandle) -> CorsLayer {
    let methods = vec![
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
        Method::OPTIONS,
    ];
    let headers = vec![
        AUTHORIZATION,
        CONTENT_TYPE,
        IDEMPOTENCY_KEY.clone(),
        X_REQUEST_ID.clone(),
        X_MM_CLIENT.clone(),
    ];
    // A Matrix app in a browser may run on any site, and Synapse answers them all. So do the calls
    // that are taken over from it; they go by the token alone.
    let allow = AllowOrigin::predicate(move |origin: &HeaderValue, req: &http::request::Parts| {
        crate::reports::is_matrix_report(req.uri.path())
            || origin_allowed(&config.load().server.cors_origins, origin)
    });

    // SECURITY(L4): `allow_credentials(true)` is required so browsers send
    // `Authorization: Bearer <token>` cross-origin. Safe because the allow-list is
    // always explicit (never `*`), which credentialed CORS requires.
    CorsLayer::new()
        .allow_origin(allow)
        .allow_methods(methods)
        .allow_headers(headers)
        .allow_credentials(true)
}

/// Record inbound request latency, labelled by matched route, method and status.
///
/// Requests that match no route are labelled `unmatched` rather than by their URI: 404
/// scanning traffic is attacker-controlled, and letting it name label values is an
/// unbounded-cardinality hole that can take the whole Prometheus instance down.
async fn track_request_duration(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| "unmatched".to_string());
    let method = req.method().as_str().to_owned();

    let started = std::time::Instant::now();
    let response = next.run(req).await;

    mm_core::metrics_global::HTTP_REQUEST_DURATION
        .with_label_values(&[&route, &method, response.status().as_str()])
        .observe(started.elapsed().as_secs_f64());

    response
}

/// Path prefixes of the API the apps call. Only these are counted by app
/// version: appservice transactions, webhooks, admin and internal routes are
/// not apps.
const CLIENT_API_PREFIXES: &[&str] = &["/_mm/client/", "/_mm/widget/", "/_mm/fleet/", "/mm/v1/"];

/// Whether a request path is one the apps call.
pub fn is_client_api_path(path: &str) -> bool {
    CLIENT_API_PREFIXES.iter().any(|p| path.starts_with(p))
}

/// Count client API requests by `X-MM-Client` app and version (ADR-0011
/// section 5.4). A request without the header counts as `unknown`: from the
/// app release that adds the header on, that is exactly the apps that have
/// not updated.
async fn count_client_version(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if req.method() != Method::OPTIONS && is_client_api_path(req.uri().path()) {
        let header = req.headers().get(&X_MM_CLIENT).and_then(|v| v.to_str().ok());
        mm_core::metrics_global::count_client_request(header);
    }
    next.run(req).await
}

/// Apply standard middleware to a router.
///
/// Includes:
/// - CORS, whose allow-list is read from `config` on every request (Live: a
///   dashboard change to `server.cors_origins` applies without a restart)
/// - Request tracing with the `x-request-id` as a span field
/// - Request ID propagation: if the incoming request lacks an
///   `x-request-id` header, a v4 UUID is generated; the header is
///   echoed back on the response for correlation across services.
/// - Auth config extension for extractors
pub fn apply_middleware(router: Router, config: ConfigHandle, auth_config: AuthConfig) -> Router {
    let trace_layer = TraceLayer::new_for_http().make_span_with(|request: &http::Request<_>| {
        let request_id = request
            .headers()
            .get(&X_REQUEST_ID)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        tracing::info_span!(
            "http_request",
            method = %request.method(),
            uri = %request.uri(),
            request_id = %request_id,
        )
    });

    router
        .layer(axum::Extension(auth_config))
        // Latency histogram. Added via `Router::layer`, so it sits *after* routing and
        // can therefore read `MatchedPath` — which is the whole point: the label must be
        // the route template (`/streams/{id}`), never the raw URI, or every stream id
        // ever seen becomes its own time series.
        .layer(axum::middleware::from_fn(track_request_duration))
        .layer(axum::middleware::from_fn(count_client_version))
        // M9: Limit request body size to 1 MB to prevent abuse
        .layer(DefaultBodyLimit::max(1_048_576))
        // Propagate must come before SetRequestId in the stack: tower
        // layers execute in reverse order, so `PropagateRequestIdLayer`
        // runs on the response path, and `SetRequestIdLayer` runs first
        // on the request path (ensures downstream layers see the id).
        .layer(PropagateRequestIdLayer::new(X_REQUEST_ID.clone()))
        .layer(trace_layer)
        .layer(SetRequestIdLayer::new(
            X_REQUEST_ID.clone(),
            MakeRequestUuid,
        ))
        .layer(build_cors(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_admin_admits_admin_and_refuses_demo_with_the_forbidden_error() {
        let admin = AdminAuth { role: AdminRole::Admin, user_id: None };
        assert!(admin.require_admin().is_ok());

        let demo = AdminAuth { role: AdminRole::Demo, user_id: Some("@op:example.org".into()) };
        let Err(ApiError(MMError::Api { code, message, .. })) = demo.require_admin() else {
            panic!("demo must be refused");
        };
        assert_eq!(code, ErrorCode::Forbidden);
        assert_eq!(message, "admin access required");
    }

    #[test]
    fn test_constant_time_eq_same() {
        assert!(constant_time_eq(b"hello", b"hello"));
    }

    #[test]
    fn test_constant_time_eq_different() {
        assert!(!constant_time_eq(b"hello", b"world"));
    }

    #[test]
    fn test_constant_time_eq_different_lengths() {
        assert!(!constant_time_eq(b"short", b"longer-string"));
    }

    fn auth() -> AuthConfig {
        AuthConfig {
            jwt_signing_key: String::new(),
            admin_token: String::new(),
            hs_token: String::new(),
            matrix_homeserver_url: String::new(),
        }
    }

    fn preflight(origin: &str) -> http::Request<axum::body::Body> {
        http::Request::builder()
            .method("OPTIONS")
            .uri("/ping")
            .header("origin", origin)
            .header("access-control-request-method", "PATCH")
            .body(axum::body::Body::empty())
            .unwrap()
    }

    fn allowed_origin(resp: &http::Response<axum::body::Body>) -> Option<String> {
        resp.headers()
            .get("access-control-allow-origin")
            .map(|v| v.to_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn cors_follows_the_live_config_without_a_restart() {
        use tower::ServiceExt;
        let mut c = mm_core::config::Config::default();
        c.server.cors_origins = vec!["https://a.example".into()];
        let handle = mm_core::config_handle::ConfigHandle::new(c.clone());
        let app = apply_middleware(
            Router::new().route("/ping", axum::routing::get(|| async { "ok" })),
            handle.clone(),
            auth(),
        );

        let r = app.clone().oneshot(preflight("https://a.example")).await.unwrap();
        assert_eq!(allowed_origin(&r).as_deref(), Some("https://a.example"));
        assert_eq!(
            r.headers()
                .get("access-control-allow-credentials")
                .and_then(|v| v.to_str().ok()),
            Some("true"),
            "browsers only send Authorization cross-origin when credentials are allowed"
        );
        let methods = r
            .headers()
            .get("access-control-allow-methods")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            methods.contains("PATCH"),
            "settings dashboard PATCH endpoints need PATCH in the allow-list: {methods}"
        );
        let r = app.clone().oneshot(preflight("https://b.example")).await.unwrap();
        assert_eq!(allowed_origin(&r), None);

        c.server.cors_origins = vec!["https://b.example".into()];
        handle.store(c);
        let r = app.clone().oneshot(preflight("https://b.example")).await.unwrap();
        assert_eq!(allowed_origin(&r).as_deref(), Some("https://b.example"));
        let r = app.oneshot(preflight("https://a.example")).await.unwrap();
        assert_eq!(allowed_origin(&r), None);
    }

    #[test]
    fn empty_origin_list_means_localhost_dev_defaults() {
        let ok = HeaderValue::from_static("http://localhost:5173");
        let other = HeaderValue::from_static("https://evil.example");
        assert!(origin_allowed(&[], &ok));
        assert!(!origin_allowed(&[], &other));
        assert!(!origin_allowed(&["https://a.example".into()], &ok));
    }

    #[test]
    fn origin_allowed_is_an_exact_match_not_a_prefix_scheme_or_port() {
        let configured = vec!["https://a.example".to_string()];
        let must_reject = [
            "https://a.example/",     // trailing slash
            "http://a.example",       // other scheme
            "https://a.example:8443", // other port
            "https://sub.a.example",  // subdomain
        ];
        for origin in must_reject {
            assert!(
                !origin_allowed(&configured, &HeaderValue::from_str(origin).unwrap()),
                "must reject non-exact origin: {origin}"
            );
        }
        assert!(origin_allowed(
            &configured,
            &HeaderValue::from_static("https://a.example")
        ));
    }
}
