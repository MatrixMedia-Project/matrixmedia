//! The money a creator and an operator are shown: `/creator/me/analytics/*`,
//! `/creator/me/earnings` and the admin tip figures, asked over HTTP.
//!
//! Tips are stored through the same `create_donation` the tip route uses, with the ids each
//! way of paying really leaves on a row, so a sum that cannot be read or a tip that lands in
//! the wrong column shows up here.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::OnceLock;

use api_server::{ApiServer, start, user};
use axum::http::StatusCode;
use mm_db::Database;
use mm_db::models::Donation;
use serde_json::Value;
use tokio::sync::Mutex;
use uuid::Uuid;

/// Every test here holds this: the operator's figures are sums over the whole database.
fn file_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// A way of paying, with what it leaves on the tip's row.
#[derive(Clone, Copy)]
enum Paid {
    /// Stripe Checkout, real or fakestripe: a `cs_` session.
    Card,
    /// An invoice from the creator's own wallet: the tip's own id as the session, and the
    /// invoice with its payment hash.
    Lightning,
    /// An invoice from the operator's own wallet, a way that is gone: the invoice's hash as the
    /// session, and nothing else.
    OldLightning,
    /// The payments sandbox standing in for a card: a `mock_` session.
    SandboxCard,
    /// The payments sandbox standing in for Lightning: a `mock_` session, a made-up invoice.
    SandboxLightning,
}

async fn tip(s: &ApiServer, stream: &str, donor: &str, host: &str, cents: i64, paid: Paid, status: &str) {
    let id = Uuid::new_v4();
    let lightning = matches!(paid, Paid::Lightning | Paid::SandboxLightning);
    let donation = Donation {
        id,
        stream_id: stream.into(),
        donor_user_id: donor.into(),
        recipient_user_id: host.into(),
        amount_cents: cents,
        currency: "usd".into(),
        message: None,
        tier: "blue".into(),
        pin_duration_secs: 60,
        stripe_session_id: Some(match paid {
            Paid::Card => format!("cs_test_{}", id.simple()),
            Paid::Lightning => id.to_string(),
            Paid::OldLightning => format!("{0}{0}", id.simple()),
            Paid::SandboxCard | Paid::SandboxLightning => format!("mock_{}", id.simple()),
        }),
        stripe_payment_intent_id: None,
        status: status.into(),
        idempotency_key: id.to_string(),
        created_at: chrono::Utc::now(),
        bolt11: lightning.then(|| format!("lnbc{}", id.simple())),
        payment_hash: lightning.then(|| format!("{0}{0}", id.simple())),
        is_mock: matches!(paid, Paid::SandboxCard | Paid::SandboxLightning),
        stripe_account_id: None,
    };
    s.db.create_donation(&donation).await.expect("store a tip");
}

struct Channel {
    host: String,
    room: String,
    stream: String,
}

async fn channel(s: &ApiServer) -> Channel {
    let host = user("host");
    let (room, row) = s.room().await;
    let stream = s.stream(row, &host, None).await.id;
    Channel { host, room, stream }
}

async fn get(s: &ApiServer, c: &Channel, path: &str) -> Value {
    let (code, body) = s.call("GET", path, Some(&c.host), None).await;
    assert_eq!(code, StatusCode::OK, "GET {path}: {body}");
    body
}

async fn summary(s: &ApiServer, c: &Channel) -> Value {
    get(s, c, &format!("/creator/me/analytics/rooms/{}/summary", c.room)).await
}

async fn top_donors(s: &ApiServer, c: &Channel) -> Vec<Value> {
    let path = format!("/creator/me/analytics/rooms/{}/top-donors", c.room);
    get(s, c, &path).await.as_array().expect("a list").clone()
}

fn cents(v: &Value, key: &str) -> i64 {
    v[key].as_i64().unwrap_or_else(|| panic!("no number {key} in {v}"))
}

