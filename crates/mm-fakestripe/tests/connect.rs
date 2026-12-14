//! Connected-account namespaces: `Stripe-Account` selects where an object
//! lives, Standard accounts report their controller, prices honour
//! idempotency keys, and events about connected objects carry `account` and go
//! to the Connect webhook endpoint.

mod common;

use axum::{Router, body::Bytes, extract::State, http::HeaderMap, http::StatusCode, routing::post};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const CONNECT_SECRET: &str = "whsec_connectconnectconnectconnect00";

/// A webhook sink that checks the signature against its own secret and keeps
/// the raw JSON of every accepted delivery. `bad_signatures` counts deliveries
/// signed with some other secret.
struct RawReceiver {
    url: String,
    events: Arc<Mutex<Vec<Value>>>,
    bad_signatures: Arc<Mutex<usize>>,
    attempts: Arc<Mutex<usize>>,
}

#[derive(Clone)]
struct RawState {
    secret: String,
    events: Arc<Mutex<Vec<Value>>>,
    bad: Arc<Mutex<usize>>,
    attempts: Arc<Mutex<usize>>,
}

async fn raw_receive(State(st): State<RawState>, headers: HeaderMap, body: Bytes) -> StatusCode {
    *st.attempts.lock().unwrap() += 1;
    let sig = headers
        .get("stripe-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let mut ts = "";
    let mut v1 = "";
    for part in sig.split(',') {
        if let Some(t) = part.strip_prefix("t=") {
            ts = t;
        }
        if let Some(s) = part.strip_prefix("v1=") {
            v1 = s;
        }
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(st.secret.as_bytes()).unwrap();
    mac.update(ts.as_bytes());
    mac.update(b".");
    mac.update(&body);
    if hex::encode(mac.finalize().into_bytes()) != v1 {
        *st.bad.lock().unwrap() += 1;
        return StatusCode::BAD_REQUEST;
    }
    st.events
        .lock()
        .unwrap()
        .push(serde_json::from_slice(&body).unwrap());
    StatusCode::OK
}

async fn raw_receiver(secret: &str) -> RawReceiver {
    let st = RawState {
        secret: secret.to_string(),
        events: Default::default(),
        bad: Default::default(),
        attempts: Default::default(),
    };
    let app = Router::new()
        .route("/", post(raw_receive))
        .with_state(st.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    RawReceiver {
        url,
        events: st.events,
        bad_signatures: st.bad,
        attempts: st.attempts,
    }
}

impl RawReceiver {
    fn types(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| e["type"].as_str().unwrap().to_string())
            .collect()
    }

    async fn wait_for(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.events.lock().unwrap().len() < n {
            assert!(
                Instant::now() < deadline,
                "wanted {n} events, got {:?}",
                self.types()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn of_type(&self, t: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == t)
            .cloned()
            .collect()
    }
}

/// A fake wired to a platform sink and a Connect sink with different secrets.
async fn two_endpoint_fake(extra: &[(&str, &str)]) -> (common::Fake, RawReceiver, RawReceiver) {
    let platform = raw_receiver(common::SECRET).await;
    let connect = raw_receiver(CONNECT_SECRET).await;
    let mut env = vec![
        ("MM_FAKESTRIPE_WEBHOOK_URL", platform.url.as_str()),
        ("MM_FAKESTRIPE_CONNECT_WEBHOOK_URL", connect.url.as_str()),
        ("MM_FAKESTRIPE_CONNECT_WEBHOOK_SECRET", CONNECT_SECRET),
    ];
    env.extend_from_slice(extra);
    let fake = common::spawn_fake(&env).await;
    (fake, platform, connect)
}

fn http() -> reqwest::Client {
    reqwest::Client::new()
}

async fn post_form(
    f: &common::Fake,
    path: &str,
    account: Option<&str>,
    idempotency_key: Option<&str>,
    form: &[(&str, &str)],
) -> reqwest::Response {
    let mut req = http().post(format!("{}{path}", f.base)).form(form);
    if let Some(a) = account {
        req = req.header("Stripe-Account", a);
    }
    if let Some(k) = idempotency_key {
        req = req.header("Idempotency-Key", k);
    }
    req.send().await.unwrap()
}

async fn create_price(f: &common::Fake, account: Option<&str>, key: Option<&str>) -> Value {
    let r = post_form(
        f,
        "/v1/prices",
        account,
        key,
        &[
            ("unit_amount", "500"),
            ("currency", "usd"),
            ("recurring[interval]", "month"),
            ("product_data[name]", "Tier"),
        ],
    )
    .await;
    assert_eq!(r.status(), 200);
    r.json().await.unwrap()
}

async fn subscription_checkout(
    f: &common::Fake,
    account: Option<&str>,
    price: &str,
) -> reqwest::Response {
    post_form(
        f,
        "/v1/checkout/sessions",
        account,
        None,
        &[
            ("mode", "subscription"),
            ("line_items[0][price]", price),
            ("line_items[0][quantity]", "1"),
            ("success_url", "https://x.test/ok"),
            ("subscription_data[metadata][subscription_id]", "s-1"),
        ],
    )
    .await
}

#[tokio::test]
async fn standard_account_reports_controller() {
    let fake = common::spawn_fake(&[]).await;
    let r = post_form(&fake, "/v1/accounts", None, None, &[("type", "standard")]).await;
    assert_eq!(r.status(), 200);
    let created: Value = r.json().await.unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["type"], "standard");
    let got: Value = http()
        .get(format!("{}/v1/accounts/{id}", fake.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for acct in [&created, &got] {
        assert_eq!(acct["type"], "standard");
        let c = &acct["controller"];
        assert_eq!(c["losses"]["payments"], "stripe");
        assert_eq!(c["fees"]["payer"], "account");
        assert_eq!(c["requirement_collection"], "stripe");
        assert_eq!(c["stripe_dashboard"]["type"], "full");
    }
    // async-stripe still reads the account.
    let a = stripe::Account::retrieve(&fake.client, &id.parse().unwrap(), &[])
        .await
        .unwrap();
    assert_eq!(a.id.as_str(), id);
}

#[tokio::test]
async fn express_account_keeps_express_type() {
    let fake = common::spawn_fake(&[]).await;
    let created: Value = post_form(&fake, "/v1/accounts", None, None, &[("type", "express")])
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(created["type"], "express");
}

#[tokio::test]
async fn objects_are_namespaced() {
    let fake = common::spawn_fake(&[]).await;
    let seeded = common::seed(
        &fake,
        json!({"id":"sub_fakeNs","customer":"cus_fakeNs","price":"price_x","status":"active",
            "current_period_end":1_900_000_000_i64,"account":"acct_a"}),
    )
    .await;
    assert_eq!(seeded.status(), 201);
    let url = format!("{}/v1/subscriptions/sub_fakeNs", fake.base);

    let no_header = http().get(&url).send().await.unwrap();
    assert_eq!(no_header.status(), 404);
    let body: Value = no_header.json().await.unwrap();
    assert_eq!(body["error"]["code"], "resource_missing");
    let other = http()
        .get(&url)
        .header("Stripe-Account", "acct_b")
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), 404);
    let own = http()
        .get(&url)
        .header("Stripe-Account", "acct_a")
        .send()
        .await
        .unwrap();
    assert_eq!(own.status(), 200);

    // Update and cancel from another namespace do not touch it.
    let upd = http()
        .post(&url)
        .form(&[("cancel_at_period_end", "true")])
        .send()
        .await
        .unwrap();
    assert_eq!(upd.status(), 404);
    let del = http().delete(&url).send().await.unwrap();
    assert_eq!(del.status(), 404);
    let still: Value = http()
        .get(&url)
        .header("Stripe-Account", "acct_a")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(still["status"], "active");
    assert_eq!(still["cancel_at_period_end"], false);

    // And the owner can cancel it.
    let del = http()
        .delete(&url)
        .header("Stripe-Account", "acct_a")
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 200);
}

#[tokio::test]
async fn platform_subscription_is_invisible_to_a_connected_namespace() {
    let fake = common::spawn_fake(&[]).await;
    common::seed(
        &fake,
        json!({"id":"sub_fakePlat","customer":"cus_x","price":"price_x","status":"active",
            "current_period_end":1_900_000_000_i64}),
    )
    .await;
    let r = http()
        .get(format!("{}/v1/subscriptions/sub_fakePlat", fake.base))
        .header("Stripe-Account", "acct_a")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
}

#[tokio::test]
async fn connected_checkout_refuses_unknown_price() {
    let fake = common::spawn_fake(&[]).await;
    let r = subscription_checkout(&fake, Some("acct_a"), "price_unknown").await;
    assert_eq!(r.status(), 400);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["code"], "resource_missing");
    assert_eq!(body["error"]["param"], "line_items[0][price]");

    // A price made on another account does not count.
    let other = create_price(&fake, Some("acct_b"), None).await;
    let r = subscription_checkout(&fake, Some("acct_a"), other["id"].as_str().unwrap()).await;
    assert_eq!(r.status(), 400);

    // The platform namespace still accepts any id.
    let r = subscription_checkout(&fake, None, "price_unknown").await;
    assert_eq!(r.status(), 200);

    // The account's own price works.
    let own = create_price(&fake, Some("acct_a"), None).await;
    let r = subscription_checkout(&fake, Some("acct_a"), own["id"].as_str().unwrap()).await;
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn prices_are_stored_per_namespace() {
    let fake = common::spawn_fake(&[]).await;
    let p = create_price(&fake, Some("acct_a"), None).await;
    assert!(p["id"].as_str().unwrap().starts_with("price_fake"));
    assert_eq!(p["unit_amount"], 500);
    assert_eq!(p["currency"], "usd");
    assert_eq!(p["recurring"]["interval"], "month");
    let parsed: stripe::Price = serde_json::from_value(p).unwrap();
    assert_eq!(parsed.unit_amount, Some(500));
}

#[tokio::test]
async fn price_create_requires_amount_and_currency() {
    let fake = common::spawn_fake(&[]).await;
    let r = post_form(&fake, "/v1/prices", Some("acct_a"), None, &[]).await;
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn price_create_is_idempotent_per_namespace_and_key() {
    let fake = common::spawn_fake(&[]).await;
    let a1 = create_price(&fake, Some("acct_a"), Some("k1")).await;
    let a2 = create_price(&fake, Some("acct_a"), Some("k1")).await;
    assert_eq!(a1["id"], a2["id"]);
    let a3 = create_price(&fake, Some("acct_a"), Some("k2")).await;
    assert_ne!(a1["id"], a3["id"]);
    // The same key on another account is another price.
    let b = create_price(&fake, Some("acct_b"), Some("k1")).await;
    assert_ne!(a1["id"], b["id"]);
    let platform = create_price(&fake, None, Some("k1")).await;
    assert_ne!(a1["id"], platform["id"]);
    assert_ne!(b["id"], platform["id"]);
    // No key: every call makes a new price.
    let n1 = create_price(&fake, Some("acct_a"), None).await;
    let n2 = create_price(&fake, Some("acct_a"), None).await;
    assert_ne!(n1["id"], n2["id"]);
}

#[tokio::test]
async fn connected_events_go_to_connect_url_with_account() {
    let (fake, platform, connect) = two_endpoint_fake(&[]).await;
    let price = create_price(&fake, Some("acct_a"), None).await;
    let r = subscription_checkout(&fake, Some("acct_a"), price["id"].as_str().unwrap()).await;
    assert_eq!(r.status(), 200);
    connect.wait_for(3).await;
    let completed = connect.of_type("checkout.session.completed");
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0]["account"], "acct_a");
    for t in ["invoice.paid", "customer.subscription.updated"] {
        let e = connect.of_type(t);
        assert_eq!(e.len(), 1, "{t}");
        assert_eq!(e[0]["account"], "acct_a");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*platform.attempts.lock().unwrap(), 0);
    assert_eq!(*connect.bad_signatures.lock().unwrap(), 0);
}

#[tokio::test]
async fn connected_payment_checkout_goes_to_connect_url() {
    let (fake, platform, connect) = two_endpoint_fake(&[]).await;
    let r = post_form(
        &fake,
        "/v1/checkout/sessions",
        Some("acct_a"),
        None,
        &[("mode", "payment"), ("success_url", "https://x.test/ok")],
    )
    .await;
    assert_eq!(r.status(), 200);
    connect.wait_for(1).await;
    assert_eq!(
        connect.of_type("checkout.session.completed")[0]["account"],
        "acct_a"
    );
    assert_eq!(*platform.attempts.lock().unwrap(), 0);
}

#[tokio::test]
async fn platform_events_unchanged_and_carry_no_account() {
    let (fake, platform, connect) = two_endpoint_fake(&[]).await;
    let r = post_form(
        &fake,
        "/v1/checkout/sessions",
        None,
        None,
        &[("mode", "payment"), ("success_url", "https://x.test/ok")],
    )
    .await;
    assert_eq!(r.status(), 200);
    platform.wait_for(1).await;
    let e = &platform.of_type("checkout.session.completed")[0];
    assert!(e.get("account").is_none());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*connect.attempts.lock().unwrap(), 0);
    assert_eq!(*platform.bad_signatures.lock().unwrap(), 0);
}

