//! HTTP contract of the streamer account admin API (`/_mm/admin/v1/streamer-accounts…`)
//! against a real Postgres and the real router: deposits and adjustments are idempotent,
//! attributed and audited; the flag and the allowance are set and cleared; the list shows
//! the position the credit rules use; the demo role sees no account.
//!
//! Every DB test holds one file-wide lock from before the migrations and table wipes until it
//! ends: the tests share the same tables and cargo runs them on parallel threads.

use std::sync::OnceLock;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use mm_api::admin_accounts;
use mm_api::middleware::AuthConfig;
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_db::test_support::require_or_try_pool as try_pool;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::{Mutex, MutexGuard};
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN_TOKEN: &str = "admin-token-0123456789abcdef0123456789abcdef";
const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";
const BASE: &str = "/_mm/admin/v1/streamer-accounts";
const ALICE: &str = "@alice:example.org";
const BOB: &str = "@bob:example.org";

fn config() -> Config {
    let mut cfg = Config::default();
    cfg.fleet.wallet_currency = "eur".into();
    cfg.fleet.credit_minus_allowance_minor = 0;
    cfg
}

fn app(pool: PgPool) -> axum::Router {
    app_with(pool, config())
}

fn app_with(pool: PgPool, cfg: Config) -> axum::Router {
    let auth = AuthConfig {
        jwt_signing_key: JWT_KEY.into(),
        admin_token: ADMIN_TOKEN.into(),
        hs_token: String::new(),
        matrix_homeserver_url: "https://hs.example".into(),
    };
    axum::Router::new()
        .nest(
            "/_mm/admin/v1",
            admin_accounts::routes(pool, ConfigHandle::new(cfg), None),
        )
        .layer(axum::Extension(auth))
}

fn demo_token() -> String {
    mm_core::auth::issue_admin_session_token("@demo:example.org", "demo", JWT_KEY).unwrap()
}

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"));
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, v)
}

fn lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

/// Charging recorded as on, the way the meter's `sync_charging` leaves the single
/// `mm_billing_state` row once billing is switched on, so usage not yet charged is owed.
async fn charging_recorded(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO mm_billing_state (id, charging_since, stopped_at) VALUES (true, now(), NULL)
         ON CONFLICT (id) DO UPDATE SET charging_since = EXCLUDED.charging_since,
                                        stopped_at = EXCLUDED.stopped_at",
    )
    .execute(pool)
    .await
    .expect("charging recorded");
}

/// Wipes the money tables (through the ledger's maintenance door) and the audit log,
/// prices one unit so a quote can succeed (`egress_gb` at 300 per GB, in euros), and
/// records charging as on, so usage not yet charged is owed.
async fn fresh() -> Option<(PgPool, MutexGuard<'static, ()>)> {
    let guard = lock().lock().await;
    let pool = try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.unwrap();
    drop_failing_audit(&pool).await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL mm.ledger_maintenance = 'on'")
        .execute(&mut *tx)
        .await
        .unwrap();
    for t in [
        "mm_usage_events",
        "mm_wallet_transactions",
        "mm_rate_card",
        "mm_broadcaster_wallet",
        "mm_fleet_ops_audit",
    ] {
        sqlx::query(&format!("DELETE FROM {t}"))
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("wipe {t}: {e}"));
    }
    tx.commit().await.unwrap();
    sqlx::query(
        "INSERT INTO mm_rate_card (version, currency, unit, price_minor) VALUES (1, 'eur', 'egress_gb', 300)",
    )
    .execute(&pool)
    .await
    .unwrap();
    charging_recorded(&pool).await;
    Some((pool, guard))
}

