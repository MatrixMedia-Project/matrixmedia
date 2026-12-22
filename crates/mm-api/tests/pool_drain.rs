//! Taking a relay out of the pool: its viewers are told to move, and nobody is sent back to it.
//! The relays are stand-ins that answer the way mm-switch does, in both its versions.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use mm_api::pool_sync::{PoolSyncContext, sync_once};
use mm_api::switch_pool::SwitchPool;
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_core::fleet::funding::Funding;
use mm_core::fleet::{FleetNode, NodeFlavor, NodeId, NodeState, Ownership};
use mm_core::switch_client::SwitchClient;
use mm_core::types::StreamId;
use mm_db::test_support::require_or_try_pool as try_pool;
use serde_json::json;
use tokio::sync::Mutex;

/// What a stand-in does with a request to move the viewers of a source.
#[derive(Clone, Copy)]
enum Moves {
    /// Moves them, after this long.
    After(Duration),
    /// The answer of a relay whose image does not know how.
    Refused,
}

/// A source it was asked to move, and whether a new viewer of that stream would still have been
/// placed on a relay at that moment.
type Asked = Arc<Mutex<Vec<(String, bool)>>>;

struct Relay {
    url: String,
    asked: Asked,
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    format!("http://{addr}")
}

/// The pool is handed over later: it holds a client of this very relay.
async fn relay(pool: Arc<OnceLock<Arc<SwitchPool>>>, moves: Moves) -> Relay {
    let asked: Asked = Arc::default();
    let seen = asked.clone();
    let app = Router::new().route(
        "/api/sources/{id}/move",
        post(move |Path(id): Path<String>| {
            let (pool, seen) = (pool.clone(), seen.clone());
            async move {
                let stream = id.strip_prefix("stream-").unwrap_or(&id).to_string();
                let pool = pool.get().expect("the pool is set before the sync");
                let offered = pool.assign_fanout_node(&StreamId(stream)).await.is_some();
                seen.lock().await.push((id, offered));
                match moves {
                    Moves::After(wait) => {
                        tokio::time::sleep(wait).await;
                        (StatusCode::OK, Json(json!({ "moved": 3 })))
                    }
                    Moves::Refused => (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "not a programme source" })),
                    ),
                }
            }
        }),
    );
    Relay {
        url: serve(app).await,
        asked,
    }
}

async fn origin() -> Arc<SwitchClient> {
    let app = Router::new()
        .route(
            "/api/sources",
            get(|| async { Json(json!({ "sources": [] })) }),
        )
        .route(
            "/api/viewers",
            get(|| async { Json(json!({ "viewers": [] })) }),
        );
    Arc::new(SwitchClient::new(&serve(app).await))
}

/// A pool with one relay per entry of `relays`, each carrying `streams` streams of its own, and
/// none of them in the database: the next sync takes them all out.
async fn synced(db: &sqlx::PgPool, relays: &[Moves], streams: usize) -> (Vec<Relay>, Duration) {
    let shared = Arc::new(OnceLock::new());
    let pool = Arc::new(SwitchPool::new(origin().await));
    let mut out = Vec::new();
    for (n, moves) in relays.iter().enumerate() {
        let r = relay(shared.clone(), *moves).await;
        let id = NodeId::new(format!("drain-{n}"));
        let node = FleetNode {
            id: id.clone(),
            flavor: NodeFlavor::Fanout,
            ownership: Ownership::Rented,
            state: NodeState::Healthy,
            viewer_capacity: 100,
            viewers_current: 3,
            funding: Funding::Wallet,
        };
        pool.upsert(&node, Arc::new(SwitchClient::new(&r.url)))
            .await;
        let carried: HashSet<String> = (0..streams).map(|s| format!("drain-{n}-{s}")).collect();
        pool.set_carried(&id, carried.clone()).await;
        for stream in carried {
            assert!(
                pool.assign_fanout_node(&StreamId(stream)).await.is_some(),
                "the premise: the relay is offered until it is taken out"
            );
        }
        out.push(r);
    }
    shared.set(pool.clone()).ok().expect("set once");
    let ctx = PoolSyncContext::new(ConfigHandle::new(Config::default()), None, None)
        .with_relay_base_url(|_| "http://127.0.0.1:1".to_string());
    let started = Instant::now();
    sync_once(&pool, db, &ctx).await;
    let took = started.elapsed();
    assert_eq!(pool.node_count().await, 0, "every relay is out of the pool");
    (out, took)
}

async fn database() -> Option<sqlx::PgPool> {
    let db = try_pool().await?;
    mm_db::run_pg_migrations(&db).await.expect("migrations");
    Some(db)
}

#[tokio::test]
async fn a_viewer_told_to_move_is_not_offered_the_same_relay_again() {
    let Some(db) = database().await else { return };
    let (relays, _) = synced(&db, &[Moves::After(Duration::ZERO)], 3).await;
    let asked = relays[0].asked.lock().await.clone();
    let sources: HashSet<&String> = asked.iter().map(|(id, _)| id).collect();
    assert_eq!(
        (asked.len(), sources.len()),
        (3, 3),
        "each stream once: {asked:?}"
    );
    assert!(
        asked.iter().all(|(_, offered)| !offered),
        "at the moment of the move the relay was still offered: {asked:?}"
    );
}

#[tokio::test]
async fn the_streams_of_a_relay_are_moved_at_the_same_time() {
    let Some(db) = database().await else { return };
    // One after the other these take 6 s.
    let (relays, took) = synced(&db, &[Moves::After(Duration::from_millis(300))], 20).await;
    assert_eq!(relays[0].asked.lock().await.len(), 20);
    assert!(took < Duration::from_secs(3), "{took:?}");
}

#[tokio::test]
async fn a_relay_that_hangs_or_refuses_holds_up_neither_the_others_nor_the_tick() {
    let Some(db) = database().await else { return };
    let (relays, took) = synced(
        &db,
        &[
            Moves::After(Duration::from_secs(20)),
            Moves::Refused,
            Moves::After(Duration::ZERO),
        ],
        2,
    )
    .await;
    for r in &relays {
        assert_eq!(r.asked.lock().await.len(), 2, "every relay was asked");
    }
    assert!(took < Duration::from_secs(8), "{took:?}");
}
