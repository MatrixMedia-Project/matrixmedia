//! mm-fakestripe — a minimal fake Stripe API server for MatrixMedia integration testing.
//!
//! Implements the exact subset of the Stripe REST API that mm-core's `async-stripe`
//! client calls. Does **not** attempt to be a general-purpose Stripe simulator.
//!
//! Endpoints:
//!   - `POST /v1/accounts`              → create an Express connected account
//!   - `POST /v1/account_links`         → create an onboarding link
//!   - `GET  /v1/accounts/{id}`         → retrieve an account
//!   - `POST /v1/checkout/sessions`     → create a checkout session and
//!     schedule a signed webhook back to mm-core
//!   - `GET  /v1/checkout/sessions/{id}` → retrieve a checkout session (kept in
//!     memory for a day)
//!   - `POST /v1/checkout/sessions/{id}/expire` → expire an `open` session, so
//!     it is never completed; a `complete` or `expired` one gets a 400
//!   - `GET|POST|DELETE /v1/subscriptions/{id}` → retrieve, update
//!     (`cancel_at_period_end`) or cancel a stateful subscription
//!   - `POST /_mm/seed_subscription` → adopt an existing subscription (fake-only,
//!     sends no webhook)
//!   - `POST /_mm/cancel_subscription/{sub_id}` → cancel a stored subscription
//!     (an already-canceled one is left as is) and send `customer.subscription.deleted`;
//!     an id the store does not know gets a synthetic deleted event instead
//!   - `POST /_mm/charge_refunded` → send a signed `charge.refunded` for an
//!     invoice (form: `invoice`, optional `amount`, `amount_refunded`); fake-only
//!   - anything else → Stripe-shaped 404 with no `code` (`Unrecognized request URL`);
//!     a wrong method on a known path gets the same body. Only an unknown
//!     subscription or checkout session id gets `resource_missing`
//!
//! On checkout creation, the fake fires `checkout.session.completed` back to
//! `MM_FAKESTRIPE_WEBHOOK_URL` after a short delay (unless the session was
//! expired first), signed with `MM_FAKESTRIPE_WEBHOOK_SECRET` using the
//! standard Stripe HMAC-SHA256 format.
//! A subscription-mode checkout also stores the subscription, and the events go
//! out in this order: `checkout.session.completed`, `invoice.paid`,
//! `customer.subscription.updated` (never `customer.subscription.created`). An update sends `customer.subscription.updated`,
//! a cancel `customer.subscription.deleted`.
//!
//! On account creation, the fake fires an `account.updated` event (with
//! `charges_enabled=true`) so creator onboarding flips to `complete`.
//!
//! Configuration:
//!   MM_FAKESTRIPE_LISTEN            e.g. "0.0.0.0:8787"
//!   MM_FAKESTRIPE_WEBHOOK_URL       e.g. "http://mm-core:6167/_mm/webhooks/stripe"
//!   MM_FAKESTRIPE_WEBHOOK_SECRET    the same whsec_* mm-core is configured with
//!   MM_FAKESTRIPE_CONNECT_WEBHOOK_URL    optional; e.g.
//!                                   "http://mm-core:6167/_mm/webhooks/stripe/connect"
//!   MM_FAKESTRIPE_CONNECT_WEBHOOK_SECRET the Connect whsec_* mm-core is configured with
//!   MM_FAKESTRIPE_WEBHOOK_DELAY_MS  default 500
//!   MM_FAKESTRIPE_RENEW_INTERVAL_MS how often due subscriptions are renewed or
//!                                   ended, default 60000
//!   MM_FAKESTRIPE_REDELIVERY_BACKOFF  `off` re-sends undelivered renewal webhooks on
//!                                   every sweep (tests); default backs off 60 s
//!                                   doubling to 1 h and gives up after 3 days
//!   MM_FAKESTRIPE_STATE_FILE        optional path; subscriptions persist there and
//!                                   survive restarts. A corrupt or unwritable file
//!                                   stops startup. Unset or empty = memory-only.
//!
//! Renewal: every interval the sweeper renews an `active`/`past_due` subscription
//! whose period ended (cancelling it instead if `cancel_at_period_end`); seeded
//! subscriptions whose period had already lapsed are adopted frozen (`renew = false`).
//!
//! Connected accounts: a `Stripe-Account: acct_...` header selects a namespace.
//! Subscriptions and prices live in the namespace they were created in (no
//! header is the platform account); another namespace gets `resource_missing`.
//! A Standard account (`type=standard`) reports its controller. Prices are
//! created with `POST /v1/prices` (`Idempotency-Key` honoured per namespace);
//! a subscription checkout on a connected account refuses a price it does not
//! hold. `GET /v1/tax/settings` is per namespace (set it with
//! `POST /_mm/tax_settings`). Events about a connected object, and every
//! `account.*` event, carry a top-level `account` and go to
//! `MM_FAKESTRIPE_CONNECT_WEBHOOK_URL`, signed with
//! `MM_FAKESTRIPE_CONNECT_WEBHOOK_SECRET`; when that URL is unset they go to
//! the platform URL under the platform secret, still carrying `account`.
//! `POST /_mm/deauthorize` (form `account`) sends
//! `account.application.deauthorized`.
//!
//! All fake IDs are `acct_fakeXXX`, `cs_fakeXXX`, `pi_fakeXXX`, `evt_fakeXXX`,
//! `sub_fakeXXX`, `si_fakeXXX`, `in_fakeXXX`, `cus_fakeXXX`.

mod errors;
mod renewal;
mod store;
mod subscriptions;

