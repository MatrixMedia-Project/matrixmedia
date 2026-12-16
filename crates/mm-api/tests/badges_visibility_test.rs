//! `GET /rooms/{room_id}/badges` answers only callers who have joined the room,
//! and only about users who are joined members of it (TWITCH-76).
//!
//! Drives `mm_api::badges::room_badges_for` (the handler's body) against a real
//! PostgreSQL (env-gated on `MM_DATABASE_URL`, same harness as
//! `room_streams_visibility_test.rs`) and an in-test stub of Synapse that
//! answers the admin `joined_rooms` lookup per user, and the room's
//! `joined_members`, power levels and create event per room.
//!
//! The badge cache is process-wide, so every test uses its own room and MXIDs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;

use mm_api::badges::room_badges_for;
use mm_core::permissions::TierPermissions;
use mm_core::types::UserId;
use mm_matrix::client::HomeserverClient;

use mm_db::test_support::require_or_try_pool as try_pool;

async fn ensure_migrations(pool: &PgPool) {
    static MIGRATIONS: OnceLock<Mutex<bool>> = OnceLock::new();
    let cell = MIGRATIONS.get_or_init(|| Mutex::new(false));
    let mut applied = cell.lock().await;
    if !*applied {
        mm_db::run_pg_migrations(pool)
            .await
            .expect("migrations should apply cleanly");
        *applied = true;
    }
}

// ---------------------------------------------------------------------------
// Stub Synapse: admin joined_rooms + the room reads the badges path makes
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StubSynapse {
    /// MXID → the rooms the admin API says it has joined.
    joined_rooms: StdMutex<HashMap<String, Vec<String>>>,
    /// Room → its joined members, as the room's `joined_members` lists them.
    members: StdMutex<HashMap<String, Vec<String>>>,
    /// Room → `m.room.power_levels` `users`.
    power: StdMutex<HashMap<String, Value>>,
    /// Answer every admin `joined_rooms` lookup with a 500.
    fail_admin: AtomicBool,
    power_requests: AtomicUsize,
}

impl StubSynapse {
    /// `user` has joined `room`: both the admin API and the room agree.
    fn join(&self, room: &str, user: &str) {
        self.joined_rooms
            .lock()
            .unwrap()
            .entry(user.to_string())
            .or_default()
            .push(room.to_string());
        self.members
            .lock()
            .unwrap()
            .entry(room.to_string())
            .or_default()
            .push(user.to_string());
    }

    fn power_requests(&self) -> usize {
        self.power_requests.load(Ordering::SeqCst)
    }
}

fn json_ok(v: Value) -> Response {
    axum::Json(v).into_response()
}

async fn handle(State(stub): State<Arc<StubSynapse>>, req: Request<Body>) -> Response {
    let path = urlencoding::decode(req.uri().path()).unwrap().into_owned();

    if let Some(user) = path
        .strip_prefix("/_synapse/admin/v1/users/")
        .and_then(|r| r.strip_suffix("/joined_rooms"))
    {
        if stub.fail_admin.load(Ordering::SeqCst) {
            return (StatusCode::INTERNAL_SERVER_ERROR, "synapse is down").into_response();
        }
        let rooms = stub
            .joined_rooms
            .lock()
            .unwrap()
            .get(user)
            .cloned()
            .unwrap_or_default();
        return json_ok(json!({ "total": rooms.len(), "joined_rooms": rooms }));
    }

    let Some(rest) = path.strip_prefix("/_matrix/client/v3/rooms/") else {
        return (StatusCode::NOT_FOUND, "unexpected path").into_response();
    };
    if let Some(room) = rest.strip_suffix("/joined_members") {
        let members = stub
            .members
            .lock()
            .unwrap()
            .get(room)
            .cloned()
            .unwrap_or_default();
        let joined: serde_json::Map<String, Value> = members
            .into_iter()
            .map(|m| (m, json!({ "display_name": null, "avatar_url": null })))
            .collect();
        return json_ok(json!({ "joined": joined }));
    }
    if let Some(room) = rest.strip_suffix("/state/m.room.power_levels/") {
        stub.power_requests.fetch_add(1, Ordering::SeqCst);
        let users = stub
            .power
            .lock()
            .unwrap()
            .get(room)
            .cloned()
            .unwrap_or(json!({}));
        return json_ok(json!({ "users": users, "users_default": 0 }));
    }
    if rest.ends_with("/state/m.room.create/") {
        // Room version 10: creators come from power levels alone.
        return json_ok(json!({
            "type": "m.room.create",
            "sender": "@someone:hs",
            "content": { "room_version": "10" },
        }));
    }
    (StatusCode::NOT_FOUND, "unexpected path").into_response()
}

