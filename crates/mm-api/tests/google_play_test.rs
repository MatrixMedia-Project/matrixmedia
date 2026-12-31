//! What somebody can do whose app was installed from Google Play (mm-api's `google_play`): as
//! long as the operator has not switched it on, nothing that is sold, and everything else.
//! Through the real routes and a real Postgres (`just test-db`).

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::Arc;

use api_server::{ApiServer, start_custom, user};
use axum::http::StatusCode;
use mm_payment::PaymentProviderRegistry;
use mm_payment::mock::MockProvider;
use serde_json::{Value, json};
use uuid::Uuid;

const FROM_PLAY: &str = "matrixmedia-android/0.3.0 (android; build 18; source google-play)";
/// Apps that are sold to as before.
const FROM_ELSEWHERE: [&str; 3] = [
    "matrixmedia-android/0.2.0 (android; build 17)",
    "matrixmedia-android/0.3.0 (android; build 18; source f-droid)",
    "matrixmedia-web/0.13.0",
];
const NO_SUBSCRIPTIONS: &str = "501 MM_SUBSCRIPTIONS_DISABLED";
const NO_PAYMENTS: &str = "501 MM_MONETIZATION_DISABLED";

/// A creator with two tiers, and somebody who may pay with pretended money.
struct Rig {
    s: ApiServer,
    creator: String,
    fan: String,
    small: Uuid,
    large: Uuid,
}

async fn rig() -> Option<Rig> {
    let s = start_custom(
        |config| config.monetization.donations_enabled = true,
        |state| {
            let mut payments = PaymentProviderRegistry::new();
            payments.register(Arc::new(MockProvider::new()));
            state.payment_registry = Some(Arc::new(payments));
        },
    )
    .await?;
    let (creator, fan) = (user("creator"), user("fan"));
    sqlx::query(
        "INSERT INTO mm_creator_profiles (user_id, display_name, stripe_account_id, onboarding_complete)
         VALUES ($1, 'Creator', 'acct_' || md5($1), true)",
    )
    .bind(&creator)
    .execute(&s.pool)
    .await
    .expect("creator");
    sqlx::query("INSERT INTO mm_mock_users (user_id, enabled) VALUES ($1, true)")
        .bind(&fan)
        .execute(&s.pool)
        .await
        .expect("sandbox");
    let mut tiers = Vec::new();
    for level in [1, 2] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO mm_subscription_tiers
                (creator_user_id, tier_level, name, price_cents, currency, perks_json, is_active)
             VALUES ($1, $2, 'Tier ' || $2, 500 * $2, 'usd', '[]'::jsonb, true) RETURNING id",
        )
        .bind(&creator)
        .bind(level)
        .fetch_one(&s.pool)
        .await
        .expect("tier");
        tiers.push(id);
    }
    Some(Rig { s, creator, fan, small: tiers[0], large: tiers[1] })
}

macro_rules! rig_or_skip {
    () => {{
        let Some(rig) = rig().await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig
    }};
}

/// `501 MM_SUBSCRIPTIONS_DISABLED` for a refusal, `200` for anything else.
fn show((status, body): &(StatusCode, Value)) -> String {
    match body["error"].as_str() {
        Some(code) => format!("{} {code}", status.as_u16()),
        None => status.as_u16().to_string(),
    }
}

impl Rig {
    async fn fan(&self, client: &str, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.s.call_from(client, method, path, Some(&self.fan), body).await
    }

    /// The fan's subscription to the small tier, in this state.
    async fn subscription(&self, status: &str, cancelled: bool) -> Uuid {
        sqlx::query("DELETE FROM mm_subscriptions WHERE subscriber_user_id = $1")
            .bind(&self.fan)
            .execute(&self.s.pool)
            .await
            .expect("clear");
        sqlx::query_scalar(
            "INSERT INTO mm_subscriptions
                (subscriber_user_id, creator_user_id, tier_id, status, cancel_at_period_end,
                 current_period_end, last_invoice_url, is_mock)
             VALUES ($1, $2, $3, $4, $5, now() + interval '20 days', 'https://pay.example/invoice', true)
             RETURNING id",
        )
        .bind(&self.fan)
        .bind(&self.creator)
        .bind(self.small)
        .bind(status)
        .bind(cancelled)
        .fetch_one(&self.s.pool)
        .await
        .expect("subscription")
    }

    fn tiers_path(&self) -> String {
        format!("/creators/{}/tiers", urlencoding::encode(&self.creator))
    }

    /// The operator changes the switch while the server runs.
    fn switch(&self, on: bool) {
        let mut config = (*self.s.state.config_handle.load()).clone();
        config.monetization.google_play_payments = on;
        self.s.state.config_handle.store(config);
    }