use axum::{
    Router,
    body::Bytes,
    extract::{Form, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};
use tracing::{error, info, warn};

type HmacSha256 = Hmac<Sha256>;

struct AppState {
    webhook_url: String,
    webhook_secret: String,
    /// Where events about connected accounts go. `None` sends them to the
    /// platform URL under the platform secret.
    connect_webhook_url: Option<String>,
    connect_webhook_secret: String,
    webhook_delay_ms: u64,
    http: reqwest::Client,
    store: std::sync::Mutex<store::Store>,
    /// Held across "read the row, send its subscription webhook, commit" so a
    /// delayed update event and a renewal cannot interleave and leave mm-core
    /// with a different period than the fake. `store` (a std mutex) is never
    /// held while acquiring this lock, nor across an await; the sweeper does
    /// take `store` while holding `webhook_order`.
    webhook_order: tokio::sync::Mutex<()>,
    /// Checkout Sessions by id, in memory only (never in the state file).
    /// When both are needed (a checkout completing stores its subscription),
    /// this lock is taken first and `store` inside it; never this one while
    /// `store` is held.
    checkout_sessions: std::sync::Mutex<HashMap<String, FakeCheckoutSession>>,
}

/// A Checkout Session as the fake last answered it.
struct FakeCheckoutSession {
    /// The namespace it was created in; `None` is the platform account.
    account: Option<String>,
    /// The session object; its `status` is `open`, `complete` or `expired`.
    json: Value,
}

/// How long a Checkout Session stays readable; Stripe keeps them longer, but
/// mm-core only asks about one while its row waits for a payment.
const CHECKOUT_SESSION_TTL_SECS: i64 = 86_400;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mm_fakestripe=info,tower_http=info".into()),
        )
        .init();

    let listen =
        std::env::var("MM_FAKESTRIPE_LISTEN").unwrap_or_else(|_| "0.0.0.0:8787".to_string());
    let webhook_url = std::env::var("MM_FAKESTRIPE_WEBHOOK_URL")
        .unwrap_or_else(|_| "http://mm-core:6167/_mm/webhooks/stripe".to_string());
    let webhook_secret = std::env::var("MM_FAKESTRIPE_WEBHOOK_SECRET").unwrap_or_default();
    let webhook_delay_ms: u64 = std::env::var("MM_FAKESTRIPE_WEBHOOK_DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);

    let connect_webhook_url = std::env::var("MM_FAKESTRIPE_CONNECT_WEBHOOK_URL")
        .ok()
        .filter(|u| !u.is_empty());
    let connect_webhook_secret =
        std::env::var("MM_FAKESTRIPE_CONNECT_WEBHOOK_SECRET").unwrap_or_default();
    if connect_webhook_url.is_some() && connect_webhook_secret.is_empty() {
        warn!(
            "MM_FAKESTRIPE_CONNECT_WEBHOOK_SECRET is empty — Connect webhooks will be rejected by mm-core"
        );
    }

    if webhook_secret.is_empty() {
        warn!(
            "MM_FAKESTRIPE_WEBHOOK_SECRET is empty — outbound webhooks will be rejected by mm-core"
        );
    }

    // Open the subscription store before binding: an unusable state file must
    // stop the process rather than silently fall back to memory-only.
    let state_file = std::env::var("MM_FAKESTRIPE_STATE_FILE")
        .ok()
        .filter(|p| !p.is_empty());
    let store = match store::Store::open(state_file.as_ref().map(std::path::PathBuf::from)) {
        Ok(store) => store,
        Err(e) => {
            error!(
                path = state_file.as_deref().unwrap_or(""),
                error = %e,
                "fake state unusable; refusing to start"
            );
            std::process::exit(1);
        }
    };
    info!(
        path = state_file.as_deref().unwrap_or(""),
        subscriptions = store.all().count(),
        "fake state loaded"
    );

    let renew_every = Duration::from_millis(
        std::env::var("MM_FAKESTRIPE_RENEW_INTERVAL_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|ms| *ms > 0)
            .unwrap_or(60_000),
    );

    let state = AppState {
        webhook_url: webhook_url.clone(),
        webhook_secret,
        connect_webhook_url,
        connect_webhook_secret,
        webhook_delay_ms,
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client"),
        store: std::sync::Mutex::new(store),
        webhook_order: tokio::sync::Mutex::new(()),
        checkout_sessions: std::sync::Mutex::new(HashMap::new()),
    };
    let state = Arc::new(state);
    renewal::spawn_renewal_loop(state.clone(), renew_every);

    let app = Router::new()
        .route("/", get(root))
        .route("/healthz", get(healthz))
        .route("/v1/accounts", post(create_account))
        .route("/v1/accounts/{id}", get(retrieve_account))
        .route("/v1/account_links", post(create_account_link))
        .route("/v1/prices", post(create_price))
        .route("/v1/tax/settings", get(retrieve_tax_settings))
        .route("/v1/checkout/sessions", post(create_checkout_session))
        .route("/v1/checkout/sessions/{id}", get(retrieve_checkout_session))
        .route(
            "/v1/checkout/sessions/{id}/expire",
            post(expire_checkout_session),
        )
        .route(
            "/v1/subscriptions/{id}",
            get(subscriptions::retrieve_subscription)
                .post(subscriptions::update_subscription)
                .delete(subscriptions::cancel_subscription),
        )
        .route(
            "/_mm/seed_subscription",
            post(subscriptions::seed_subscription),
        )
        .route(
            "/_mm/cancel_subscription/{sub_id}",
            post(simulate_subscription_cancelled),
        )
        .route("/_mm/charge_refunded", post(simulate_charge_refunded))
        .route("/_mm/deauthorize", post(simulate_deauthorize))
        .route("/_mm/tax_settings", post(set_tax_settings))
        // -------- LNURL-pay (LUD-06 + LUD-16) mock --------
        // Lets the LNURL-pay client (mm-payment::lnurl) resolve a Lightning
        // Address like `alice@localhost:8787` against this server during
        // local demos / integration tests, with no real Lightning node.
        .route("/.well-known/lnurlp/{name}", get(fake_lnurl_metadata))
        .route("/_mm/fakeln/cb/{name}", get(fake_lnurl_callback))
        .route("/_mm/fakeln/verify/{invoice}", get(fake_lnurl_verify))
        .fallback(errors::unrecognized_url)
        // axum 0.8's `fallback` does not cover a known path hit with the wrong
        // method (it would be an empty 405).
        .method_not_allowed_fallback(errors::unrecognized_url)
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .expect("bind MM_FAKESTRIPE_LISTEN");

    info!(
        listen = %listen,
        webhook_url = %webhook_url,
        webhook_delay_ms,
        "mm-fakestripe started"
    );

    axum::serve(listener, app).await.expect("serve");
}

async fn root() -> &'static str {
    "mm-fakestripe — Stripe API impersonator for MatrixMedia integration testing"
}

async fn healthz() -> &'static str {
    "ok"
}

// ---------------------------------------------------------------------------
// POST /v1/accounts
// ---------------------------------------------------------------------------
//
// mm-payment::stripe::connect::create_connected_account calls this, then
// immediately creates an AccountLink, and returns both IDs to mm-core.
// After a short delay, we fire a signed `account.updated` webhook with
// `charges_enabled=true` so the creator's onboarding flag flips to complete.

async fn create_account(
    State(state): State<Arc<AppState>>,
    Form(params): Form<HashMap<String, String>>,
) -> Response {
    // Capture metadata[*] pairs so we can echo them back in the webhook.
    let metadata: HashMap<String, String> = extract_bracketed(&params, "metadata[")
        .into_iter()
        .collect();
    let account_type = params
        .get("type")
        .cloned()
        .unwrap_or_else(|| "express".to_string());
    let controller = account_controller(&account_type, &params);

    let acct_id = format!("acct_fake{}", short_id());
    let now = unix_now();

    let stored = state
        .store
        .lock()
        .unwrap()
        .insert_account(store::FakeAccount {
            id: acct_id.clone(),
            account_type,
            controller,
            created: now,
        });
    if let Err(e) = stored {
        return subscriptions::state_write_failed(e);
    }
    let account_json = {
        let guard = state.store.lock().unwrap();
        account_object(guard.account(&acct_id).expect("just stored"), &metadata)
    };

    info!(acct_id = %acct_id, "created fake account");

    // Fire account.updated webhook after delay. This causes mm-core to flip
    // the creator's `onboarding_complete` flag when `charges_enabled=true`.
    let state2 = state.clone();
    let acct_for_webhook = account_json.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(state2.webhook_delay_ms)).await;
        let event = build_event_in(Some(&acct_id), "account.updated", acct_for_webhook);
        if let Err(e) = send_signed_webhook(&state2, &event).await {
            error!(error = %e, "failed to send account.updated webhook");
        }
    });

    (StatusCode::OK, axum::Json(account_json)).into_response()
}