#[tokio::test]
async fn the_30_day_numbers_hold_the_tips_that_were_paid() {
    let _file = file_lock().lock().await;
    let Some(s) = start().await else { return };
    let c = channel(&s).await;
    let donor = user("donor");
    tip(&s, &c.stream, &donor, &c.host, 500, Paid::Card, "succeeded").await;
    tip(&s, &c.stream, &donor, &c.host, 1_250, Paid::Card, "succeeded").await;
    tip(&s, &c.stream, &donor, &c.host, 9_900, Paid::Card, "pending").await;

    let numbers = summary(&s, &c).await;
    assert_eq!(cents(&numbers, "donations_cents_30d"), 1_750, "channel summary: {numbers}");

    let rooms = get(&s, &c, "/creator/me/analytics/rooms").await;
    assert_eq!(rooms[0]["matrix_room_id"], c.room.as_str(), "{rooms}");
    assert_eq!(cents(&rooms[0], "donations_cents_30d"), 1_750, "channel list: {rooms}");

    let top = top_donors(&s, &c).await;
    assert_eq!(top.len(), 1, "{top:?}");
    assert_eq!(cents(&top[0], "total_cents"), 1_750, "top tippers: {top:?}");
}

#[tokio::test]
async fn a_lightning_tip_is_never_counted_as_a_card_tip() {
    let _file = file_lock().lock().await;
    let Some(s) = start().await else { return };
    let c = channel(&s).await;
    let (card, lightning) = (user("card"), user("lightning"));
    tip(&s, &c.stream, &card, &c.host, 500, Paid::Card, "succeeded").await;
    tip(&s, &c.stream, &lightning, &c.host, 600, Paid::Lightning, "succeeded").await;
    tip(&s, &c.stream, &lightning, &c.host, 100, Paid::OldLightning, "succeeded").await;
    tip(&s, &c.stream, &lightning, &c.host, 300, Paid::Lightning, "pending").await;

    let numbers = summary(&s, &c).await;
    assert_eq!(cents(&numbers, "stripe_cents_30d"), 500, "card: {numbers}");
    assert_eq!(cents(&numbers, "lightning_paid_cents_30d"), 700, "Lightning: {numbers}");
    assert_eq!(
        cents(&numbers, "lightning_invoice_only_cents_30d"),
        300,
        "Lightning invoices without a proof: {numbers}"
    );

    let by_donor = |top: &[Value], who: &str| -> bool {
        let row = top.iter().find(|r| r["donor_user_id"] == who);
        row.unwrap_or_else(|| panic!("{who} not in {top:?}"))["lightning_only"].as_bool().unwrap()
    };
    let top = top_donors(&s, &c).await;
    assert!(by_donor(&top, &lightning), "tipped with Lightning only: {top:?}");
    assert!(!by_donor(&top, &card), "tipped by card: {top:?}");
}

#[tokio::test]
async fn sandbox_tips_are_not_earnings() {
    let _file = file_lock().lock().await;
    let Some(s) = start().await else { return };
    let c = channel(&s).await;
    let (donor, tester) = (user("donor"), user("tester"));
    tip(&s, &c.stream, &donor, &c.host, 500, Paid::Card, "succeeded").await;
    tip(&s, &c.stream, &donor, &c.host, 700, Paid::Lightning, "succeeded").await;
    tip(&s, &c.stream, &tester, &c.host, 11_000, Paid::SandboxCard, "succeeded").await;
    tip(&s, &c.stream, &tester, &c.host, 13_000, Paid::SandboxLightning, "succeeded").await;

    let earnings = get(&s, &c, "/creator/me/earnings").await;
    assert_eq!(cents(&earnings, "donations_total_cents"), 1_200, "earnings: {earnings}");
    assert_eq!(cents(&earnings, "donations_count"), 2, "earnings: {earnings}");
    assert_eq!(cents(&earnings, "lightning_invoices_total_cents"), 700, "earnings: {earnings}");
    assert_eq!(cents(&earnings, "lightning_invoices_count"), 1, "earnings: {earnings}");

    let numbers = summary(&s, &c).await;
    assert_eq!(cents(&numbers, "donations_cents_30d"), 1_200, "channel summary: {numbers}");
    assert_eq!(cents(&numbers, "unique_donors_30d"), 1, "channel summary: {numbers}");

    let rooms = get(&s, &c, "/creator/me/analytics/rooms").await;
    assert_eq!(cents(&rooms[0], "donations_cents_30d"), 1_200, "channel list: {rooms}");

    let top = top_donors(&s, &c).await;
    assert_eq!(top.len(), 1, "a sandbox tester is no tipper: {top:?}");

    let path = format!("/creator/me/analytics/rooms/{}/timeseries?metric=donations", c.room);
    let series = get(&s, &c, &path).await;
    let drawn: f64 =
        series["buckets"].as_array().unwrap().iter().map(|b| b["value"].as_f64().unwrap()).sum();
    assert_eq!(drawn, 1_200.0, "chart: {series}");
}