#[tokio::test]
async fn account_events_go_to_connect_url_with_the_account_id() {
    let (fake, platform, connect) = two_endpoint_fake(&[]).await;
    let created: Value = post_form(&fake, "/v1/accounts", None, None, &[("type", "standard")])
        .await
        .json()
        .await
        .unwrap();
    connect.wait_for(1).await;
    let e = &connect.of_type("account.updated")[0];
    assert_eq!(e["account"], created["id"]);
    assert_eq!(e["data"]["object"]["id"], created["id"]);
    assert_eq!(*platform.attempts.lock().unwrap(), 0);
}

#[tokio::test]
async fn without_a_connect_url_connected_events_use_the_platform_endpoint() {
    let platform = raw_receiver(common::SECRET).await;
    let fake = common::spawn_fake(&[("MM_FAKESTRIPE_WEBHOOK_URL", &platform.url)]).await;
    let created: Value = post_form(&fake, "/v1/accounts", None, None, &[("type", "standard")])
        .await
        .json()
        .await
        .unwrap();
    platform.wait_for(1).await;
    let e = &platform.of_type("account.updated")[0];
    assert_eq!(e["account"], created["id"]);
    assert_eq!(*platform.bad_signatures.lock().unwrap(), 0);

    // A connected checkout does the same.
    let price = create_price(&fake, Some("acct_a"), None).await;
    subscription_checkout(&fake, Some("acct_a"), price["id"].as_str().unwrap()).await;
    platform.wait_for(4).await;
    assert_eq!(
        platform.of_type("checkout.session.completed")[0]["account"],
        "acct_a"
    );
    assert_eq!(*platform.bad_signatures.lock().unwrap(), 0);
}