/// The controller an account is created with. A Standard account always gets
/// the values Stripe reports for one; otherwise the request's
/// `controller[...]` parameters are echoed back as a nested object.
fn account_controller(account_type: &str, params: &HashMap<String, String>) -> Option<Value> {
    if account_type == "standard" {
        return Some(json!({
            "type": "account",
            "is_controller": false,
            "losses": { "payments": "stripe" },
            "fees": { "payer": "account" },
            "requirement_collection": "stripe",
            "stripe_dashboard": { "type": "full" },
        }));
    }
    let mut root = serde_json::Map::new();
    for (key, value) in params {
        let Some(path) = key.strip_prefix("controller[") else {
            continue;
        };
        let parts: Vec<&str> = path.trim_end_matches(']').split("][").collect();
        let mut cur = &mut root;
        for (i, part) in parts.iter().enumerate() {
            if i + 1 == parts.len() {
                cur.insert((*part).to_string(), Value::String(value.clone()));
            } else {
                let next = cur
                    .entry((*part).to_string())
                    .or_insert_with(|| Value::Object(Default::default()));
                let Some(obj) = next.as_object_mut() else {
                    break;
                };
                cur = obj;
            }
        }
    }
    (!root.is_empty()).then_some(Value::Object(root))
}

fn account_object(acct: &store::FakeAccount, metadata: &HashMap<String, String>) -> Value {
    let mut v = json!({
        "id": acct.id,
        "object": "account",
        "type": acct.account_type,
        "charges_enabled": true,
        "payouts_enabled": true,
        "details_submitted": true,
        "country": "US",
        "default_currency": "usd",
        "created": acct.created,
        "deleted": false,
        "email": null,
        "metadata": metadata,
    });
    if let Some(c) = &acct.controller {
        v["controller"] = c.clone();
    }
    v
}

// ---------------------------------------------------------------------------
// GET /v1/accounts/{id}
// ---------------------------------------------------------------------------
//
// mm-payment::stripe::connect::check_onboarding_status reads `charges_enabled`.
// A known account comes back as created; an unknown id gets the Express shape
// with charges_enabled=true.

async fn retrieve_account(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let known = state.store.lock().unwrap().account(&id).cloned();
    let account_json = match known {
        Some(acct) => account_object(&acct, &HashMap::new()),
        None => json!({
            "id": id,
            "object": "account",
            "type": "express",
            "charges_enabled": true,
            "payouts_enabled": true,
            "details_submitted": true,
            "country": "US",
            "default_currency": "usd",
            "created": unix_now(),
            "deleted": false,
            "email": null,
            "metadata": {},
        }),
    };
    (StatusCode::OK, axum::Json(account_json))
}

// ---------------------------------------------------------------------------
// POST /v1/account_links
// ---------------------------------------------------------------------------

async fn create_account_link(
    State(_state): State<Arc<AppState>>,
    Form(params): Form<HashMap<String, String>>,
) -> impl IntoResponse {
    let acct_id = params
        .get("account")
        .cloned()
        .unwrap_or_else(|| "acct_fake_unknown".to_string());
    let now = unix_now();

    let link = json!({
        "object": "account_link",
        "url": format!("https://fake-stripe.local/onboarding/{acct_id}?ts={now}"),
        "created": now,
        "expires_at": now + 300,
    });

    info!(acct_id = %acct_id, "created fake account link");

    (StatusCode::OK, axum::Json(link))
}

// ---------------------------------------------------------------------------
// POST /v1/checkout/sessions
// ---------------------------------------------------------------------------
//
// The critical endpoint. mm-payment sends price_data, metadata, transfer_data.
// We generate a stable session_id, return it, and schedule a signed
// `checkout.session.completed` webhook referencing that same session_id.
//
// mm-core's webhook handler looks up the donation row by stripe_session_id
// and flips status from pending → succeeded.

async fn create_checkout_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(params): Form<HashMap<String, String>>,
) -> Response {
    let metadata = extract_bracketed(&params, "metadata[");
    let mode = params
        .get("mode")
        .cloned()
        .unwrap_or_else(|| "payment".to_string());
    let success_url = params.get("success_url").cloned();
    let cancel_url = params.get("cancel_url").cloned();

    let is_subscription = mode == "subscription";
    if is_subscription && !params.contains_key("line_items[0][price]") {
        return errors::stripe_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            Some("parameter_missing"),
            "Missing required param: line_items[0][price].".to_string(),
            Some("line_items[0][price]"),
        );
    }
    let account = namespace(&headers);
    // A connected account only knows the prices made on it.
    if is_subscription
        && let (Some(_), Some(price)) = (&account, params.get("line_items[0][price]"))
        && state
            .store
            .lock()
            .unwrap()
            .price_in(price, account.as_deref())
            .is_none()
    {
        return errors::stripe_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            Some("resource_missing"),
            format!("No such price: '{price}'"),
            Some("line_items[0][price]"),
        );
    }
    let automatic_tax = json!({
        "enabled": params.get("automatic_tax[enabled]").map(String::as_str) == Some("true"),
        "liability": null,
        "status": null,
    });
    let session_id = format!("cs_fake{}", short_id());
    let now = unix_now();

    // Payment sessions have a payment_intent; subscription sessions have a
    // subscription id. Populate whichever one is relevant so mm-core's webhook
    // handler can dispatch correctly.
    let payment_intent_id: Option<String> = if is_subscription {
        None
    } else {
        Some(format!("pi_fake{}", short_id()))
    };
    let subscription_id: Option<String> = if is_subscription {
        Some(format!("sub_fake{}", short_id()))
    } else {
        None
    };

    // The session returned to mm-core (status=open, unpaid — as if the customer
    // has not yet paid). We'll mutate it for the webhook below.
    let session_response = json!({
        "id": session_id,
        "object": "checkout.session",
        "mode": mode,
        "url": format!("https://fake-stripe.local/checkout/{session_id}"),
        "status": "open",
        "payment_status": "unpaid",
        "created": now,
        "expires_at": now + 1800,
        "livemode": false,
        "payment_method_types": ["card"],
        "currency": "usd",
        "metadata": metadata,
        "success_url": success_url,
        "cancel_url": cancel_url,
        "automatic_tax": automatic_tax,
        "custom_fields": [],
        "custom_text": {
            "after_submit": null,
            "shipping_address": null,
            "submit": null,
            "terms_of_service_acceptance": null
        },
        "shipping_options": [],
    });

    info!(
        session_id = %session_id,
        mode = %mode,
        subscription_id = ?subscription_id,
        "created fake checkout session"
    );

    {
        let mut sessions = state.checkout_sessions.lock().unwrap();
        sessions.retain(|_, s| {
            s.json["created"].as_i64().unwrap_or(0) > now - CHECKOUT_SESSION_TTL_SECS
        });
        sessions.insert(
            session_id.clone(),
            FakeCheckoutSession {
                account: account.clone(),
                json: session_response.clone(),
            },
        );
    }

    // Spawn the webhook AFTER the response is sent.
    let state2 = state.clone();
    let mut session_for_webhook = session_response.clone();
    session_for_webhook["status"] = json!("complete");
    session_for_webhook["payment_status"] = json!("paid");
    session_for_webhook["payment_intent"] = json!(payment_intent_id);
    session_for_webhook["subscription"] = json!(subscription_id);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(state2.webhook_delay_ms)).await;
        // Paid only if still open: an expired session is never completed. The
        // subscription is stored before the session reads `complete`, both
        // under the session lock: whoever reads the session paid finds its
        // subscription, and an expire cannot come in between.
        let checkout_sub = {
            let mut sessions = state2.checkout_sessions.lock().unwrap();
            let stored = sessions.get_mut(&session_id);
            if stored.as_ref().is_some_and(|s| s.json["status"] != "open") {
                info!(session_id = %session_id, "checkout session expired; not completing it");
                return;
            }
            let checkout_sub = subscription_id.as_deref().map(|sub_id| {
                let sub = checkout_subscription(sub_id, &params, account.clone(), unix_now());
                if let Ok(sub) = &sub
                    && let Err(e) = state2.store.lock().unwrap().insert_new(sub.clone())
                {
                    error!(error = %e, sub_id = %sub_id, "failed to store checkout subscription");
                }
                (sub_id.to_string(), sub.ok())
            });
            if let Some(stored) = stored {
                stored.json = session_for_webhook.clone();
            }
            checkout_sub
        };
        let completed = build_event_in(
            account.as_deref(),
            "checkout.session.completed",
            session_for_webhook,
        );
        let Some((sub_id, checkout_sub)) = checkout_sub else {
            if let Err(e) = send_signed_webhook(&state2, &completed).await {
                error!(error = %e, "failed to send checkout.session.completed webhook");
            }
            return;
        };
        let mut events = vec![completed];
        match checkout_sub {
            Some(sub) => {
                let invoice_id = format!("in_fake{}", short_id());
                events.push(build_event_in(
                    account.as_deref(),
                    "invoice.paid",
                    subscriptions::invoice_json(&sub, &invoice_id, unix_now()),
                ));
                events.push(build_event_in(
                    account.as_deref(),
                    "customer.subscription.updated",
                    subscriptions::subscription_json(&sub),
                ));
            }
            None => error!(sub_id = %sub_id, "subscription checkout lost its price"),
        }
        send_in_order(&state2, &events).await;
    });

    (StatusCode::OK, axum::Json(session_response)).into_response()
}

