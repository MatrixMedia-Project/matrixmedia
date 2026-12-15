//! The stateful subscription routes: JSON shaped so async-stripe deserialises
//! it, seed, retrieve, update (`cancel_at_period_end`, price swap, metadata),
//! cancel, and the webhook sends they trigger.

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
    extract::{Form, Path, State},
    http::{HeaderMap, StatusCode},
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

pub(crate) fn state_write_failed(e: impl std::fmt::Display) -> Response {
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
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let account = crate::namespace(&headers);
    let found = state
        .store
        .lock()
        .unwrap()
        .get_in(&id, account.as_deref())
        .cloned();
    match found {
        Some(sub) => (StatusCode::OK, Json(subscription_json(&sub))).into_response(),
        None => no_such_subscription(&id),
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
    /// The connected account the subscription lives on; absent is the
    /// platform account.
    account: Option<String>,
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
        pending_renewal_events: false,
        redelivery: Default::default(),
        account: b.account.filter(|a| !a.is_empty()),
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

// ---------------------------------------------------------------------------
// POST /v1/subscriptions/{id}
// ---------------------------------------------------------------------------

const PRORATION_BEHAVIORS: [&str; 3] = ["create_prorations", "none", "always_invoice"];

/// The only updates the fake implements; everything else is rejected so a
/// caller never believes an unsupported change took effect.
#[derive(Default)]
struct UpdateParams {
    cancel_at_period_end: Option<bool>,
    item_id: Option<String>,
    price: Option<String>,
    metadata: BTreeMap<String, String>,
}

#[allow(
    clippy::result_large_err,
    reason = "the error is axum's `Response`, built and returned once per request"
)]
fn parse_update(form: Vec<(String, String)>) -> Result<UpdateParams, Response> {
    let mut p = UpdateParams::default();
    for (key, value) in form {
        match key.as_str() {
            "cancel_at_period_end" => {
                p.cancel_at_period_end = Some(match value.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => {
                        return Err(invalid(
                            format!("Invalid boolean: {value}"),
                            Some("cancel_at_period_end"),
                        ));
                    }
                });
            }
            "proration_behavior" => {
                if !PRORATION_BEHAVIORS.contains(&value.as_str()) {
                    return Err(invalid(
                        format!("Invalid proration_behavior: {value}"),
                        Some("proration_behavior"),
                    ));
                }
            }
            "items[0][id]" => p.item_id = Some(value),
            "items[0][price]" => p.price = Some(value),
            k if k.starts_with("metadata[") && k.ends_with(']') && k.len() > "metadata[]".len() => {
                p.metadata
                    .insert(k["metadata[".len()..k.len() - 1].to_string(), value);
            }
            _ => {
                return Err(stripe_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    Some("parameter_unknown"),
                    format!("Received unknown parameter: {key}"),
                    Some(&key),
                ));
            }
        }
    }
    Ok(p)
}

pub async fn update_subscription(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    let account = crate::namespace(&headers);
    let p = match parse_update(form) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // Validate, apply and detect a change under one lock hold.
    let res = state
        .store
        .lock()
        .unwrap()
        .update_in(&id, account.as_deref(), |sub| {
            if sub.status == FakeStatus::Canceled {
                return Err(invalid(
                    format!("A canceled subscription can only update its metadata: '{id}'"),
                    None,
                ));
            }
            if let Some(item) = &p.item_id
                && *item != sub.item_id
            {
                return Err(stripe_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    Some("resource_missing"),
                    format!("No such subscription_item: '{item}'"),
                    Some("items[0][id]"),
                ));
            }
            let before = sub.clone();
            if let Some(c) = p.cancel_at_period_end {
                sub.cancel_at_period_end = c;
            }
            if let Some(price) = &p.price {
                sub.price_id = price.clone();
            }
            sub.metadata.extend(p.metadata.clone());
            Ok((*sub != before, sub.clone()))
        });
    match res {
        Ok(Some(Ok((changed, sub)))) => {
            if changed {
                let state2 = state.clone();
                let id = sub.id.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(state2.webhook_delay_ms))
                        .await;
                    let _order = state2.webhook_order.lock().await;
                    // Build from the row as it is now: a renewal may have
                    // moved the period since this request.
                    let current = state2.store.lock().unwrap().get(&id).cloned();
                    let Some(current) = current else { return };
                    let event = crate::build_event_in(
                        current.account.as_deref(),
                        "customer.subscription.updated",
                        subscription_json(&current),
                    );
                    crate::send_in_order(&state2, &[event]).await;
                });
            }
            (StatusCode::OK, Json(subscription_json(&sub))).into_response()
        }
        Ok(Some(Err(resp))) => resp,
        Ok(None) => no_such_subscription(&id),
        Err(e) => state_write_failed(e),
    }
}

// ---------------------------------------------------------------------------
// Cancel (DELETE /v1/subscriptions/{id}, the test hook, the period-end sweep)
// ---------------------------------------------------------------------------

/// The cancel change itself, shared by `cancel_stored` and the sweeper's
/// webhook payload: `canceled`, `canceled_at` and `ended_at` set, any pending
/// period-end cancel cleared.
pub(crate) fn cancel_at(sub: &mut FakeSubscription, at: i64) {
    sub.status = FakeStatus::Canceled;
    sub.cancel_at_period_end = false;
    sub.canceled_at = Some(at);
    sub.ended_at = Some(at);
}

/// Cancel a stored subscription now: `canceled`, `canceled_at` and `ended_at`
/// set, any pending period-end cancel cleared. Returns the stored row and
/// whether this call changed it (`false` if it was already canceled, in which
/// case nothing is touched). `Ok(None)` for an unknown id.
pub(crate) fn cancel_stored(
    state: &AppState,
    id: &str,
    account: Option<&str>,
    now: i64,
) -> Result<Option<(FakeSubscription, bool)>, crate::store::StoreError> {
    state.store.lock().unwrap().update_in(id, account, |sub| {
        if sub.status == FakeStatus::Canceled {
            return (sub.clone(), false);
        }
        cancel_at(sub, now);
        (sub.clone(), true)
    })
}

/// Send `customer.subscription.deleted` for `sub` after the webhook delay.
pub(crate) fn spawn_deleted_webhook(state: &Arc<AppState>, sub: &FakeSubscription) {
    let state = state.clone();
    let event = crate::build_event_in(
        sub.account.as_deref(),
        "customer.subscription.deleted",
        subscription_json(sub),
    );
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(state.webhook_delay_ms)).await;
        crate::send_in_order(&state, &[event]).await;
    });
}

pub(crate) fn no_such_subscription(id: &str) -> Response {
    stripe_error(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        Some("resource_missing"),
        format!("No such subscription: '{id}'"),
        Some("id"),
    )
}

pub async fn cancel_subscription(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let account = crate::namespace(&headers);
    match cancel_stored(&state, &id, account.as_deref(), unix_now()) {
        Ok(Some((sub, changed))) => {
            if changed {
                spawn_deleted_webhook(&state, &sub);
            }
            (StatusCode::OK, Json(subscription_json(&sub))).into_response()
        }
        Ok(None) => no_such_subscription(&id),
        Err(e) => state_write_failed(e),
    }
}