#[tokio::test]
async fn sandbox_subscriptions_are_not_income() {
    let _file = file_lock().lock().await;
    let Some(s) = start().await else { return };
    let c = channel(&s).await;
    // Both on the same $5 tier; the second was bought in the payments sandbox.
    s.subscribe(&user("subscriber"), &c.host, &c.room, 1).await;
    let tester = user("tester");
    s.subscribe(&tester, &c.host, &c.room, 1).await;
    sqlx::query("UPDATE mm_subscriptions SET is_mock = true WHERE subscriber_user_id = $1")
        .bind(&tester)
        .execute(&s.pool)
        .await
        .expect("mark the sandbox row");

    let earnings = get(&s, &c, "/creator/me/earnings").await;
    assert_eq!(cents(&earnings, "mrr_cents"), 500, "{earnings}");
    // The count is of people, and the subscriber list shows both.
    assert_eq!(cents(&earnings, "subscribers_active"), 2, "{earnings}");
}

async fn admin(s: &ApiServer, path: &str) -> Value {
    let (code, body) = s.admin_get(path).await;
    assert_eq!(code, StatusCode::OK, "GET {path}: {body}");
    body
}

#[tokio::test]
async fn the_operator_sees_how_each_tip_was_paid() {
    let _file = file_lock().lock().await;
    let Some(s) = start().await else { return };
    let c = channel(&s).await;
    let mut expected = Vec::new();
    for (paid, provider) in [
        (Paid::Card, "stripe"),
        (Paid::Lightning, "lightning"),
        (Paid::OldLightning, "lightning"),
        (Paid::SandboxCard, "stripe"),
        (Paid::SandboxLightning, "lightning"),
    ] {
        let donor = user("payer");
        tip(&s, &c.stream, &donor, &c.host, 500, paid, "succeeded").await;
        expected.push((donor, provider));
    }

    let list = admin(&s, "/donations?limit=100").await;
    for (donor, provider) in expected {
        let row = list["donations"].as_array().unwrap().iter().find(|d| d["donor_user_id"] == *donor);
        let row = row.unwrap_or_else(|| panic!("no tip of {donor} in {list}"));
        assert_eq!(row["provider"], provider, "{row}");
    }
}

#[tokio::test]
async fn sandbox_tips_are_not_the_operators_revenue() {
    let _file = file_lock().lock().await;
    let Some(s) = start().await else { return };
    let c = channel(&s).await;
    let figures = async || {
        let overview = admin(&s, "/platform/metrics-summary").await;
        let revenue = admin(&s, "/platform/revenue").await;
        let stats = admin(&s, "/lightning-stats").await;
        [
            cents(&overview, "donations_total_cents"),
            cents(&revenue["totals"], "gross_cents"),
            cents(&stats["lightning"], "total_amount_cents"),
            cents(&stats["lightning"]["confirmed"], "total_amount_cents"),
            cents(&stats["stripe"], "total_amount_cents"),
        ]
    };
    let before = figures().await;
    tip(&s, &c.stream, &user("tester"), &c.host, 11_000, Paid::SandboxCard, "succeeded").await;
    tip(&s, &c.stream, &user("tester"), &c.host, 13_000, Paid::SandboxLightning, "succeeded").await;
    tip(&s, &c.stream, &user("donor"), &c.host, 500, Paid::Card, "succeeded").await;
    tip(&s, &c.stream, &user("donor"), &c.host, 700, Paid::Lightning, "succeeded").await;
    let after = figures().await;

    let grown: Vec<i64> = after.iter().zip(before).map(|(a, b)| a - b).collect();
    assert_eq!(
        grown,
        [1_200, 1_200, 700, 700, 500],
        "all tips, 30-day revenue, Lightning, confirmed Lightning, card"
    );
}
