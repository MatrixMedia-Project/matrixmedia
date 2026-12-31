//! Tiers that cost nothing: offered and taken without Stripe, and never a way into a tier that
//! costs something. The server here has no Stripe key and, but for one test, nobody who takes
//! payments. Through the real routes and a real Postgres (`just test-db`).

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::Arc;

use api_server::{ApiServer, start, start_custom, user};
use axum::http::StatusCode;
use mm_api::middleware::tier_gate::resolve_with_pool;
use mm_api::monetization::renew_free_subscriptions;
use mm_payment::PaymentProviderRegistry;
use mm_payment::mock::MockProvider;
use serde_json::{Value, json};
use uuid::Uuid;

macro_rules! server_or_skip {
    ($start:expr) => {{
        let Some(server) = $start.await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        server
    }};
}

async fn offer(s: &ApiServer, creator: &str, level: i32, cents: i64) -> (StatusCode, Value) {
    let tier = json!({
        "name": format!("Level {level}"), "tier_level": level, "price_cents": cents,
        "permissions": { "can_read": true, "can_join_live": true },
    });
    s.call("POST", "/creator/tiers", Some(creator), Some(tier)).await
}

async fn free_tier(s: &ApiServer, creator: &str, level: i32) -> Uuid {
    let (status, body) = offer(s, creator, level, 0).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((&body["price_cents"], &body["stripe_price_id"]), (&json!(0), &Value::Null), "{body}");
    serde_json::from_value(body["id"].clone()).unwrap()
}

/// A tier for money, as one stands there that was made with a Stripe account.
async fn paid_tier(s: &ApiServer, creator: &str, level: i32) -> Uuid {
    sqlx::query(
        "INSERT INTO mm_creator_profiles (user_id, display_name, stripe_account_id, onboarding_complete)
         VALUES ($1, 'Creator', 'acct_' || md5($1), true) ON CONFLICT DO NOTHING",
    )
    .bind(creator)
    .execute(&s.pool)
    .await
    .expect("creator");
    sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, tier_level, name, price_cents, currency, perks_json, is_active)
         VALUES ($1, $2, 'Paid', 500, 'usd', '[]'::jsonb, true) RETURNING id",
    )
    .bind(creator)
    .bind(level)
    .fetch_one(&s.pool)
    .await
    .expect("tier")
}

async fn take(s: &ApiServer, who: &str, tier: Uuid) -> (StatusCode, Value) {
    s.call("POST", "/subscriptions", Some(who), Some(json!({ "tier_id": tier }))).await
}

/// Takes a free tier; returns the id of the subscription.
async fn taken(s: &ApiServer, who: &str, tier: Uuid) -> String {
    let (status, body) = take(s, who, tier).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((&body["checkout_url"], &body["is_mock"]), (&Value::Null, &json!(false)), "{body}");
    body["subscription_id"].as_str().unwrap().to_owned()
}

/// Code of a refusal, or the status.
fn show((status, body): &(StatusCode, Value)) -> String {
    let code = body["error"].as_str().unwrap_or_default();
    format!("{} {code}", status.as_u16()).trim_end().to_owned()
}