#[tokio::test]
async fn deauthorize_hook_sends_event() {
    let (fake, platform, connect) = two_endpoint_fake(&[]).await;
    let r = post_form(
        &fake,
        "/_mm/deauthorize",
        None,
        None,
        &[("account", "acct_a")],
    )
    .await;
    assert_eq!(r.status(), 200);
    connect.wait_for(1).await;
    let e = &connect.of_type("account.application.deauthorized")[0];
    assert_eq!(e["account"], "acct_a");
    assert_eq!(*platform.attempts.lock().unwrap(), 0);

    let bad = post_form(&fake, "/_mm/deauthorize", None, None, &[]).await;
    assert_eq!(bad.status(), 400);
}

#[tokio::test]
async fn admin_hooks_take_an_account() {
    let (fake, platform, connect) = two_endpoint_fake(&[]).await;
    // seeded connected sub, cancelled through the hook, no account passed:
    // the event follows the stored row's namespace.
    common::seed(
        &fake,
        json!({"id":"sub_fakeHook","customer":"cus_x","price":"price_x","status":"active",
            "current_period_end":1_900_000_000_i64,"account":"acct_a"}),
    )
    .await;
    let r = http()
        .post(format!(
            "{}/_mm/cancel_subscription/sub_fakeHook",
            fake.base
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    connect.wait_for(1).await;
    assert_eq!(
        connect.of_type("customer.subscription.deleted")[0]["account"],
        "acct_a"
    );
    // An unknown id with an account gets a synthetic event in that namespace.
    let r = post_form(
        &fake,
        "/_mm/cancel_subscription/sub_fakeGone",
        None,
        None,
        &[("account", "acct_b")],
    )
    .await;
    assert_eq!(r.status(), 202);
    connect.wait_for(2).await;
    assert_eq!(
        connect.of_type("customer.subscription.deleted")[1]["account"],
        "acct_b"
    );
    // charge.refunded with an account.
    let r = post_form(
        &fake,
        "/_mm/charge_refunded",
        None,
        None,
        &[("invoice", "in_fakeX"), ("account", "acct_a")],
    )
    .await;
    assert_eq!(r.status(), 200);
    connect.wait_for(3).await;
    assert_eq!(connect.of_type("charge.refunded")[0]["account"], "acct_a");
    assert_eq!(*platform.attempts.lock().unwrap(), 0);
}

#[tokio::test]
async fn tax_settings_are_per_namespace() {
    let fake = common::spawn_fake(&[]).await;
    let get = |account: Option<&'static str>| {
        let base = fake.base.clone();
        async move {
            let mut req = http().get(format!("{base}/v1/tax/settings"));
            if let Some(a) = account {
                req = req.header("Stripe-Account", a);
            }
            req.send().await.unwrap().json::<Value>().await.unwrap()
        }
    };
    let d = get(Some("acct_a")).await;
    assert_eq!(d["status"], "pending");
    assert!(d["defaults"]["tax_behavior"].is_null());

    let r = post_form(
        &fake,
        "/_mm/tax_settings",
        None,
        None,
        &[
            ("account", "acct_a"),
            ("status", "active"),
            ("tax_behavior", "exclusive"),
        ],
    )
    .await;
    assert_eq!(r.status(), 200);
    let a = get(Some("acct_a")).await;
    assert_eq!(a["status"], "active");
    assert_eq!(a["defaults"]["tax_behavior"], "exclusive");
    let b = get(Some("acct_b")).await;
    assert_eq!(b["status"], "pending");
    let p = get(None).await;
    assert_eq!(p["status"], "pending");
}

#[tokio::test]
async fn automatic_tax_is_echoed_on_the_session() {
    let fake = common::spawn_fake(&[]).await;
    let price = create_price(&fake, Some("acct_a"), None).await;
    let r = post_form(
        &fake,
        "/v1/checkout/sessions",
        Some("acct_a"),
        None,
        &[
            ("mode", "subscription"),
            ("line_items[0][price]", price["id"].as_str().unwrap()),
            ("automatic_tax[enabled]", "true"),
        ],
    )
    .await;
    let s: Value = r.json().await.unwrap();
    assert_eq!(s["automatic_tax"]["enabled"], true);
}

#[tokio::test]
async fn old_state_file_loads_into_platform_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("state.json");
    let sub = json!({
        "id":"sub_fakeOld","customer":"cus_o","status":"active","price_id":"price_o",
        "item_id":"si_o","created":1_000_000,"current_period_start":1_000_000,
        "current_period_end":1_900_000_000_i64,"cancel_at_period_end":false,
        "canceled_at":null,"ended_at":null,"metadata":{}
    });
    std::fs::write(
        &file,
        json!({"version":1,"subscriptions":{"sub_fakeOld":sub}}).to_string(),
    )
    .unwrap();
    let fake = common::spawn_fake(&[("MM_FAKESTRIPE_STATE_FILE", file.to_str().unwrap())]).await;
    assert_eq!(
        common::retrieve(&fake, "sub_fakeOld").await.id.as_str(),
        "sub_fakeOld"
    );
    let r = http()
        .get(format!("{}/v1/subscriptions/sub_fakeOld", fake.base))
        .header("Stripe-Account", "acct_a")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
}

