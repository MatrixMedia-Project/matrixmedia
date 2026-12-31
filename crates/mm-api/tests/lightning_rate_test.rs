//! The dollar rate for Lightning tips: `GET /lightning/rate`, and `POST /donations` with the
//! sats the donor has seen (`amount_sats`). Nobody may be asked for another number of sats
//! than the one shown, and a tip without `amount_sats` stays what it always was, because the
//! released apps depend on it. For both, an invoice over another number than the wallet was
//! asked for is refused.
//!
//! Needs a real Postgres: skips without `MM_DATABASE_URL`, fails loudly with `MM_REQUIRE_DB`.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use api_server::{ApiServer, JWT_KEY, start_custom, user};
use axum::http::StatusCode;
use mm_db::Database;
use mm_payment::PaymentProviderRegistry;
use mm_payment::mock::MockProvider;
use mm_payment::rate::{LightningRate, Price, PricePage};
use serde_json::{Value, json};

/// A price page of the test. Every question is counted; `cents` 0 is "does not answer".
#[derive(Clone, Default)]
struct Page {
    cents: Arc<AtomicI64>,
    asked: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl PricePage for Page {
    async fn price(&self) -> Result<Price, String> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        match self.cents.load(Ordering::SeqCst) {
            0 => Err("down".into()),
            usd_cents => Ok(Price {
                usd_cents,
                at: chrono::Utc::now(),
            }),
        }
    }
}

struct Rig {
    s: ApiServer,
    page: Page,
}

/// A server with tips on. Its price page names `cents` for a bitcoin.
async fn rig(cents: i64) -> Option<Rig> {
    let page = Page::default();
    page.cents.store(cents, Ordering::SeqCst);
    let asked = Some(Arc::new(page.clone()) as Arc<dyn PricePage>);
    let s = start_custom(
        |c| {
            c.monetization.donations_enabled = true;
            c.matrix.server_name = "hs".into();
        },
        |state| {
            let mut payments = PaymentProviderRegistry::new();
            payments.register(Arc::new(MockProvider::new()));
            state.payment_registry = Some(Arc::new(payments));
            // The wallets of these tests are on this computer.
            state.lnurl_client = mm_payment::lnurl::LnurlPayClient::new_allowing_local();
            state.lightning_rate = LightningRate::new(asked, Arc::new(chrono::Utc::now));
        },
    )
    .await?;
    Some(Rig { s, page })
}

/// 2,037 sats for a dollar.
const PRICE: i64 = 4_908_000;

/// A wallet that answers with a real signed invoice.
struct Wallet {
    address: String,
    /// The amount of each request, in msat.
    asked: Arc<Mutex<Vec<u64>>>,
}

impl Wallet {
    /// Its invoices ask for what it was asked for.
    async fn honest() -> Self {
        Self::writing(|msat| invoice(Some(msat))).await
    }

    /// `invoice` gets the msat it was asked for.
    async fn writing(invoice: impl Fn(u64) -> String + Clone + Send + Sync + 'static) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let metadata = json!({
            "callback": format!("http://{at}/cb"), "tag": "payRequest", "metadata": "[]",
            "minSendable": 1_000u64, "maxSendable": 100_000_000_000u64, "commentAllowed": 200,
        });
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let router = axum::Router::new()
            .route(
                "/.well-known/lnurlp/{name}",
                axum::routing::get(async move || axum::Json(metadata)),
            )
            .route(
                "/cb",
                axum::routing::get(
                    async move |axum::extract::RawQuery(query): axum::extract::RawQuery| {
                        let query = query.unwrap_or_default();
                        let amount = query
                            .split('&')
                            .find_map(|p| p.strip_prefix("amount="))
                            .unwrap();
                        let msat: u64 = amount.parse().unwrap();
                        log.lock().unwrap().push(msat);
                        axum::Json(json!({ "pr": invoice(msat), "routes": [] }))
                    },
                ),
            );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            address: format!("sats@{at}"),
            asked,
        }
    }

    fn asked(&self) -> Vec<u64> {
        self.asked.lock().unwrap().clone()
    }
}

/// An invoice made now, which can be paid for an hour.
fn invoice(msat: Option<u64>) -> String {
    let nobodys = *uuid::Uuid::new_v4().as_bytes();
    aged_invoice(msat, [nobodys, nobodys].concat(), 0, None)
}