// ---------------------------------------------------------------------------
// GET /v1/checkout/sessions/{id}, POST /v1/checkout/sessions/{id}/expire
// ---------------------------------------------------------------------------
//
// A session lives in the namespace it was created in. Expiring an `open`
// session makes it `expired`, and its delayed completion is then skipped; a
// `complete` or `expired` one is refused with a 400, as Stripe does.

fn no_such_checkout_session(id: &str) -> Response {
    errors::stripe_error(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        Some("resource_missing"),
        format!("No such checkout.session: '{id}'"),
        Some("session"),
    )
}

async fn retrieve_checkout_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let account = namespace(&headers);
    let sessions = state.checkout_sessions.lock().unwrap();
    match sessions.get(&id).filter(|s| s.account == account) {
        Some(session) => (StatusCode::OK, axum::Json(session.json.clone())).into_response(),
        None => no_such_checkout_session(&id),
    }
}

async fn expire_checkout_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let account = namespace(&headers);
    let mut sessions = state.checkout_sessions.lock().unwrap();
    let Some(session) = sessions.get_mut(&id).filter(|s| s.account == account) else {
        return no_such_checkout_session(&id);
    };
    if session.json["status"] != "open" {
        let status = session.json["status"].as_str().unwrap_or("?").to_string();
        return errors::stripe_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            None,
            format!(
                "Only Checkout Sessions with a status of `open` can be expired; this one is `{status}`."
            ),
            None,
        );
    }
    session.json["status"] = json!("expired");
    info!(session_id = %id, "expired fake checkout session");
    (StatusCode::OK, axum::Json(session.json.clone())).into_response()
}

/// The subscription a subscription-mode checkout creates. Fails with the 400
/// Stripe gives when the price is missing.
#[allow(
    clippy::result_large_err,
    reason = "the error is axum's `Response`, built and returned once per request"
)]
fn checkout_subscription(
    sub_id: &str,
    params: &HashMap<String, String>,
    account: Option<String>,
    now: i64,
) -> Result<store::FakeSubscription, Response> {
    let Some(price) = params.get("line_items[0][price]") else {
        return Err(errors::stripe_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            Some("parameter_missing"),
            "Missing required param: line_items[0][price].".to_string(),
            Some("line_items[0][price]"),
        ));
    };
    Ok(store::FakeSubscription {
        id: sub_id.to_string(),
        customer: format!("cus_fake{}", short_id()),
        status: store::FakeStatus::Active,
        price_id: price.clone(),
        item_id: format!("si_fake{}", short_id()),
        created: now,
        current_period_start: now,
        current_period_end: now + store::PERIOD_SECS,
        cancel_at_period_end: false,
        canceled_at: None,
        ended_at: None,
        metadata: extract_bracketed(params, "subscription_data[metadata]["),
        renew: true,
        pending_renewal_events: false,
        redelivery: Default::default(),
        account,
    })
}

// ---------------------------------------------------------------------------
// POST /v1/prices
// ---------------------------------------------------------------------------
//
// A recurring Price in the namespace `Stripe-Account` selects. A repeated
// `Idempotency-Key` in the same namespace returns the price made the first
// time, as Stripe does.

async fn create_price(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(params): Form<HashMap<String, String>>,
) -> Response {
    let missing = |param: &str| {
        errors::stripe_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            Some("parameter_missing"),
            format!("Missing required param: {param}."),
            Some(param),
        )
    };
    let Some(unit_amount) = params.get("unit_amount") else {
        return missing("unit_amount");
    };
    let Ok(unit_amount) = unit_amount.parse::<i64>() else {
        return errors::stripe_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            None,
            format!("Invalid integer: {unit_amount}"),
            Some("unit_amount"),
        );
    };
    let Some(currency) = params.get("currency") else {
        return missing("currency");
    };
    let price = store::FakePrice {
        id: format!("price_fake{}", short_id()),
        account: namespace(&headers),
        product: format!("prod_fake{}", short_id()),
        unit_amount,
        currency: currency.to_lowercase(),
        interval: params
            .get("recurring[interval]")
            .cloned()
            .unwrap_or_else(|| "month".to_string()),
        created: unix_now(),
        idempotency_key: headers
            .get("idempotency-key")
            .and_then(|v| v.to_str().ok())
            .filter(|k| !k.is_empty())
            .map(str::to_string),
    };
    let stored = state.store.lock().unwrap().insert_price(price);
    match stored {
        Ok(price) => {
            info!(price_id = %price.id, account = ?price.account, "fake price");
            axum::Json(price_json(&price)).into_response()
        }
        Err(e) => subscriptions::state_write_failed(e),
    }
}

fn price_json(p: &store::FakePrice) -> Value {
    json!({
        "id": p.id,
        "object": "price",
        "active": true,
        "billing_scheme": "per_unit",
        "created": p.created,
        "currency": p.currency,
        "livemode": false,
        "lookup_key": null,
        "metadata": {},
        "nickname": null,
        "product": p.product,
        "recurring": {
            "interval": p.interval,
            "interval_count": 1,
            "usage_type": "licensed",
            "aggregate_usage": null,
            "trial_period_days": null,
        },
        "tax_behavior": "unspecified",
        "tiers_mode": null,
        "transform_quantity": null,
        "type": "recurring",
        "unit_amount": p.unit_amount,
        "unit_amount_decimal": p.unit_amount.to_string(),
    })
}

// ---------------------------------------------------------------------------
// GET /v1/tax/settings and POST /_mm/tax_settings
// ---------------------------------------------------------------------------