#[tokio::test]
async fn namespaces_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("state.json");
    let file_s = file.to_str().unwrap();
    let first = common::spawn_fake(&[("MM_FAKESTRIPE_STATE_FILE", file_s)]).await;
    let price = create_price(&first, Some("acct_a"), Some("k1")).await;
    common::seed(
        &first,
        json!({"id":"sub_fakeKeepA","customer":"cus_x","price":"price_x","status":"active",
            "current_period_end":1_900_000_000_i64,"account":"acct_a"}),
    )
    .await;
    let acct: Value = post_form(&first, "/v1/accounts", None, None, &[("type", "standard")])
        .await
        .json()
        .await
        .unwrap();
    drop(first);

    let second = common::spawn_fake(&[("MM_FAKESTRIPE_STATE_FILE", file_s)]).await;
    let url = format!("{}/v1/subscriptions/sub_fakeKeepA", second.base);
    assert_eq!(http().get(&url).send().await.unwrap().status(), 404);
    let own = http()
        .get(&url)
        .header("Stripe-Account", "acct_a")
        .send()
        .await
        .unwrap();
    assert_eq!(own.status(), 200);
    // The price and its idempotency key are remembered.
    let again = create_price(&second, Some("acct_a"), Some("k1")).await;
    assert_eq!(again["id"], price["id"]);
    let r = subscription_checkout(&second, Some("acct_a"), price["id"].as_str().unwrap()).await;
    assert_eq!(r.status(), 200);
    let got: Value = http()
        .get(format!(
            "{}/v1/accounts/{}",
            second.base,
            acct["id"].as_str().unwrap()
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["type"], "standard");
    assert_eq!(got["controller"]["fees"]["payer"], "account");
}

#[tokio::test]
async fn renewal_events_keep_the_subscription_namespace() {
    let (fake, platform, connect) =
        two_endpoint_fake(&[("MM_FAKESTRIPE_RENEW_INTERVAL_MS", "100")]).await;
    let past = chrono::Utc::now().timestamp() - 100;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeRenewA","customer":"cus_x","price":"price_x","status":"active",
            "current_period_end":past,"renew":true,"account":"acct_a"}),
    )
    .await;
    assert_eq!(r.status(), 201);
    connect.wait_for(2).await;
    for t in ["customer.subscription.updated", "invoice.paid"] {
        assert_eq!(connect.of_type(t)[0]["account"], "acct_a", "{t}");
    }
    assert_eq!(*platform.attempts.lock().unwrap(), 0);
}