    /// Every sale once, as the app `client`: what is asked for, and the answer.
    async fn sales(&self, client: &str) -> Vec<(&'static str, String)> {
        let mut answers = Vec::new();
        answers.push(("the price list", show(&self.fan(client, "GET", &self.tiers_path(), None).await)));

        self.subscription("cancelled", false).await;
        let buy = Some(json!({ "tier_id": self.small }));
        answers.push(("a subscription", show(&self.fan(client, "POST", "/subscriptions", buy).await)));

        let ended = self.subscription("cancelled", false).await;
        let again = format!("/subscriptions/{ended}/resume");
        answers.push(("one that had ended", show(&self.fan(client, "POST", &again, None).await)));

        let running = self.subscription("active", false).await;
        let change = format!("/subscriptions/{running}/change-tier");
        let larger = Some(json!({ "tier_id": self.large }));
        answers.push(("another tier", show(&self.fan(client, "POST", &change, larger).await)));

        let grant = Some(json!({ "grant_id": Uuid::new_v4() }));
        for (what, kind) in [("a link to a broadcast", "streams"), ("a link to a recording", "recordings")] {
            let invoice = format!("/{kind}/none/paywall/invoice");
            answers.push((what, show(&self.fan(client, "POST", &invoice, grant.clone()).await)));
        }
        answers
    }
}

#[tokio::test]
async fn nothing_is_sold_to_an_app_from_google_play() {
    let rig = rig_or_skip!();
    assert_eq!(
        rig.sales(FROM_PLAY).await,
        [
            ("the price list", NO_SUBSCRIPTIONS.to_owned()),
            ("a subscription", NO_SUBSCRIPTIONS.to_owned()),
            ("one that had ended", NO_SUBSCRIPTIONS.to_owned()),
            ("another tier", NO_SUBSCRIPTIONS.to_owned()),
            ("a link to a broadcast", NO_PAYMENTS.to_owned()),
            ("a link to a recording", NO_PAYMENTS.to_owned()),
        ]
    );
}

/// What the routes answer when they sell: the links do not exist, so they are not found.
fn sold() -> Vec<(&'static str, String)> {
    [
        ("the price list", "200"),
        ("a subscription", "200"),
        ("one that had ended", "200"),
        ("another tier", "200"),
        ("a link to a broadcast", "404 MM_NOT_FOUND"),
        ("a link to a recording", "404 MM_NOT_FOUND"),
    ]
    .map(|(what, answer)| (what, answer.to_owned()))
    .to_vec()
}

#[tokio::test]
async fn every_other_app_is_sold_to_as_before() {
    let rig = rig_or_skip!();
    for client in FROM_ELSEWHERE {
        assert_eq!(rig.sales(client).await, sold(), "{client}");
    }
}

#[tokio::test]
async fn the_switch_counts_at_once() {
    let rig = rig_or_skip!();
    rig.switch(true);
    assert_eq!(rig.sales(FROM_PLAY).await, sold());
    rig.switch(false);
    assert_eq!(show(&rig.fan(FROM_PLAY, "GET", &rig.tiers_path(), None).await), NO_SUBSCRIPTIONS);
}

/// The answer of a server that sells nothing at all stays what it was.
#[tokio::test]
async fn without_payments_the_answer_is_the_old_one() {
    let rig = rig_or_skip!();
    let mut config = (*rig.s.state.config_handle.load()).clone();
    config.monetization.enabled = false;
    rig.s.state.config_handle.store(config);
    for client in [FROM_PLAY, FROM_ELSEWHERE[0]] {
        let (status, body) = rig.fan(client, "GET", &rig.tiers_path(), None).await;
        assert_eq!((status.as_u16(), &body["message"]), (501, &json!("Monetization is not enabled")), "{client}");
    }
}

#[tokio::test]
async fn an_own_subscription_goes_on() {
    let rig = rig_or_skip!();
    let running = rig.subscription("active", false).await;

    let (status, body) = rig.fan(FROM_PLAY, "GET", "/subscriptions", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["subscriptions"][0]["id"], json!(running), "{body}");
    assert_eq!(body["subscriptions"][0]["receipt_url"], "https://pay.example/invoice", "a receipt");

    let check = format!("/subscriptions/check?creator_user_id={}", urlencoding::encode(&rig.creator));
    let (status, body) = rig.fan(FROM_PLAY, "GET", &check, None).await;
    assert_eq!((status, &body["entitled"]), (StatusCode::OK, &json!(true)), "{body}");

    let one = format!("/subscriptions/{running}");
    let cancelled = rig.fan(FROM_PLAY, "DELETE", &one, None).await;
    assert!(cancelled.0.is_success(), "{cancelled:?}");
    let undone = rig.fan(FROM_PLAY, "POST", &format!("{one}/resume"), None).await;
    assert_eq!((undone.0, &undone.1["checkout_url"]), (StatusCode::OK, &Value::Null), "{undone:?}");
}

