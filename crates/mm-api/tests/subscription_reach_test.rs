//! What a viewer can buy from the public tier list, and what it opens.
//!
//! The subscriptions here are bought through `POST /subscriptions` by a viewer in the payments
//! sandbox that settles at once, so the rows are the ones the server really writes. Watching is
//! asked of `authorize_viewer`, the one gate for every way a live stream is watched.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::Arc;

use api_server::{ApiServer, start_custom, user};
use axum::http::StatusCode;
use mm_api::client::{ViewerGate, authorize_viewer};
use mm_core::permissions::TierPermissions;
use mm_core::types::UserId;
use mm_payment::PaymentProviderRegistry;
use mm_payment::mock::MockProvider;
use serde_json::{Value, json};
use uuid::Uuid;

/// The server with the payments sandbox behind it.
async fn server() -> Option<ApiServer> {
    start_custom(
        |_| {},
        |state| {
            let mut payments = PaymentProviderRegistry::new();
            payments.register(Arc::new(MockProvider::new()));
            state.payment_registry = Some(Arc::new(payments));
        },
    )
    .await
}

/// A creator who finished setting up payments.
async fn creator(s: &ApiServer) -> String {
    let id = user("creator");
    sqlx::query(
        "INSERT INTO mm_creator_profiles
            (user_id, display_name, stripe_account_id, onboarding_complete, platform_fee_pct)
         VALUES ($1, 'Reach test creator', 'acct_test_reach', true, 0)",
    )
    .bind(&id)
    .execute(&s.pool)
    .await
    .expect("creator profile");
    id
}

/// A viewer in the payments sandbox, whose checkouts are paid at once.
async fn viewer(s: &ApiServer) -> String {
    let id = user("viewer");
    sqlx::query("INSERT INTO mm_mock_users (user_id, enabled, auto_settle) VALUES ($1, true, true)")
        .bind(&id)
        .execute(&s.pool)
        .await
        .expect("sandbox viewer");
    id
}

/// A tier of `creator` for all their rooms.
async fn tier(s: &ApiServer, creator: &str, level: i32) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, is_active)
         VALUES ($1, NULL, $2, 'Everywhere', 700, 'usd', '[]'::jsonb, $3, true)
         RETURNING id",
    )
    .bind(creator)
    .bind(level)
    .bind(serde_json::to_value(TierPermissions::full_size_user_default()).unwrap())
    .fetch_one(&s.pool)
    .await
    .expect("tier")
}

async fn subscribe(s: &ApiServer, who: &str, tier: &Value, room: Option<&str>) -> (StatusCode, Value) {
    let mut body = json!({ "tier_id": tier });
    if let Some(room) = room {
        body["room_id"] = json!(room);
    }
    s.call("POST", "/subscriptions", Some(who), Some(body)).await
}

async fn may_watch(s: &ApiServer, stream: &str, who: &str) -> Result<(), String> {
    let config = s.state.config();
    let gate = ViewerGate::from_state(&s.state, &config);
    match authorize_viewer(&gate, stream, &UserId(who.into())).await {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("{:?}", axum::response::IntoResponse::into_response(e).status())),
    }
}

#[tokio::test]
async fn a_creator_wide_tier_bought_on_a_locked_stream_opens_every_room_of_the_creator() {
    let Some(s) = server().await else { return };
    let (host, who) = (creator(&s).await, viewer(&s).await);
    let ((room_a, row_a), (room_b, row_b)) = (s.room().await, s.room().await);
    s.joins(&who, &[&room_a, &room_b]);
    let stream_a = s.stream(row_a, &host, Some(1)).await.id;
    let stream_b = s.stream(row_b, &host, Some(1)).await.id;
    let bought = tier(&s, &host, 1).await;

    let (code, body) = subscribe(&s, &who, &json!(bought), Some(&room_a)).await;
    assert_eq!(code, StatusCode::OK, "subscribe on the locked stream: {body}");

    assert_eq!(may_watch(&s, &stream_a, &who).await, Ok(()), "the room it was bought in");
    assert_eq!(may_watch(&s, &stream_b, &who).await, Ok(()), "the creator's other room");
}

