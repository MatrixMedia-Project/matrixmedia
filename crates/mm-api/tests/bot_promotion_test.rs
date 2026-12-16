//! The bot's power-level promotion in a room: before room version 12 the bot is
//! listed at 100; from version 12 a creator is never written into `users`.
//! Recording stub homeserver, no database.

#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use axum::http::StatusCode;
use serde_json::{Value, json};

use mm_core::config::MatrixConfig;
use stub_homeserver::StubHomeserver;

const BOT: &str = "@mmbot:example.org";
const ALICE: &str = "@alice:example.org";
const ROOM: &str = "!room:example.org";

fn create_event(sender: &str, version: &str) -> Value {
    json!({
        "type": "m.room.create",
        "state_key": "",
        "sender": sender,
        "content": { "room_version": version }
    })
}

/// Run `ensure_bot_in_room_cfg` against a stub that answers the given create
/// event (`None` keeps the stub default) and power-levels content.
async fn run(create: Option<Value>, power_levels: Value) -> std::sync::Arc<StubHomeserver> {
    run_with_create_status(create, StatusCode::OK, power_levels).await
}

async fn run_with_create_status(
    create: Option<Value>,
    create_status: StatusCode,
    power_levels: Value,
) -> std::sync::Arc<StubHomeserver> {
    let (stub, url) = stub_homeserver::spawn().await;
    if let Some(c) = create {
        stub.answer_get(&format!("{ROOM}/state/m.room.create/"), create_status, c);
    }
    stub.answer_get(
        &format!("{ROOM}/state/m.room.power_levels"),
        StatusCode::OK,
        power_levels,
    );
    let cfg = MatrixConfig {
        homeserver_url: url,
        server_name: "example.org".into(),
        synapse_admin_token: "adm".into(),
        as_token: "as".into(),
        ..MatrixConfig::default()
    };
    // `ApiError` has no `Debug`, so `unwrap` is not available.
    assert!(
        mm_api::rooms::ensure_bot_in_room_cfg(&cfg, ALICE, ROOM)
            .await
            .is_ok()
    );
    stub
}

#[tokio::test]
async fn a_bot_that_created_a_v12_room_is_not_promoted() {
    let stub = run(Some(create_event(BOT, "12")), json!({ "users": {} })).await;
    assert!(stub.state_puts("m.room.power_levels").is_empty());
    let read = stub
        .recorded()
        .into_iter()
        .find(|r| r.method == "GET" && r.path.ends_with("/state/m.room.create/"))
        .unwrap();
    assert!(read.query.contains("format=event"));
}

#[tokio::test]
async fn in_a_v12_room_a_human_created_the_bot_is_promoted_without_the_creator() {
    let stub = run(Some(create_event(ALICE, "12")), json!({ "users": {} })).await;
    let puts = stub.state_puts("m.room.power_levels");
    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0].body["users"], json!({ BOT: 100 }));
}

#[tokio::test]
async fn before_v12_the_promotion_is_unchanged() {
    let stub = run(None, json!({ "users": { ALICE: 100 } })).await;
    let puts = stub.state_puts("m.room.power_levels");
    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0].body["users"], json!({ ALICE: 100, BOT: 100 }));
}

#[tokio::test]
async fn an_unreadable_create_event_makes_no_promotion() {
    let stub = run_with_create_status(
        Some(json!({ "errcode": "M_UNKNOWN" })),
        StatusCode::BAD_GATEWAY,
        json!({ "users": {} }),
    )
    .await;
    assert!(stub.state_puts("m.room.power_levels").is_empty());
}
