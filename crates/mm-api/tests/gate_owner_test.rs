//! `POST /gates` and `DELETE /gates/{type}/{id}` belong to the host of the stream or
//! recording, through the real routes and a real Postgres (`just test-db`).

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use api_server::{ApiServer, user};
use axum::http::StatusCode;
use mm_db::models::ContentGate;
use mm_db::monetization_db::{MonetizationDb, PgMonetizationDb};
use mm_db::{Database, PgDatabase};
use serde_json::json;
use uuid::Uuid;

const KINDS: [&str; 2] = ["stream", "recording"];

macro_rules! server_or_skip {
    () => {{
        let Some(server) = api_server::start().await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        server
    }};
}

/// A stream or a recording hosted by `host`; returns its id.
async fn content(s: &ApiServer, kind: &str, host: &str) -> String {
    let (_, room) = s.room().await;
    let stream = s.stream(room, host, None).await;
    match kind {
        "stream" => stream.id,
        _ => s.recording(&stream, None).await.id,
    }
}

async fn save(s: &ApiServer, who: &str, kind: &str, id: &str, level: i32) -> StatusCode {
    let body = json!({ "content_type": kind, "content_id": id, "min_tier_level": level });
    s.call("POST", "/gates", Some(who), Some(body)).await.0
}

async fn remove(s: &ApiServer, who: &str, kind: &str, id: &str) -> StatusCode {
    s.call("DELETE", &format!("/gates/{kind}/{id}"), Some(who), None).await.0
}

/// What a gate row says: `(creator, level)`.
async fn stored(s: &ApiServer, kind: &str, id: &str) -> Option<(String, i32)> {
    let gate: Option<ContentGate> =
        Database::get_content_gate(&s.db, kind, id).await.expect("read gate");
    gate.map(|g| (g.creator_user_id, g.min_tier_level))
}

#[tokio::test]
async fn another_user_cannot_create_a_gate() {
    let s = server_or_skip!();
    let (host, other) = (user("host"), user("other"));
    for kind in KINDS {
        let id = content(&s, kind, &host).await;
        assert_eq!(save(&s, &other, kind, &id, 3).await, StatusCode::FORBIDDEN, "{kind}");
        assert_eq!(stored(&s, kind, &id).await, None, "{kind}: nothing written");
    }
}

#[tokio::test]
async fn another_user_cannot_change_a_gate() {
    let s = server_or_skip!();
    let (host, other) = (user("host"), user("other"));
    for kind in KINDS {
        let id = content(&s, kind, &host).await;
        Database::create_content_gate(&s.db, kind, &id, &host, 3, 0).await.unwrap();
        assert_eq!(save(&s, &other, kind, &id, 1).await, StatusCode::FORBIDDEN, "{kind}");
        assert_eq!(stored(&s, kind, &id).await, Some((host.clone(), 3)), "{kind}: row unchanged");
    }
}

#[tokio::test]
async fn another_user_cannot_delete_a_gate() {
    let s = server_or_skip!();
    let (host, other) = (user("host"), user("other"));
    for kind in KINDS {
        let id = content(&s, kind, &host).await;
        Database::create_content_gate(&s.db, kind, &id, &host, 3, 0).await.unwrap();
        assert_eq!(remove(&s, &other, kind, &id).await, StatusCode::FORBIDDEN, "{kind}");
        assert_eq!(stored(&s, kind, &id).await, Some((host.clone(), 3)), "{kind}: row unchanged");
    }
}

#[tokio::test]
async fn the_host_creates_changes_and_deletes_a_gate() {
    let s = server_or_skip!();
    let host = user("host");
    for kind in KINDS {
        let id = content(&s, kind, &host).await;
        assert_eq!(save(&s, &host, kind, &id, 2).await, StatusCode::OK, "{kind}");
        assert_eq!(stored(&s, kind, &id).await, Some((host.clone(), 2)), "{kind}");
        assert_eq!(save(&s, &host, kind, &id, 4).await, StatusCode::OK, "{kind}");
        assert_eq!(stored(&s, kind, &id).await, Some((host.clone(), 4)), "{kind}");
        assert_eq!(remove(&s, &host, kind, &id).await, StatusCode::OK, "{kind}");
        assert_eq!(stored(&s, kind, &id).await, None, "{kind}");
    }
}

#[tokio::test]
async fn unknown_content_is_not_found_and_writes_nothing() {
    let s = server_or_skip!();
    let caller = user("caller");
    let stream = content(&s, "stream", &caller).await;
    let unknown = Uuid::new_v4().to_string();
    // The caller hosts `stream`, but it is neither a "room" nor a recording.
    for (kind, id) in [
        ("stream", &unknown),
        ("recording", &unknown),
        ("room", &stream),
        ("recording", &stream),
    ] {
        assert_eq!(save(&s, &caller, kind, id, 1).await, StatusCode::NOT_FOUND, "{kind}");
        assert_eq!(remove(&s, &caller, kind, id).await, StatusCode::NOT_FOUND, "{kind}");
        assert_eq!(stored(&s, kind, id).await, None, "{kind}: nothing written");
    }
}

/// A row that names somebody else as the creator, from before the host check.
#[tokio::test]
async fn a_gate_with_the_wrong_creator_is_corrected_when_the_host_saves_it() {
    let s = server_or_skip!();
    let (host, other) = (user("host"), user("other"));
    let id = content(&s, "stream", &host).await;
    Database::create_content_gate(&s.db, "stream", &id, &other, 5, 0).await.unwrap();

    assert_eq!(save(&s, &host, "stream", &id, 2).await, StatusCode::OK);
    assert_eq!(stored(&s, "stream", &id).await, Some((host, 2)));
}

/// mm-db carries the upsert twice; both must replace the creator.
#[tokio::test]
async fn both_database_layers_replace_the_creator() {
    let s = server_or_skip!();
    let layers: [(&str, Box<dyn GateWriter>); 2] = [
        ("Database", Box::new(PgDatabase::from_pool(s.pool.clone()))),
        ("MonetizationDb", Box::new(PgMonetizationDb::new(s.pool.clone()))),
    ];
    for (name, layer) in layers {
        let id = Uuid::new_v4().to_string();
        layer.save(&id, "@first:hs").await;
        let gate = layer.save(&id, "@second:hs").await;
        assert_eq!(gate.creator_user_id, "@second:hs", "{name}");
    }
}

#[async_trait::async_trait]
trait GateWriter {
    async fn save(&self, id: &str, creator: &str) -> ContentGate;
}

#[async_trait::async_trait]
impl GateWriter for PgDatabase {
    async fn save(&self, id: &str, creator: &str) -> ContentGate {
        Database::create_content_gate(self, "stream", id, creator, 1, 0).await.unwrap()
    }
}

#[async_trait::async_trait]
impl GateWriter for PgMonetizationDb {
    async fn save(&self, id: &str, creator: &str) -> ContentGate {
        MonetizationDb::create_content_gate(self, "stream", id, creator, 1, 0).await.unwrap()
    }
}