/// The page of an invoice that is not paid asks for money: that is no receipt. It stays with the
/// subscription after a cancel, and when Stripe gives up.
#[tokio::test]
async fn the_page_of_an_unpaid_invoice_is_left_out() {
    let rig = rig_or_skip!();
    let page = async |client| {
        let (status, body) = rig.fan(client, "GET", "/subscriptions", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["subscriptions"][0]["receipt_url"].clone()
    };
    for status in ["past_due", "cancelled", "expired"] {
        rig.subscription(status, false).await;
        assert_eq!(page(FROM_PLAY).await, Value::Null, "{status}");
        assert_eq!(page(FROM_ELSEWHERE[0]).await, "https://pay.example/invoice", "{status}");
    }
    rig.switch(true);
    assert_eq!(page(FROM_PLAY).await, "https://pay.example/invoice");
}

#[tokio::test]
async fn a_refusal_changes_nothing() {
    let rig = rig_or_skip!();
    let row = async || -> (Uuid, String, Uuid, Option<String>) {
        sqlx::query_as(
            "SELECT id, status, tier_id, stripe_subscription_id FROM mm_subscriptions WHERE subscriber_user_id = $1",
        )
        .bind(&rig.fan)
        .fetch_one(&rig.s.pool)
        .await
        .expect("one subscription")
    };
    let larger = json!({ "tier_id": rig.large });
    for (status, path) in [
        ("cancelled", "/subscriptions"),
        ("cancelled", "/subscriptions/{id}/resume"),
        ("active", "/subscriptions/{id}/change-tier"),
    ] {
        let id = rig.subscription(status, false).await;
        let path = path.replace("{id}", &id.to_string());
        let answer = rig.fan(FROM_PLAY, "POST", &path, Some(larger.clone())).await;
        assert_eq!(show(&answer), NO_SUBSCRIPTIONS, "{path}");
        assert_eq!(row().await, (id, status.to_owned(), rig.small, None), "{path}");
    }
}

/// The tools of a creator, tips, and what is no sale: the same answer for both apps, and none of
/// them that something is switched off.
#[tokio::test]
async fn everything_that_is_no_sale_goes_on() {
    let rig = rig_or_skip!();
    let (room, row) = rig.s.room().await;
    rig.s.joins(&rig.creator, &[room.as_str()]);
    rig.s.joins(&rig.fan, &[room.as_str()]);
    let stream = rig.s.stream(row, &rig.creator, None).await.id;
    let creator = urlencoding::encode(&rig.creator).into_owned();
    let a_room = urlencoding::encode(&room).into_owned();
    let small = rig.small;
    let requests: Vec<(&str, String, &str, Option<Value>)> = vec![
        // The names of the levels for "Who can watch": released apps ask with a room.
        ("GET", format!("/creators/{a_room}/tiers"), &rig.creator, None),
        ("GET", "/creator/me/tiers".into(), &rig.creator, None),
        ("PUT", format!("/creator/tiers/{small}"), &rig.creator, Some(json!({ "name": "New name" }))),
        ("GET", "/creator/profile".into(), &rig.creator, None),
        ("GET", "/creator/me/subscribers".into(), &rig.creator, None),
        ("PUT", format!("/streams/{stream}/paywall"), &rig.creator, Some(json!({ "paywall_price_sats": 100 }))),
        ("GET", format!("/creators/{creator}/profile"), &rig.fan, None),
        ("POST", "/donations".into(), &rig.fan, Some(json!({
            "stream_id": stream, "amount_cents": 500,
        }))),
        ("GET", format!("/streams/{stream}/donations"), &rig.fan, None),
        ("GET", "/discover/following".into(), &rig.fan, None),
    ];
    for (method, path, who, body) in requests {
        let play = rig.s.call_from(FROM_PLAY, method, &path, Some(who), body.clone()).await;
        let other = rig.s.call_from(FROM_ELSEWHERE[1], method, &path, Some(who), body).await;
        assert_eq!(show(&play), show(&other), "{method} {path}: {play:?} {other:?}");
        assert!(play.0.is_success(), "{method} {path}: {play:?}");
    }
}

/// The public file of the server says how it stands, for every program that wants to know.
#[tokio::test]
async fn the_public_file_says_whether_it_sells_there() {
    let rig = rig_or_skip!();
    let says = || {
        let file = mm_api::wellknown::build_response(&rig.s.state);
        serde_json::to_value(file).unwrap()["mm_server"]["payment"]["google_play"].clone()
    };
    assert_eq!(says(), false);
    rig.switch(true);
    assert_eq!(says(), true);
}