async fn audit_rows(pool: &PgPool, action: &str) -> Vec<(String, String)> {
    sqlx::query_as("SELECT target, actor FROM mm_fleet_ops_audit WHERE action = $1 ORDER BY id")
        .bind(action)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn all_audit_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_fleet_ops_audit")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(kind, amount_minor, actor)` of every ledger row for `user`, oldest first.
async fn ledger(pool: &PgPool, user: &str) -> Vec<(String, i64, Option<String>)> {
    sqlx::query_as(
        "SELECT kind, amount_minor, actor FROM mm_wallet_transactions WHERE user_id = $1 ORDER BY id",
    )
    .bind(user)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Makes every audit insert whose action is in `actions` fail, inside whatever
/// transaction it runs in, until [`drop_failing_audit`].
async fn fail_audit_for(pool: &PgPool, actions: &[&str]) {
    drop_failing_audit(pool).await;
    sqlx::query(
        "CREATE FUNCTION mm_test_fail_account_audit() RETURNS trigger AS $$
         BEGIN RAISE EXCEPTION 'test: the audit insert fails'; END $$ LANGUAGE plpgsql",
    )
    .execute(pool)
    .await
    .unwrap();
    let list = actions
        .iter()
        .map(|a| format!("'{a}'"))
        .collect::<Vec<_>>()
        .join(", ");
    sqlx::query(&format!(
        "CREATE TRIGGER mm_test_fail_account_audit BEFORE INSERT ON mm_fleet_ops_audit
         FOR EACH ROW WHEN (NEW.action IN ({list}))
         EXECUTE FUNCTION mm_test_fail_account_audit()"
    ))
    .execute(pool)
    .await
    .unwrap();
}

async fn drop_failing_audit(pool: &PgPool) {
    sqlx::query("DROP TRIGGER IF EXISTS mm_test_fail_account_audit ON mm_fleet_ops_audit")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DROP FUNCTION IF EXISTS mm_test_fail_account_audit()")
        .execute(pool)
        .await
        .unwrap();
}

/// `(keep_active, minus_allowance_minor)` of `user`'s wallet row.
async fn controls(pool: &PgPool, user: &str) -> (bool, Option<i64>) {
    sqlx::query_as(
        "SELECT keep_active, minus_allowance_minor FROM mm_broadcaster_wallet WHERE user_id = $1",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The detail of every audit row with `action`, oldest first.
async fn audit_details(pool: &PgPool, action: &str) -> Vec<Value> {
    sqlx::query_scalar("SELECT detail FROM mm_fleet_ops_audit WHERE action = $1 ORDER BY id")
        .bind(action)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn has_wallet(pool: &PgPool, user: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_broadcaster_wallet WHERE user_id = $1)")
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn entry(kind: &str, amount: i64, note: &str, request_id: Uuid) -> Value {
    json!({"kind": kind, "amount_minor": amount, "note": note, "request_id": request_id})
}

async fn post_entry(app: &axum::Router, user: &str, body: Value) -> (StatusCode, Value) {
    call(
        app,
        "POST",
        &format!("{BASE}/{user}/entries"),
        ADMIN_TOKEN,
        Some(body),
    )
    .await
}

/// Metered usage not yet charged.
async fn unrated_usage(pool: &PgPool, user: &str, unit: &str, milli: i64) {
    sqlx::query(
        "INSERT INTO mm_usage_events (user_id, broadcast_id, unit, quantity_milli, idempotency_key, occurred_at)
         VALUES ($1, 'b-accounts', $2, $3, $4, now() - interval '5 minutes')",
    )
    .bind(user)
    .bind(unit)
    .bind(milli)
    .bind(format!("accounts-{user}-{unit}"))
    .execute(pool)
    .await
    .unwrap();
}

// ---- entries ------------------------------------------------------------------------------

#[tokio::test]
async fn a_deposit_credits_the_account_and_writes_one_audit_row() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!(
            "MM_DATABASE_URL not set — skipping a_deposit_credits_the_account_and_writes_one_audit_row"
        );
        return;
    };
    let app = app(pool.clone());
    let request_id = Uuid::new_v4();
    let (status, v) = post_entry(
        &app,
        ALICE,
        entry("deposit", 1250, "bank transfer", request_id),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["user_id"], ALICE);
    assert_eq!(v["currency"], "eur");
    assert_eq!(v["balance_minor"], 1250);
    assert_eq!(v["ledger_minor"], 1250);

    assert_eq!(
        ledger(&pool, ALICE).await,
        vec![("deposit".to_string(), 1250, Some("admin-token".to_string()))]
    );
    let rows = audit_rows(&pool, "account.deposit").await;
    assert_eq!(rows, vec![(ALICE.to_string(), "admin-token".to_string())]);
    let detail: Value = sqlx::query_scalar(
        "SELECT detail FROM mm_fleet_ops_audit WHERE action = 'account.deposit'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        detail,
        json!({"amount_minor": 1250, "note": "bank transfer", "request_id": request_id})
    );
    assert_eq!(all_audit_rows(&pool).await, 1, "no other audit row");
}

#[tokio::test]
async fn the_same_request_twice_is_one_deposit() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping the_same_request_twice_is_one_deposit");
        return;
    };
    let app = app(pool.clone());
    let body = entry("deposit", 1250, "bank transfer", Uuid::new_v4());
    let (status, v) = post_entry(&app, ALICE, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    let (status, v) = post_entry(&app, ALICE, body).await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["balance_minor"], 1250);
    assert_eq!(ledger(&pool, ALICE).await.len(), 1, "one ledger row");
    assert_eq!(
        audit_rows(&pool, "account.deposit").await.len(),
        1,
        "one audit row"
    );
}

#[tokio::test]
async fn a_retry_repairs_a_missing_audit_row() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping a_retry_repairs_a_missing_audit_row");
        return;
    };
    let app = app(pool.clone());
    let request_id = Uuid::new_v4();
    let body = entry("deposit", 1250, "bank transfer", request_id);
    let (status, v) = post_entry(&app, ALICE, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    // As if the audit insert had failed after the money was recorded.
    sqlx::query("DELETE FROM mm_fleet_ops_audit WHERE action = 'account.deposit'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(audit_rows(&pool, "account.deposit").await.is_empty());

    let (status, v) = post_entry(&app, ALICE, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["balance_minor"], 1250);
    assert_eq!(ledger(&pool, ALICE).await.len(), 1, "still one ledger row");
    assert_eq!(
        audit_rows(&pool, "account.deposit").await,
        vec![(ALICE.to_string(), "admin-token".to_string())],
        "the retry wrote the missing audit row"
    );
    let detail: Value = sqlx::query_scalar(
        "SELECT detail FROM mm_fleet_ops_audit WHERE action = 'account.deposit'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        detail,
        json!({"amount_minor": 1250, "note": "bank transfer", "request_id": request_id})
    );

    let (status, _) = post_entry(&app, ALICE, body).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        audit_rows(&pool, "account.deposit").await.len(),
        1,
        "a third send writes nothing"
    );
    assert_eq!(all_audit_rows(&pool).await, 1);
}