/// The level somebody has with a creator; `None` without a subscription.
async fn level(s: &ApiServer, who: &str, creator: &str) -> Option<i64> {
    let path = format!("/subscriptions/check?creator_user_id={}", urlencoding::encode(creator));
    let (status, body) = s.call("GET", &path, Some(who), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["tier_level"].as_i64().filter(|_| body["entitled"] == true)
}

async fn listed(s: &ApiServer, who: &str) -> Vec<Value> {
    let (status, body) = s.call("GET", "/subscriptions", Some(who), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["subscriptions"].as_array().unwrap().clone()
}

#[tokio::test]
async fn a_free_tier_is_offered_and_taken_without_stripe() {
    let s = server_or_skip!(start());
    // Without a profile, too: that comes with the set-up of payments.
    let (creator, fan) = (user("creator"), user("fan"));
    let tier = free_tier(&s, &creator, 1).await;
    let path = format!("/creators/{}/tiers", urlencoding::encode(&creator));
    let (_, offered) = s.call("GET", &path, Some(&fan), None).await;
    assert_eq!(offered["tiers"][0]["price_cents"], 0, "{offered}");

    assert_eq!(level(&s, &fan, &creator).await, None);
    let id = taken(&s, &fan, tier).await;
    assert_eq!(level(&s, &fan, &creator).await, Some(1));
    let mine = listed(&s, &fan).await;
    assert_eq!(mine.len(), 1);
    assert_eq!((&mine[0]["id"], &mine[0]["status"], &mine[0]["price_cents"]), (&json!(id), &json!("active"), &json!(0)));
    assert_eq!(show(&take(&s, &fan, tier).await), "409 MM_ALREADY_SUBSCRIBED");
}

#[tokio::test]
async fn it_ends_at_once_and_can_be_taken_again() {
    let s = server_or_skip!(start());
    let (creator, fan) = (user("creator"), user("fan"));
    let tier = free_tier(&s, &creator, 2).await;
    let id = taken(&s, &fan, tier).await;

    let one = format!("/subscriptions/{id}");
    let (status, _) = s.call("DELETE", &one, Some(&fan), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(level(&s, &fan, &creator).await, None, "nothing was paid, so nothing runs out");
    assert_eq!(listed(&s, &fan).await[0]["status"], "cancelled");

    assert_eq!(taken(&s, &fan, tier).await, id, "the same subscription");
    assert_eq!(level(&s, &fan, &creator).await, Some(2));

    s.call("DELETE", &one, Some(&fan), None).await;
    let (status, body) = s.call("POST", &format!("{one}/resume"), Some(&fan), None).await;
    assert_eq!((status, &body["resumed"], &body["checkout_url"]), (StatusCode::OK, &json!(true), &Value::Null));
    assert_eq!(level(&s, &fan, &creator).await, Some(2));
}

/// A free subscription has nothing at Stripe, and a change of the tier asks Stripe only when there
/// is something: without a rule of its own, this would open what others pay for.
#[tokio::test]
async fn no_way_leads_from_a_free_tier_into_a_paid_one() {
    let s = server_or_skip!(start());
    let (creator, fan) = (user("creator"), user("fan"));
    let (low, high) = (free_tier(&s, &creator, 1).await, free_tier(&s, &creator, 2).await);
    let paid = paid_tier(&s, &creator, 5).await;
    let id = taken(&s, &fan, low).await;
    let change = async |to: Uuid| {
        let path = format!("/subscriptions/{id}/change-tier");
        s.call("POST", &path, Some(&fan), Some(json!({ "tier_id": to }))).await
    };

    assert_eq!(show(&change(paid).await), "400 MM_INVALID_REQUEST");
    assert_eq!(show(&take(&s, &fan, paid).await), "409 MM_ALREADY_SUBSCRIBED");
    assert_eq!(level(&s, &fan, &creator).await, Some(1));

    assert_eq!(show(&change(high).await), "200", "from free to free");
    assert_eq!(level(&s, &fan, &creator).await, Some(2));

    // And the other way: whoever pays goes on paying, so nothing may look free.
    sqlx::query("UPDATE mm_subscriptions SET tier_id = $2, is_free = false, stripe_subscription_id = 'mock_x' WHERE id = $1::uuid")
        .bind(&id)
        .bind(paid)
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(show(&change(low).await), "400 MM_INVALID_REQUEST");
}

/// The level the server makes for every room says what everybody may do. It is no tier to take.
#[tokio::test]
async fn the_spectator_level_cannot_be_taken() {
    let s = server_or_skip!(start());
    let (creator, fan) = (user("creator"), user("fan"));
    let (room, _) = s.room().await;
    s.call("GET", &format!("/creator/me?room_id={room}"), Some(&creator), None).await;
    let spectator: Uuid = sqlx::query_scalar(
        "SELECT id FROM mm_subscription_tiers WHERE creator_user_id = $1 AND tier_level = 0",
    )
    .bind(&creator)
    .fetch_one(&s.pool)
    .await
    .expect("the spectator level of the room");
    assert_eq!(show(&take(&s, &fan, spectator).await), "404 MM_NOT_FOUND");
    assert!(listed(&s, &fan).await.is_empty());
}

#[tokio::test]
async fn a_price_is_nothing_or_at_least_99_cents() {
    let s = server_or_skip!(start());
    let creator = user("creator");
    paid_tier(&s, &creator, 5).await;
    for cents in [-1, 1, 98, 5000] {
        assert_eq!(show(&offer(&s, &creator, 1, cents).await), "400 MM_INVALID_AMOUNT", "{cents}");
    }
    assert_eq!(show(&offer(&s, &user("new"), 1, 500).await), "412 MM_CREATOR_NOT_ONBOARDED", "for money it takes Stripe");
}

/// A level keeps its tier also when the creator has removed that.
#[tokio::test]
async fn a_level_that_was_used_is_refused_with_a_reason() {
    let s = server_or_skip!(start());
    let creator = user("creator");
    let tier = free_tier(&s, &creator, 1).await;
    s.call("DELETE", &format!("/creator/tiers/{tier}"), Some(&creator), None).await;
    assert_eq!(show(&offer(&s, &creator, 1, 0).await), "409 MM_TIER_LIMIT_REACHED");
}

/// Its month goes on by itself: nobody pays, so nobody says that a new one began.
#[tokio::test]
async fn it_goes_on_until_it_is_cancelled() {
    let s = server_or_skip!(start());
    let creator = user("creator");
    let (free, paid) = (free_tier(&s, &creator, 1).await, paid_tier(&s, &creator, 5).await);
    let (stays, ends, pays) = (user("stays"), user("ends"), user("pays"));
    taken(&s, &stays, free).await;
    let cancelled = taken(&s, &ends, free).await;
    s.call("DELETE", &format!("/subscriptions/{cancelled}"), Some(&ends), None).await;
    sqlx::query(
        "INSERT INTO mm_subscriptions (subscriber_user_id, creator_user_id, tier_id, status, current_period_end)
         VALUES ($1, $2, $3, 'active', now())",
    )
    .bind(&pays)
    .bind(&creator)
    .bind(paid)
    .execute(&s.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE mm_subscriptions SET current_period_end = now() + interval '2 hours' WHERE creator_user_id = $1")
        .bind(&creator)
        .execute(&s.pool)
        .await
        .unwrap();
    renew_free_subscriptions(&s.state).await;
    let days_left = async |who: &str| -> i32 {
        sqlx::query_scalar(
            "SELECT extract(day FROM current_period_end - now())::int FROM mm_subscriptions WHERE subscriber_user_id = $1",
        )
        .bind(who)
        .fetch_one(&s.pool)
        .await
        .unwrap()
    };
    assert_eq!(days_left(&stays).await, 29);
    assert_eq!(days_left(&ends).await, 0, "cancelled");
    assert_eq!(days_left(&pays).await, 0, "a month for money begins when Stripe says so");
    assert_eq!(level(&s, &stays, &creator).await, Some(1));
}

#[tokio::test]
async fn removing_the_tier_ends_what_is_free_and_nothing_that_is_paid() {
    let s = server_or_skip!(start());
    let (creator, fan, pays) = (user("creator"), user("fan"), user("pays"));
    let (free, paid) = (free_tier(&s, &creator, 1).await, paid_tier(&s, &creator, 5).await);
    let id = taken(&s, &fan, free).await;
    sqlx::query(
        "INSERT INTO mm_subscriptions (subscriber_user_id, creator_user_id, tier_id, status, current_period_end)
         VALUES ($1, $2, $3, 'active', now() + interval '9 days')",
    )
    .bind(&pays)
    .bind(&creator)
    .bind(paid)
    .execute(&s.pool)
    .await
    .unwrap();
    assert_eq!(level(&s, &fan, &creator).await, Some(1), "also asked before, so the answer is remembered");
    for tier in [free, paid] {
        let (status, _) = s.call("DELETE", &format!("/creator/tiers/{tier}"), Some(&creator), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    assert_eq!(level(&s, &fan, &creator).await, None);
    assert_eq!(level(&s, &pays, &creator).await, Some(5));
    let back = s.call("POST", &format!("/subscriptions/{id}/resume"), Some(&fan), None).await;
    assert_eq!(show(&back), "404 MM_NOT_FOUND");
}

#[tokio::test]
async fn somebody_the_creator_has_blocked_cannot_take_it() {
    let s = server_or_skip!(start());
    let (creator, fan) = (user("creator"), user("fan"));
    let tier = free_tier(&s, &creator, 1).await;
    sqlx::query("INSERT INTO mm_creator_blocks (creator_user_id, blocked_user_id) VALUES ($1, $2)")
        .bind(&creator)
        .bind(&fan)
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(show(&take(&s, &fan, tier).await), "403 MM_PERMISSION_DENIED");
    assert!(listed(&s, &fan).await.is_empty());
}

/// Who is blocked later loses what they had for nothing, and keeps what they pay for.
#[tokio::test]
async fn blocking_somebody_ends_their_free_tier() {
    let s = server_or_skip!(start());
    let (creator, fan, pays) = (user("creator"), user("fan"), user("pays"));
    let (free, higher) = (free_tier(&s, &creator, 1).await, free_tier(&s, &creator, 2).await);
    let paid = paid_tier(&s, &creator, 5).await;
    let id = taken(&s, &fan, free).await;
    sqlx::query(
        "INSERT INTO mm_subscriptions (subscriber_user_id, creator_user_id, tier_id, status, current_period_end)
         VALUES ($1, $2, $3, 'active', now() + interval '9 days')",
    )
    .bind(&pays)
    .bind(&creator)
    .bind(paid)
    .execute(&s.pool)
    .await
    .unwrap();
    assert_eq!(level(&s, &fan, &creator).await, Some(1));
    for who in [&fan, &pays] {
        let path = format!("/discover/block/{}", urlencoding::encode(who));
        let (status, body) = s.call("POST", &path, Some(&creator), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    assert_eq!(level(&s, &fan, &creator).await, None);
    assert_eq!(level(&s, &pays, &creator).await, Some(5));
    for (path, tier) in [(format!("/subscriptions/{id}/resume"), free), (format!("/subscriptions/{id}/change-tier"), higher)] {
        let (status, _) = s.call("POST", &path, Some(&fan), Some(json!({ "tier_id": tier }))).await;
        assert!(status.is_client_error(), "{path}: {status}");
    }
    assert_eq!(level(&s, &fan, &creator).await, None);
}

/// A free tier of one room, beside one that is paid for in all rooms, takes nothing away.
#[tokio::test]
async fn what_is_paid_for_counts_before_what_is_free() {
    let s = server_or_skip!(start());
    let (creator, fan) = (user("creator"), user("fan"));
    let (room, _) = s.room().await;
    let paid = paid_tier(&s, &creator, 2).await;
    sqlx::query("UPDATE mm_subscription_tiers SET permissions = $2 WHERE id = $1")
        .bind(paid)
        .bind(json!({ "can_read": true, "can_watch_recordings": true }))
        .execute(&s.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO mm_subscriptions (subscriber_user_id, creator_user_id, tier_id, status, current_period_end)
         VALUES ($1, $2, $3, 'active', now() + interval '9 days')",
    )
    .bind(&fan)
    .bind(&creator)
    .bind(paid)
    .execute(&s.pool)
    .await
    .unwrap();
    let of_the_room = json!({ "name": "Room", "tier_level": 1, "price_cents": 0, "room_id": room, "permissions": { "can_read": true } });
    let (status, body) = s.call("POST", "/creator/tiers", Some(&creator), Some(of_the_room)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    taken(&s, &fan, serde_json::from_value(body["id"].clone()).unwrap()).await;

    let may = resolve_with_pool(&s.pool, &fan, &creator, &room).await;
    assert!(may.can_watch_recordings, "{may:?}");
}

/// Two taps at once: one subscription, and no error of the server.
#[tokio::test]
async fn two_at_once_make_one() {
    let s = server_or_skip!(start());
    let (creator, fan) = (user("creator"), user("fan"));
    let tier = free_tier(&s, &creator, 1).await;
    let (a, b) = tokio::join!(take(&s, &fan, tier), take(&s, &fan, tier));
    let mut answers = [show(&a), show(&b)];
    answers.sort();
    assert_eq!(answers, ["200", "409 MM_ALREADY_SUBSCRIBED"]);
    assert_eq!(listed(&s, &fan).await.len(), 1);
}

/// Where nothing is paid, nothing is sold: that also goes for an app from Google Play.
#[tokio::test]
async fn an_app_from_google_play_gets_the_free_tiers() {
    const PLAY: &str = "matrixmedia-android/0.3.0 (android; build 18; source google-play)";
    let s = server_or_skip!(start());
    let (creator, fan) = (user("creator"), user("fan"));
    let paid = paid_tier(&s, &creator, 5).await;
    let path = format!("/creators/{}/tiers", urlencoding::encode(&creator));
    let none = s.call_from(PLAY, "GET", &path, Some(&fan), None).await;
    assert_eq!(show(&none), "501 MM_SUBSCRIPTIONS_DISABLED", "nothing but tiers for money");

    let (low, high) = (free_tier(&s, &creator, 1).await, free_tier(&s, &creator, 2).await);
    let (status, body) = s.call_from(PLAY, "GET", &path, Some(&fan), None).await;
    let prices: Vec<_> = body["tiers"].as_array().unwrap().iter().map(|t| t["price_cents"].clone()).collect();
    assert_eq!((status, prices), (StatusCode::OK, vec![json!(0), json!(0)]), "{body}");

    let ask = async |path: &str, tier: Uuid| {
        s.call_from(PLAY, "POST", path, Some(&fan), Some(json!({ "tier_id": tier }))).await
    };
    assert_eq!(show(&ask("/subscriptions", paid).await), "501 MM_SUBSCRIPTIONS_DISABLED");
    let took = ask("/subscriptions", low).await;
    assert_eq!(show(&took), "200");
    let change = format!("/subscriptions/{}/change-tier", took.1["subscription_id"].as_str().unwrap());
    assert_eq!(show(&ask(&change, paid).await), "501 MM_SUBSCRIPTIONS_DISABLED");
    assert_eq!(show(&ask(&change, high).await), "200");
}

/// Whoever wants to pay after all cancels the free one and can do so right away.
#[tokio::test]
async fn after_a_free_one_a_paid_one_can_be_bought() {
    let s = server_or_skip!(start_custom(
        |_| {},
        |state| {
            let mut payments = PaymentProviderRegistry::new();
            payments.register(Arc::new(MockProvider::new()));
            state.payment_registry = Some(Arc::new(payments));
        },
    ));
    let (creator, fan) = (user("creator"), user("fan"));
    let (free, paid) = (free_tier(&s, &creator, 1).await, paid_tier(&s, &creator, 5).await);
    sqlx::query("INSERT INTO mm_mock_users (user_id, enabled) VALUES ($1, true)")
        .bind(&fan)
        .execute(&s.pool)
        .await
        .unwrap();
    let id = taken(&s, &fan, free).await;
    s.call("DELETE", &format!("/subscriptions/{id}"), Some(&fan), None).await;

    let (status, body) = take(&s, &fan, paid).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["checkout_url"].is_string(), "{body}");
    assert_eq!(level(&s, &fan, &creator).await, None, "not before it is paid");
    let waits: (String, bool) = sqlx::query_as("SELECT status, is_free FROM mm_subscriptions WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert_eq!(waits, ("incomplete".to_owned(), false));
    // And back: an unpaid attempt does not stand in the way of a free tier.
    assert_eq!(taken(&s, &fan, free).await, id);
    assert_eq!(level(&s, &fan, &creator).await, Some(1));
}

#[tokio::test]
async fn the_creator_sees_who_pays_nothing() {
    let s = server_or_skip!(start());
    let creator = user("creator");
    let (free, paid) = (free_tier(&s, &creator, 1).await, paid_tier(&s, &creator, 5).await);
    taken(&s, &user("a"), free).await;
    taken(&s, &user("b"), free).await;
    sqlx::query(
        "INSERT INTO mm_subscriptions (subscriber_user_id, creator_user_id, tier_id, status, current_period_end)
         VALUES ('@pays:hs', $1, $2, 'active', now() + interval '9 days')",
    )
    .bind(&creator)
    .bind(paid)
    .execute(&s.pool)
    .await
    .unwrap();
    let (status, body) = s.call("GET", "/creator/me/earnings", Some(&creator), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let numbers = ["subscribers_active", "subscribers_free", "mrr_cents"].map(|n| body[n].as_i64());
    assert_eq!(numbers, [Some(3), Some(2), Some(500)], "{body}");
}
