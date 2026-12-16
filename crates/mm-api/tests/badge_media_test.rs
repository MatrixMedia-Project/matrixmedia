//! Tier badge images: a creator uploads one (multipart field `file`), mm-core stores it by
//! content hash through `MediaStorage` and serves it without auth under the client prefix.
//! Skipped without `MM_DATABASE_URL` like the other DB tests.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::{Extension, Router};
use mm_api::badge_image::{BadgeImageKind, badge_object_name};
use mm_api::badge_media::{self, BadgeMedia};
use mm_api::middleware::AuthConfig;
use mm_api::monetization::NOT_YOUR_TIER;
use mm_api::rate_limit::SignupRateLimiter;
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_core::media::LocalStorage;
use mm_core::permissions::TierPermissions;
use mm_db::test_support::require_or_try_pool;
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;

const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";

/// Held while migrating: tests in this binary run in parallel, and concurrent runs of the
/// raw-SQL migrations can deadlock.
fn lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

struct Fx {
    pool: PgPool,
    dir: tempfile::TempDir,
    app: Router,
}

impl Fx {
    fn media(&self) -> PathBuf {
        self.dir.path().join("media")
    }

    fn badges(&self) -> PathBuf {
        self.media().join("badges")
    }
}

async fn fx() -> Option<Fx> {
    fx_with(|_| {}, badge_media::UPLOADS_PER_CREATOR_PER_HOUR).await
}

async fn fx_with(cfg: impl FnOnce(&mut Config), per_hour: u32) -> Option<Fx> {
    // Before any request: see `logs`.
    logs();
    let pool = require_or_try_pool().await?;
    {
        let _g = lock().lock().await;
        mm_db::run_pg_migrations(&pool).await.expect("migrations");
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.monetization.enabled = true;
    config.monetization.subscriptions_enabled = true;
    config.server.public_url = Some("https://mm.example".into());
    cfg(&mut config);
    let media = BadgeMedia {
        pool: pool.clone(),
        storage: Arc::new(LocalStorage::new(dir.path().join("media"))),
        config: ConfigHandle::new(config),
        limiter: Arc::new(SignupRateLimiter::new(per_hour)),
    };
    // The same prefix lib.rs nests these routes under.
    let app = Router::new()
        .nest("/_mm/client/v1", badge_media::routes(media))
        .layer(Extension(AuthConfig {
            jwt_signing_key: JWT_KEY.into(),
            admin_token: String::new(),
            hs_token: String::new(),
            matrix_homeserver_url: String::new(),
        }));
    Some(Fx { pool, dir, app })
}

/// A fresh user id, so tests sharing the database never see each other's rows.
fn user(tag: &str) -> String {
    format!("@bm_{tag}_{}:test", Uuid::new_v4().simple())
}

fn token(user: &str) -> String {
    mm_core::auth::issue_session_token(user, JWT_KEY).unwrap().0
}

/// A paid tier owned by `creator` (`None`: a platform default). Each gets its own room:
/// tiers are unique per (creator, room, level), and the seeded platform defaults already
/// hold level 1 with no room.
async fn tier(pool: &PgPool, creator: Option<&str>) -> Uuid {
    let room = format!("!bm_{}:test", Uuid::new_v4().simple());
    sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, is_active)
         VALUES ($1, $2, 1, 'Supporter', 500, 'usd', '[]'::jsonb, $3, true)
         RETURNING id",
    )
    .bind(creator)
    .bind(room)
    .bind(serde_json::to_value(TierPermissions::full_size_user_default()).unwrap())
    .fetch_one(pool)
    .await
    .expect("create tier")
}

