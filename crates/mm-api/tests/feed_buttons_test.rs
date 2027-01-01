//! "Tip" and "Subscribe" on the cards of the Feed: the apps read in the public file of the server
//! whether to show them. Through the real route and a real Postgres (`just test-db`).

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use api_server::{ApiServer, start};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use mm_api::client_port_router;
use mm_core::config::MonetizationConfig;
use serde_json::{Value, json};
use tower::ServiceExt;

/// What the public file says about the two buttons: tips, subscriptions.
async fn buttons(s: &ApiServer) -> Value {
    let request = Request::get("/.well-known/matrixmedia/operator.json").body(Body::empty()).unwrap();
    let answer = client_port_router(s.state.clone(), None).oneshot(request).await.unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    let file = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
    let file: Value = serde_json::from_slice(&file).unwrap();
    let payment = &file["mm_server"]["payment"];
    json!([payment["feed_tips"], payment["feed_subscriptions"]])
}

/// The operator changes a switch while the server runs.
fn switch(s: &ApiServer, edit: impl FnOnce(&mut MonetizationConfig)) {
    let mut config = (*s.state.config_handle.load()).clone();
    edit(&mut config.monetization);
    s.state.config_handle.store(config);
}

#[tokio::test]
async fn the_public_file_says_which_buttons_the_feed_offers() {
    let Some(s) = start().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    assert_eq!(buttons(&s).await, json!([false, false]), "neither at first");
    switch(&s, |m| m.feed_tips = true);
    assert_eq!(buttons(&s).await, json!([true, false]), "only tips");
    switch(&s, |m| (m.feed_tips, m.feed_subscriptions) = (false, true));
    assert_eq!(buttons(&s).await, json!([false, true]), "only subscriptions");
}