/// Rows from before the tier decided the scope hold the room they were bought in.
#[tokio::test]
async fn an_older_row_kept_under_a_room_opens_every_room_its_tier_is_for() {
    let Some(s) = server().await else { return };
    let (host, who) = (creator(&s).await, viewer(&s).await);
    let ((room_a, _), (room_b, row_b)) = (s.room().await, s.room().await);
    s.joins(&who, &[&room_a, &room_b]);
    let stream_b = s.stream(row_b, &host, Some(1)).await.id;
    let bought = tier(&s, &host, 1).await;
    sqlx::query(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status, current_period_end)
         VALUES ($1, $2, $3, $4, 'active', now() + interval '30 days')",
    )
    .bind(&who)
    .bind(&host)
    .bind(&room_a)
    .bind(bought)
    .execute(&s.pool)
    .await
    .expect("older row");

    assert_eq!(may_watch(&s, &stream_b, &who).await, Ok(()));
}

/// Ending such a row closes every room it opened at once, not after the minute the gate caches.
#[tokio::test]
async fn an_older_row_that_ends_closes_every_room_at_once() {
    let Some(s) = server().await else { return };
    let (host, who) = (creator(&s).await, viewer(&s).await);
    let ((room_a, _), (room_b, row_b)) = (s.room().await, s.room().await);
    s.joins(&who, &[&room_a, &room_b]);
    let stream_b = s.stream(row_b, &host, Some(1)).await.id;
    let bought = tier(&s, &host, 1).await;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status, past_due_since,
             current_period_end)
         VALUES ($1, $2, $3, $4, 'past_due', now(), now() + interval '30 days')
         RETURNING id",
    )
    .bind(&who)
    .bind(&host)
    .bind(&room_a)
    .bind(bought)
    .fetch_one(&s.pool)
    .await
    .expect("older row");
    assert_eq!(may_watch(&s, &stream_b, &who).await, Ok(()), "while it is paid");

    // Cancelling after a failed payment ends the subscription at once.
    let (code, body) = s.call("DELETE", &format!("/subscriptions/{id}"), Some(&who), None).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(may_watch(&s, &stream_b, &who).await, Err("403".into()), "after it ended");
}

/// A room's own tier is for that room only.
#[tokio::test]
async fn a_rooms_own_tier_opens_only_that_room() {
    let Some(s) = server().await else { return };
    let (host, who) = (creator(&s).await, viewer(&s).await);
    let ((room_a, row_a), (room_b, row_b)) = (s.room().await, s.room().await);
    s.joins(&who, &[&room_a, &room_b]);
    let stream_a = s.stream(row_a, &host, Some(1)).await.id;
    let stream_b = s.stream(row_b, &host, Some(1)).await.id;
    s.subscribe(&who, &host, &room_a, 1).await;

    assert_eq!(may_watch(&s, &stream_a, &who).await, Ok(()));
    assert_eq!(may_watch(&s, &stream_b, &who).await, Err("403".into()));
}

async fn offered(s: &ApiServer, who: &str, creator: &str) -> Vec<Value> {
    let (code, body) = s.call("GET", &format!("/creators/{creator}/tiers"), Some(who), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    body["tiers"].as_array().unwrap_or_else(|| panic!("no tiers: {body}")).clone()
}

#[tokio::test]
async fn every_tier_a_viewer_is_offered_can_be_bought() {
    let Some(s) = server().await else { return };
    let host = creator(&s).await;
    tier(&s, &host, 2).await;

    let list = offered(&s, &viewer(&s).await, &host).await;
    assert!(!list.is_empty(), "the creator's own tier is offered");
    for t in &list {
        let (code, body) = subscribe(&s, &viewer(&s).await, &t["id"], None).await;
        assert_eq!(code, StatusCode::OK, "level {} \"{}\": {body}", t["tier_level"], t["name"]);
    }

    let without_tiers = creator(&s).await;
    let list = offered(&s, &viewer(&s).await, &without_tiers).await;
    assert!(list.is_empty(), "nothing to buy, nothing offered: {list:?}");
}

/// Released Android apps ask with the room's id to name the levels in the host's "Who can watch"
/// picker. A room is no creator and sells nothing, so it still gets the platform's level names.
#[tokio::test]
async fn a_room_id_still_answers_the_platforms_level_names() {
    let Some(s) = server().await else { return };
    let (room, _) = s.room().await;
    let levels: Vec<i64> = offered(&s, &user("host"), &room)
        .await
        .iter()
        .map(|t| t["tier_level"].as_i64().unwrap())
        .collect();
    assert_eq!(levels, [1, 2, 3, 4]);
}
