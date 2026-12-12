//! Subscription JSON (shaped so async-stripe deserialises it), the seed route
//! and `GET /v1/subscriptions/{id}`.

use crate::{
    AppState,
    errors::stripe_error,
    short_id,
    store::{FakeStatus, FakeSubscription, PERIOD_SECS},
    unix_now,
};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

fn status_str(s: FakeStatus) -> &'static str {
    match s {
        FakeStatus::Active => "active",
        FakeStatus::PastDue => "past_due",
        FakeStatus::Incomplete => "incomplete",
        FakeStatus::Canceled => "canceled",
    }
}

/// The subscription object as Stripe returns it, one item, no expansion.
pub fn subscription_json(sub: &FakeSubscription) -> Value {
    json!({
        "id": sub.id,
        "object": "subscription",
        "automatic_tax": { "enabled": false, "liability": null },
        "billing_cycle_anchor": sub.created,
        "cancel_at_period_end": sub.cancel_at_period_end,
        "cancel_at": if sub.cancel_at_period_end { json!(sub.current_period_end) } else { Value::Null },
        "canceled_at": sub.canceled_at,
        "ended_at": sub.ended_at,
        "collection_method": "charge_automatically",
        "created": sub.created,
        "currency": "usd",
        "current_period_start": sub.current_period_start,
        "current_period_end": sub.current_period_end,
        "customer": sub.customer,
        "items": {
            "object": "list",
            "data": [{
                "id": sub.item_id,
                "object": "subscription_item",
                "created": sub.created,
                "quantity": 1,
                "subscription": sub.id,
                "tax_rates": [],
                "price": {
                    "id": sub.price_id,
                    "object": "price",
                    "active": true,
                    "currency": "usd",
                    "livemode": false,
                    "type": "recurring",
                },
            }],
            "has_more": false,
            "url": format!("/v1/subscription_items?subscription={}", sub.id),
        },
        "livemode": false,
        "metadata": sub.metadata,
        "start_date": sub.created,
        "status": status_str(sub.status),
    })
}

/// A paid invoice for one renewal of `sub`.
pub fn invoice_json(sub: &FakeSubscription, invoice_id: &str, now: i64) -> Value {
    json!({
        "id": invoice_id,
        "object": "invoice",
        "customer": sub.customer,
        "subscription": sub.id,
        "status": "paid",
        "paid": true,
        "currency": "usd",
        "created": now,
        "livemode": false,
        "hosted_invoice_url": format!("https://fake-stripe.local/invoices/{invoice_id}"),
        "period_start": sub.current_period_start,
        "period_end": sub.current_period_end,
    })
}

fn state_write_failed(e: impl std::fmt::Display) -> Response {
    stripe_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "api_error",
        None,
        format!("fake state write failed: {e}"),
        None,
    )
}

// ---------------------------------------------------------------------------
// GET /v1/subscriptions/{id}
// ---------------------------------------------------------------------------

pub async fn retrieve_subscription(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let found = state.store.lock().unwrap().get(&id).cloned();
    match found {
        Some(sub) => (StatusCode::OK, Json(subscription_json(&sub))).into_response(),
        None => stripe_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            Some("resource_missing"),
            format!("No such subscription: '{id}'"),
            Some("id"),
        ),
    }
}

// ---------------------------------------------------------------------------
// POST /_mm/seed_subscription
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct SeedBody {
    id: String,
    customer: String,
    price: String,
    status: FakeStatus,
    current_period_end: i64,
    current_period_start: Option<i64>,
    #[serde(default)]
    cancel_at_period_end: bool,
    canceled_at: Option<i64>,
    renew: Option<bool>,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
}

fn invalid(message: String, param: Option<&str>) -> Response {
    stripe_error(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        None,
        message,
        param,
    )
}

/// Adopt an existing subscription into the fake. Fake-only; never sends a
/// webhook.
pub async fn seed_subscription(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let b: SeedBody = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(e) => return invalid(format!("invalid seed body: {e}"), None),
    };
    if !b.id.starts_with("sub_") {
        return invalid(
            format!("Invalid subscription id: '{}' (must start with sub_)", b.id),
            Some("id"),
        );
    }
    let now = unix_now();
    let start = b
        .current_period_start
        .unwrap_or(b.current_period_end - PERIOD_SECS);
    let ended_at = if b.status == FakeStatus::Canceled {
        b.canceled_at
    } else {
        None
    };
    let sub = FakeSubscription {
        id: b.id.clone(),
        customer: b.customer,
        status: b.status,
        price_id: b.price,
        item_id: format!("si_fake{}", short_id()),
        created: start,
        current_period_start: start,
        current_period_end: b.current_period_end,
        cancel_at_period_end: b.cancel_at_period_end,
        canceled_at: b.canceled_at,
        ended_at,
        metadata: b.metadata,
        renew: b.renew.unwrap_or(b.current_period_end > now),
    };
    let out = subscription_json(&sub);
    let res = state.store.lock().unwrap().insert_new(sub);
    match res {
        Ok(()) => (StatusCode::CREATED, Json(out)).into_response(),
        Err(crate::store::StoreError::AlreadyExists(id)) => stripe_error(
            StatusCode::CONFLICT,
            "invalid_request_error",
            Some("resource_already_exists"),
            format!("Subscription already exists: '{id}'"),
            Some("id"),
        ),
        Err(e) => state_write_failed(e),
    }
}
