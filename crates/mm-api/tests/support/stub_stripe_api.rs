//! A recording stub of the Stripe API for the webhook and subscription tests.
//!
//! It answers the calls mm-core makes with `stripe::Client` (subscription
//! retrieve / update / cancel, invoice and charge retrieve, Checkout Session
//! expire / retrieve) from objects a test puts in it, in the JSON shapes
//! async-stripe accepts, and records every request (method, path, form
//! body). A test can make the next requests (of any method, or of one
//! method) fail with a Stripe 500, refuse them with a Stripe 400, answer
//! late, or hold one request until the test lets it go.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::oneshot;

#[derive(Debug, Clone)]
struct StubSubscription {
    status: String,
    cancel_at_period_end: bool,
    current_period_end: i64,
    price_id: String,
    canceled_at: Option<i64>,
    /// The connected account the object lives on; `None` = the platform account.
    account: Option<String>,
    /// Answered as `latest_invoice`; `None` leaves the field out, as
    /// mm-fakestripe does.
    latest_invoice: Option<String>,
}

/// (status, tax_behavior) answered by `GET /v1/tax/settings`.
type TaxAnswer = (String, Option<String>);

#[derive(Debug, Clone)]
struct StubCheckoutSession {
    /// `open`, `complete` or `expired`.
    status: String,
    /// The subscription a paid subscription-mode session started.
    subscription: Option<String>,
    /// The connected account the object lives on; `None` = the platform account.
    account: Option<String>,
}

#[derive(Default)]
struct Inner {
    subscriptions: Mutex<HashMap<String, StubSubscription>>,
    /// Invoice id -> (its account, its subscription id).
    invoices: Mutex<HashMap<String, (Option<String>, String)>>,
    /// Charge id -> (its account, its invoice id).
    charges: Mutex<HashMap<String, (Option<String>, String)>>,
    /// Counter behind the `acct_stub<n>` / `cs_stub<n>` ids.
    next_id: Mutex<u32>,
    fail_next: Mutex<usize>,
    /// HTTP method -> how many of its next requests fail, and with which
    /// status (500 `api_error` or 400 `invalid_request_error`).
    fail_next_on: Mutex<HashMap<String, (usize, StatusCode)>>,
    /// (method, path) of a request to hold, and its gate.
    holds: Mutex<Vec<(String, String, Gate)>>,
    delay_next: Mutex<Option<u64>>,
    requests: Mutex<Vec<(String, String, String)>>,
    /// Method, path and `Stripe-Account` header of every request.
    requests_with_account: Mutex<Vec<(String, String, Option<String>)>>,
    /// Price id -> the account it was created on.
    prices: Mutex<HashMap<String, Option<String>>>,
    /// (account, `Idempotency-Key`) -> the price id the first create with
    /// that key answered; a repeat answers the same id, as Stripe does.
    price_keys: Mutex<HashMap<(Option<String>, String), String>>,
    /// Path and `Idempotency-Key` of every request that carried one.
    idempotency_keys: Mutex<Vec<(String, String)>>,
    /// Account -> (status, tax_behavior) answered by `GET /v1/tax/settings`.
    tax_settings: Mutex<HashMap<Option<String>, TaxAnswer>>,
    /// Checkout Sessions a test put in, by id.
    checkout_sessions: Mutex<HashMap<String, StubCheckoutSession>>,
    /// Accounts whose owner disconnected them from the platform.
    lost_accounts: Mutex<Vec<String>>,
}

/// The stub's side of a held request: it says when the request arrived and
/// waits for the release.
struct Gate {
    reached: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// The test's side of a held request (see [`StubStripeApi::hold_next`]).
pub struct HeldRequest {
    reached: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

impl HeldRequest {
    /// Waits until the request has arrived at the stub (recorded, not yet
    /// answered).
    pub async fn reached(&mut self) {
        (&mut self.reached)
            .await
            .expect("the stub dropped the held request");
    }

