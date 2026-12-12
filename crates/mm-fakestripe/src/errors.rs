//! Stripe-shaped error responses.
//!
//! async-stripe only reports an API error when the body looks like
//! `{"error": {...}}`; anything else surfaces as a deserialise failure.
//! Every `code` used here must be a variant of async-stripe's `ErrorCode`
//! (`resource_missing`, `resource_already_exists`, `parameter_unknown`,
//! `parameter_missing`), otherwise decoding the error fails too.

use axum::{
    Json,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

/// Build a Stripe-style error response. `code` and `param` are omitted
/// from the body when `None`.
pub fn stripe_error(
    status: StatusCode,
    error_type: &str,
    code: Option<&str>,
    message: String,
    param: Option<&str>,
) -> Response {
    let mut error = Map::new();
    error.insert("type".into(), json!(error_type));
    if let Some(code) = code {
        error.insert("code".into(), json!(code));
    }
    error.insert("message".into(), json!(message));
    if let Some(param) = param {
        error.insert("param".into(), json!(param));
    }
    (status, Json(json!({ "error": Value::Object(error) }))).into_response()
}

/// Fallback for routes the fake does not implement, worded like Stripe's.
pub async fn unrecognized_url(method: Method, uri: Uri) -> Response {
    stripe_error(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        None,
        format!("Unrecognized request URL ({method}: {})", uri.path()),
        None,
    )
}
