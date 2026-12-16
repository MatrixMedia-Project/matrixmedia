//! SwitchClient::add_file_source against a stub mm-switch: the body it sends, with and without
//! the file's hash and size, and a refusal from the node.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use serde_json::{Value, json};

use mm_core::switch_client::{FileIntegrity, SwitchClient};

const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

type Bodies = Arc<Mutex<Vec<Value>>>;

/// An mm-switch whose `POST /api/sources/file` records the body and answers `status`.
async fn stub(status: StatusCode) -> (String, Bodies) {
    let bodies: Bodies = Arc::default();
    let router = Router::new()
        .route(
            "/api/sources/file",
            post(
                move |State(bodies): State<Bodies>, axum::Json(body): axum::Json<Value>| async move {
                    bodies.lock().unwrap().push(body);
                    (status, "download failed: 404 from origin\n")
                },
            ),
        )
        .with_state(bodies.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{addr}"), bodies)
}

fn keys(body: &Value) -> Vec<String> {
    let mut k: Vec<String> = body.as_object().unwrap().keys().cloned().collect();
    k.sort_unstable();
    k
}

#[tokio::test]
async fn a_known_file_is_registered_with_its_hash_and_size() {
    let (url, bodies) = stub(StatusCode::OK).await;
    let integrity = FileIntegrity::new(SHA, 6_000_000).unwrap();
    SwitchClient::new(&url)
        .add_file_source(
            "ad-1",
            "https://matrix.example.org/_mm/ads/x.webm",
            false,
            Some(&integrity),
        )
        .await
        .unwrap();
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    assert_eq!(keys(&bodies[0]), ["bytes", "id", "loop", "path", "sha256"]);
    assert_eq!(
        bodies[0],
        json!({
            "id": "ad-1",
            "path": "https://matrix.example.org/_mm/ads/x.webm",
            "loop": false,
            "sha256": SHA,
            "bytes": 6_000_000,
        })
    );
}

#[tokio::test]
async fn an_unknown_file_is_registered_with_the_three_old_keys() {
    let (url, bodies) = stub(StatusCode::OK).await;
    SwitchClient::new(&url)
        .add_file_source("ad-1", "http://mm-web/_mm/ads/x.webm", false, None)
        .await
        .unwrap();
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    assert_eq!(keys(&bodies[0]), ["id", "loop", "path"]);
    assert_eq!(
        bodies[0],
        json!({ "id": "ad-1", "path": "http://mm-web/_mm/ads/x.webm", "loop": false })
    );
}

/// The node answers with an HTTP error when it cannot fetch or check the file: that is an `Err`
/// carrying the status, so the caller does not switch the viewer onto a source that is not there.
#[tokio::test]
async fn a_refusal_from_the_node_is_an_error_carrying_the_status() {
    for status in [
        StatusCode::BAD_GATEWAY,
        StatusCode::UNPROCESSABLE_ENTITY,
        StatusCode::NOT_FOUND,
    ] {
        let (url, _) = stub(status).await;
        let err = SwitchClient::new(&url)
            .add_file_source("ad-1", "http://mm-web/_mm/ads/x.webm", false, None)
            .await
            .expect_err("a non-2xx answer must be an error");
        assert!(
            err.contains(&status.as_u16().to_string()),
            "{status}: {err}"
        );
    }
}
