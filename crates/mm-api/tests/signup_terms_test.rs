//! Sign-up with the terms the server announces: what `GET /mm/v1/register/terms` says is
//! what `POST /mm/v1/register` accepts and the audit row keeps. Synapse is a stub.

mod support {
    pub mod api_server;
    pub mod stub_homeserver;
}

use std::sync::Arc;

use axum::http::StatusCode;
use mm_core::synapse_admin::SynapseAdminClient;
use serde_json::{Value, json};
use support::api_server::{self, ApiServer};
use uuid::Uuid;

const SYNAPSE_REGISTER: &str = "/_synapse/admin/v1/register";

/// A server whose operator asks for `version`, with sign-up going to the stub Synapse.
async fn start(version: &str) -> Option<ApiServer> {
    api_server::start_custom(
        |config| config.matrix.signup_tos_current_version = version.into(),
        |state| {
            let synapse = state.config_handle.load().matrix.homeserver_url.clone();
            state.synapse_admin = Arc::new(SynapseAdminClient::new(synapse, "secret".into()));
        },
    )
    .await
}

fn set_version(server: &ApiServer, version: &str) {
    let mut config = (*server.state.config_handle.load()).clone();
    config.matrix.signup_tos_current_version = version.into();
    server.state.config_handle.store(config);
}

/// A call without any token, as an app makes it before there is an account.
async fn read_version(server: &ApiServer) -> String {
    let res = reqwest::get(format!("{}/mm/v1/register/terms", server.root))
        .await
        .expect("request");
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = res.json().await.expect("JSON");
    body["tos_version"]
        .as_str()
        .expect("tos_version")
        .to_owned()
}

async fn sign_up(server: &ApiServer, username: &str, tos_version: &str) -> (StatusCode, Value) {
    let res = reqwest::Client::new()
        .post(format!("{}/mm/v1/register", server.root))
        .json(
            &json!({ "username": username, "password": "long-enough", "tos_version": tos_version }),
        )
        .send()
        .await
        .expect("request");
    (res.status(), res.json().await.unwrap_or(Value::Null))
}

/// Synapse creates `username`; returns the account's Matrix id.
fn synapse_creates(server: &ApiServer, username: &str) -> String {
    let user_id = format!("@{username}:hs");
    server
        .homeserver
        .answer_get(SYNAPSE_REGISTER, StatusCode::OK, json!({ "nonce": "n" }));
    server.homeserver.answer_post(
        SYNAPSE_REGISTER,
        StatusCode::OK,
        json!({ "user_id": user_id, "home_server": "hs", "access_token": "t", "device_id": "D" }),
    );
    user_id
}

fn new_username() -> String {
    format!("new-{}", Uuid::new_v4().simple())
}

async fn stored_version(server: &ApiServer, user_id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT tos_version FROM mm_signups WHERE mxid = $1")
        .bind(user_id)
        .fetch_optional(&server.pool)
        .await
        .expect("read mm_signups")
}

#[tokio::test]
async fn the_version_just_read_signs_up_and_is_stored() {
    let Some(server) = start("2026-12").await else {
        return;
    };
    let username = new_username();
    let user_id = synapse_creates(&server, &username);

    let version = read_version(&server).await;
    let (status, body) = sign_up(&server, &username, &version).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user_id"], user_id);
    assert_eq!(
        stored_version(&server, &user_id).await.as_deref(),
        Some("2026-12")
    );
}

/// The apps recognise this refusal by the code and the word "tos" in the message.
#[tokio::test]
async fn a_changed_version_refuses_the_old_one_until_it_is_read_again() {
    let Some(server) = start("v1").await else {
        return;
    };
    let username = new_username();
    let user_id = synapse_creates(&server, &username);
    let old = read_version(&server).await;

    set_version(&server, "v2");
    let (status, body) = sign_up(&server, &username, &old).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "MM_INVALID_REQUEST");
    assert_eq!(body["message"], "tos version mismatch");
    assert!(
        server
            .homeserver
            .recorded()
            .iter()
            .all(|r| r.path != SYNAPSE_REGISTER),
        "a refused sign-up must not reach Synapse"
    );

    let new = read_version(&server).await;
    assert_eq!(new, "v2");
    let (status, body) = sign_up(&server, &username, &new).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored_version(&server, &user_id).await.as_deref(),
        Some("v2")
    );
}