#[tokio::test]
async fn a_deposit_without_a_note_is_refused() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping a_deposit_without_a_note_is_refused");
        return;
    };
    let app = app(pool.clone());
    for note in ["", "  ab  ", &"x".repeat(501)] {
        let (status, v) =
            post_entry(&app, ALICE, entry("deposit", 1250, note, Uuid::new_v4())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "note {note:?}: {v}");
        assert_eq!(v["error"], "MM_INVALID_REQUEST");
        assert!(
            v["message"]
                .as_str()
                .unwrap()
                .contains("a note saying why is required"),
            "{v}"
        );
    }
    assert!(
        !has_wallet(&pool, ALICE).await,
        "a refused entry opens no account"
    );
    assert_eq!(all_audit_rows(&pool).await, 0);
}

#[tokio::test]
async fn a_note_with_control_characters_is_refused() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping a_note_with_control_characters_is_refused");
        return;
    };
    let app = app(pool.clone());
    for note in [
        "bank\u{0000}transfer",
        "bank\u{001b}[2Jtransfer",
        "bank\rtransfer",
    ] {
        let (status, v) =
            post_entry(&app, ALICE, entry("deposit", 1250, note, Uuid::new_v4())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "note {note:?}: {v}");
        assert_eq!(
            v["message"],
            "the note contains characters that cannot be stored"
        );
    }
    assert!(
        !has_wallet(&pool, ALICE).await,
        "nothing reached the database"
    );

    // Newlines and tabs are fine.
    let (status, v) = post_entry(
        &app,
        ALICE,
        entry("deposit", 1250, "bank transfer\n\tref 42", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
}

#[tokio::test]
async fn an_applied_entry_is_answered_201_even_when_its_view_cannot_be_priced() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!(
            "MM_DATABASE_URL not set — skipping an_applied_entry_is_answered_201_even_when_its_view_cannot_be_priced"
        );
        return;
    };
    let app = app(pool.clone());
    // Metered GPU minutes and no GPU price on the card: the quote fails after the entry.
    unrated_usage(&pool, ALICE, "gpu_minute", 2000).await;
    let (status, v) = post_entry(
        &app,
        ALICE,
        entry("deposit", 800, "bank transfer", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["standing"], "unknown");
    assert_eq!(v["balance_minor"], 800, "the ledger figure");
    assert_eq!(v["ledger_minor"], 800);
    assert_eq!(v["unbilled_minor"], 0);
    assert_eq!(ledger(&pool, ALICE).await.len(), 1);
}

