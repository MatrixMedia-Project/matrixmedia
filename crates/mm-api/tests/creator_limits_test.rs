//! Limits the server promises, asked over HTTP: how many tiers a creator can sell, and how long
//! a tip's note may be.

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

/// The server with the payments sandbox behind it.
async fn server() -> Option<ApiServer> {
    start_custom(
        |config| config.monetization.donations_enabled = true,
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
         VALUES ($1, 'Limits test creator', 'acct_test_limits', true, 0)",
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

async fn create_tier(s: &ApiServer, host: &str, room: Option<&str>, level: i32) -> (StatusCode, Value) {
    let mut body = json!({ "name": format!("Level {level}"), "tier_level": level, "price_cents": 100 * level });
    if let Some(room) = room {
        body["room_id"] = json!(room);
    }
    s.call("POST", "/creator/tiers", Some(host), Some(body)).await
}

/// Five paid tiers for all rooms, and five of its own for each room that wants them (V025). The
/// free Spectator level, which the server adds to every room the creator looks at, is no tier
/// anybody sells and takes no place. A room without a tier has all five free, whether the creator
/// looked at it before or not.
#[tokio::test]
async fn a_creator_can_sell_five_tiers_everywhere_and_five_more_in_each_room() {
    let Some(s) = server().await else { return };
    let host = creator(&s).await;
    let mut rooms = Vec::new();
    for _ in 0..6 {
        let (room, _) = s.room().await;
        let (code, body) = s.call("GET", &format!("/creator/me?room_id={room}"), Some(&host), None).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        rooms.push(room);
    }
    let free: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mm_subscription_tiers WHERE creator_user_id = $1 AND tier_level = 0",
    )
    .bind(&host)
    .fetch_one(&s.pool)
    .await
    .unwrap();
    assert_eq!(free, 6, "every room has its Spectator level");
    let (never_looked_at, _) = s.room().await;

    for room in [None, Some(&*rooms[0]), Some(&*rooms[1]), Some(&*never_looked_at)] {
        for level in 1..=5 {
            let (code, body) = create_tier(&s, &host, room, level).await;
            assert_eq!(code, StatusCode::OK, "level {level} for {room:?}: {body}");
        }
    }
}

/// A note may be 150 characters long. It is stored escaped, and the escapes count: the column,
/// the published donation event and every reader know 150 characters. So a note whose escapes do
/// not fit loses the characters at its end, and never the tip.
#[tokio::test]
async fn a_long_tip_note_never_costs_the_tip() {
    let Some(s) = server().await else { return };
    let (host, who) = (creator(&s).await, viewer(&s).await);
    let (room, row) = s.room().await;
    s.joins(&who, &[&room]);
    let stream = s.stream(row, &host, None).await.id;

    for (note, stored) in [
        ("x".repeat(150), "x".repeat(150)),
        ("Q&A! ".repeat(30), format!("{}Q&amp;", "Q&amp;A! ".repeat(16))),
        ("&".repeat(150), "&amp;".repeat(30)),
    ] {
        let tip = json!({ "stream_id": stream, "amount_cents": 500, "message": note });
        let (code, body) = s.call("POST", "/donations", Some(&who), Some(tip)).await;
        assert_eq!(code, StatusCode::OK, "a note of {} characters: {body}", note.chars().count());
        let kept: Option<String> = sqlx::query_scalar(
            "SELECT message FROM mm_donations WHERE stream_id = $1 ORDER BY created_at DESC LIMIT 1",
        )
        .bind(&stream)
        .fetch_one(&s.pool)
        .await
        .unwrap();
        assert_eq!(kept.as_deref(), Some(&*stored));
    }
}
