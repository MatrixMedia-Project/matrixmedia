//! Paying for a share link from an ordinary wallet, as a visitor of the web page does: the
//! page creates an invoice, the visitor pays it somewhere else, and the page asks the server
//! whether it is paid. The money goes from wallet to wallet; the server only ever learns of
//! it from the creator's wallet service (LUD-21) or from the payer's proof.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use api_server::{ApiServer, start_custom, user};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use mm_db::Database;
use mm_db::share_grants_db::{ShareType, insert_share_grant, new_share_grant_id};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The wallet service behind the creator's Lightning Address, with real signed invoices.
#[derive(Clone)]
struct Wallet {
    host: String,
    /// Whether its invoices can be checked (LUD-21).
    checkable: bool,
    /// For how many seconds its invoices can be paid.
    payable_for: Arc<AtomicU64>,
    /// How often it was asked whether an invoice is paid.
    asked: Arc<AtomicUsize>,
    /// It takes the question and does not answer.
    hangs: Arc<AtomicBool>,
    /// It has had enough questions.
    refuses: Arc<AtomicBool>,
    /// What it sends as proof instead of the right one.
    false_proof: Arc<Mutex<Option<Value>>>,
    /// Invoice to preimage and whether it is paid.
    invoices: Arc<Mutex<HashMap<String, (String, bool)>>>,
}

impl Wallet {
    async fn start(checkable: bool) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let wallet = Self {
            host: listener.local_addr().unwrap().to_string(),
            checkable,
            payable_for: Arc::new(AtomicU64::new(600)),
            asked: Arc::default(),
            hangs: Arc::default(),
            refuses: Arc::default(),
            false_proof: Arc::default(),
            invoices: Arc::default(),
        };
        let router = axum::Router::new()
            .route("/.well-known/lnurlp/{name}", axum::routing::get(metadata))
            .route("/cb", axum::routing::get(callback))
            .route("/verify/{hash}", axum::routing::get(verify))
            .with_state(wallet.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        wallet
    }

    fn address(&self) -> String {
        format!("sats@{}", self.host)
    }

    /// Somebody pays the invoice. Their wallet learns the preimage; the page does not.
    fn pay(&self, invoice: &str) -> String {
        let mut invoices = self.invoices.lock().unwrap();
        let entry = invoices.get_mut(invoice).expect("an invoice of this wallet");
        entry.1 = true;
        entry.0.clone()
    }
}

async fn metadata(State(w): State<Wallet>) -> axum::Json<Value> {
    axum::Json(json!({
        "callback": format!("http://{}/cb", w.host), "tag": "payRequest", "metadata": "[]",
        "minSendable": 1_000, "maxSendable": 10_000_000, "commentAllowed": 200,
    }))
}

async fn callback(
    State(w): State<Wallet>,
    Query(q): Query<HashMap<String, String>>,
) -> axum::Json<Value> {
    use bitcoin::hashes::Hash as _;
    let preimage: [u8; 32] = Sha256::digest(uuid::Uuid::new_v4().as_bytes()).into();
    let hash: [u8; 32] = Sha256::digest(preimage).into();
    let secret = bitcoin::secp256k1::SecretKey::from_slice(&[0x42; 32]).unwrap();
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let invoice = lightning_invoice::InvoiceBuilder::new(lightning_invoice::Currency::BitcoinTestnet)
        .description("test".to_string())
        .payment_hash(bitcoin::hashes::sha256::Hash::from_byte_array(hash))
        .payment_secret(lightning_invoice::PaymentSecret([0x11; 32]))
        .current_timestamp()
        .expiry_time(std::time::Duration::from_secs(w.payable_for.load(Ordering::SeqCst)))
        .min_final_cltv_expiry_delta(144)
        .amount_milli_satoshis(q["amount"].parse().unwrap())
        .build_signed(|h| secp.sign_ecdsa_recoverable(h, &secret))
        .unwrap()
        .to_string();
    w.invoices
        .lock()
        .unwrap()
        .insert(invoice.clone(), (hex::encode(preimage), false));
    let mut answer = json!({ "status": "OK", "routes": [], "pr": invoice });
    if w.checkable {
        answer["verify"] = json!(format!("http://{}/verify/{}", w.host, hex::encode(hash)));
    }
    axum::Json(answer)
}