async fn retrieve_tax_settings(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let t = state
        .store
        .lock()
        .unwrap()
        .tax_settings(namespace(&headers).as_deref());
    axum::Json(json!({
        "object": "tax.settings",
        "status": t.status,
        "status_details": {},
        "defaults": { "tax_behavior": t.tax_behavior, "tax_code": null },
        "head_office": null,
        "livemode": false,
    }))
    .into_response()
}

/// Fake-only: set a namespace's tax settings. Form: `account` (optional,
/// default the platform), `status` (`pending` or `active`, default `active`),
/// `tax_behavior` (empty or absent for none).
async fn set_tax_settings(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let params = form_params(&body);
    let status = params
        .get("status")
        .cloned()
        .unwrap_or_else(|| "active".to_string());
    if !["pending", "active"].contains(&status.as_str()) {
        return hook_bad_request("status must be pending or active");
    }
    let tax_behavior = params
        .get("tax_behavior")
        .filter(|b| !b.is_empty())
        .cloned();
    let account = params.get("account").filter(|a| !a.is_empty());
    let res = state.store.lock().unwrap().set_tax_settings(
        account.map(String::as_str),
        store::FakeTaxSettings {
            status,
            tax_behavior,
        },
    );
    match res {
        Ok(()) => axum::Json(json!({"ok": true})).into_response(),
        Err(e) => subscriptions::state_write_failed(e),
    }
}

/// Decode an `application/x-www-form-urlencoded` body. The admin hooks take
/// their form optionally, so they read the raw body instead of `Form`.
pub(crate) fn form_params(body: &[u8]) -> HashMap<String, String> {
    reqwest::Url::parse(&format!(
        "http://fake.invalid/?{}",
        String::from_utf8_lossy(body)
    ))
    .map(|u| u.query_pairs().into_owned().collect())
    .unwrap_or_default()
}

fn hook_bad_request(msg: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        axum::Json(json!({"error": {"type": "invalid_request_error", "message": msg}})),
    )
        .into_response()
}