/// An invoice made `age` seconds ago, paid with `preimage`. Without `expiry` it does not say
/// for how many seconds it can be paid.
fn aged_invoice(msat: Option<u64>, preimage: Vec<u8>, age: u64, expiry: Option<u64>) -> String {
    use bitcoin::hashes::{Hash as _, sha256};
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
    let secret = SecretKey::from_slice(&[0x42; 32]).unwrap();
    let now = chrono::Utc::now().timestamp() as u64;
    let mut invoice = InvoiceBuilder::new(Currency::BitcoinTestnet)
        .description("lightning-rate-test".to_string())
        .payment_hash(sha256::Hash::hash(&preimage))
        .payment_secret(PaymentSecret([0x11; 32]))
        .duration_since_epoch(Duration::from_secs(now - age))
        .min_final_cltv_expiry_delta(144);
    if let Some(expiry) = expiry {
        invoice = invoice.expiry_time(Duration::from_secs(expiry));
    }
    if let Some(msat) = msat {
        invoice = invoice.amount_milli_satoshis(msat);
    }
    invoice
        .build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &secret))
        .unwrap()
        .to_string()
}

impl Rig {
    /// The operator types a rate into the dashboard, or empties the field.
    fn fix_rate(&self, sats_per_usd: Option<i64>) {
        let mut config = (*self.s.state.config()).clone();
        config.monetization.lightning_sats_per_usd = sats_per_usd;
        self.s.state.config_handle.store(config);
    }

    /// A live stream whose host is paid at `address`.
    async fn stream(&self, address: &str) -> String {
        let (_, room_row) = self.s.room().await;
        let host = user("host");
        self.s
            .db
            .create_creator_profile(&host, "Host", 0.0)
            .await
            .expect("creator profile");
        self.s
            .db
            .set_creator_lightning_address(&host, Some(address))
            .await
            .expect("address");
        self.s.stream(room_row, &host, None).await.id
    }

    async fn sandbox_donor(&self) -> String {
        let donor = user("sandbox");
        self.s
            .db
            .set_mock_payments(&donor, true, false, "lightning_rate_test")
            .await
            .expect("sandbox");
        donor
    }

    async fn rate(&self) -> (StatusCode, Value) {
        self.s
            .call("GET", "/lightning/rate", Some(&user("donor")), None)
            .await
    }

    async fn tip(&self, donor: &str, body: &Value, key: Option<&str>) -> (StatusCode, Value) {
        let token = mm_core::auth::issue_session_token(donor, JWT_KEY)
            .unwrap()
            .0;
        let mut request = reqwest::Client::new()
            .post(format!("{}/_mm/client/v1/donations", self.s.root))
            .bearer_auth(token)
            .json(body);
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        let response = request.send().await.expect("request");
        (
            response.status(),
            response.json().await.unwrap_or(Value::Null),
        )
    }

    async fn stored(&self, stream: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM mm_donations WHERE stream_id = $1")
            .bind(stream)
            .fetch_one(&self.s.pool)
            .await
            .expect("count")
    }

    async fn status(&self, tip: &Value) -> String {
        sqlx::query_scalar("SELECT status FROM mm_donations WHERE id = $1::uuid")
            .bind(tip["donation_id"].as_str())
            .fetch_one(&self.s.pool)
            .await
            .expect("status")
    }