/// LUD-21, as the wallets that have it answer.
async fn verify(
    State(w): State<Wallet>,
    Path(hash): Path<String>,
) -> Result<axum::Json<Value>, StatusCode> {
    w.asked.fetch_add(1, Ordering::SeqCst);
    if w.hangs.load(Ordering::SeqCst) {
        std::future::pending::<()>().await;
    }
    if w.refuses.load(Ordering::SeqCst) {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let invoices = w.invoices.lock().unwrap();
    for (invoice, (preimage, paid)) in invoices.iter() {
        if hex::encode(Sha256::digest(hex::decode(preimage).unwrap())) == hash {
            let mut shown = json!(paid.then_some(preimage));
            if let Some(instead) = &*w.false_proof.lock().unwrap() {
                shown = instead.clone();
            }
            return Ok(axum::Json(
                json!({ "status": "OK", "settled": paid, "preimage": shown, "pr": invoice }),
            ));
        }
    }
    Ok(axum::Json(json!({ "status": "ERROR", "reason": "Not found" })))
}

/// Something behind a paid share link, and somebody in front of the page.
struct Sale {
    server: ApiServer,
    wallet: Wallet,
    /// `streams` or `recordings`.
    kind: &'static str,
    target: String,
    grant: String,
}

/// The secret a browser makes before it pays.
const SECRET: &str = "0123456789abcdef0123456789abcdef";

async fn sale(kind: &'static str, checkable: bool, share: ShareType) -> Option<Sale> {
    let server = start_custom(
        |_| {},
        |state| state.lnurl_client = mm_payment::lnurl::LnurlPayClient::new_allowing_local(),
    )
    .await?;
    let wallet = Wallet::start(checkable).await;
    let (_, room_row) = server.room().await;
    let host = user("host");
    server.db.create_creator_profile(&host, "Host", 0.0).await.expect("creator profile");
    server
        .db
        .set_creator_lightning_address(&host, Some(&wallet.address()))
        .await
        .expect("address");
    let stream = server.stream(room_row, &host, None).await;
    let target = match kind {
        "streams" => stream.id,
        _ => server.recording(&stream, None).await.id,
    };
    sqlx::query(&format!(
        "UPDATE mm_{kind} SET link_access = 'public', paywall_price_sats = 100 WHERE id = $1"
    ))
    .bind(&target)
    .execute(&server.pool)
    .await
    .expect("price");
    let grant = new_share_grant_id();
    let expires = chrono::Utc::now() + chrono::Duration::hours(1);
    let one = kind.trim_end_matches('s');
    insert_share_grant(&server.pool, &grant, one, &target, &host, expires, share)
        .await
        .expect("share link");
    Some(Sale { server, wallet, kind, target, grant })
}

async fn live(checkable: bool) -> Option<Sale> {
    sale("streams", checkable, ShareType::ShareForAllPaid).await
}

impl Sale {
    async fn call(&self, what: &str, mut body: Value) -> (StatusCode, Value) {
        body["grant_id"] = json!(self.grant);
        let path = format!("/{}/{}/paywall/{what}", self.kind, self.target);
        self.server.call("POST", &path, None, Some(body)).await
    }

    /// Ask for an invoice as the page does; the claim id and the invoice.
    async fn invoice(&self) -> (String, String) {
        self.invoice_with(json!({ "access_token": SECRET })).await
    }

    async fn invoice_with(&self, body: Value) -> (String, String) {
        let (status, body) = self.call("invoice", body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["wallet_confirms"], self.wallet.checkable, "{body}");
        let text = |key: &str| body[key].as_str().unwrap().to_string();
        (text("claim_id"), text("bolt11"))
    }

    async fn status(&self, claim: &str) -> Value {
        let (status, body) = self.call("status", json!({ "claim_id": claim })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn proof(&self, claim: &str, preimage: &str) -> (StatusCode, Value) {
        self.call("proof", json!({ "claim_id": claim, "preimage": preimage })).await
    }

    /// Whether the recording is given out for this secret, asked like the page.
    async fn plays_with(&self, token: &str) -> bool {
        assert_eq!(self.kind, "recordings");
        let path = format!("/recordings/{}/public-view", self.target);
        let body = json!({ "grant_id": self.grant, "access_token": token });
        let (status, body) = self.server.call("POST", &path, None, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["playback_url"].is_string()
    }

    async fn sql(&self, query: &str) {
        sqlx::query(query)
            .bind(&self.target)
            .execute(&self.server.pool)
            .await
            .expect("sql");
    }

    /// The wallet may be asked again.
    async fn a_moment_later(&self) {
        self.sql(
            "UPDATE mm_paywall_checks SET asked_at = now() - interval '4 seconds'
              WHERE claim_id IN (SELECT id FROM mm_paywall_claims WHERE target_id = $1)",
        )
        .await;
    }

    /// The time of the invoice is over and the clean-up has run.
    async fn time_is_over(&self) {
        self.sql(
            "UPDATE mm_paywall_claims SET expires_at = now() - interval '1 second' WHERE target_id = $1",
        )
        .await;
        mm_db::paywall_db::expire_pending_claims(&self.server.pool).await.expect("sweep");
    }
}

#[tokio::test]
async fn a_payment_from_an_ordinary_wallet_opens_the_link() {
    for kind in ["streams", "recordings"] {
        let Some(sale) = sale(kind, true, ShareType::ShareForAllPaid).await else { return };
        let (claim, invoice) = sale.invoice().await;
        assert_eq!(sale.status(&claim).await["status"], "pending");

        sale.wallet.pay(&invoice);
        sale.a_moment_later().await;

        let after = sale.status(&claim).await;
        assert_eq!(after["status"], "succeeded", "{kind}: paid, and the page is told: {after}");
        assert!(after["access_token"].is_null(), "the browser has its own secret: {after}");
        // The answer got lost; the next look says the same.
        assert_eq!(sale.status(&claim).await["status"], "succeeded");
    }
}

/// The whole point: before the payment the secret opens nothing, afterwards it does.
#[tokio::test]
async fn the_browsers_own_secret_opens_the_video_once_it_is_paid() {
    let paid = ShareType::ShareForAllPaid;
    let Some(sale) = sale("recordings", true, paid).await else { return };
    let (claim, invoice) = sale.invoice().await;
    assert!(!sale.plays_with(SECRET).await, "not paid");
    sale.wallet.pay(&invoice);
    assert_eq!(sale.status(&claim).await["status"], "succeeded");
    assert!(sale.plays_with(SECRET).await, "paid");
    assert!(!sale.plays_with(&"f".repeat(32)).await, "somebody else's secret");
}

/// The same for a live broadcast: 402 before the payment, and a place afterwards.
#[tokio::test]
async fn the_browsers_own_secret_opens_a_live_broadcast() {
    let Some(sale) = live(true).await else { return };
    let (claim, invoice) = sale.invoice().await;
    let join = async || {
        let path = format!("/streams/{}/public-join", sale.target);
        let body = json!({ "grant_id": sale.grant, "access_token": SECRET });
        sale.server.call("POST", &path, None, Some(body)).await
    };
    let (status, body) = join().await;
    assert_eq!((status, &body["error"]), (StatusCode::PAYMENT_REQUIRED, &json!("MM_PAYMENT_REQUIRED")));
    sale.wallet.pay(&invoice);
    assert_eq!(sale.status(&claim).await["status"], "succeeded");
    let (status, body) = join().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["sfu_token"].as_str().is_some_and(|t| !t.is_empty()), "{body}");
}

/// The wallet service of one creator takes questions and does not answer. Who pays another
/// creator must not notice.
#[tokio::test]
async fn a_wallet_that_hangs_holds_up_only_its_own_creator() {
    let Some(slow) = live(true).await else { return };
    let Some(other) = live(true).await else { return };
    let mut waiting = Vec::new();
    for _ in 0..20 {
        waiting.push(slow.invoice().await.0);
    }
    let (claim, invoice) = other.invoice().await;
    other.wallet.pay(&invoice);
    slow.wallet.hangs.store(true, Ordering::SeqCst);

    let slow = Arc::new(slow);
    let pages: Vec<_> = waiting
        .into_iter()
        .map(|claim| {
            let slow = slow.clone();
            tokio::spawn(async move { slow.status(&claim).await })
        })
        .collect();
    while slow.wallet.asked.load(Ordering::SeqCst) < 4 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(other.status(&claim).await["status"], "succeeded");
    assert_eq!(slow.wallet.asked.load(Ordering::SeqCst), 4, "questions open for one creator");
    pages.iter().for_each(|page| page.abort());
}

/// A page from before this change, still open in a browser, makes no secret.
#[tokio::test]
async fn an_older_page_gets_its_token_once() {
    for by_proof in [false, true] {
        let paid = ShareType::ShareForAllPaid;
        let Some(sale) = sale("recordings", true, paid).await else { return };
        let (claim, invoice) = sale.invoice_with(json!({})).await;
        let preimage = sale.wallet.pay(&invoice);
        let first = match by_proof {
            true => sale.proof(&claim, &preimage).await.1,
            false => sale.status(&claim).await,
        };
        let token = first["access_token"].as_str().unwrap_or_else(|| panic!("{first}"));
        assert!(sale.plays_with(token).await);
        assert!(sale.status(&claim).await["access_token"].is_null(), "only once");
    }
}

#[tokio::test]
async fn a_payment_or_a_proof_that_comes_late_still_opens_the_link() {
    let Some(asked) = live(true).await else { return };
    let (claim, invoice) = asked.invoice().await;
    asked.time_is_over().await;
    assert_eq!(asked.status(&claim).await["status"], "expired");
    asked.wallet.pay(&invoice);
    asked.a_moment_later().await;
    assert_eq!(asked.status(&claim).await["status"], "succeeded", "the wallet knows");

    let Some(silent) = live(false).await else { return };
    let (claim, invoice) = silent.invoice().await;
    let preimage = silent.wallet.pay(&invoice);
    silent.time_is_over().await;
    let (status, body) = silent.proof(&claim, &preimage).await;
    assert_eq!((status, &body["status"]), (StatusCode::OK, &json!("succeeded")), "{body}");
    assert_eq!(silent.wallet.asked.load(Ordering::SeqCst), 0, "it cannot be asked");
}

/// The page waits as long as paying helps: until the invoice ends, but no longer than the link
/// lives, and never longer than a day.
#[tokio::test]
async fn the_page_is_told_until_when_paying_helps() {
    let Some(sale) = live(true).await else { return };
    let hour = 3_600;
    for (invoice, link, page) in [(300, hour, 300), (30 * 24 * hour, hour, hour), (30 * 24 * hour, 48 * hour, 24 * hour)] {
        sale.wallet.payable_for.store(invoice as u64, Ordering::SeqCst);
        sqlx::query("UPDATE mm_share_grants SET expires_at = now() + make_interval(secs => $2) WHERE id = $1::uuid")
            .bind(&sale.grant)
            .bind(link as f64)
            .execute(&sale.server.pool)
            .await
            .expect("link");
        let (_, body) = sale.call("invoice", json!({ "access_token": SECRET })).await;
        let end = chrono::DateTime::parse_from_rfc3339(body["expires_at"].as_str().unwrap()).unwrap();
        let secs = (end.to_utc() - chrono::Utc::now()).num_seconds();
        assert!((page - 10..=page + 1).contains(&secs), "{invoice} {link}: {secs}");
        let told = body["payable_for_secs"].as_i64().unwrap();
        assert!((page - 10..=page + 1).contains(&told), "{invoice} {link}: {told}");
        let link_end = chrono::DateTime::parse_from_rfc3339(body["link_ends_at"].as_str().unwrap()).unwrap();
        assert!((link_end.to_utc() - chrono::Utc::now()).num_seconds() > link - 10);
        assert_eq!(body["single_use"], false);
    }
}

/// The creator chose the wallet service. A yes without the right proof is not believed.
#[tokio::test]
async fn a_wallet_that_says_paid_without_the_right_proof_is_not_believed() {
    let Some(sale) = live(true).await else { return };
    let (claim, invoice) = sale.invoice().await;
    let preimage = sale.wallet.pay(&invoice);
    for instead in [json!("ab".repeat(32)), json!(""), Value::Null, json!(1)] {
        *sale.wallet.false_proof.lock().unwrap() = Some(instead.clone());
        sale.a_moment_later().await;
        assert_eq!(sale.status(&claim).await["status"], "pending", "{instead}");
    }
    // The viewer still gets in with the proof from their own wallet.
    let (status, body) = sale.proof(&claim, &preimage).await;
    assert_eq!((status, &body["status"]), (StatusCode::OK, &json!("succeeded")), "{body}");
}

/// Everybody with the link can make this server ask.
#[tokio::test]
async fn many_questions_at_once_are_one_question_to_the_wallet() {
    let Some(sale) = live(true).await else { return };
    let (claim, invoice) = sale.invoice().await;
    let looks = futures::future::join_all((0..10).map(|_| sale.status(&claim))).await;
    assert!(looks.iter().all(|l| l["status"] == "pending"));
    assert_eq!(sale.wallet.asked.load(Ordering::SeqCst), 1);

    sale.wallet.pay(&invoice);
    sale.a_moment_later().await;
    futures::future::join_all((0..10).map(|_| sale.status(&claim))).await;
    assert_eq!(sale.wallet.asked.load(Ordering::SeqCst), 2);
    assert_eq!(sale.status(&claim).await["status"], "succeeded", "both pages get in");
    sale.a_moment_later().await;
    sale.status(&claim).await;
    assert_eq!(sale.wallet.asked.load(Ordering::SeqCst), 2, "settled, nothing to ask");
}

#[tokio::test]
async fn nobody_is_asked_to_pay_for_a_place_that_is_not_there() {
    let Some(sale) = live(true).await else { return };
    sale.sql(
        "UPDATE mm_rooms SET max_participants =
                (SELECT count(*) FROM mm_participants WHERE stream_id = $1 AND left_at IS NULL)
          WHERE id = (SELECT room_id FROM mm_streams WHERE id = $1)",
    )
    .await;
    let (status, body) = sale.call("invoice", json!({ "access_token": SECRET })).await;
    assert_eq!((status, &body["error"]), (StatusCode::CONFLICT, &json!("MM_ROOM_FULL")), "{body}");
    sale.sql(
        "UPDATE mm_rooms SET max_participants = max_participants + 1
          WHERE id = (SELECT room_id FROM mm_streams WHERE id = $1)",
    )
    .await;
    sale.invoice().await;
}

/// The places were taken while the visitor paid. The payment counts, and they get in later.
#[tokio::test]
async fn whoever_has_paid_gets_in_when_a_place_is_free() {
    let Some(sale) = live(true).await else { return };
    let (claim, invoice) = sale.invoice().await;
    sale.wallet.pay(&invoice);
    let places = async |sql: &str| {
        sale.sql(&format!(
            "UPDATE mm_rooms SET max_participants = {sql}
              WHERE id = (SELECT room_id FROM mm_streams WHERE id = $1)"
        ))
        .await;
    };
    places("(SELECT count(*) FROM mm_participants WHERE stream_id = $1 AND left_at IS NULL)").await;
    assert_eq!(sale.status(&claim).await["status"], "succeeded");
    let join = async || {
        let path = format!("/streams/{}/public-join", sale.target);
        let body = json!({ "grant_id": sale.grant, "access_token": SECRET });
        sale.server.call("POST", &path, None, Some(body)).await
    };
    let (status, body) = join().await;
    assert_eq!((status, &body["error"]), (StatusCode::CONFLICT, &json!("MM_ROOM_FULL")), "{body}");
    places("max_participants + 1").await;
    let (status, body) = join().await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_link_for_one_viewer_is_not_sold_twice() {
    for kind in ["streams", "recordings"] {
        let Some(sale) = sale(kind, true, ShareType::SingleSharePaid).await else { return };
        let (claim, invoice) = sale.invoice().await;
        sale.invoice_with(json!({ "access_token": "x".repeat(40) })).await; // nobody has paid yet
        sale.wallet.pay(&invoice);
        assert_eq!(sale.status(&claim).await["status"], "succeeded");
        let (status, body) = sale.call("invoice", json!({ "access_token": "y".repeat(40) })).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{kind}: {body}");
    }
}

/// Two invoices of a link for one viewer were out before anybody had paid. Once one is paid,
/// whoever holds the other is told so, and does not get in with it either.
#[tokio::test]
async fn the_second_invoice_of_a_link_for_one_viewer_is_worth_nothing() {
    let one = ShareType::SingleSharePaid;
    let Some(sale) = sale("recordings", true, one).await else { return };
    let (first, paid) = sale.invoice().await;
    let other_secret = "x".repeat(40);
    let (_, answer) = sale.call("invoice", json!({ "access_token": other_secret })).await;
    assert_eq!(answer["single_use"], true, "the page has to say so: {answer}");
    let second = answer["claim_id"].as_str().unwrap();
    sale.wallet.pay(&paid);
    assert_eq!(sale.status(&first).await["status"], "succeeded");

    let (status, body) = sale.call("status", json!({ "claim_id": second })).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let preimage = sale.wallet.pay(answer["bolt11"].as_str().unwrap());
    let (status, body) = sale.proof(second, &preimage).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!sale.plays_with(&other_secret).await);
    assert!(sale.plays_with(SECRET).await, "the first payer");
}

#[tokio::test]
async fn nothing_is_sold_over_a_link_that_is_about_to_end() {
    let Some(sale) = live(true).await else { return };
    for (left, sold) in [("9 minutes", false), ("11 minutes", true)] {
        sqlx::query(&format!("UPDATE mm_share_grants SET expires_at = now() + interval '{left}' WHERE id = $1::uuid"))
            .bind(&sale.grant)
            .execute(&sale.server.pool)
            .await
            .expect("link");
        let (status, body) = sale.call("invoice", json!({ "access_token": SECRET })).await;
        assert_eq!(status == StatusCode::OK, sold, "{left}: {status} {body}");
    }
}

/// A script that takes invoices and pays none is stopped before it takes them from everybody.
#[tokio::test]
async fn one_visitor_cannot_use_up_the_invoices_of_a_link() {
    let Some(sale) = live(true).await else { return };
    let http = reqwest::Client::new();
    let url = format!("{}/_mm/client/v1/streams/{}/paywall/invoice", sale.server.root, sale.target);
    let ask = async |address: String| {
        http.post(&url)
            .header("x-forwarded-for", address)
            .json(&json!({ "grant_id": sale.grant, "access_token": SECRET }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    };
    // Asks until somebody is refused, a few at a time, and says how many got an invoice.
    let sold = async |visitor: Option<&str>| {
        let mut sold = 0;
        for round in 0..100 {
            let answers = futures::future::join_all((0..8).map(|n| {
                ask(visitor.map_or_else(|| format!("198.51.{round}.{n}"), str::to_owned))
            }))
            .await;
            assert!(answers.iter().all(|s| [200, 429].contains(s)), "{answers:?}");
            sold += answers.iter().filter(|s| **s == 200).count();
            if answers.contains(&429) {
                return sold;
            }
        }
        panic!("{sold} invoices and nobody was refused");
    };
    // Both limits refill while the test runs, on a slow machine by a lot: one more in 6 s for
    // the visitor, two more in every second for the link.
    let began = std::time::Instant::now();
    let script = sold(Some("203.0.113.1")).await;
    let most = 10 + began.elapsed().as_secs() as usize / 6;
    assert!((10..=most).contains(&script), "{script} for one visitor, not 10 to {most}");

    // 120 for the link, and the script has some of them.
    let all = script + sold(None).await;
    let most = 120 + (began.elapsed().as_secs_f64() * 2.0) as usize;
    assert!((120..=most).contains(&all), "{all} over the link, not 120 to {most}");
}

/// The creator takes the video back while somebody has the invoice on the screen.
#[tokio::test]
async fn nobody_is_asked_to_pay_for_a_video_that_is_gone() {
    for kind in ["streams", "recordings"] {
        for (change, expected) in [
            ("link_access = 'members'", StatusCode::NOT_FOUND),
            ("min_tier_level = 1", StatusCode::PAYMENT_REQUIRED),
        ] {
            let Some(sale) = sale(kind, true, ShareType::ShareForAllPaid).await else { return };
            let (claim, _) = sale.invoice().await;
            assert_eq!(sale.status(&claim).await["status"], "pending");
            sale.sql(&format!("UPDATE mm_{kind} SET {change} WHERE id = $1")).await;
            let (status, body) = sale.call("status", json!({ "claim_id": claim })).await;
            assert_eq!(status, expected, "{kind}, {change}: {body}");
        }
    }
}

/// The page may ask while the proof is on its way. That it is this visitor who has paid must not
/// count as "somebody else was faster".
#[tokio::test]
async fn the_payer_of_a_link_for_one_viewer_is_not_refused_for_their_own_payment() {
    for _ in 0..5 {
        let Some(sale) = sale("recordings", true, ShareType::SingleSharePaid).await else { return };
        let (claim, invoice) = sale.invoice().await;
        let preimage = sale.wallet.pay(&invoice);
        let answers = futures::future::join_all((0..40).map(async |n| {
            tokio::time::sleep(std::time::Duration::from_micros(n * 700)).await;
            sale.proof(&claim, &preimage).await
        }))
        .await;
        for (status, body) in answers {
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }
}

#[tokio::test]
async fn a_wallet_service_that_refuses_is_left_alone_for_a_while() {
    let Some(sale) = live(true).await else { return };
    let (claim, invoice) = sale.invoice().await;
    sale.wallet.pay(&invoice);
    sale.wallet.refuses.store(true, Ordering::SeqCst);
    let later = async |seconds: u32| {
        sale.sql(&format!(
            "UPDATE mm_paywall_checks SET asked_at = asked_at - interval '{seconds} seconds'
              WHERE claim_id IN (SELECT id FROM mm_paywall_claims WHERE target_id = $1)"
        ))
        .await;
        sale.status(&claim).await["status"].as_str().unwrap().to_string()
    };
    assert_eq!(sale.status(&claim).await["status"], "pending");
    sale.wallet.refuses.store(false, Ordering::SeqCst);
    assert_eq!(later(10).await, "pending");
    assert_eq!(sale.wallet.asked.load(Ordering::SeqCst), 1, "not asked again yet");
    assert_eq!(later(6).await, "succeeded");
}

#[tokio::test]
async fn a_secret_that_could_be_guessed_is_refused() {
    let Some(sale) = live(true).await else { return };
    for bad in ["", "short", &"a".repeat(31), &"a".repeat(129), &format!("{}é", "a".repeat(40)), &" ".repeat(40)] {
        let (status, body) = sale.call("invoice", json!({ "access_token": bad })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad:?}: {body}");
    }
}
