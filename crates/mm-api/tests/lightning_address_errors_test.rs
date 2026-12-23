//! A tip or a share-link payment for which the creator's wallet gives no invoice. The payer
//! hears that the Lightning Address did not answer, and nothing about what this server saw
//! when it called the wallet; that goes to the log.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use api_server::{ApiServer, start_custom, user};
use axum::http::StatusCode;
use mm_db::Database;
use mm_db::share_grants_db::{ShareType, insert_share_grant, new_share_grant_id};
use mm_payment::PaymentProviderRegistry;
use mm_payment::mock::MockProvider;
use serde_json::{Value, json};

/// The status and the code the apps know a failed payment by, and the general message.
fn no_answer() -> Value {
    json!({
        "error": "MM_PAYMENT_FAILED",
        "message": "this Lightning Address did not answer correctly",
    })
}

async fn server() -> Option<ApiServer> {
    start_custom(
        |c| c.monetization.donations_enabled = true,
        |state| {
            let mut payments = PaymentProviderRegistry::new();
            payments.register(Arc::new(MockProvider::new()));
            state.payment_registry = Some(Arc::new(payments));
            // The wallets of these tests are on this computer.
            state.lnurl_client = mm_payment::lnurl::LnurlPayClient::new_allowing_local();
        },
    )
    .await
}

/// A live stream whose host is paid at `address`, with a share link that costs 100 sats.
/// Returns the stream's id and the link's.
async fn priced_stream(s: &ApiServer, address: &str) -> (String, String) {
    let (_, room_row) = s.room().await;
    let host = user("host");
    s.db.create_creator_profile(&host, "Host", 0.0)
        .await
        .expect("creator profile");
    s.db.set_creator_lightning_address(&host, Some(address))
        .await
        .expect("address");
    let stream = s.stream(room_row, &host, None).await;
    sqlx::query(
        "UPDATE mm_streams SET link_access = 'public', paywall_price_sats = 100 WHERE id = $1",
    )
    .bind(&stream.id)
    .execute(&s.pool)
    .await
    .expect("price the stream");
    let grant = new_share_grant_id();
    let expires = chrono::Utc::now() + chrono::Duration::hours(1);
    insert_share_grant(
        &s.pool,
        &grant,
        "stream",
        &stream.id,
        &host,
        expires,
        ShareType::ShareForAllPaid,
    )
    .await
    .expect("share link");
    (stream.id, grant)
}

/// How many tips and share-link payments are stored for the stream.
async fn stored(s: &ApiServer, stream_id: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM mm_donations WHERE stream_id = $1)
              + (SELECT count(*) FROM mm_paywall_claims WHERE target_id = $1)",
    )
    .bind(stream_id)
    .fetch_one(&s.pool)
    .await
    .expect("count")
}

#[tokio::test]
async fn a_wallet_that_does_not_answer_is_named_as_the_problem_and_nothing_more() {
    let Some(s) = server().await else { return };
    // Nothing listens on the discard port.
    let (stream, grant) = priced_stream(&s, "sats@127.0.0.1:9").await;
    let tip = json!({ "stream_id": stream, "amount_cents": 500, "payment_provider": "lightning" });
    let invoice = format!("/streams/{stream}/paywall/invoice");
    for (path, who, body) in [
        ("/donations", Some(user("donor")), tip),
        (invoice.as_str(), None, json!({ "grant_id": grant })),
    ] {
        let (status, answer) = s.call("POST", path, who.as_deref(), Some(body)).await;
        assert_eq!(
            (status, answer),
            (StatusCode::PAYMENT_REQUIRED, no_answer()),
            "{path}"
        );
    }
    assert_eq!(
        stored(&s, &stream).await,
        0,
        "nothing was invoiced, so nothing is stored"
    );
}

/// The price of a share link and the note sent with it are not the viewer's, so the viewer
/// is not told what is wrong with them.
#[tokio::test]
async fn a_share_link_viewer_is_not_told_about_the_hosts_price() {
    let Some(s) = server().await else { return };
    // A wallet that takes no less than 1,000 sats.
    let metadata = json!({
        "callback": "https://wallet.example/cb", "tag": "payRequest", "metadata": "[]",
        "minSendable": 1_000_000, "maxSendable": 10_000_000, "commentAllowed": 200,
    });
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let wallet = axum::Router::new().route(
        "/.well-known/lnurlp/{name}",
        axum::routing::get(async move || {
            count.fetch_add(1, Ordering::SeqCst);
            axum::Json(metadata)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("sats@{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, wallet).await.unwrap() });

    let (stream, grant) = priced_stream(&s, &address).await;
    let path = format!("/streams/{stream}/paywall/invoice");
    let (status, answer) = s
        .call("POST", &path, None, Some(json!({ "grant_id": grant })))
        .await;
    assert_eq!(
        (status, answer),
        (StatusCode::PAYMENT_REQUIRED, no_answer())
    );
    assert_eq!(asked.load(Ordering::SeqCst), 1, "the wallet named its limits");
    assert_eq!(stored(&s, &stream).await, 0);
}