/// The namespace a request selects with `Stripe-Account`; `None` is the
/// platform account.
pub(crate) fn namespace(headers: &HeaderMap) -> Option<String> {
    headers
        .get("stripe-account")
        .and_then(|v| v.to_str().ok())
        .filter(|a| !a.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// POST /_mm/deauthorize
// ---------------------------------------------------------------------------
//
// Not a real Stripe route: sends `account.application.deauthorized` for the
// form field `account`, as Stripe does when a creator disconnects the app.

async fn simulate_deauthorize(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let params = form_params(&body);
    let Some(account) = params.get("account").filter(|a| a.starts_with("acct_")) else {
        return hook_bad_request("account is required and must start with acct_");
    };
    let event = build_event_in(
        Some(account),
        "account.application.deauthorized",
        json!({"id": "ca_fake", "object": "application", "name": "MatrixMedia"}),
    );
    match send_signed_webhook(&state, &event).await {
        Ok(()) => axum::Json(json!({"sent": true})).into_response(),
        Err(e) => {
            warn!(account = %account, error = %e, "account.application.deauthorized not delivered");
            (
                StatusCode::BAD_GATEWAY,
                axum::Json(json!({"sent": false, "error": e.to_string()})),
            )
                .into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// POST /_mm/cancel_subscription/{sub_id}
// ---------------------------------------------------------------------------
//
// This is NOT a real Stripe endpoint — it's an admin hook the test harness
// uses to trigger a `customer.subscription.deleted` webhook without touching
// mm-core's cancel endpoint. A stored subscription is canceled in the store
// and announced with its stored shape; if it is already canceled the event is
// still sent, with no state change. An id the store does not know gets a
// synthetic deleted event. Useful for testing the webhook-driven cancel path
// end-to-end.

async fn simulate_subscription_cancelled(
    State(state): State<Arc<AppState>>,
    Path(sub_id): Path<String>,
    body: Bytes,
) -> Response {
    let now = unix_now();
    let params = form_params(&body);
    let given = params.get("account").filter(|a| !a.is_empty());
    // Without an `account` the stored row's own namespace is used; with one,
    // the row must live there, or the id counts as unknown.
    let namespace = match given {
        Some(a) => Some(a.clone()),
        None => state
            .store
            .lock()
            .unwrap()
            .get(&sub_id)
            .and_then(|s| s.account.clone()),
    };
    // A stored subscription is canceled for real (an already-canceled one is
    // left as is) and announced with its stored shape.
    match subscriptions::cancel_stored(&state, &sub_id, namespace.as_deref(), now) {
        Ok(Some((sub, _))) => {
            info!(sub_id = %sub_id, "simulating customer.subscription.deleted webhook");
            subscriptions::spawn_deleted_webhook(&state, &sub);
            return StatusCode::ACCEPTED.into_response();
        }
        Ok(None) => {}
        Err(e) => return subscriptions::state_write_failed(e),
    }
    // async-stripe's Subscription type has many non-Option required fields.
    // The set below matches the minimum surface that deserializes cleanly.
    let sub_object = json!({
        "id": sub_id,
        "object": "subscription",
        "automatic_tax": { "enabled": false, "liability": null, "status": null },
        "billing_cycle_anchor": now - 3600,
        "cancel_at_period_end": false,
        "canceled_at": now,
        "created": now - 3600,
        "currency": "usd",
        "current_period_start": now - 3600,
        "current_period_end": now + 86400,
        "customer": format!("cus_fake{}", short_id()),
        "items": {
            "object": "list",
            "data": [],
            "has_more": false,
            "url": "/v1/subscription_items"
        },
        "livemode": false,
        "metadata": {},
        "start_date": now - 3600,
        "status": "canceled",
    });
    info!(sub_id = %sub_id, "simulating customer.subscription.deleted webhook");
    let state2 = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(state2.webhook_delay_ms)).await;
        let event = build_event_in(
            namespace.as_deref(),
            "customer.subscription.deleted",
            sub_object,
        );
        if let Err(e) = send_signed_webhook(&state2, &event).await {
            error!(error = %e, "failed to send customer.subscription.deleted webhook");
        }
    });
    StatusCode::ACCEPTED.into_response()
}

// ---------------------------------------------------------------------------
// POST /_mm/charge_refunded
// ---------------------------------------------------------------------------
//
// Not a real Stripe route (like `/_mm/cancel_subscription`): sends a signed
// `charge.refunded` for the charge of `invoice`, as Stripe does after a refund
// from the dashboard. Form fields: `invoice` (required, `in_...`), `amount`
// (cents, default 500), `amount_refunded` (default `amount`). The charge is
// `refunded` only when the whole amount was refunded. Answers 200 with
// `{"sent": true, "charge": "ch_fake..."}`, or 502 when delivery failed.

async fn simulate_charge_refunded(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let params = form_params(&body);
    let bad = |msg: &str| {
        (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": {"type": "invalid_request_error", "message": msg}})),
        )
            .into_response()
    };
    let Some(invoice) = params.get("invoice").filter(|i| i.starts_with("in_")) else {
        return bad("invoice is required and must start with in_");
    };
    let int = |key: &str| params.get(key).map(|v| v.parse::<i64>());
    let amount = match int("amount") {
        None => 500,
        Some(Ok(v)) => v,
        Some(Err(_)) => return bad("amount must be an integer"),
    };
    let amount_refunded = match int("amount_refunded") {
        None => amount,
        Some(Ok(v)) => v,
        Some(Err(_)) => return bad("amount_refunded must be an integer"),
    };
    let charge = charge_json(invoice, amount, amount_refunded);
    let charge_id = charge["id"].clone();
    let account = params.get("account").filter(|a| !a.is_empty());
    let event = build_event_in(account.map(String::as_str), "charge.refunded", charge);
    match send_signed_webhook(&state, &event).await {
        Ok(()) => axum::Json(json!({"sent": true, "charge": charge_id})).into_response(),
        Err(e) => {
            warn!(invoice = %invoice, error = %e, "charge.refunded not delivered");
            (
                StatusCode::BAD_GATEWAY,
                axum::Json(json!({"sent": false, "error": e.to_string()})),
            )
                .into_response()
        }
    }
}

/// A succeeded Charge for `invoice`, refunded by `amount_refunded` of `amount`.
fn charge_json(invoice: &str, amount: i64, amount_refunded: i64) -> Value {
    json!({
        "id": format!("ch_fake{}", short_id()),
        "object": "charge",
        "amount": amount,
        "amount_captured": amount,
        "amount_refunded": amount_refunded,
        "currency": "usd",
        "customer": "cus_fake",
        "invoice": invoice,
        "livemode": false,
        "paid": true,
        "refunded": amount_refunded == amount,
        "status": "succeeded",
        "balance_transaction": "txn_fake",
        "billing_details": { "address": { "city": null, "country": null, "line1": null, "line2": null, "postal_code": null, "state": null }, "email": null, "name": null, "phone": null },
        "calculated_statement_descriptor": null,
        "captured": true,
        "description": null,
        "disputed": false,
        "failure_code": null,
        "failure_message": null,
        "fraud_details": {},
        "metadata": {},
        "outcome": null,
        "payment_intent": null,
        "payment_method": "pm_fake",
        "payment_method_details": { "type": "card", "card": { "brand": "visa", "last4": "4242", "exp_month": 12, "exp_year": 2030, "country": "US", "funding": "credit" } },
        "receipt_url": null,
        "source": null,
        "statement_descriptor": null,
        "statement_descriptor_suffix": null,
        "created": unix_now(),
    })
}

// ---------------------------------------------------------------------------
// Webhook plumbing
// ---------------------------------------------------------------------------

/// An event about an object in namespace `account` (`None`: the platform
/// account). A connected event carries a top-level `account`.
fn build_event_in(account: Option<&str>, event_type: &str, object: Value) -> Value {
    let mut event = build_event(event_type, object);
    if let Some(a) = account {
        event["account"] = Value::String(a.to_string());
    }
    event
}

fn build_event(event_type: &str, object: Value) -> Value {
    json!({
        "id": format!("evt_fake{}", short_id()),
        "object": "event",
        "api_version": "2024-11-20.acacia",
        "created": unix_now(),
        "data": {
            "object": object,
        },
        "livemode": false,
        "pending_webhooks": 0,
        "request": { "id": null, "idempotency_key": null },
        "type": event_type,
    })
}

/// Send each event in turn, waiting for each delivery to finish. If the first
/// event cannot be delivered the rest are not sent: mm-core only creates its
/// row from that event, so later ones would update a row that does not exist.
/// A failed later delivery is logged and does not stop the rest. Never sleeps.
async fn send_in_order(state: &AppState, events: &[Value]) {
    send_in_order_with(events, |event| async move {
        send_signed_webhook(state, &event).await
    })
    .await;
}

type SendResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn send_in_order_with<F, Fut>(events: &[Value], mut send: F)
where
    F: FnMut(Value) -> Fut,
    Fut: std::future::Future<Output = SendResult>,
{
    for (i, event) in events.iter().enumerate() {
        let Err(e) = send(event.clone()).await else {
            continue;
        };
        let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("?");
        error!(error = %e, event_type, "failed to send webhook");
        if i == 0 {
            // Checkout-session and invoice events carry the id under
            // `subscription`; a subscription object carries it as `id`.
            let sub_id = event
                .pointer("/data/object/subscription")
                .or_else(|| event.pointer("/data/object/id"))
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            if events.len() > 1 {
                error!(
                    sub_id,
                    "first webhook not delivered; skipping the rest of the sequence"
                );
            } else {
                error!(sub_id, "webhook not delivered");
            }
            return;
        }
    }
}

async fn send_signed_webhook(
    state: &AppState,
    event: &Value,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let payload = serde_json::to_string(event)?;
    let ts = unix_now();
    let signed_payload = format!("{}.{}", ts, payload);

    // An event with a top-level `account` is about a connected account and
    // goes to the Connect endpoint when one is configured; otherwise (and for
    // platform events) to the platform endpoint.
    let (url, secret) = match (&state.connect_webhook_url, event.get("account")) {
        (Some(connect_url), Some(Value::String(_))) => {
            (connect_url.as_str(), state.connect_webhook_secret.as_str())
        }
        _ => (state.webhook_url.as_str(), state.webhook_secret.as_str()),
    };
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|e| format!("HMAC key error: {e}"))?;
    mac.update(signed_payload.as_bytes());
    let sig = hex::encode(mac.finalize().into_bytes());
    let header = format!("t={ts},v1={sig}");

    info!(
        url = %url,
        event_type = %event.get("type").and_then(|v| v.as_str()).unwrap_or("?"),
        event_id = %event.get("id").and_then(|v| v.as_str()).unwrap_or("?"),
        "sending signed webhook"
    );

    let res = state
        .http
        .post(url)
        .header("Content-Type", "application/json")
        .header("Stripe-Signature", header)
        .body(payload)
        .send()
        .await?;

    let status = res.status();
    let body = res.text().await.unwrap_or_default();
    if status.is_success() {
        info!(status = %status, "webhook delivered");
        Ok(())
    } else {
        // Callers that must know about delivery (the renewal sweeper) rely on
        // this being an Err; the others log it as a failed send.
        Err(format!("webhook delivery answered {status}: {body}").into())
    }
}

// ---------------------------------------------------------------------------
// LNURL-pay (LUD-06 + LUD-16) mock
// ---------------------------------------------------------------------------
//
// Lets local demos exercise the true-P2P Lightning path without a real
// Lightning Address. Configure a creator's lightning_address as
// `<name>@localhost:8787` (or whatever MM_FAKESTRIPE_LISTEN binds to).
//
// `mm-payment::lnurl::LnurlPayClient` will then resolve via the LUD-16
// well-known URL pattern, which now uses HTTP for `.localhost`/`.local`/
// `.test` domains and bare-loopback addresses.
//
// The "callback" returns a real, signed BOLT11 invoice (test signing key)
// for exactly the requested amount, committed to one well-known test
// preimage: SHA256("mm-fakeln-preimage") =
// d0cd6a95369f9073fd96a07c0aa2e8a641262b08aaddca2fbf3ef4ed99a48eb7.
// Demo/test flows "pay" by pasting that preimage into the proof field —
// mm-core's amount assertion, payment-hash extraction, and preimage
// verification all run for real. No actual Lightning settlement occurs.
//
// Two names behave like the wallet services a paid share link meets, with
// another preimage for each invoice (mm-core takes an invoice only once):
//   autopay@…  pays its invoices itself after 8 seconds and can be asked
//              whether one is paid (LUD-21);
//   silent@…   cannot be asked; the preimage of each invoice is in our log.

#[derive(serde::Deserialize)]
struct CallbackQuery {
    amount: u64,
    #[serde(default)]
    comment: Option<String>,
}

async fn fake_lnurl_metadata(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let _ = state; // unused — purely informational endpoint
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost:8787")
        .to_string();
    // Mirror mm-payment's `is_local_domain` (RFC 6761 special-use names go
    // plain HTTP): the metadata callback must use the same scheme the
    // LNURL client used to reach us, or wallets get an https:// URL for a
    // plain-HTTP demo server. In particular `*.test`/`*.local` docker
    // aliases (e.g. `fakestripe.test:8787`) are HTTP on both sides.
    let scheme = lnurl_callback_scheme(&host);
    let _ = uri;

    let callback = format!("{scheme}://{host}/_mm/fakeln/cb/{name}");
    let metadata_array =
        format!(r#"[["text/plain","Sats for {name}"],["text/identifier","{name}@{host}"]]"#);

    let body = json!({
        "callback": callback,
        // 0.0001 BTC max, 1 sat min — wide enough for any demo amount.
        "maxSendable": 10_000_000_000u64,
        "minSendable": 1_000u64,
        "metadata": metadata_array,
        "tag": "payRequest",
        "commentAllowed": 200u32,
    });

    info!(name = %name, "fakeln: returned LUD-06 metadata");
    (StatusCode::OK, axum::Json(body))
}

/// The preimage of invoices for every name but `autopay` and `silent`.
fn well_known_preimage() -> [u8; 32] {
    use sha2::Digest;
    Sha256::digest(b"mm-fakeln-preimage").into()
}

/// The preimage of one invoice of `autopay` or `silent`; `invoice` is `{made at}-{random}`.
fn preimage_of(invoice: &str) -> [u8; 32] {
    use sha2::Digest;
    Sha256::digest(format!("mm-fakeln-preimage:{invoice}")).into()
}

/// Build a real signed BOLT11 for `amount_msat`, committed to `preimage`. Amounts below the advertised 1_000 msat
/// minimum are clamped, mirroring what a real wallet service would do
/// at its own floor rather than issuing an unpayable invoice.
fn fake_bolt11(amount_msat: u64, preimage: [u8; 32]) -> String {
    use bitcoin::hashes::Hash as _;
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
    use sha2::Digest;

    let payment_hash_bytes: [u8; 32] = Sha256::digest(preimage).into();
    let payment_hash =
        bitcoin::hashes::sha256::Hash::from_slice(&payment_hash_bytes).expect("32-byte slice");
    let secret = SecretKey::from_slice(&[0x42; 32]).expect("test signing key");
    let secp = Secp256k1::new();

    InvoiceBuilder::new(Currency::Bitcoin)
        .description("mm-fakeln test invoice".to_string())
        .payment_hash(payment_hash)
        .payment_secret(PaymentSecret([0x11; 32]))
        .current_timestamp()
        .min_final_cltv_expiry_delta(144)
        .amount_milli_satoshis(amount_msat.max(1_000))
        .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &secret))
        .expect("build fake invoice")
        .to_string()
}