    /// Lets the request be answered.
    pub fn release(self) {
        let _ = self.release.send(());
    }
}

#[derive(Clone)]
pub struct StubStripeApi {
    inner: Arc<Inner>,
    base: String,
}

impl StubStripeApi {
    /// Start a stub on an ephemeral port.
    pub async fn start() -> StubStripeApi {
        let inner = Arc::new(Inner::default());
        let app = axum::Router::new()
            .fallback(handle)
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub stripe");
        let addr = listener.local_addr().expect("stub stripe addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        StubStripeApi {
            inner,
            base: format!("http://{addr}/"),
        }
    }

    /// The base for `stripe::Client::from_url`; it ends in `/`.
    pub fn base(&self) -> String {
        self.base.clone()
    }

    /// A subscription on the platform account.
    pub fn put_subscription(
        &self,
        id: &str,
        status: &str,
        cancel_at_period_end: bool,
        current_period_end: i64,
        price_id: &str,
    ) {
        self.put_subscription_in(
            None,
            id,
            status,
            cancel_at_period_end,
            current_period_end,
            price_id,
        );
    }

    /// A subscription on `account` (`None` = the platform account). A request
    /// whose `Stripe-Account` header differs gets 404 `resource_missing`.
    pub fn put_subscription_in(
        &self,
        account: Option<&str>,
        id: &str,
        status: &str,
        cancel_at_period_end: bool,
        current_period_end: i64,
        price_id: &str,
    ) {
        self.inner.subscriptions.lock().unwrap().insert(
            id.to_string(),
            StubSubscription {
                status: status.to_string(),
                cancel_at_period_end,
                current_period_end,
                price_id: price_id.to_string(),
                canceled_at: None,
                account: account.map(str::to_string),
                latest_invoice: None,
            },
        );
    }

    /// Name `invoice` as the latest invoice of subscription `id`, as Stripe
    /// does once the subscription has generated it.
    pub fn set_latest_invoice(&self, id: &str, invoice: &str) {
        self.inner
            .subscriptions
            .lock()
            .unwrap()
            .get_mut(id)
            .unwrap_or_else(|| panic!("stub has no subscription {id}"))
            .latest_invoice = Some(invoice.to_string());
    }

    /// An invoice on the platform account.
    pub fn put_invoice(&self, id: &str, subscription: &str) {
        self.put_invoice_in(None, id, subscription);
    }

    pub fn put_invoice_in(&self, account: Option<&str>, id: &str, subscription: &str) {
        self.inner.invoices.lock().unwrap().insert(
            id.to_string(),
            (account.map(str::to_string), subscription.to_string()),
        );
    }

    /// A charge on the platform account.
    pub fn put_charge(&self, id: &str, invoice: &str) {
        self.put_charge_in(None, id, invoice);
    }

    pub fn put_charge_in(&self, account: Option<&str>, id: &str, invoice: &str) {
        self.inner.charges.lock().unwrap().insert(
            id.to_string(),
            (account.map(str::to_string), invoice.to_string()),
        );
    }

    /// What `GET /v1/tax/settings` answers on `account` (`None` = the
    /// platform account). Unset: status `pending`, no `tax_behavior`.
    pub fn set_tax_settings(
        &self,
        account: Option<&str>,
        status: &str,
        tax_behavior: Option<&str>,
    ) {
        self.inner.tax_settings.lock().unwrap().insert(
            account.map(str::to_string),
            (status.to_string(), tax_behavior.map(str::to_string)),
        );
    }

    /// A subscription-mode Checkout Session on `account` (`None` = the
    /// platform account) in `status` (`open`, `complete` or `expired`),
    /// naming `subscription` once paid. Expiring it answers like Stripe: an
    /// `open` session becomes `expired`, any other is refused with a 400.
    pub fn put_checkout_session_in(
        &self,
        account: Option<&str>,
        id: &str,
        status: &str,
        subscription: Option<&str>,
    ) {
        self.inner.checkout_sessions.lock().unwrap().insert(
            id.to_string(),
            StubCheckoutSession {
                status: status.to_string(),
                subscription: subscription.map(str::to_string),
                account: account.map(str::to_string),
            },
        );
    }

