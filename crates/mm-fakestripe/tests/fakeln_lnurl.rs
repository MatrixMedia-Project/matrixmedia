//! Integration test: drive `mm-payment::lnurl::LnurlPayClient` against the
//! fakeln endpoints exposed by the running mm-fakestripe binary.
//!
//! Verifies the full LUD-16 → LUD-06 → invoice round trip works without a
//! real Lightning node, which is the demo path mm-server uses when a
//! creator publishes `<name>@localhost:<port>` as their Lightning Address.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mm_payment::lnurl::LnurlPayClient;

/// The binary on a port of its own; it ends with the test, also after a failure.
struct FakeLn {
    child: std::process::Child,
    port: u16,
}

impl Drop for FakeLn {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn start() -> FakeLn {
    // Random port — let the OS assign one.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let child = Command::new(env!("CARGO_BIN_EXE_mm-fakestripe"))
        .env("MM_FAKESTRIPE_LISTEN", format!("127.0.0.1:{port}"))
        .env("MM_FAKESTRIPE_WEBHOOK_URL", "http://127.0.0.1:1/nowhere")
        .env("MM_FAKESTRIPE_WEBHOOK_SECRET", "whsec_irrelevant")
        .env("MM_FAKESTRIPE_WEBHOOK_DELAY_MS", "10")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mm-fakestripe");
    let fake = FakeLn { child, port };
    let deadline = Instant::now() + Duration::from_secs(5);
    let healthy = format!("http://127.0.0.1:{port}/healthz");
    while !reqwest::get(&healthy).await.is_ok_and(|r| r.status().is_success()) {
        assert!(Instant::now() < deadline, "mm-fakestripe did not start within 5s");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    fake
}

#[tokio::test(flavor = "multi_thread")]
async fn lnurl_pay_client_roundtrips_through_fakeln() {
    let fake = start().await;
    let port = fake.port;

    // Drive the real client.
    let address = format!("alice@127.0.0.1:{port}");
    let client = LnurlPayClient::new_allowing_local();

    let invoice = client
        .request_invoice(&address, 5_000, Some("hello from a unit test"))
        .await
        .expect("LnurlPayClient round trip");

    assert!(
        invoice.pr.starts_with("lnbc"),
        "fake BOLT11 should start with `lnbc`, got: {}",
        invoice.pr
    );
    assert!(
        invoice.success_action.is_some(),
        "fakeln should populate a successAction"
    );

    // The invoice must survive the real checks mm-core runs before it
    // stores a donation/paywall claim: parse, exact-amount assertion
    // (the request above was 5_000 msat = 5 sats), and preimage proof
    // against fakeln's well-known test preimage,
    // SHA256("mm-fakeln-preimage").
    const FAKELN_PREIMAGE_HEX: &str =
        "d0cd6a95369f9073fd96a07c0aa2e8a641262b08aaddca2fbf3ef4ed99a48eb7";
    mm_payment::bolt11::assert_invoice_amount_sats(&invoice.pr, 5).expect("5 sats");
    let hash = mm_payment::bolt11::extract_payment_hash(&invoice.pr).expect("payment hash");
    mm_payment::bolt11::verify_preimage(FAKELN_PREIMAGE_HEX, &hash).expect("test preimage");
    assert!(invoice.verify.is_none());
}

/// The two kinds of wallet service a paid share link meets, for demos: one that can be asked
/// whether an invoice is paid, and one that cannot. Each of their invoices is another one, as
/// in real life; mm-core takes an invoice only once.
#[tokio::test(flavor = "multi_thread")]
async fn autopay_pays_itself_and_can_be_asked_silent_does_neither() {
    let fake = start().await;
    let client = LnurlPayClient::new_allowing_local();
    let hash = |pr: &str| mm_payment::bolt11::extract_payment_hash(pr).unwrap();
    let ask = async |name: &str| {
        let address = format!("{name}@127.0.0.1:{}", fake.port);
        client.request_invoice(&address, 5_000, None).await.expect(name)
    };

    let (one, two) = (ask("autopay").await, ask("autopay").await);
    assert_ne!(hash(&one.pr), hash(&two.pr));
    let verify = one.verify.expect("can be asked");
    assert!(!client.is_paid(&verify, &hash(&one.pr)).await.expect("answer"), "not yet");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !client.is_paid(&verify, &hash(&one.pr)).await.expect("answer") {
        assert!(Instant::now() < deadline, "it never paid");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let (one, two) = (ask("silent").await, ask("silent").await);
    assert_ne!(hash(&one.pr), hash(&two.pr));
    assert!(one.verify.is_none() && two.verify.is_none());
}