#[tokio::test]
async fn an_adjustment_below_zero_is_refused() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping an_adjustment_below_zero_is_refused");
        return;
    };
    let app = app(pool.clone());
    let (status, _) = post_entry(
        &app,
        ALICE,
        entry("deposit", 100, "opening balance", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, v) = post_entry(
        &app,
        ALICE,
        entry("adjustment", -150, "correction", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "MM_INSUFFICIENT_BALANCE");
    assert_eq!(
        v["message"],
        "the adjustment would take the ledger below zero"
    );

    let (status, v) = call(&app, "GET", &format!("{BASE}/{ALICE}"), ADMIN_TOKEN, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["account"]["balance_minor"], 100);
    assert_eq!(ledger(&pool, ALICE).await.len(), 1);
    assert!(audit_rows(&pool, "account.adjustment").await.is_empty());

    // A downward adjustment within the balance goes through.
    let (status, v) = post_entry(
        &app,
        ALICE,
        entry("adjustment", -40, "correction", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["balance_minor"], 60);
    assert_eq!(audit_rows(&pool, "account.adjustment").await.len(), 1);
}

#[tokio::test]
async fn a_negative_first_entry_creates_no_account() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping a_negative_first_entry_creates_no_account");
        return;
    };
    let app = app(pool.clone());
    let (status, v) = post_entry(
        &app,
        BOB,
        entry("adjustment", -10, "correction", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["error"], "MM_NOT_FOUND");
    assert_eq!(
        v["message"],
        "no account for this user; a first entry must be a deposit or a positive adjustment"
    );
    assert!(
        !has_wallet(&pool, BOB).await,
        "no account row was left behind"
    );
    assert!(ledger(&pool, BOB).await.is_empty());
    assert_eq!(all_audit_rows(&pool).await, 0);

    // A positive adjustment may open the account.
    let (status, v) = post_entry(
        &app,
        BOB,
        entry("adjustment", 25, "goodwill credit", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["balance_minor"], 25);
}

#[tokio::test]
async fn a_reused_request_id_for_a_different_entry_is_refused() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!(
            "MM_DATABASE_URL not set — skipping a_reused_request_id_for_a_different_entry_is_refused"
        );
        return;
    };
    let app = app(pool.clone());
    let request_id = Uuid::new_v4();
    let (status, _) = post_entry(
        &app,
        ALICE,
        entry("deposit", 1250, "bank transfer", request_id),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Same id, a different amount; a different kind; a different user.
    for (user, body) in [
        (ALICE, entry("deposit", 1300, "bank transfer", request_id)),
        (
            ALICE,
            entry("adjustment", 1250, "bank transfer", request_id),
        ),
        (BOB, entry("deposit", 1250, "bank transfer", request_id)),
    ] {
        let (status, v) = post_entry(&app, user, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{user}: {v}");
        assert_eq!(v["error"], "MM_REQUEST_ID_REUSED");
        assert_eq!(
            v["message"],
            "this request id was already used for a different entry"
        );
    }
    assert_eq!(ledger(&pool, ALICE).await.len(), 1, "one ledger row");
    let (_, v) = call(&app, "GET", &format!("{BASE}/{ALICE}"), ADMIN_TOKEN, None).await;
    assert_eq!(
        v["account"]["balance_minor"], 1250,
        "the balance is unchanged"
    );
    assert!(
        !has_wallet(&pool, BOB).await,
        "the refused entry opened no account for bob"
    );
    assert_eq!(
        all_audit_rows(&pool).await,
        1,
        "only the first entry was audited"
    );
}

#[tokio::test]
async fn an_amount_out_of_range_is_refused_before_the_database() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!(
            "MM_DATABASE_URL not set — skipping an_amount_out_of_range_is_refused_before_the_database"
        );
        return;
    };
    let app = app(pool.clone());
    for (kind, amount, rule) in [
        ("deposit", 0, "a deposit must be above 0"),
        ("deposit", -5, "a deposit must be above 0"),
        ("adjustment", 0, "an adjustment must not be 0"),
        ("deposit", 100_000_001, "at most 100000000"),
        ("adjustment", -100_000_001, "at most 100000000"),
    ] {
        let (status, v) = post_entry(
            &app,
            ALICE,
            entry(kind, amount, "a valid note", Uuid::new_v4()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{kind} {amount}: {v}");
        assert!(
            v["message"].as_str().unwrap().contains(rule),
            "{kind} {amount}: {v}"
        );
    }
    let (status, v) = post_entry(
        &app,
        ALICE,
        entry("refund", 10, "a valid note", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        !has_wallet(&pool, ALICE).await,
        "nothing reached the database"
    );

    // The largest amount allowed goes through.
    let (status, v) = post_entry(
        &app,
        ALICE,
        entry("deposit", 100_000_000, "a valid note", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
}

#[tokio::test]
async fn a_bad_user_id_is_refused() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping a_bad_user_id_is_refused");
        return;
    };
    let app = app(pool.clone());
    for user in ["alice", "@alice", "alice:example.org"] {
        let (status, v) = call(&app, "GET", &format!("{BASE}/{user}"), ADMIN_TOKEN, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{user}: {v}");
        let (status, v) = post_entry(
            &app,
            user,
            entry("deposit", 10, "a valid note", Uuid::new_v4()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{user}: {v}");
        let (status, v) = call(
            &app,
            "PATCH",
            &format!("{BASE}/{user}"),
            ADMIN_TOKEN,
            Some(json!({"keep_active": true})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{user}: {v}");
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_broadcaster_wallet")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

// ---- patch --------------------------------------------------------------------------------

#[tokio::test]
async fn the_flag_and_the_allowance_are_set_and_cleared() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!(
            "MM_DATABASE_URL not set — skipping the_flag_and_the_allowance_are_set_and_cleared"
        );
        return;
    };
    let app = app(pool.clone());
    let path = format!("{BASE}/{ALICE}");

    let (status, v) = call(
        &app,
        "PATCH",
        &path,
        ADMIN_TOKEN,
        Some(json!({"keep_active": true, "minus_allowance_minor": 300})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["keep_active"], true);
    assert_eq!(v["minus_allowance_minor"], 300);
    assert_eq!(v["effective_allowance_minor"], 300);
    assert_eq!(
        v["currency"], "eur",
        "the account was opened in the server's currency"
    );
    assert_eq!(
        audit_rows(&pool, "account.keep_active").await,
        vec![(ALICE.to_string(), "admin-token".to_string())]
    );
    assert_eq!(
        audit_rows(&pool, "account.allowance").await,
        vec![(ALICE.to_string(), "admin-token".to_string())]
    );

    let (status, v) = call(
        &app,
        "PATCH",
        &path,
        ADMIN_TOKEN,
        Some(json!({"minus_allowance_minor": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["minus_allowance_minor"], Value::Null);
    assert_eq!(v["keep_active"], true);
    // Keep-active with no allowance of its own and no server threshold: no limit.
    assert_eq!(v["effective_allowance_minor"], Value::Null);
    assert_eq!(audit_rows(&pool, "account.allowance").await.len(), 2);
    assert_eq!(audit_rows(&pool, "account.keep_active").await.len(), 1);

    let (status, v) = call(&app, "PATCH", &path, ADMIN_TOKEN, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["keep_active"], true);
    assert_eq!(v["minus_allowance_minor"], Value::Null);
    assert_eq!(
        all_audit_rows(&pool).await,
        3,
        "an empty patch writes no audit row"
    );

    // Setting a value it already has is not a change.
    let (status, _) = call(
        &app,
        "PATCH",
        &path,
        ADMIN_TOKEN,
        Some(json!({"keep_active": true, "minus_allowance_minor": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(all_audit_rows(&pool).await, 3, "no change, no audit row");

    // Out of range: refused, nothing changed.
    for bad in [json!(-1), json!(1_000_000_001i64)] {
        let (status, v) = call(
            &app,
            "PATCH",
            &path,
            ADMIN_TOKEN,
            Some(json!({"keep_active": false, "minus_allowance_minor": bad})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    }
    let (_, v) = call(&app, "GET", &path, ADMIN_TOKEN, None).await;
    assert_eq!(
        v["account"]["keep_active"], true,
        "a refused patch changes nothing"
    );
    assert_eq!(all_audit_rows(&pool).await, 3);

    // An empty patch for a user with no account creates nothing.
    let (status, v) = call(
        &app,
        "PATCH",
        &format!("{BASE}/{BOB}"),
        ADMIN_TOKEN,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
    assert!(!has_wallet(&pool, BOB).await);
}

#[tokio::test]
async fn a_patch_whose_audit_fails_changes_nothing() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping a_patch_whose_audit_fails_changes_nothing");
        return;
    };
    let app = app(pool.clone());
    let (status, _) = post_entry(
        &app,
        ALICE,
        entry("deposit", 100, "opening balance", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Every control's audit row fails: the flag is not left set, and no account is opened.
    fail_audit_for(&pool, &["account.keep_active", "account.allowance"]).await;
    let (status_alice, v_alice) = call(
        &app,
        "PATCH",
        &format!("{BASE}/{ALICE}"),
        ADMIN_TOKEN,
        Some(json!({"keep_active": true})),
    )
    .await;
    let (status_bob, v_bob) = call(
        &app,
        "PATCH",
        &format!("{BASE}/{BOB}"),
        ADMIN_TOKEN,
        Some(json!({"keep_active": true})),
    )
    .await;
    // Only the allowance's audit row fails: the flag, updated and audited earlier in the
    // same request, is rolled back with it.
    fail_audit_for(&pool, &["account.allowance"]).await;
    let (status_both, v_both) = call(
        &app,
        "PATCH",
        &format!("{BASE}/{ALICE}"),
        ADMIN_TOKEN,
        Some(json!({"keep_active": true, "minus_allowance_minor": 300})),
    )
    .await;
    drop_failing_audit(&pool).await;

    assert_eq!(status_alice, StatusCode::INTERNAL_SERVER_ERROR, "{v_alice}");
    assert_eq!(status_bob, StatusCode::INTERNAL_SERVER_ERROR, "{v_bob}");
    assert_eq!(status_both, StatusCode::INTERNAL_SERVER_ERROR, "{v_both}");
    assert_eq!(
        controls(&pool, ALICE).await,
        (false, None),
        "nothing changed"
    );
    assert!(
        !has_wallet(&pool, BOB).await,
        "no account was opened for bob"
    );
    assert!(audit_rows(&pool, "account.keep_active").await.is_empty());
    assert!(audit_rows(&pool, "account.allowance").await.is_empty());

    // With the audit working again, the same request goes through.
    let (status, v) = call(
        &app,
        "PATCH",
        &format!("{BASE}/{ALICE}"),
        ADMIN_TOKEN,
        Some(json!({"keep_active": true, "minus_allowance_minor": 300})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(controls(&pool, ALICE).await, (true, Some(300)));
}

#[tokio::test]
async fn a_patch_records_what_it_changed_from_and_to() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping a_patch_records_what_it_changed_from_and_to");
        return;
    };
    let app = app(pool.clone());
    let path = format!("{BASE}/{ALICE}");
    let (status, v) = call(
        &app,
        "PATCH",
        &path,
        ADMIN_TOKEN,
        Some(json!({"keep_active": true, "minus_allowance_minor": 300})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (status, v) = call(
        &app,
        "PATCH",
        &path,
        ADMIN_TOKEN,
        Some(json!({"keep_active": true, "minus_allowance_minor": 500})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");

    assert_eq!(
        audit_details(&pool, "account.keep_active").await,
        vec![json!({"from": false, "to": true})],
        "no row for the unchanged flag"
    );
    assert_eq!(
        audit_details(&pool, "account.allowance").await,
        vec![
            json!({"from": null, "to": 300}),
            json!({"from": 300, "to": 500})
        ]
    );
}

// ---- reads --------------------------------------------------------------------------------

#[tokio::test]
async fn the_list_shows_the_balance_the_rules_use() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping the_list_shows_the_balance_the_rules_use");
        return;
    };
    // A user no other test file uses, so leftover streams elsewhere cannot count.
    let lister = "@acct-lister:example.org";
    let app = app(pool.clone());
    let (status, _) = post_entry(
        &app,
        lister,
        entry("deposit", 1000, "bank transfer", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    // One metered GB, not yet charged, at 300.
    unrated_usage(&pool, lister, "egress_gb", 1000).await;
    // One live stream.
    sqlx::query("INSERT INTO mm_rooms (matrix_room_id) VALUES ('!acct-lister:example.org') ON CONFLICT DO NOTHING")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO mm_streams (id, room_id, host_user_id, status)
         SELECT 'acct-lister-stream', id, $1, 'active' FROM mm_rooms
          WHERE matrix_room_id = '!acct-lister:example.org'
         ON CONFLICT DO NOTHING",
    )
    .bind(lister)
    .execute(&pool)
    .await
    .unwrap();

    let (status, v) = call(&app, "GET", BASE, ADMIN_TOKEN, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{v}");
    let row = &rows[0];
    assert_eq!(row["user_id"], lister);
    assert_eq!(row["balance_minor"], 700);
    assert_eq!(row["ledger_minor"], 1000);
    assert_eq!(row["unbilled_minor"], 300);
    assert_eq!(row["accruing_minor"], 0);
    assert_eq!(row["burn_minor_per_hour"], 0);
    assert_eq!(row["minutes_left"], Value::Null);
    assert_eq!(row["standing"], "served");
    assert_eq!(row["can_go_live"], true);
    assert_eq!(row["keep_active"], false);
    assert_eq!(row["effective_allowance_minor"], 0);
    assert_eq!(row["live_streams"], 1);
    assert!(
        chrono::DateTime::parse_from_rfc3339(row["updated_at"].as_str().unwrap()).is_ok(),
        "{row}"
    );
}

// Final fix wave F4. The view says whether the rules are in force, so that
// `can_go_live: false` with billing off or in observe does not read as "refused".
#[tokio::test]
async fn the_list_says_whether_the_rules_are_in_force() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping the_list_says_whether_the_rules_are_in_force");
        return;
    };
    let app = app(pool.clone());
    let (status, _) = post_entry(
        &app,
        ALICE,
        entry("deposit", 500, "bank transfer", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // The test's default config: billing off.
    let (status, v) = call(&app, "GET", BASE, ADMIN_TOKEN, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v[0]["enforced"], false, "{v}");

    let mut on = config();
    on.fleet.billing_enabled = true;
    on.fleet.ladder_mode = mm_core::fleet::ladder::LadderMode::Degrade;
    let (status, v) = call(&app_with(pool.clone(), on), "GET", BASE, ADMIN_TOKEN, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v[0]["enforced"], true, "{v}");
}

#[tokio::test]
async fn one_unpriceable_account_does_not_fail_the_list() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!(
            "MM_DATABASE_URL not set — skipping one_unpriceable_account_does_not_fail_the_list"
        );
        return;
    };
    let app = app(pool.clone());
    for user in [ALICE, BOB] {
        let (status, _) = post_entry(
            &app,
            user,
            entry("deposit", 500, "bank transfer", Uuid::new_v4()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }
    // Bob has metered GPU minutes, and the card has no GPU price: his quote fails.
    unrated_usage(&pool, BOB, "gpu_minute", 2000).await;

    let (status, v) = call(&app, "GET", BASE, ADMIN_TOKEN, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{v}");
    assert_eq!(rows[0]["user_id"], ALICE);
    assert_eq!(rows[0]["standing"], "served");
    assert_eq!(rows[0]["balance_minor"], 500);
    assert_eq!(rows[1]["user_id"], BOB);
    assert_eq!(rows[1]["standing"], "unknown");
    assert_eq!(rows[1]["balance_minor"], 500, "the ledger figure");
    assert_eq!(rows[1]["unbilled_minor"], 0);
    assert_eq!(rows[1]["accruing_minor"], 0);
    assert_eq!(rows[1]["burn_minor_per_hour"], 0);
    assert_eq!(
        rows[1]["can_go_live"], true,
        "our own failure never blocks a go-live"
    );

    // The detail of the unpriceable account answers too.
    let (status, v) = call(&app, "GET", &format!("{BASE}/{BOB}"), ADMIN_TOKEN, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["account"]["standing"], "unknown");
}

#[tokio::test]
async fn the_detail_lists_the_newest_entries_first() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping the_detail_lists_the_newest_entries_first");
        return;
    };
    let app = app(pool.clone());
    let (status, _) = post_entry(
        &app,
        ALICE,
        entry("deposit", 100, "first transfer", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = post_entry(
        &app,
        ALICE,
        entry("deposit", 250, "second transfer", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    // Another streamer's entry never shows in Alice's detail.
    let (status, _) = post_entry(
        &app,
        BOB,
        entry("deposit", 999, "bob's transfer", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, v) = call(&app, "GET", &format!("{BASE}/{ALICE}"), ADMIN_TOKEN, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["account"]["user_id"], ALICE);
    assert_eq!(v["account"]["balance_minor"], 350);
    let entries = v["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{v}");
    assert_eq!(entries[0]["kind"], "deposit");
    assert_eq!(entries[0]["amount_minor"], 250);
    assert_eq!(entries[0]["note"], "second transfer");
    assert_eq!(entries[0]["actor"], "admin-token");
    assert_eq!(entries[0]["broadcast_id"], Value::Null);
    assert!(
        chrono::DateTime::parse_from_rfc3339(entries[0]["created_at"].as_str().unwrap()).is_ok()
    );
    assert_eq!(entries[1]["note"], "first transfer");

    // No account: 404.
    let (status, v) = call(
        &app,
        "GET",
        &format!("{BASE}/@nobody:example.org"),
        ADMIN_TOKEN,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["error"], "MM_NOT_FOUND");
}

#[tokio::test]
async fn the_demo_role_sees_no_account() {
    let Some((pool, _g)) = fresh().await else {
        eprintln!("MM_DATABASE_URL not set — skipping the_demo_role_sees_no_account");
        return;
    };
    let app = app(pool.clone());
    let (status, _) = post_entry(
        &app,
        ALICE,
        entry("deposit", 100, "bank transfer", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let demo = demo_token();
    let attempts = [
        ("GET", BASE.to_string(), None),
        ("GET", format!("{BASE}/{ALICE}"), None),
        (
            "POST",
            format!("{BASE}/{ALICE}/entries"),
            Some(entry("deposit", 100, "bank transfer", Uuid::new_v4())),
        ),
        (
            "PATCH",
            format!("{BASE}/{ALICE}"),
            Some(json!({"keep_active": true})),
        ),
    ];
    for (method, path, body) in attempts {
        let (status, v) = call(&app, method, &path, &demo, body).await;
        // `require_admin` refuses the demo role with `ErrorCode::Forbidden`, which this
        // codebase maps to 401 (see `mm-api/src/error.rs`).
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}: {v}");
        assert_eq!(v["error"], "MM_FORBIDDEN", "{method} {path}: {v}");
        assert!(v.get("balance_minor").is_none() && v.get("user_id").is_none());
    }
    assert_eq!(
        ledger(&pool, ALICE).await.len(),
        1,
        "the demo deposit wrote nothing"
    );
    let (_, v) = call(&app, "GET", &format!("{BASE}/{ALICE}"), ADMIN_TOKEN, None).await;
    assert_eq!(
        v["account"]["keep_active"], false,
        "the demo patch wrote nothing"
    );
}
