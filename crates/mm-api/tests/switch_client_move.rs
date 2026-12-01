//! SwitchClient::move_source against a stub mm-switch (TWITCH-68).

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use serde_json::json;

use mm_core::switch_client::SwitchClient;

async fn stub(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn move_source_posts_reason_and_reads_count() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new()
        .route(
            "/api/sources/{id}/move",
            post(
                move |State(seen): State<Arc<Mutex<Vec<String>>>>,
                      Path(id): Path<String>,
                      axum::Json(body): axum::Json<serde_json::Value>| async move {
                    seen.lock().unwrap().push(format!(
                        "{id}:{}",
                        body.get("reason").and_then(|v| v.as_str()).unwrap_or("")
                    ));
                    (
                        StatusCode::OK,
                        axum::Json(json!({"id": id, "moved": 3, "reason": "drain"})),
                    )
                },
            ),
        )
        .with_state(seen.clone());
    let url = stub(router).await;
    let moved = SwitchClient::new(&url)
        .move_source("stream-1", "drain")
        .await
        .unwrap();
    assert_eq!(moved, 3);
    assert_eq!(*seen.lock().unwrap(), vec!["stream-1:drain".to_string()]);
}

#[tokio::test]
async fn move_source_reads_404_as_zero() {
    let router = Router::new().route(
        "/api/sources/{id}/move",
        post(|| async { StatusCode::NOT_FOUND }),
    );
    let url = stub(router).await;
    assert_eq!(
        SwitchClient::new(&url)
            .move_source("gone", "drain")
            .await
            .unwrap(),
        0
    );
}