    /// How many times the sandbox has settled something by itself for `donor`.
    async fn settled_by_itself(&self, donor: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM mm_security_audit
             WHERE user_id = $1 AND event_type = 'payments_mock.auto_settle'",
        )
        .bind(donor)
        .fetch_one(&self.s.pool)
        .await
        .expect("audit")
    }

    /// The donor's wallet shows that it has paid.
    async fn prove(&self, donor: &str, tip: &Value, preimage: &[u8]) {
        let id = tip["donation_id"].as_str().unwrap();
        let path = format!("/donations/{id}/lightning-proof");
        let proof = json!({ "preimage": hex::encode(preimage) });
        let (status, body) = self.s.call("POST", &path, Some(donor), Some(proof)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

/// A $5 Lightning tip as the released apps send it.
fn old_tip(stream: &str) -> Value {
    json!({ "stream_id": stream, "amount_cents": 500, "payment_provider": "lightning" })
}

/// The same tip from an app that says how many sats it has shown.
fn tip_of(stream: &str, sats: i64) -> Value {
    let mut tip = old_tip(stream);
    tip["amount_sats"] = json!(sats);
    tip
}

fn asked_msat(bolt11: &Value) -> Option<u64> {
    mm_payment::bolt11::invoice_amount_msat(bolt11.as_str().expect("an invoice")).expect("readable")
}

fn no_rate() -> Value {
    json!({
        "error": "MM_RATE_UNAVAILABLE",
        "message": "The price for Lightning is not known at the moment",
    })
}

fn rate_changed(sats_per_usd: i64) -> Value {
    json!({
        "error": "MM_RATE_CHANGED",
        "message": "The Lightning rate has changed: show the new number of sats before asking again",
        "sats_per_usd": sats_per_usd,
    })
}

fn already_paid(tip: &Value) -> (StatusCode, Value) {
    let body = json!({
        "error": "MM_TIP_ALREADY_PAID",
        "message": "This tip is already paid",
        "donation_id": tip["donation_id"],
    });
    (StatusCode::CONFLICT, body)
}

fn not_payable(tip: &Value) -> (StatusCode, Value) {
    let body = json!({
        "error": "MM_TIP_NOT_PAYABLE",
        "message": "The invoice of this tip can no longer be paid",
        "donation_id": tip["donation_id"],
    });
    (StatusCode::CONFLICT, body)
}

#[tokio::test]
async fn the_rate_is_told_to_whoever_may_tip() {
    let Some(rig) = rig(PRICE).await else { return };
    let before = chrono::Utc::now().timestamp();
    let (status, rate) = rig.rate().await;
    assert_eq!(status, StatusCode::OK, "{rate}");
    assert_eq!(
        (&rate["sats_per_usd"], &rate["valid_secs"]),
        (&json!(2037), &json!(600)),
        "{rate}"
    );
    assert_eq!(rate.as_object().unwrap().len(), 3, "{rate}");
    let as_of = rate["as_of"].as_str().unwrap();
    assert_eq!(as_of.len(), "2026-12-28T19:50:00Z".len(), "{as_of}");
    assert!(as_of.ends_with('Z'), "{as_of}");
    let as_of = as_of
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap()
        .timestamp();
    assert!((before..=before + 60).contains(&as_of));

    // The next one hears the same without another question to the page.
    let (_, next) = rig.rate().await;
    assert_eq!(
        (&next["sats_per_usd"], &next["as_of"]),
        (&rate["sats_per_usd"], &rate["as_of"])
    );
    assert_eq!(rig.page.asked.load(Ordering::SeqCst), 1);

    let (status, _) = rig.s.call("GET", "/lightning/rate", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for off in [
        |c: &mut mm_core::config::Config| c.monetization.donations_enabled = false,
        |c: &mut mm_core::config::Config| c.monetization.enabled = false,
    ] {
        let mut config = (*rig.s.state.config()).clone();
        off(&mut config);
        rig.s.state.config_handle.store(config);
        let (status, body) = rig.rate().await;
        assert_eq!(
            (status, &body["error"]),
            (
                StatusCode::NOT_IMPLEMENTED,
                &json!("MM_MONETIZATION_DISABLED")
            )
        );
    }
}

#[tokio::test]
async fn the_operators_number_wins_and_applies_at_once() {
    let Some(rig) = rig(0).await else { return };
    assert_eq!(
        rig.rate().await,
        (StatusCode::SERVICE_UNAVAILABLE, no_rate())
    );
    rig.fix_rate(Some(1_800));
    let (status, rate) = rig.rate().await;
    assert_eq!(
        (status, &rate["sats_per_usd"]),
        (StatusCode::OK, &json!(1_800)),
        "{rate}"
    );
    rig.fix_rate(None);
    assert_eq!(rig.rate().await.0, StatusCode::SERVICE_UNAVAILABLE);
}

/// The released apps count 1,500 sats for a dollar and send only cents. Whatever the rate is,
/// known or not, they get exactly that, and no price page is asked for them.
#[tokio::test]
async fn a_tip_without_amount_sats_is_what_it_always_was() {
    for price in [PRICE, 0] {
        let Some(rig) = rig(price).await else { return };
        let wallet = Wallet::honest().await;
        let stream = rig.stream(&wallet.address).await;
        let donor = user("donor");
        // $5.00, and the $2.45 that an iPhone makes of 3,675 sats.
        for (cents, sats) in [(500, 7_500), (245, 3_675), (10_000, 150_000)] {
            for provider in ["lightning", "ln", "Lightning"] {
                let mut tip = old_tip(&stream);
                tip["amount_cents"] = json!(cents);
                tip["payment_provider"] = json!(provider);
                // The key was never read for these: two requests are two tips.
                let (status, body) = rig.tip(&donor, &tip, Some("the same key")).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(wallet.asked().pop(), Some(sats * 1_000));
                assert_eq!(asked_msat(&body["invoice"]["bolt11"]), Some(sats * 1_000));

                let id = body["donation_id"].clone();
                let invoice = body["invoice"]["bolt11"].clone();
                let tier = mm_payment::tier_for_amount(cents);
                assert_eq!(
                    body,
                    json!({
                        "donation_id": id, "checkout_url": invoice,
                        "invoice": { "bolt11": invoice, "payment_hash": id, "amount_sats": sats },
                        "tier": tier.name, "pin_duration_secs": tier.pin_duration_secs, "is_mock": false,
                    })
                );
            }
        }
        assert_eq!(rig.stored(&stream).await, 9);
        assert_eq!(rig.page.asked.load(Ordering::SeqCst), 0, "no page is asked");
    }
}

#[tokio::test]
async fn the_invoice_asks_for_the_sats_the_donor_has_seen() {
    let Some(rig) = rig(PRICE).await else { return };
    let wallet = Wallet::honest().await;
    let stream = rig.stream(&wallet.address).await;
    // $5.00 is 10,185 sats; up to 3 % away from it is still the same tip.
    for sats in [10_185, 9_880, 10_490] {
        let (status, body) = rig.tip(&user("donor"), &tip_of(&stream, sats), None).await;
        assert_eq!(status, StatusCode::OK, "{sats}: {body}");
        assert_eq!(wallet.asked().pop(), Some(sats as u64 * 1_000));
        assert_eq!(
            asked_msat(&body["invoice"]["bolt11"]),
            Some(sats as u64 * 1_000)
        );
        assert_eq!(body["invoice"]["amount_sats"], sats, "{body}");
        assert_eq!(body["checkout_url"], body["invoice"]["bolt11"]);
        let hash = mm_payment::bolt11::extract_payment_hash(body["checkout_url"].as_str().unwrap());
        assert_eq!(body["invoice"]["payment_hash"], hash.unwrap());
        assert_eq!(body["is_mock"], false);
    }
    assert_eq!(rig.stored(&stream).await, 3);
}

#[tokio::test]
async fn a_rate_that_moved_away_or_is_not_known_makes_no_tip() {
    let Some(rig) = rig(PRICE).await else { return };
    let wallet = Wallet::honest().await;
    let stream = rig.stream(&wallet.address).await;
    let donors = [user("donor"), rig.sandbox_donor().await];
    for donor in &donors {
        // 7,500 is what an app with the old number would show.
        for sats in [9_879, 10_491, 7_500, 0, -10_185, i64::MAX, i64::MIN] {
            assert_eq!(
                rig.tip(donor, &tip_of(&stream, sats), None).await,
                (StatusCode::CONFLICT, rate_changed(2_037)),
                "{sats}"
            );
        }
    }
    rig.fix_rate(Some(1_000));
    let moved = rig.tip(&donors[0], &tip_of(&stream, 10_185), None).await;
    assert_eq!(moved, (StatusCode::CONFLICT, rate_changed(1_000)));
    assert_eq!(
        rig.tip(&donors[0], &tip_of(&stream, 5_000), None).await.0,
        StatusCode::OK
    );
    assert_eq!((rig.stored(&stream).await, wallet.asked().len()), (1, 1));

    let Some(blind) = self::rig(0).await else {
        return;
    };
    let stream = blind.stream(&wallet.address).await;
    for donor in [user("donor"), blind.sandbox_donor().await] {
        assert_eq!(
            blind.tip(&donor, &tip_of(&stream, 10_185), None).await,
            (StatusCode::SERVICE_UNAVAILABLE, no_rate())
        );
    }
    assert_eq!((blind.stored(&stream).await, wallet.asked().len()), (0, 1));
}

/// At the lowest rate a sat is ten cents: rounding alone is more than 3 %, and an app that
/// counts again gets the same number again.
#[tokio::test]
async fn rounding_to_whole_sats_is_no_moved_rate() {
    let Some(rig) = rig(0).await else { return };
    rig.fix_rate(Some(10));
    let wallet = Wallet::honest().await;
    let stream = rig.stream(&wallet.address).await;
    for (sats, status) in [(11, StatusCode::OK), (12, StatusCode::CONFLICT)] {
        let mut tip = tip_of(&stream, sats);
        tip["amount_cents"] = json!(105);
        let (got, body) = rig.tip(&user("donor"), &tip, None).await;
        assert_eq!(got, status, "{sats}: {body}");
    }
    assert_eq!(
        (rig.stored(&stream).await, wallet.asked()),
        (1, vec![11_000])
    );
}

#[tokio::test]
async fn sats_are_for_lightning_only() {
    let Some(rig) = rig(PRICE).await else { return };
    let stream = rig.stream("sats@127.0.0.1:9").await;
    // The sandbox matters: it sends every tip to the same provider.
    for donor in [user("donor"), rig.sandbox_donor().await] {
        for provider in [json!("stripe"), json!(""), json!("paypal"), Value::Null] {
            let mut tip = tip_of(&stream, 10_185);
            tip["payment_provider"] = provider.clone();
            if provider.is_null() {
                tip.as_object_mut().unwrap().remove("payment_provider");
            }
            let (status, body) = rig.tip(&donor, &tip, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{provider}: {body}");
            assert_eq!(body["error"], "MM_INVALID_REQUEST", "{provider}: {body}");
        }
    }
    assert_eq!(rig.stored(&stream).await, 0);
}

/// The limits are in dollars, whatever a dollar is in sats.
#[tokio::test]
async fn the_limits_stay_on_the_dollars() {
    let Some(rig) = rig(PRICE).await else { return };
    let wallet = Wallet::honest().await;
    let stream = rig.stream(&wallet.address).await;
    for (cents, sats, fine) in [
        (99, 2_017, false),
        (100, 2_037, true),
        (10_000, 203_700, true),
        (10_001, 203_720, false),
    ] {
        let mut tip = tip_of(&stream, sats);
        tip["amount_cents"] = json!(cents);
        let (status, body) = rig.tip(&user("donor"), &tip, None).await;
        assert_eq!(status.is_success(), fine, "{cents}: {body}");
        if !fine {
            assert_eq!(body["error"], "MM_INVALID_AMOUNT", "{cents}: {body}");
        }
    }
}

/// Whoever pays an invoice pays what it says, and the proof counts as the whole tip. So it is
/// the number that was asked for or no tip, also for the released apps, which name no sats.
#[tokio::test]
async fn an_invoice_for_another_number_is_refused() {
    let Some(rig) = rig(PRICE).await else { return };
    type Writes = fn(u64) -> Option<u64>;
    let wallets: [(&str, Writes); 7] = [
        ("one sat", |_| Some(1_000)),
        ("a sat less", |msat| Some(msat - 1_000)),
        ("a sat more", |msat| Some(msat + 1_000)),
        ("twice as many", |msat| Some(msat * 2)),
        ("a part of a sat less", |msat| Some(msat - 1)),
        ("a part of a sat more", |msat| Some(msat + 1)),
        ("no amount", |_| None),
    ];
    for (what, writes) in wallets {
        for with_sats in [false, true] {
            let wallet = Wallet::writing(move |msat| invoice(writes(msat))).await;
            let stream = rig.stream(&wallet.address).await;
            let (tip, sats) = if with_sats {
                (tip_of(&stream, 10_185), 10_185)
            } else {
                (old_tip(&stream), 7_500)
            };
            let (status, body) = rig.tip(&user("donor"), &tip, None).await;
            let heard = json!({
                "error": "MM_PAYMENT_FAILED",
                "message": "this Lightning Address did not answer correctly",
            });
            assert_eq!(
                (status, body),
                (StatusCode::PAYMENT_REQUIRED, heard),
                "{what}, amount_sats: {with_sats}"
            );
            assert_eq!(wallet.asked(), [sats * 1_000]);
            assert_eq!(rig.stored(&stream).await, 0, "{what}");
        }
    }
}

#[tokio::test]
async fn a_repeated_request_gives_the_same_tip() {
    let Some(rig) = rig(PRICE).await else { return };
    let wallet = Wallet::honest().await;
    let stream = rig.stream(&wallet.address).await;
    for donor in [user("donor"), rig.sandbox_donor().await] {
        rig.fix_rate(None);
        let mut tip = tip_of(&stream, 10_185);
        tip["message"] = json!("Hi <3");
        let key = uuid::Uuid::new_v4().to_string();
        let (status, first) = rig.tip(&donor, &tip, Some(&key)).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["invoice"]["amount_sats"], 10_185, "{first}");

        // Also when the rate has moved meanwhile.
        rig.fix_rate(Some(5_000));
        assert_eq!(
            rig.tip(&donor, &tip, Some(&key)).await,
            (StatusCode::OK, first.clone())
        );

        // The key does not make another tip of it, nor the old one of another.
        rig.fix_rate(None);
        for (field, other) in [
            ("amount_sats", json!(10_200)),
            ("amount_cents", json!(501)),
            ("message", json!("Bye")),
        ] {
            let mut another = tip.clone();
            another[field] = other;
            let (status, body) = rig.tip(&donor, &another, Some(&key)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {body}");
            assert_eq!(body["error"], "MM_INVALID_REQUEST", "{field}: {body}");
        }
        // It belongs to its donor: with the same key somebody else makes their own tip.
        let (status, theirs) = rig.tip(&user("other"), &tip, Some(&key)).await;
        assert_eq!(status, StatusCode::OK, "{theirs}");
        assert_ne!(theirs["donation_id"], first["donation_id"]);
        // Without a key every request is a tip.
        let (_, again) = rig.tip(&donor, &tip, None).await;
        assert_ne!(again["donation_id"], first["donation_id"]);
    }
    assert_eq!(rig.stored(&stream).await, 6);
    for key in ["", "  ", &"x".repeat(256)] {
        let (status, body) = rig
            .tip(&user("donor"), &tip_of(&stream, 10_185), Some(key))
            .await;
        assert_eq!(
            (status, &body["error"]),
            (StatusCode::BAD_REQUEST, &json!("MM_INVALID_REQUEST"))
        );
    }
}

/// An app that asks again before the first answer is there.
#[tokio::test]
async fn requests_at_the_same_time_with_one_key_give_one_tip() {
    let Some(rig) = rig(PRICE).await else { return };
    let wallet = Wallet::honest().await;
    let stream = rig.stream(&wallet.address).await;
    let (donor, tip) = (user("donor"), tip_of(&stream, 10_185));
    let ask = || rig.tip(&donor, &tip, Some("one key"));
    let (a, b, c) = tokio::join!(ask(), ask(), ask());
    assert_eq!(a.0, StatusCode::OK, "{}", a.1);
    assert_eq!((&a, &a), (&b, &c));
    assert_eq!(rig.stored(&stream).await, 1);
}

/// Nobody is sent to an invoice that no wallet can pay any more. The next tip needs a new key.
#[tokio::test]
async fn a_repeated_request_never_gives_an_invoice_whose_time_is_over() {
    let Some(rig) = rig(PRICE).await else { return };
    let preimage = [0x5A; 32];
    for (age, expiry, payable) in [
        (3_000, None, true),
        (3_601, None, false),
        (3_601, Some(7_200), true),
        (601, Some(600), false),
        (0, Some(0), false),
    ] {
        let wallet =
            Wallet::writing(move |msat| aged_invoice(Some(msat), preimage.into(), age, expiry))
                .await;
        let stream = rig.stream(&wallet.address).await;
        let (donor, tip) = (user("donor"), tip_of(&stream, 10_185));
        let (status, first) = rig.tip(&donor, &tip, Some("one")).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let again = rig.tip(&donor, &tip, Some("one")).await;
        if payable {
            assert_eq!(again, (StatusCode::OK, first), "{age} of {expiry:?}");
            continue;
        }
        assert_eq!(again, not_payable(&first), "{age} of {expiry:?}");
        assert_eq!((rig.stored(&stream).await, wallet.asked().len()), (1, 1));
        let (status, next) = rig.tip(&donor, &tip, Some("two")).await;
        assert_eq!(status, StatusCode::OK, "{next}");
        assert_ne!(next["donation_id"], first["donation_id"]);

        // It may have been paid in time, and the proof comes only now.
        assert_eq!(rig.status(&first).await, "pending");
        rig.prove(&donor, &first, &preimage).await;
        let again = rig.tip(&donor, &tip, Some("one")).await;
        assert_eq!(again, already_paid(&first));
    }
}

/// The money is never asked for a second time.
#[tokio::test]
async fn a_repeated_request_for_a_tip_that_is_done_gives_no_invoice() {
    let Some(rig) = rig(PRICE).await else { return };
    let preimage = [0x5B; 32];
    let wallet =
        Wallet::writing(move |msat| aged_invoice(Some(msat), preimage.into(), 0, None)).await;
    let stream = rig.stream(&wallet.address).await;
    let (donor, tip) = (user("donor"), tip_of(&stream, 10_185));
    let (_, first) = rig.tip(&donor, &tip, Some("one")).await;
    rig.prove(&donor, &first, &preimage).await;
    // Also when there is no rate.
    for cents in [PRICE, 0] {
        rig.page.cents.store(cents, Ordering::SeqCst);
        let again = rig.tip(&donor, &tip, Some("one")).await;
        assert_eq!(again, already_paid(&first));
    }
    // Another tip under the same key is still a mistake of the app, not a paid tip.
    let (status, body) = rig.tip(&donor, &tip_of(&stream, 10_200), Some("one")).await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &json!("MM_INVALID_REQUEST"))
    );

    for status in ["failed", "refunded"] {
        sqlx::query("UPDATE mm_donations SET status = $1 WHERE id = $2::uuid")
            .bind(status)
            .bind(first["donation_id"].as_str())
            .execute(&rig.s.pool)
            .await
            .expect("status");
        let again = rig.tip(&donor, &tip, Some("one")).await;
        assert_eq!(again, not_payable(&first), "{status}");
    }
    assert_eq!((rig.stored(&stream).await, wallet.asked().len()), (1, 1));
}

/// The first request can end after the tip is stored and before it is settled. A test account
/// that settles by itself then gets it settled by the next one, once.
#[tokio::test]
async fn a_repeated_request_settles_what_the_first_one_left() {
    let Some(rig) = rig(PRICE).await else { return };
    let stream = rig.stream("sats@127.0.0.1:9").await;
    let (donor, tip) = (rig.sandbox_donor().await, tip_of(&stream, 10_185));
    let by_itself = async |on| {
        let set = rig.s.db.set_mock_payments(&donor, true, on, "test").await;
        set.expect("sandbox");
    };
    let (status, first) = rig.tip(&donor, &tip, Some("one")).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    // The simulated card counts its sessions from 0 after every start of the server.
    let (_, older) = rig.tip(&rig.sandbox_donor().await, &tip, None).await;
    sqlx::query(
        "UPDATE mm_donations SET stripe_session_id =
             (SELECT stripe_session_id FROM mm_donations WHERE id = $1::uuid)
         WHERE id = $2::uuid",
    )
    .bind(first["donation_id"].as_str())
    .bind(older["donation_id"].as_str())
    .execute(&rig.s.pool)
    .await
    .expect("the same session");
    // The time of an invoice that nobody can pay is never over.
    assert_eq!(
        rig.tip(&donor, &tip, Some("one")).await,
        (StatusCode::OK, first.clone())
    );

    by_itself(true).await;
    let ask = || rig.tip(&donor, &tip, Some("one"));
    let (a, b, c, d) = tokio::join!(ask(), ask(), ask(), ask());
    for again in [a, b, c, d] {
        assert_eq!(again, already_paid(&first));
    }
    assert_eq!(rig.status(&first).await, "succeeded");
    assert_eq!(rig.settled_by_itself(&donor).await, 1);
    assert_eq!(rig.status(&older).await, "pending", "somebody else's tip");

    // The same at the first moment: one tip, settled once, and one invoice.
    let ask = || rig.tip(&donor, &tip, Some("two"));
    let (a, b, c) = tokio::join!(ask(), ask(), ask());
    let (made, others): (Vec<_>, Vec<_>) = [a, b, c]
        .into_iter()
        .partition(|(status, _)| status.is_success());
    assert_eq!((made.len(), others.len()), (1, 2), "{made:?} {others:?}");
    for other in others {
        assert_eq!(other, already_paid(&made[0].1));
    }
    assert_eq!(rig.settled_by_itself(&donor).await, 2);

    // Settled by hand is paid too.
    by_itself(false).await;
    let (_, third) = rig.tip(&donor, &tip, Some("three")).await;
    let settle = json!({ "donation_id": third["donation_id"] });
    let (status, body) = rig
        .s
        .call("POST", "/mock/settle", Some(&donor), Some(settle))
        .await;
    assert_eq!(
        (status, &body["status"]),
        (StatusCode::OK, &json!("succeeded")),
        "{body}"
    );
    let again = rig.tip(&donor, &tip, Some("three")).await;
    assert_eq!(again, already_paid(&third));
    assert_eq!(rig.stored(&stream).await, 4);
}

/// A test account needs no wallet and moves no money, but it hears about the rate like
/// everybody else, so the apps can be tried with it.
#[tokio::test]
async fn test_accounts_keep_working() {
    let Some(rig) = rig(PRICE).await else { return };
    let stream = rig.stream("sats@127.0.0.1:9").await;
    let donor = rig.sandbox_donor().await;
    for (tip, start, sats) in [
        (old_tip(&stream), "lnmock1sandbox500h", 7_500),
        (tip_of(&stream, 10_190), "lnmock1sandbox500", 10_190),
    ] {
        let (status, body) = rig.tip(&donor, &tip, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["is_mock"], true, "{body}");
        assert!(
            body["invoice"]["bolt11"]
                .as_str()
                .unwrap()
                .starts_with(start),
            "{body}"
        );
        assert_eq!(
            body["invoice"]["payment_hash"].as_str().unwrap().len(),
            64,
            "{body}"
        );
        assert_eq!(body["invoice"]["amount_sats"], sats, "{body}");
    }
    // The card of a test account has neither an invoice nor sats.
    let card = json!({ "stream_id": stream, "amount_cents": 500 });
    let (status, body) = rig.tip(&donor, &card, None).await;
    assert_eq!(
        (status, body.get("invoice")),
        (StatusCode::OK, None),
        "{body}"
    );
}

// ---------------------------------------------------------------------------
// Support from the page of a creator: no account, no broadcast (mm-api's `support`)
// ---------------------------------------------------------------------------

impl Rig {
    /// A creator with a page, paid at `address`.
    async fn creator(&self, address: Option<&str>) -> String {
        let nova = user("nova");
        self.s.db.create_creator_profile(&nova, "Nova", 0.0).await.expect("creator profile");
        self.s.db.set_creator_lightning_address(&nova, address).await.expect("address");
        self.page_is(&nova, true).await;
        nova
    }

    async fn page_is(&self, who: &str, shown: bool) {
        let (status, body) = self.s.call("PUT", "/me/page", Some(who), Some(json!({ "shown": shown }))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn offered(&self, who: &str) -> Value {
        let path = format!("/creators/{}/page", urlencoding::encode(who));
        self.s.call("GET", &path, None, None).await.1["support"].clone()
    }

    async fn support(&self, who: &str, visitor: &str, body: Value) -> (StatusCode, Value) {
        let name = urlencoding::encode(who).into_owned();
        let response = reqwest::Client::new()
            .post(format!("{}/_mm/client/v1/creators/{name}/support", self.s.root))
            .header("X-Forwarded-For", visitor)
            .json(&body)
            .send()
            .await
            .expect("request");
        (response.status(), response.json().await.unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn somebody_without_an_account_supports_a_creator_who_is_not_live() {
    let Some(r) = rig(PRICE).await else { return };
    let wallet = Wallet::honest().await;
    let nova = r.creator(Some(&wallet.address)).await;
    assert_eq!(r.offered(&nova).await, json!({ "min_cents": 100, "max_cents": 10_000 }));

    let gift = json!({ "amount_cents": 500, "message": "Thank you for last night!" });
    let (status, body) = r.support(&nova, "203.0.113.1", gift).await;
    // 5 dollars at 2,037 sats for one, and exactly that is what the wallet writes.
    assert_eq!((status, &body["amount_sats"]), (StatusCode::OK, &json!(10_185)), "{body}");
    assert_eq!(wallet.asked(), [10_185_000]);
    let invoice = body["invoice"].as_str().unwrap();
    mm_payment::bolt11::assert_invoice_amount_sats(invoice, 10_185).unwrap();

    // Nothing of it stays here.
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_donations WHERE recipient_user_id = $1")
        .bind(&nova)
        .fetch_one(&r.s.pool)
        .await
        .unwrap();
    assert_eq!(kept, 0);
}

#[tokio::test]
async fn support_is_only_where_there_is_a_page_and_a_wallet() {
    let Some(r) = rig(PRICE).await else { return };
    let wallet = Wallet::honest().await;
    let nova = r.creator(Some(&wallet.address)).await;
    let gift = || json!({ "amount_cents": 500 });

    r.page_is(&nova, false).await;
    assert_eq!(r.support(&nova, "203.0.113.2", gift()).await.0, StatusCode::NOT_FOUND);
    r.page_is(&nova, true).await;

    let poor = r.creator(None).await;
    assert_eq!(r.offered(&poor).await, Value::Null);
    assert_eq!(r.support(&poor, "203.0.113.2", gift()).await.0, StatusCode::PRECONDITION_FAILED);

    for wrong in [json!(0), json!(-500), json!(99), json!(10_001)] {
        let (status, body) = r.support(&nova, "203.0.113.2", json!({ "amount_cents": wrong })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{wrong}: {body}");
    }
    let long = json!({ "amount_cents": 500, "message": "a".repeat(151) });
    assert_eq!(r.support(&nova, "203.0.113.2", long).await.0, StatusCode::BAD_REQUEST);

    let mut config = (*r.s.state.config()).clone();
    config.monetization.donations_enabled = false;
    r.s.state.config_handle.store(config);
    assert_eq!(r.offered(&nova).await, Value::Null, "the operator takes no tips");
    assert!(r.support(&nova, "203.0.113.2", gift()).await.0.is_server_error());
    assert_eq!(wallet.asked(), [0u64; 0], "no wallet was asked for any of it");
}

#[tokio::test]
async fn an_invoice_over_another_sum_is_not_passed_on() {
    let Some(r) = rig(PRICE).await else { return };
    let greedy = Wallet::writing(|msat| invoice(Some(msat * 2))).await;
    let nova = r.creator(Some(&greedy.address)).await;
    let (status, body) = r.support(&nova, "203.0.113.3", json!({ "amount_cents": 500 })).await;
    assert_eq!((status, body.get("invoice")), (StatusCode::PAYMENT_REQUIRED, None), "{body}");
}

#[tokio::test]
async fn without_a_rate_nobody_is_asked_for_a_wrong_sum() {
    let Some(r) = rig(0).await else { return };
    let wallet = Wallet::honest().await;
    let nova = r.creator(Some(&wallet.address)).await;
    let (status, body) = r.support(&nova, "203.0.113.4", json!({ "amount_cents": 500 })).await;
    assert_eq!(body["error"], "MM_RATE_UNAVAILABLE", "{status} {body}");
    assert_eq!(wallet.asked(), [0u64; 0]);
}

#[tokio::test]
async fn nobody_makes_this_server_ask_a_wallet_without_end() {
    use mm_api::support::{ASKS_PER_CREATOR, ASKS_PER_VISITOR};
    let Some(r) = rig(PRICE).await else { return };
    let wallet = Wallet::honest().await;
    let nova = r.creator(Some(&wallet.address)).await;
    let ask = async |visitor: String| r.support(&nova, &visitor, json!({ "amount_cents": 500 })).await.0;
    for _ in 0..ASKS_PER_VISITOR {
        assert_eq!(ask("203.0.113.5".into()).await, StatusCode::OK);
    }
    assert_eq!(ask("203.0.113.5".into()).await, StatusCode::TOO_MANY_REQUESTS);
    for n in ASKS_PER_VISITOR..ASKS_PER_CREATOR {
        assert_eq!(ask(format!("198.51.100.{n}")).await, StatusCode::OK);
    }
    assert_eq!(ask("198.51.100.200".into()).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(wallet.asked().len(), ASKS_PER_CREATOR as usize);
}
