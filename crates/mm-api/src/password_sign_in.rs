//! `POST /auth/password`: signing in on a page of this server with a name and a password.
//!
//! It gives the same key an app gets for its OpenID token, for somebody's own things, and never
//! the one of the console (`admin_login`). Only for accounts of this server: a password for
//! another one must not be typed here.

use std::net::IpAddr;
use std::sync::Arc;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};

use mm_core::error::{ErrorCode, MMError};

use crate::admin::{SynapseLogin, password_login};
use crate::client_ip::extract_client_ip;
use crate::creator_page::whose;
use crate::error::ApiError;
use crate::rate_limit::SignupRateLimiter;
use crate::state::SharedState;

/// Tries an hour from one address, over all names.
pub const TRIES_PER_VISITOR: u32 = 30;
/// Tries an hour for one name, from all addresses.
pub const TRIES_PER_NAME: u32 = 60;
const MAX_PASSWORD: usize = 512;

struct Tries {
    visitor: SignupRateLimiter,
    name: SignupRateLimiter,
}

pub fn routes(state: SharedState) -> Router {
    let tries = Tries {
        visitor: SignupRateLimiter::new(TRIES_PER_VISITOR),
        name: SignupRateLimiter::new(TRIES_PER_NAME),
    };
    Router::new()
        .route("/auth/password", post(sign_in))
        .layer(Extension(Arc::new(tries)))
        .with_state(state)
}

/// Not `Debug`: a password must not get into a log.
#[derive(Deserialize)]
struct Typed {
    name: String,
    password: String,
}

#[derive(Serialize)]
struct Key {
    mm_token: String,
    refresh_token: String,
    user_id: String,
    expires_in: u64,
}

async fn sign_in(
    State(state): State<SharedState>,
    Extension(tries): Extension<Arc<Tries>>,
    headers: HeaderMap,
    Json(typed): Json<Typed>,
) -> Result<Json<Key>, ApiError> {
    let refuse = |why| ApiError(MMError::api(ErrorCode::InvalidRequest, why));
    let cfg = state.config();
    let who = whose(typed.name.trim(), &cfg.matrix.server_name)
        .ok_or_else(|| refuse("this is no account of this server"))?;
    if typed.password.is_empty() || typed.password.len() > MAX_PASSWORD {
        return Err(refuse("there is no such password"));
    }
    // Before the Matrix server hears of it.
    let visitor = extract_client_ip(&headers);
    // The Matrix server knows `Tom` as `tom`.
    for (tries, of) in [(&tries.visitor, &visitor), (&tries.name, &who.to_lowercase())] {
        tries.allow(of).map_err(MMError::rate_limited)?;
    }

    let http = mm_core::http::shared();
    let hs_url = &cfg.matrix.homeserver_url;
    let address = visitor.parse::<IpAddr>().ok();
    let SynapseLogin { access_token, user_id } =
        password_login(http, hs_url, &who, &typed.password, address)
            .await
            .map_err(|(code, why)| MMError::api(code, why))?;
    // It was only to see that the password is right.
    let ended = http
        .post(format!("{hs_url}/_matrix/client/v3/logout"))
        .bearer_auth(&access_token)
        .json(&serde_json::json!({}))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status);
    if let Err(e) = ended {
        tracing::warn!(user_id, error = %e.without_url(), "password sign-in: the Matrix session was not ended");
    }

    let (mm_token, refresh_token) = mm_core::auth::issue_session_token(&user_id, &cfg.jwt_signing_key)?;
    Ok(Json(Key { mm_token, refresh_token, user_id, expires_in: 900 }))
}
