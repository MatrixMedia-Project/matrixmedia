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

use api_server::{ApiServer, start, user};
use axum::http::StatusCode;
use mm_db::Database;
use mm_db::models::Donation;
use serde_json::Value;
use uuid::Uuid;

/// A way of paying, with what it leaves on the tip's row.
#[derive(Clone, Copy)]
enum Paid {
    /// Stripe Checkout, real or fakestripe: a `cs_` session.
    Card,
    /// An invoice from the creator's own wallet: the tip's own id as the session, and the
    /// invoice with its payment hash.
    Lightning,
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
    let Some(s) = start().await else { return };
    let c = channel(&s).await;
    let (card, lightning) = (user("card"), user("lightning"));
    tip(&s, &c.stream, &card, &c.host, 500, Paid::Card, "succeeded").await;
    tip(&s, &c.stream, &lightning, &c.host, 700, Paid::Lightning, "succeeded").await;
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
