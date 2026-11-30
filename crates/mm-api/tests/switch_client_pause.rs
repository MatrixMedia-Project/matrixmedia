//! SwitchClient::pause_source against a stub mm-switch (axum on 127.0.0.1:0).

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use serde_json::json;

use mm_core::switch_client::SwitchClient;

async fn stub(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

/// A stub whose pause endpoint records the source id and answers `status`.
async fn pause_stub(status: StatusCode) -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new()
        .route(
            "/api/sources/{id}/pause",
            post(
                move |State(seen): State<Arc<Mutex<Vec<String>>>>, Path(id): Path<String>| async move {
                    seen.lock().unwrap().push(id.clone());
                    (status, axum::Json(json!({"id": id, "paused": true})))
                },
            ),
        )
        .with_state(seen.clone());
    (stub(router).await, seen)
}

#[tokio::test]
async fn pause_source_posts_to_the_source() {
    let (url, seen) = pause_stub(StatusCode::OK).await;
    let found = SwitchClient::new(&url).pause_source("src-1").await.unwrap();
    assert!(found);
    assert_eq!(*seen.lock().unwrap(), vec!["src-1".to_string()]);
}

#[tokio::test]
async fn pause_source_reads_404_as_no_source() {
    let (url, _) = pause_stub(StatusCode::NOT_FOUND).await;
    assert!(!SwitchClient::new(&url).pause_source("gone").await.unwrap());
}

#[tokio::test]
async fn pause_source_errors_on_500() {
    let (url, _) = pause_stub(StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(SwitchClient::new(&url).pause_source("src-1").await.is_err());
}

#[tokio::test]
async fn pause_source_errors_on_400() {
    let (url, _) = pause_stub(StatusCode::BAD_REQUEST).await;
    assert!(SwitchClient::new(&url).pause_source("viewer-x").await.is_err());
}

#[tokio::test]
async fn a_source_list_without_paused_fields_still_parses() {
    let url = stub(Router::new().route(
        "/api/sources",
        get(|| async {
            axum::Json(json!({"sources": [
                {"id": "a", "type": "programme", "active": true},
                {"id": "b", "type": "programme", "active": false,
                 "paused": true, "pause_reason": "host"}
            ]}))
        }),
    ))
    .await;
    let sources = SwitchClient::new(&url).list_sources().await.unwrap();
    assert!(!sources[0].paused);
    assert_eq!(sources[0].pause_reason, None);
    assert!(sources[1].paused);
    assert_eq!(sources[1].pause_reason.as_deref(), Some("host"));
}