async fn fake_lnurl_callback(
    Path(name): Path<String>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(q): axum::extract::Query<CallbackQuery>,
) -> impl IntoResponse {
    // A real signed BOLT11 for the requested amount. "Pay" it in demos
    // by pasting its test preimage into the proof field.
    let invoice = format!("{}-{}", chrono::Utc::now().timestamp(), uuid::Uuid::new_v4().simple());
    let preimage = match name.as_str() {
        "autopay" | "silent" => preimage_of(&invoice),
        _ => well_known_preimage(),
    };
    let mut body = json!({
        "pr": fake_bolt11(q.amount, preimage),
        "routes": [],
        "successAction": {
            "tag": "message",
            "message": format!("Thanks for the sats, {name}!")
        }
    });
    if name == "autopay" {
        let host = headers
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost:8787");
        let scheme = lnurl_callback_scheme(host);
        body["verify"] = json!(format!("{scheme}://{host}/_mm/fakeln/verify/{invoice}"));
    }
    info!(name = %name, amount_msat = q.amount, comment = ?q.comment,
        preimage = %hex::encode(preimage), "fakeln: returned signed BOLT11");
    (StatusCode::OK, axum::Json(body))
}

/// LUD-21 for `autopay`: its invoices are paid 8 seconds after they were made.
async fn fake_lnurl_verify(Path(invoice): Path<String>) -> impl IntoResponse {
    let made_at = invoice.split('-').next().and_then(|t| t.parse::<i64>().ok());
    let Some(made_at) = made_at else {
        return axum::Json(json!({ "status": "ERROR", "reason": "Not found" }));
    };
    let settled = chrono::Utc::now().timestamp() >= made_at.saturating_add(8);
    let preimage = settled.then(|| hex::encode(preimage_of(&invoice)));
    axum::Json(json!({ "status": "OK", "settled": settled, "preimage": preimage }))
}