async fn badge_url(pool: &PgPool, tier: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT badge_url FROM mm_subscription_tiers WHERE id = $1")
        .bind(tier)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A PNG whose IHDR declares `w`x`h`, padded with zeros to `len` bytes.
fn png_sized(w: u32, h: u32, len: usize) -> Vec<u8> {
    let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    v.extend_from_slice(&[0, 0, 0, 13]);
    v.extend_from_slice(b"IHDR");
    v.extend_from_slice(&w.to_be_bytes());
    v.extend_from_slice(&h.to_be_bytes());
    v.resize(len.max(v.len()), 0);
    v
}

fn png(len: usize) -> Vec<u8> {
    png_sized(64, 64, len)
}

fn multipart(field: &str, file: &[u8]) -> (String, Vec<u8>) {
    let b = "mmboundary7";
    let mut body = format!(
        "--{b}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"badge.png\"\r\nContent-Type: image/png\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(file);
    body.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={b}"), body)
}

fn request(
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<(String, Vec<u8>)>,
) -> Request<Body> {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = bearer {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let body = match body {
        Some((ct, b)) => {
            req = req.header("content-type", ct);
            Body::from(b)
        }
        None => Body::empty(),
    };
    req.body(body).unwrap()
}

async fn call(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Bytes) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    (parts.status, parts.headers, bytes)
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<(String, Vec<u8>)>,
) -> (StatusCode, HeaderMap, Bytes) {
    call(app, request(method, uri, bearer, body)).await
}

fn json(body: &Bytes) -> Value {
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

/// `(error, message)` of an error body.
fn err(v: &Value) -> (&str, &str) {
    (
        v["error"].as_str().unwrap_or(""),
        v["message"].as_str().unwrap_or(""),
    )
}

fn upload_uri(tier: Uuid) -> String {
    format!("/_mm/client/v1/creator/tiers/{tier}/badge")
}

async fn upload_body(
    f: &Fx,
    tier: Uuid,
    user: &str,
    body: (String, Vec<u8>),
) -> (StatusCode, Value) {
    let (st, _, b) = send(
        &f.app,
        "POST",
        &upload_uri(tier),
        Some(&token(user)),
        Some(body),
    )
    .await;
    (st, json(&b))
}

async fn upload(f: &Fx, tier: Uuid, user: &str, file: &[u8]) -> (StatusCode, Value) {
    upload_body(f, tier, user, multipart("file", file)).await
}

#[tokio::test]
async fn a_creator_uploads_a_png_and_mm_core_serves_it() {
    let Some(f) = fx().await else { return };
    let me = user("up");
    let t = tier(&f.pool, Some(&me)).await;
    let bytes = png(64);

    let (st, v) = upload(&f, t, &me, &bytes).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let name = badge_object_name(&bytes, BadgeImageKind::Png);
    let url = format!("https://mm.example/_mm/client/v1/media/badges/{name}");
    assert_eq!(v["badge_url"].as_str(), Some(url.as_str()));
    assert_eq!(badge_url(&f.pool, t).await.as_deref(), Some(url.as_str()));
    assert!(f.badges().join(&name).is_file());

    // No auth: the apps load it like any image.
    let (st, h, body) = send(
        &f.app,
        "GET",
        &format!("/_mm/client/v1/media/badges/{name}"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h[header::CONTENT_TYPE], "image/png");
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(
        h[header::CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );
    assert_eq!(&body[..], &bytes[..]);
}

#[tokio::test]
async fn the_same_image_twice_is_stored_once() {
    use std::os::unix::fs::MetadataExt;

    let Some(f) = fx().await else { return };
    let me = user("twice");
    let (a, b) = (
        tier(&f.pool, Some(&me)).await,
        tier(&f.pool, Some(&me)).await,
    );
    let bytes = png(100);

    let (st, first) = upload(&f, a, &me, &bytes).await;
    assert_eq!(st, StatusCode::OK, "{first}");
    let stored = f
        .badges()
        .join(badge_object_name(&bytes, BadgeImageKind::Png));
    let inode = std::fs::metadata(&stored).unwrap().ino();
    let (st, second) = upload(&f, b, &me, &bytes).await;
    assert_eq!(st, StatusCode::OK, "{second}");

    assert_eq!(first["badge_url"], second["badge_url"]);
    assert_eq!(std::fs::read_dir(f.badges()).unwrap().count(), 1);
    // Not rewritten: clients cache the object as immutable.
    assert_eq!(std::fs::metadata(&stored).unwrap().ino(), inode);
}

/// A log writer that keeps everything written to it.
#[derive(Clone)]
struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Everything this test binary logs. The subscriber is process-wide and `fx_with` installs
/// it before any request: a subscriber scoped to one test misses events whose callsite a
/// parallel test reached first.
fn logs() -> Arc<std::sync::Mutex<Vec<u8>>> {
    static LOGS: OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Capture(buf.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("one global subscriber");
        buf
    })
    .clone()
}

#[tokio::test]
async fn every_upload_logs_who_stored_which_object() {
    let Some(f) = fx().await else { return };
    let me = user("log");
    let (a, b) = (
        tier(&f.pool, Some(&me)).await,
        tier(&f.pool, Some(&me)).await,
    );
    let bytes = png(77);
    // The second upload finds the object already stored; it is logged all the same.
    for t in [a, b] {
        let (st, v) = upload(&f, t, &me, &bytes).await;
        assert_eq!(st, StatusCode::OK, "{v}");
    }

    let log = String::from_utf8(logs().lock().unwrap().clone()).unwrap();
    let who = format!("user={me} ");
    let lines: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("badge image stored") && l.contains(&who))
        .collect();
    assert_eq!(lines.len(), 2, "{log}");
    let name = badge_object_name(&bytes, BadgeImageKind::Png);
    for (line, t) in lines.iter().zip([a, b]) {
        for field in [
            format!("user={me}"),
            format!("tier_id={t}"),
            format!("object={name}"),
            "bytes=77".to_owned(),
        ] {
            assert!(line.contains(&field), "{field} missing from {line}");
        }
        // A JWT starts `eyJ` (base64 of `{"`).
        assert!(!line.contains("eyJ"), "a token in {line}");
    }
}

#[tokio::test]
async fn only_the_tier_owner_may_upload() {
    let Some(f) = fx().await else { return };
    let me = user("me");
    let theirs = tier(&f.pool, Some(&user("other"))).await;
    let platform = tier(&f.pool, None).await;

    // The same answer tier update gives.
    for t in [theirs, platform] {
        let (st, v) = upload(&f, t, &me, &png(64)).await;
        assert_eq!(
            (st, err(&v)),
            (StatusCode::UNAUTHORIZED, ("MM_FORBIDDEN", NOT_YOUR_TIER)),
            "{t}"
        );
    }
    let (st, v) = upload(&f, Uuid::new_v4(), &me, &png(64)).await;
    assert_eq!(
        (st, err(&v)),
        (StatusCode::NOT_FOUND, ("MM_NOT_FOUND", "Tier not found"))
    );
    let (st, _, _) = send(
        &f.app,
        "POST",
        &upload_uri(theirs),
        None,
        Some(multipart("file", &png(64))),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    assert!(!f.badges().exists());
    assert_eq!(badge_url(&f.pool, theirs).await, None);
    assert_eq!(badge_url(&f.pool, platform).await, None);
}

#[tokio::test]
async fn non_images_and_oversize_files_are_400() {
    let Some(f) = fx().await else { return };
    let me = user("bad");
    let t = tier(&f.pool, Some(&me)).await;
    let unsupported = "The badge image must be a PNG, JPEG, WebP or GIF file.";
    let too_large = "The badge image is larger than 256 KiB.";

    let cases: [(&str, Vec<u8>, &str); 5] = [
        (
            "svg",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec(),
            unsupported,
        ),
        ("one byte over", png(262_145), too_large),
        ("past the body limit", png(400 * 1024), too_large),
        ("empty", Vec::new(), "The badge image is empty."),
        (
            "513 pixels wide",
            png_sized(513, 513, 64),
            "Badge images can be at most 512\u{d7}512 pixels.",
        ),
    ];
    for (what, file, message) in cases {
        let (st, v) = upload(&f, t, &me, &file).await;
        assert_eq!(
            (st, err(&v)),
            (StatusCode::BAD_REQUEST, ("MM_INVALID_REQUEST", message)),
            "{what}"
        );
    }
    assert_eq!(badge_url(&f.pool, t).await, None);
    assert!(!f.badges().exists());
}

#[tokio::test]
async fn a_body_without_a_file_field_is_400() {
    let Some(f) = fx().await else { return };
    let me = user("field");
    let t = tier(&f.pool, Some(&me)).await;
    let message = "Send the image as multipart/form-data in a field named file.";

    for body in [
        multipart("image", &png(64)),
        ("application/json".to_string(), b"{}".to_vec()),
    ] {
        let (st, v) = upload_body(&f, t, &me, body).await;
        assert_eq!(
            (st, err(&v)),
            (StatusCode::BAD_REQUEST, ("MM_INVALID_REQUEST", message))
        );
    }
    assert_eq!(badge_url(&f.pool, t).await, None);
}

/// What an upload to a tier that does not exist answers under `cfg`: the gates run
/// before the tier lookup, so a refusal here is the gate's.
async fn gated(cfg: impl FnOnce(&mut Config)) -> Option<(StatusCode, Value)> {
    let f = fx_with(cfg, badge_media::UPLOADS_PER_CREATOR_PER_HOUR).await?;
    Some(upload(&f, Uuid::new_v4(), &user("gate"), &png(64)).await)
}

#[tokio::test]
async fn uploads_need_https_public_url_and_subscriptions() {
    let https_only = "Badge image uploads need server.public_url to be an https URL";
    let no_https = (
        StatusCode::NOT_IMPLEMENTED,
        ("MM_FEATURE_DISABLED", https_only),
    );

    // Anything but a plain https origin (and path) would end up in every stored badge URL.
    for public_url in [
        None,
        Some("http://mm.example"),
        Some("https://"),
        Some("https://:8443"),
        Some("https://user@"),
        Some("https://@"),
        Some("https://user@mm.example"),
        Some("https://:secret@mm.example"),
        Some("https://mm.example?q"),
        Some("https://mm.example#top"),
    ] {
        let Some((st, v)) = gated(|c| c.server.public_url = public_url.map(Into::into)).await
        else {
            return;
        };
        assert_eq!((st, err(&v)), no_https, "{public_url:?}");
    }
    let (st, v) = gated(|c| c.monetization.subscriptions_enabled = false)
        .await
        .unwrap();
    assert_eq!(
        (st, err(&v).0),
        (StatusCode::NOT_IMPLEMENTED, "MM_SUBSCRIPTIONS_DISABLED")
    );
}

#[tokio::test]
async fn uploads_are_rate_limited_per_creator() {
    let Some(f) = fx_with(|_| {}, 2).await else {
        return;
    };
    let me = user("rate");
    let t = tier(&f.pool, Some(&me)).await;

    // A body declared past the limit is refused before the limiter, so it spends no quota.
    let body = multipart("file", &png(400 * 1024));
    let len = body.1.len();
    let mut req = request("POST", &upload_uri(t), Some(&token(&me)), Some(body));
    req.headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    let (st, _, b) = call(&f.app, req).await;
    assert_eq!(
        (st, err(&json(&b))),
        (
            StatusCode::BAD_REQUEST,
            (
                "MM_INVALID_REQUEST",
                "The badge image is larger than 256 KiB."
            )
        )
    );

    for _ in 0..2 {
        let (st, v) = upload(&f, t, &me, &png(64)).await;
        assert_eq!(st, StatusCode::OK, "{v}");
    }
    let (st, v) = upload(&f, t, &me, &png(64)).await;
    assert_eq!(
        (st, err(&v).0),
        (StatusCode::TOO_MANY_REQUESTS, "MM_RATE_LIMITED")
    );

    let someone = user("rate2");
    let theirs = tier(&f.pool, Some(&someone)).await;
    let (st, v) = upload(&f, theirs, &someone, &png(64)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn bad_names_and_missing_files_are_404() {
    let Some(f) = fx().await else { return };
    // `media/` exists, `media/badges/` does not.
    std::fs::create_dir_all(f.media()).unwrap();
    std::fs::write(f.media().join("secret.png"), png(64)).unwrap();

    let a = "a".repeat(64);
    for name in [
        "..%2Fsecret.png".to_string(),
        format!("{}.png", "A".repeat(64)),
        format!("{}.png", "a".repeat(63)),
        format!("{a}.svg"),
        format!("{a}.jpeg"),
        // Well formed, never stored.
        format!("{a}.png"),
    ] {
        let (st, _, b) = send(
            &f.app,
            "GET",
            &format!("/_mm/client/v1/media/badges/{name}"),
            None,
            None,
        )
        .await;
        assert_eq!(
            (st, err(&json(&b)).0),
            (StatusCode::NOT_FOUND, "MM_NOT_FOUND"),
            "{name}"
        );
    }
}