    /// The stored status of a Checkout Session the test put in.
    pub fn checkout_session_status(&self, id: &str) -> String {
        self.inner
            .checkout_sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|s| s.status.clone())
            .unwrap_or_else(|| panic!("stub has no checkout session {id}"))
    }

    /// The account a price created through the stub lives on (`None` outer =
    /// no such price).
    pub fn price_account(&self, id: &str) -> Option<Option<String>> {
        self.inner.prices.lock().unwrap().get(id).cloned()
    }

    /// From now on the platform has no access to `account`: its owner disconnected it. Every
    /// request on it or about it is refused like Stripe does.
    pub fn lose_account(&self, account: &str) {
        self.inner.lost_accounts.lock().unwrap().push(account.to_string());
    }

    /// The next `n` requests answer 500 with a Stripe `api_error` body.
    pub fn fail_next(&self, n: usize) {
        *self.inner.fail_next.lock().unwrap() = n;
    }

    /// The next `n` requests with HTTP `method` answer 500 like `fail_next`;
    /// requests with other methods are answered as usual.
    pub fn fail_next_on(&self, method: &str, n: usize) {
        self.inner
            .fail_next_on
            .lock()
            .unwrap()
            .insert(method.to_string(), (n, StatusCode::INTERNAL_SERVER_ERROR));
    }

    /// The next `n` requests with HTTP `method` are refused with a Stripe 400
    /// (`invalid_request_error`) and change nothing; requests with other
    /// methods are answered as usual.
    pub fn refuse_next_on(&self, method: &str, n: usize) {
        self.inner
            .fail_next_on
            .lock()
            .unwrap()
            .insert(method.to_string(), (n, StatusCode::BAD_REQUEST));
    }