/// Scheme for the LNURL-pay callback URL for a given Host header value.
/// Mirrors `mm_payment::lnurl::types::LightningAddress::is_local_domain`:
/// anything the client treats as local must come back as `http`, or the
/// client will try TLS against this plain-HTTP demo server.
fn lnurl_callback_scheme(host: &str) -> &'static str {
    let bare = host.split(':').next().unwrap_or(host);
    if bare == "localhost"
        || bare == "127.0.0.1"
        || bare == "::1"
        || bare.ends_with(".localhost")
        || bare.ends_with(".local")
        || bare.ends_with(".test")
    {
        "http"
    } else {
        "https"
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

/// Stripe form encoding uses `prefix` + `key]` pairs, e.g. `metadata[key]=value`.
/// Lift those into a map keyed by `key`.
fn extract_bracketed(params: &HashMap<String, String>, prefix: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in params {
        if let Some(inner) = k.strip_prefix(prefix)
            && let Some(key) = inner.strip_suffix(']')
        {
            out.insert(key.to_string(), v.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_first_event_stops_the_sequence() {
        let events: Vec<Value> = ["checkout.session.completed", "invoice.paid", "x"]
            .iter()
            .map(|t| build_event(t, json!({"subscription": "sub_fakeX"})))
            .collect();
        let sent = std::sync::Mutex::new(Vec::new());
        send_in_order_with(&events, |e| {
            sent.lock()
                .unwrap()
                .push(e["type"].as_str().unwrap().to_string());
            async { Err("connection refused".into()) }
        })
        .await;
        assert_eq!(*sent.lock().unwrap(), ["checkout.session.completed"]);

        // a later failure does not stop the rest
        let sent = std::sync::Mutex::new(Vec::new());
        send_in_order_with(&events, |e| {
            let t = e["type"].as_str().unwrap().to_string();
            let fail = t == "invoice.paid";
            sent.lock().unwrap().push(t);
            async move { if fail { Err("boom".into()) } else { Ok(()) } }
        })
        .await;
        assert_eq!(sent.lock().unwrap().len(), 3);
    }

    #[test]
    fn charge_refunded_event_parses_as_a_stripe_charge() {
        let event = build_event("charge.refunded", charge_json("in_t", 500, 500));
        let event: stripe::Event = serde_json::from_value(event).unwrap();
        let stripe::EventObject::Charge(charge) = event.data.object else {
            panic!("expected a charge");
        };
        assert!(charge.refunded);
        assert_eq!(charge.invoice.unwrap().id().as_str(), "in_t");
    }

    #[test]
    fn partial_refund_is_not_marked_refunded() {
        let c = charge_json("in_t", 500, 200);
        assert_eq!(c["refunded"], false);
        assert_eq!(c["amount_refunded"], 200);
    }

    #[test]
    fn checkout_subscription_is_renewable() {
        let params: HashMap<String, String> = [
            ("line_items[0][price]", "price_tierA"),
            ("subscription_data[metadata][tier_id]", "tierA"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let Ok(s) = checkout_subscription("sub_fakeX", &params, None, 1_000_000) else {
            panic!("expected Ok");
        };
        assert!(s.renew);
        assert_eq!(s.status, store::FakeStatus::Active);
        assert_eq!(s.price_id, "price_tierA");
        assert_eq!(
            (s.current_period_start, s.current_period_end),
            (1_000_000, 3_592_000)
        );
        assert_eq!(s.metadata["tier_id"], "tierA");
    }

    /// A local webhook receiver: the session ids of the
    /// `checkout.session.completed` events it was sent.
    async fn completed_sessions_receiver() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let got = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = got.clone();
        let app = Router::new().route(
            "/hook",
            post(move |body: Bytes| {
                let sink = sink.clone();
                async move {
                    let event: Value = serde_json::from_slice(&body).unwrap();
                    if event["type"] == "checkout.session.completed" {
                        let id = event["data"]["object"]["id"].as_str().unwrap();
                        sink.lock().unwrap().push(id.to_string());
                    }
                    StatusCode::OK
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/hook"), got)
    }

    fn test_state(webhook_url: String, webhook_delay_ms: u64) -> Arc<AppState> {
        Arc::new(AppState {
            webhook_url,
            webhook_secret: "whsec_test".into(),
            connect_webhook_url: None,
            connect_webhook_secret: String::new(),
            webhook_delay_ms,
            http: reqwest::Client::new(),
            store: std::sync::Mutex::new(store::Store::open(None).unwrap()),
            webhook_order: tokio::sync::Mutex::new(()),
            checkout_sessions: std::sync::Mutex::new(HashMap::new()),
        })
    }

    async fn json_body(res: Response) -> Value {
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// A new subscription-mode session on the platform account; its id.
    async fn open_session(state: &Arc<AppState>) -> String {
        let params: HashMap<String, String> = [
            ("mode", "subscription"),
            ("line_items[0][price]", "price_fakeT"),
            ("success_url", "https://mm.example/ok"),
            ("cancel_url", "https://mm.example/cancel"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let res =
            create_checkout_session(State(state.clone()), HeaderMap::new(), Form(params)).await;
        assert_eq!(res.status(), StatusCode::OK);
        json_body(res).await["id"].as_str().unwrap().to_string()
    }

    async fn session_answer(res: Response) -> (StatusCode, Value) {
        let status = res.status();
        (status, json_body(res).await)
    }

    #[tokio::test]
    async fn expired_session_is_not_completed() {
        let (url, completed) = completed_sessions_receiver().await;
        let state = test_state(url, 300);
        let expired = open_session(&state).await;
        let paid = open_session(&state).await;

        // Another account does not see the session.
        let mut other = HeaderMap::new();
        other.insert("stripe-account", "acct_fakeOther".parse().unwrap());
        let res = expire_checkout_session(State(state.clone()), Path(expired.clone()), other).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        // Expired before its delayed completion.
        let res = expire_checkout_session(
            State(state.clone()),
            Path(expired.clone()),
            HeaderMap::new(),
        )
        .await;
        let (status, body) = session_answer(res).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let session: stripe::CheckoutSession = serde_json::from_value(body).unwrap();
        assert_eq!(session.status, Some(stripe::CheckoutSessionStatus::Expired));

        // The other session completes (the receiver works), the expired one never does.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !completed.lock().unwrap().contains(&paid) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the open session was never completed"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(*completed.lock().unwrap(), vec![paid.clone()]);

        // A paid session cannot be expired, and still reads paid, naming its subscription.
        let res =
            expire_checkout_session(State(state.clone()), Path(paid.clone()), HeaderMap::new())
                .await;
        let (status, body) = session_answer(res).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"]["type"], "invalid_request_error");
        let res =
            retrieve_checkout_session(State(state.clone()), Path(paid.clone()), HeaderMap::new())
                .await;
        let (status, body) = session_answer(res).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let session: stripe::CheckoutSession = serde_json::from_value(body).unwrap();
        assert_eq!(
            session.status,
            Some(stripe::CheckoutSessionStatus::Complete)
        );
        let sub = session
            .subscription
            .expect("a paid session names its subscription");
        assert!(sub.id().as_str().starts_with("sub_fake"));

        let res = retrieve_checkout_session(
            State(state.clone()),
            Path(expired.clone()),
            HeaderMap::new(),
        )
        .await;
        let session: stripe::CheckoutSession =
            serde_json::from_value(json_body(res).await).unwrap();
        assert_eq!(session.status, Some(stripe::CheckoutSessionStatus::Expired));
        assert!(session.subscription.is_none());

        let res = retrieve_checkout_session(
            State(state.clone()),
            Path("cs_fakeNope".into()),
            HeaderMap::new(),
        )
        .await;
        let (status, body) = session_answer(res).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "resource_missing");

        // Only the paid session started a subscription.
        let stored: Vec<String> = state
            .store
            .lock()
            .unwrap()
            .all()
            .map(|s| s.id.clone())
            .collect();
        assert_eq!(stored, vec![sub.id().as_str().to_string()]);
    }

    /// A session never reads `complete` before its subscription is in the
    /// store: a retrieve-then-cancel in between would get a 404 on the
    /// subscription, which is then stored active anyway and renews with no
    /// row behind it. The test holds the store (as a slow state-file write
    /// would) while the delayed completion runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paid_session_reads_complete_only_once_its_subscription_is_stored() {
        let state = test_state("http://127.0.0.1:9/nowhere".into(), 50);
        let id = open_session(&state).await;

        {
            let store = state.store.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the delayed completion never ran"
                );
                // Busy: the completion holds the session while it waits for the store.
                let Ok(sessions) = state.checkout_sessions.try_lock() else {
                    break;
                };
                assert_eq!(
                    sessions[&id].json["status"], "open",
                    "the session reads paid while its subscription is not stored"
                );
                drop(sessions);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(store.all().count(), 0);
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let sub = loop {
            let session = state.checkout_sessions.lock().unwrap()[&id].json.clone();
            if session["status"] == "complete" {
                break session["subscription"].as_str().unwrap().to_string();
            }
            assert!(std::time::Instant::now() < deadline, "never completed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(state.store.lock().unwrap().get(&sub).is_some());
    }

    #[test]
    fn callback_scheme_agrees_with_the_client_local_rule() {
        // Everything mm-payment treats as local (plain HTTP) must come
        // back http — otherwise the client tries TLS against this server.
        for host in [
            "localhost:8787",
            "127.0.0.1:8787",
            "svc.localhost:8787",
            "fakestripe.local:8787",
            "fakestripe.test:8787",
        ] {
            assert_eq!(lnurl_callback_scheme(host), "http", "{host}");
        }
        for host in ["example.com", "wallet.example:8080", "10.0.0.5:8787"] {
            assert_eq!(lnurl_callback_scheme(host), "https", "{host}");
        }
    }
}