async fn serve(stub: Arc<StubSynapse>) -> String {
    let app = Router::new().fallback(handle).with_state(stub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

// ---------------------------------------------------------------------------
// Fixture: a room whose creator (PL 100) sells a "Gold" tier, and a fan with
// an active Gold subscription. Who has joined the room is up to each test.
// ---------------------------------------------------------------------------

struct Fixture {
    pool: PgPool,
    stub: Arc<StubSynapse>,
    synapse_url: String,
    hs: HomeserverClient,
    room: String,
    creator: String,
    fan: String,
    tag: String,
}

impl Fixture {
    fn user(&self, name: &str) -> String {
        format!("@{name}-{}:hs", self.tag)
    }
}

async fn fixture(pool: &PgPool, test: &str) -> Fixture {
    let tag = format!("{test}-{}", uuid::Uuid::new_v4().simple());
    let room = format!("!badges-{tag}:hs");
    let creator = format!("@creator-{tag}:hs");
    let fan = format!("@fan-{tag}:hs");

    let perms = serde_json::to_value(TierPermissions::full_size_user_default()).unwrap();
    let tier_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, badge_url, is_active)
         VALUES ($1, $2, 3, 'Gold', 500, 'usd', '[]'::jsonb, $3,
                 'https://example.com/gold.png', true)
         RETURNING id",
    )
    .bind(&creator)
    .bind(&room)
    .bind(&perms)
    .fetch_one(pool)
    .await
    .expect("create Gold tier");
    sqlx::query(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status, current_period_end)
         VALUES ($1, $2, $3, $4, 'active', now() + interval '30 days')",
    )
    .bind(&fan)
    .bind(&creator)
    .bind(&room)
    .bind(tier_id)
    .execute(pool)
    .await
    .expect("create fan's subscription");

    let stub = Arc::new(StubSynapse::default());
    stub.power
        .lock()
        .unwrap()
        .insert(room.clone(), json!({ creator.clone(): 100 }));
    let synapse_url = serve(stub.clone()).await;
    let hs = HomeserverClient::new(synapse_url.clone(), "as-tok".into(), "@mmbot:hs".into());
    Fixture {
        pool: pool.clone(),
        stub,
        synapse_url,
        hs,
        room,
        creator,
        fan,
        tag,
    }
}

/// The handler body for `caller` asking about `ids`, with Synapse admin token
/// `admin_token`. Ids are sorted, as the handler's parser leaves them.
async fn badges(f: &Fixture, caller: &str, admin_token: &str, ids: &[&str]) -> Value {
    let mut ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
    ids.sort();
    room_badges_for(
        &f.pool,
        &f.hs,
        &reqwest::Client::new(),
        &f.synapse_url,
        admin_token,
        &UserId(caller.to_string()),
        &f.room,
        &ids,
    )
    .await
    .expect("room_badges_for")
}

fn entry<'a>(body: &'a Value, user: &str) -> &'a Value {
    body["badges"]
        .as_array()
        .expect("badges array")
        .iter()
        .find(|b| b["user_id"] == user)
        .unwrap_or_else(|| panic!("no entry for {user} in {body}"))
}