    /// The next `method path` request is recorded, then held unanswered
    /// until the returned handle releases it.
    pub fn hold_next(&self, method: &str, path: &str) -> HeldRequest {
        let (reached_tx, reached_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        self.inner.holds.lock().unwrap().push((
            method.to_string(),
            path.to_string(),
            Gate {
                reached: reached_tx,
                release: release_rx,
            },
        ));
        HeldRequest {
            reached: reached_rx,
            release: release_tx,
        }
    }

    /// The next request is answered after `ms` milliseconds.
    pub fn delay_next(&self, ms: u64) {
        *self.inner.delay_next.lock().unwrap() = Some(ms);
    }

    /// Every request so far: (method, path, form body).
    pub fn idempotency_keys(&self) -> Vec<(String, String)> {
        self.inner.idempotency_keys.lock().unwrap().clone()
    }

    pub fn requests(&self) -> Vec<(String, String, String)> {
        self.inner.requests.lock().unwrap().clone()
    }

    /// Every request so far with its `Stripe-Account` header:
    /// (method, path, account).
    pub fn requests_with_account(&self) -> Vec<(String, String, Option<String>)> {
        self.inner.requests_with_account.lock().unwrap().clone()
    }

    /// The stored status of a subscription the test put in.
    pub fn subscription_status(&self, id: &str) -> String {
        self.inner
            .subscriptions
            .lock()
            .unwrap()
            .get(id)
            .map(|s| s.status.clone())
            .unwrap_or_else(|| panic!("stub has no subscription {id}"))
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Shaped like mm-fakestripe's `subscription_json`, plus `latest_invoice`
/// when the test set one.
fn subscription_json(id: &str, sub: &StubSubscription) -> Value {
    let created = sub.current_period_end - 30 * 86400;
    let mut json = json!({
        "id": id,
        "object": "subscription",
        "automatic_tax": { "enabled": false, "liability": null },
        "billing_cycle_anchor": created,
        "cancel_at_period_end": sub.cancel_at_period_end,
        "cancel_at": if sub.cancel_at_period_end { json!(sub.current_period_end) } else { Value::Null },
        "canceled_at": sub.canceled_at,
        "ended_at": sub.canceled_at,
        "collection_method": "charge_automatically",
        "created": created,
        "currency": "usd",
        "current_period_start": created,
        "current_period_end": sub.current_period_end,
        "customer": "cus_test",
        "items": {
            "object": "list",
            "data": [{
                "id": format!("si_{}", id.trim_start_matches("sub_")),
                "object": "subscription_item",
                "created": created,
                "quantity": 1,
                "subscription": id,
                "tax_rates": [],
                "price": {
                    "id": sub.price_id,
                    "object": "price",
                    "active": true,
                    "currency": "usd",
                    "livemode": false,
                    "type": "recurring",
                },
            }],
            "has_more": false,
            "url": format!("/v1/subscription_items?subscription={id}"),
        },
        "livemode": false,
        "metadata": {},
        "start_date": created,
        "status": sub.status,
    });
    if let Some(invoice) = &sub.latest_invoice {
        json["latest_invoice"] = json!(invoice);
    }
    json
}

/// Shaped like mm-fakestripe's `invoice_json`.
fn invoice_json(id: &str, subscription: &str) -> Value {
    let now = now();
    json!({
        "id": id,
        "object": "invoice",
        "customer": "cus_test",
        "subscription": subscription,
        "status": "paid",
        "paid": true,
        "currency": "usd",
        "created": now,
        "livemode": false,
        "hosted_invoice_url": format!("https://stub-stripe.local/invoices/{id}"),
        "period_start": now - 30 * 86400,
        "period_end": now,
    })
}

/// Shaped like the `charge_refunded` fixture in `subs_lifecycle_test.rs`.
fn charge_json(id: &str, invoice: &str) -> Value {
    json!({
        "id": id,
        "object": "charge",
        "amount": 500,
        "amount_captured": 500,
        "amount_refunded": 500,
        "currency": "usd",
        "customer": "cus_test",
        "invoice": invoice,
        "livemode": false,
        "paid": true,
        "refunded": true,
        "status": "succeeded",
        "balance_transaction": "txn_test",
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
        "payment_method": "pm_test",
        "payment_method_details": { "type": "card", "card": { "brand": "visa", "last4": "4242", "exp_month": 12, "exp_year": 2030, "country": "US", "funding": "credit" } },
        "receipt_url": null,
        "source": null,
        "statement_descriptor": null,
        "statement_descriptor_suffix": null,
        "created": now(),
    })
}

fn next_id(stub: &Inner) -> u32 {
    let mut n = stub.next_id.lock().unwrap();
    *n += 1;
    *n
}

fn form_field(form: &str, key: &str) -> Option<String> {
    url::form_urlencoded::parse(form.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

/// A freshly created account: not yet able to take charges.
fn account_json(id: &str, kind: &str) -> Value {
    json!({
        "id": id,
        "object": "account",
        "type": kind,
        "charges_enabled": false,
        "details_submitted": false,
        "payouts_enabled": false,
        "livemode": false,
        "metadata": {},
    })
}

fn checkout_session_json(id: &str) -> Value {
    json!({
        "id": id,
        "object": "checkout.session",
        "url": format!("https://stub.example/checkout/{id}"),
        "automatic_tax": { "enabled": false, "liability": null, "status": null },
        "created": now(),
        "custom_fields": [],
        "custom_text": {
            "after_submit": null,
            "shipping_address": null,
            "submit": null,
            "terms_of_service_acceptance": null,
        },
        "expires_at": now() + 86400,
        "livemode": false,
        "metadata": {},
        "mode": "payment",
        "payment_method_types": ["card"],
        "payment_status": "unpaid",
        "shipping_options": [],
        "status": "open",
    })
}

/// A stored subscription-mode session, in its current status.
fn stored_checkout_session_json(id: &str, session: &StubCheckoutSession) -> Value {
    let mut json = checkout_session_json(id);
    json["mode"] = json!("subscription");
    json["status"] = json!(session.status);
    json["url"] = Value::Null;
    if session.status == "complete" {
        json["payment_status"] = json!("paid");
    }
    json["subscription"] = json!(session.subscription);
    json
}

fn price_json(id: &str, form: &str) -> Value {
    json!({
        "id": id,
        "object": "price",
        "active": true,
        "created": now(),
        "currency": form_field(form, "currency").unwrap_or_else(|| "usd".to_string()),
        "livemode": false,
        "metadata": {},
        "recurring": { "interval": "month", "interval_count": 1, "usage_type": "licensed" },
        "type": "recurring",
        "unit_amount": form_field(form, "unit_amount").and_then(|v| v.parse::<i64>().ok()),
    })
}

fn tax_settings_json(status: &str, tax_behavior: Option<&str>) -> Value {
    json!({
        "object": "tax.settings",
        "defaults": { "tax_behavior": tax_behavior, "tax_code": null },
        "livemode": false,
        "status": status,
    })
}

fn stripe_error(status: StatusCode, error: Value) -> Response {
    (status, axum::Json(json!({ "error": error }))).into_response()
}

fn no_such(kind: &str, id: &str) -> Response {
    stripe_error(
        StatusCode::NOT_FOUND,
        json!({
            "type": "invalid_request_error",
            "code": "resource_missing",
            "message": format!("No such {kind}: '{id}'"),
        }),
    )
}

async fn handle(State(stub): State<Arc<Inner>>, req: Request<Body>) -> Response {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let account = req
        .headers()
        .get("stripe-account")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let idempotency_key = req
        .headers()
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Some(key) = &idempotency_key {
        stub.idempotency_keys
            .lock()
            .unwrap()
            .push((path.clone(), key.clone()));
    }
    let bytes = axum::body::to_bytes(req.into_body(), 1_000_000)
        .await
        .unwrap_or_default();
    let form = String::from_utf8_lossy(&bytes).into_owned();
    stub.requests
        .lock()
        .unwrap()
        .push((method.clone(), path.clone(), form.clone()));
    stub.requests_with_account.lock().unwrap().push((
        method.clone(),
        path.clone(),
        account.clone(),
    ));

    let gate = {
        let mut holds = stub.holds.lock().unwrap();
        holds
            .iter()
            .position(|(m, p, _)| *m == method && *p == path)
            .map(|i| holds.remove(i).2)
    };
    if let Some(gate) = gate {
        let _ = gate.reached.send(());
        let _ = gate.release.await;
    }

    let asked_about = path.strip_prefix("/v1/accounts/").map(str::to_string);
    let lost = |a: &Option<String>| {
        a.as_ref().is_some_and(|a| stub.lost_accounts.lock().unwrap().contains(a))
    };
    if lost(&account) || lost(&asked_about) {
        return stripe_error(
            StatusCode::FORBIDDEN,
            json!({ "type": "invalid_request_error", "code": "account_invalid",
                    "message": "The provided key does not have access to the account" }),
        );
    }

    let delay = stub.delay_next.lock().unwrap().take();
    if let Some(ms) = delay {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }
    {
        let mut left = stub.fail_next.lock().unwrap();
        if *left > 0 {
            *left -= 1;
            return stripe_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "type": "api_error", "message": "stub failure" }),
            );
        }
    }
    {
        let mut by_method = stub.fail_next_on.lock().unwrap();
        if let Some((left, status)) = by_method.get_mut(method.as_str())
            && *left > 0
        {
            *left -= 1;
            return if *status == StatusCode::INTERNAL_SERVER_ERROR {
                stripe_error(
                    *status,
                    json!({ "type": "api_error", "message": "stub failure" }),
                )
            } else {
                stripe_error(
                    *status,
                    json!({ "type": "invalid_request_error", "message": "stub refusal" }),
                )
            };
        }
    }

    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method.as_str(), segments.as_slice()) {
        ("GET" | "POST" | "DELETE", ["v1", "subscriptions", id]) => {
            let mut subs = stub.subscriptions.lock().unwrap();
            let Some(sub) = subs.get_mut(*id).filter(|s| s.account == account) else {
                return no_such("subscription", id);
            };
            if method == "POST" {
                let field = url::form_urlencoded::parse(form.as_bytes())
                    .find(|(k, _)| k == "cancel_at_period_end")
                    .map(|(_, v)| v.into_owned());
                if let Some(v) = field {
                    sub.cancel_at_period_end = v == "true";
                }
            } else if method == "DELETE" {
                sub.status = "canceled".to_string();
                sub.cancel_at_period_end = false;
                sub.canceled_at = Some(now());
            }
            axum::Json(subscription_json(id, sub)).into_response()
        }
        ("GET", ["v1", "invoices", id]) => match stub.invoices.lock().unwrap().get(*id) {
            Some((owner, subscription)) if *owner == account => {
                axum::Json(invoice_json(id, subscription)).into_response()
            }
            _ => no_such("invoice", id),
        },
        ("GET", ["v1", "charges", id]) => match stub.charges.lock().unwrap().get(*id) {
            Some((owner, invoice)) if *owner == account => {
                axum::Json(charge_json(id, invoice)).into_response()
            }
            _ => no_such("charge", id),
        },
        ("POST", ["v1", "accounts"]) => {
            let kind = form_field(&form, "type").unwrap_or_else(|| "standard".to_string());
            let n = next_id(&stub);
            axum::Json(account_json(&format!("acct_stub{n}"), &kind)).into_response()
        }
        ("POST", ["v1", "account_links"]) => {
            let Some(acct) = form_field(&form, "account") else {
                return stripe_error(
                    StatusCode::BAD_REQUEST,
                    json!({ "type": "invalid_request_error", "message": "Missing required param: account." }),
                );
            };
            axum::Json(json!({
                "object": "account_link",
                "created": now(),
                "expires_at": now() + 300,
                "url": format!("https://stub.example/onboard/{acct}"),
            }))
            .into_response()
        }
        ("POST", ["v1", "checkout", "sessions"]) => {
            let n = next_id(&stub);
            axum::Json(checkout_session_json(&format!("cs_stub{n}"))).into_response()
        }
        ("GET", ["v1", "checkout", "sessions", id]) => {
            let sessions = stub.checkout_sessions.lock().unwrap();
            match sessions.get(*id).filter(|s| s.account == account) {
                Some(session) => {
                    axum::Json(stored_checkout_session_json(id, session)).into_response()
                }
                None => no_such("checkout.session", id),
            }
        }
        ("POST", ["v1", "checkout", "sessions", id, "expire"]) => {
            let mut sessions = stub.checkout_sessions.lock().unwrap();
            let Some(session) = sessions.get_mut(*id).filter(|s| s.account == account) else {
                return no_such("checkout.session", id);
            };
            if session.status != "open" {
                return stripe_error(
                    StatusCode::BAD_REQUEST,
                    json!({
                        "type": "invalid_request_error",
                        "message": format!(
                            "Only Checkout Sessions with a status of `open` can be expired; this one is `{}`.",
                            session.status
                        ),
                    }),
                );
            }
            session.status = "expired".to_string();
            axum::Json(stored_checkout_session_json(id, session)).into_response()
        }
        ("POST", ["v1", "prices"]) => {
            if let Some(key) = &idempotency_key
                && let Some(id) = stub
                    .price_keys
                    .lock()
                    .unwrap()
                    .get(&(account.clone(), key.clone()))
            {
                return axum::Json(price_json(id, &form)).into_response();
            }
            let id = format!("price_stub{}", next_id(&stub));
            if let Some(key) = idempotency_key {
                stub.price_keys
                    .lock()
                    .unwrap()
                    .insert((account.clone(), key), id.clone());
            }
            stub.prices.lock().unwrap().insert(id.clone(), account);
            axum::Json(price_json(&id, &form)).into_response()
        }
        ("GET", ["v1", "tax", "settings"]) => {
            let (status, behavior) = stub
                .tax_settings
                .lock()
                .unwrap()
                .get(&account)
                .cloned()
                .unwrap_or_else(|| ("pending".to_string(), None));
            axum::Json(tax_settings_json(&status, behavior.as_deref())).into_response()
        }
        _ => stripe_error(
            StatusCode::NOT_FOUND,
            json!({
                "type": "invalid_request_error",
                "message": format!("Unrecognized request URL ({method}: {path})"),
            }),
        ),
    }
}

/// async-stripe deserialises strictly: each shape the stub answers with must
/// parse into its `stripe::` type, or the client reports a JSON error.
#[test]
fn stub_shapes_parse_into_stripe_types() {
    let sub = StubSubscription {
        status: "past_due".into(),
        cancel_at_period_end: true,
        current_period_end: 1_700_000_000,
        price_id: "price_test".into(),
        canceled_at: Some(1_699_000_000),
        account: None,
        latest_invoice: None,
    };
    let parsed: stripe::Subscription =
        serde_json::from_value(subscription_json("sub_test_shape", &sub)).expect("subscription");
    assert_eq!(parsed.status, stripe::SubscriptionStatus::PastDue);
    assert!(parsed.cancel_at_period_end);
    assert_eq!(parsed.current_period_end, 1_700_000_000);
    let price = parsed.items.data[0].price.as_ref().expect("item price");
    assert_eq!(price.id.as_str(), "price_test");
    assert!(parsed.latest_invoice.is_none());

    let with_latest = StubSubscription {
        latest_invoice: Some("in_test_latest".into()),
        ..sub
    };
    let parsed: stripe::Subscription =
        serde_json::from_value(subscription_json("sub_test_shape", &with_latest))
            .expect("subscription with latest_invoice");
    let latest = parsed.latest_invoice.as_ref().expect("latest_invoice");
    assert_eq!(latest.id().as_str(), "in_test_latest");

    let invoice: stripe::Invoice =
        serde_json::from_value(invoice_json("in_test_shape", "sub_test_shape")).expect("invoice");
    let invoice_sub = invoice.subscription.as_ref().expect("invoice subscription");
    assert_eq!(invoice_sub.id().as_str(), "sub_test_shape");

    let charge: stripe::Charge =
        serde_json::from_value(charge_json("ch_test_shape", "in_test_shape")).expect("charge");
    let charge_invoice = charge.invoice.as_ref().expect("charge invoice");
    assert_eq!(charge_invoice.id().as_str(), "in_test_shape");
}

/// The shapes the stub answers account and checkout calls with parse too.
#[test]
fn account_and_checkout_shapes_parse_into_stripe_types() {
    let account: stripe::Account =
        serde_json::from_value(account_json("acct_stub1", "standard")).expect("account");
    assert_eq!(account.id.as_str(), "acct_stub1");
    assert_eq!(account.type_, Some(stripe::AccountType::Standard));
    let session: stripe::CheckoutSession =
        serde_json::from_value(checkout_session_json("cs_stub1")).expect("checkout session");
    assert_eq!(session.id.as_str(), "cs_stub1");
    assert!(session.url.is_some());

    let paid = StubCheckoutSession {
        status: "complete".into(),
        subscription: Some("sub_test_paid".into()),
        account: None,
    };
    let session: stripe::CheckoutSession =
        serde_json::from_value(stored_checkout_session_json("cs_test_paid", &paid))
            .expect("paid checkout session");
    assert_eq!(
        session.status,
        Some(stripe::CheckoutSessionStatus::Complete)
    );
    let sub = session.subscription.as_ref().expect("session subscription");
    assert_eq!(sub.id().as_str(), "sub_test_paid");
    let expired = StubCheckoutSession {
        status: "expired".into(),
        subscription: None,
        account: None,
    };
    let session: stripe::CheckoutSession =
        serde_json::from_value(stored_checkout_session_json("cs_test_gone", &expired))
            .expect("expired checkout session");
    assert_eq!(session.status, Some(stripe::CheckoutSessionStatus::Expired));
    assert!(session.subscription.is_none());
}

/// The answers go through a real `stripe::Client`: objects parse, an unknown
/// id is a Stripe 404 (`resource_missing`), `fail_next` is a Stripe 500, and
/// the form field of an update lands.
#[tokio::test]
async fn stub_answers_through_the_stripe_client() {
    let stub = StubStripeApi::start().await;
    let client = stripe::Client::from_url(stub.base().as_str(), "sk_test_stub");
    stub.put_subscription("sub_test_rt", "active", false, 1_700_000_000, "price_rt");
    stub.put_invoice("in_test_rt", "sub_test_rt");
    stub.put_charge("ch_test_rt", "in_test_rt");
    let sid: stripe::SubscriptionId = "sub_test_rt".parse().unwrap();

    let sub = stripe::Subscription::retrieve(&client, &sid, &[])
        .await
        .expect("retrieve");
    assert_eq!(sub.status, stripe::SubscriptionStatus::Active);
    let invoice = stripe::Invoice::retrieve(&client, &"in_test_rt".parse().unwrap(), &[])
        .await
        .expect("invoice");
    assert_eq!(invoice.id.as_str(), "in_test_rt");
    let charge = stripe::Charge::retrieve(&client, &"ch_test_rt".parse().unwrap(), &[])
        .await
        .expect("charge");
    assert_eq!(charge.id.as_str(), "ch_test_rt");

    let missing: stripe::SubscriptionId = "sub_test_missing".parse().unwrap();
    match stripe::Subscription::retrieve(&client, &missing, &[]).await {
        Err(stripe::StripeError::Stripe(req)) => {
            assert_eq!(req.http_status, 404);
            assert_eq!(req.code, Some(stripe::ErrorCode::ResourceMissing));
        }
        other => panic!("unknown id: expected a Stripe 404, got {other:?}"),
    }

    stub.fail_next(1);
    match stripe::Subscription::retrieve(&client, &sid, &[]).await {
        Err(stripe::StripeError::Stripe(req)) => assert_eq!(req.http_status, 500),
        other => panic!("fail_next: expected a Stripe 500, got {other:?}"),
    }

    let params = stripe::UpdateSubscription {
        cancel_at_period_end: Some(true),
        ..Default::default()
    };
    let updated = stripe::Subscription::update(&client, &sid, params)
        .await
        .expect("update");
    assert!(updated.cancel_at_period_end);
    let canceled =
        stripe::Subscription::cancel(&client, &sid, stripe::CancelSubscription::default())
            .await
            .expect("cancel");
    assert_eq!(canceled.status, stripe::SubscriptionStatus::Canceled);
    assert_eq!(stub.subscription_status("sub_test_rt"), "canceled");

    let reqs = stub.requests();
    let gets = reqs
        .iter()
        .filter(|(m, p, _)| m == "GET" && p == "/v1/subscriptions/sub_test_rt")
        .count();
    assert_eq!(gets, 2, "one ok and one failed retrieve: {reqs:?}");
    assert!(
        reqs.iter()
            .any(|(m, _, body)| m == "POST" && body.contains("cancel_at_period_end=true")),
        "the update's form body is recorded: {reqs:?}"
    );
}