/// The entry says nothing about `user`: no role, no tier.
fn assert_empty(body: &Value, user: &str) {
    let e = entry(body, user);
    assert_eq!(e["roles"], json!([]), "{user} roles in {body}");
    assert_eq!(e["tier_name"], Value::Null, "{user} tier_name in {body}");
    assert_eq!(e["tier_level"], Value::Null, "{user} tier_level in {body}");
    assert_eq!(e["badge_url"], Value::Null, "{user} badge_url in {body}");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_member_sees_the_creator_role_and_a_members_tier() {
    let Some(pool) = try_pool().await else {
        eprintln!(
            "MM_DATABASE_URL not set — skipping a_member_sees_the_creator_role_and_a_members_tier"
        );
        return;
    };
    ensure_migrations(&pool).await;
    let f = fixture(&pool, "member").await;
    let viewer = f.user("viewer");
    for u in [&f.creator, &f.fan, &viewer] {
        f.stub.join(&f.room, u);
    }

    let body = badges(&f, &viewer, "admin-tok", &[&f.creator, &f.fan]).await;

    assert_eq!(entry(&body, &f.creator)["roles"], json!(["creator"]));
    let fan = entry(&body, &f.fan);
    assert_eq!(fan["tier_name"], "Gold");
    assert_eq!(fan["tier_level"], 3);
    assert_eq!(fan["badge_url"], "https://example.com/gold.png");
}

#[tokio::test]
async fn a_caller_who_has_not_joined_the_room_learns_nothing() {
    let Some(pool) = try_pool().await else {
        eprintln!(
            "MM_DATABASE_URL not set — skipping a_caller_who_has_not_joined_the_room_learns_nothing"
        );
        return;
    };
    ensure_migrations(&pool).await;
    let f = fixture(&pool, "outsider").await;
    f.stub.join(&f.room, &f.creator);
    f.stub.join(&f.room, &f.fan);
    let outsider = f.user("outsider");
    // Joined somewhere, just not here.
    f.stub.join("!elsewhere:hs", &outsider);

    let body = badges(&f, &outsider, "admin-tok", &[&f.creator, &f.fan]).await;

    // Same shape: one entry per requested id, in the handler's order.
    let mut expected = vec![f.creator.clone(), f.fan.clone()];
    expected.sort();
    let ids: Vec<&str> = body["badges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["user_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, expected);
    assert_eq!(body["room_id"], f.room.as_str());
    assert_empty(&body, &f.fan);
    assert_empty(&body, &f.creator);
    assert_eq!(
        f.stub.power_requests(),
        0,
        "no room read on an outsider's behalf"
    );
}

#[tokio::test]
async fn a_member_learns_nothing_about_a_user_outside_the_room() {
    let Some(pool) = try_pool().await else {
        eprintln!(
            "MM_DATABASE_URL not set — skipping a_member_learns_nothing_about_a_user_outside_the_room"
        );
        return;
    };
    ensure_migrations(&pool).await;
    let f = fixture(&pool, "nonmember-id").await;
    let viewer = f.user("viewer");
    f.stub.join(&f.room, &f.creator);
    f.stub.join(&f.room, &viewer);
    // The fan subscribes to the creator but has not joined this room.

    let body = badges(&f, &viewer, "admin-tok", &[&f.creator, &f.fan]).await;

    assert_eq!(entry(&body, &f.creator)["roles"], json!(["creator"]));
    assert_empty(&body, &f.fan);
}

#[tokio::test]
async fn a_members_cached_answer_is_not_served_to_a_caller_outside_the_room() {
    let Some(pool) = try_pool().await else {
        eprintln!(
            "MM_DATABASE_URL not set — skipping a_members_cached_answer_is_not_served_to_a_caller_outside_the_room"
        );
        return;
    };
    ensure_migrations(&pool).await;
    let f = fixture(&pool, "warm-cache").await;
    let viewer = f.user("viewer");
    let outsider = f.user("outsider");
    for u in [&f.creator, &f.fan, &viewer] {
        f.stub.join(&f.room, u);
    }

    let warm = badges(&f, &viewer, "admin-tok", &[&f.fan]).await;
    assert_eq!(
        entry(&warm, &f.fan)["tier_name"],
        "Gold",
        "the member's answer is cached"
    );

    let body = badges(&f, &outsider, "admin-tok", &[&f.fan]).await;
    assert_empty(&body, &f.fan);
}

#[tokio::test]
async fn a_failed_membership_lookup_fails_closed() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping a_failed_membership_lookup_fails_closed");
        return;
    };
    ensure_migrations(&pool).await;
    let f = fixture(&pool, "synapse-down").await;
    let viewer = f.user("viewer");
    for u in [&f.creator, &f.fan, &viewer] {
        f.stub.join(&f.room, u);
    }
    f.stub.fail_admin.store(true, Ordering::SeqCst);

    let body = badges(&f, &viewer, "admin-tok", &[&f.fan]).await;
    assert_empty(&body, &f.fan);
}

#[tokio::test]
async fn without_an_admin_token_everyone_is_an_outsider() {
    let Some(pool) = try_pool().await else {
        eprintln!(
            "MM_DATABASE_URL not set — skipping without_an_admin_token_everyone_is_an_outsider"
        );
        return;
    };
    ensure_migrations(&pool).await;
    let f = fixture(&pool, "no-token").await;
    let viewer = f.user("viewer");
    for u in [&f.creator, &f.fan, &viewer] {
        f.stub.join(&f.room, u);
    }

    let body = badges(&f, &viewer, "", &[&f.fan]).await;
    assert_empty(&body, &f.fan);
}
