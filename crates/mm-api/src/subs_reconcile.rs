//! Subscription reconcile (Twitch P0 #4, TWITCH-72).
//!
//! Compares every Stripe-keyed local subscription against Stripe itself
//! (status, period end, price) and records the run in
//! `mm_subscription_reconcile_runs`. Runs daily (first pass 60 s after startup) and on
//! demand from the admin API. Stripe stays the source of truth for money;
//! this job only *reports* drift — the webhook handlers do the syncing.

use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::SharedState;
use mm_core::error::{ErrorCode, MMError};

const MAX_CHECKED_PER_RUN: i64 = 500;

/// How long after a local cancel the row stays in the reconcile, so a
/// subscription we ended that Stripe still bills is caught.
const CANCELLED_LOOKBACK_DAYS: i64 = 35;

#[derive(Debug, PartialEq)]
pub struct Mismatch {
    pub subscription_id: Uuid,
    pub stripe_subscription_id: String,
    pub field: &'static str,
    pub local: String,
    pub stripe: String,
}

fn map_status(status: stripe::SubscriptionStatus) -> &'static str {
    use stripe::SubscriptionStatus::*;
    match status {
        Active => "active",
        PastDue => "past_due",
        Canceled => "cancelled",
        Incomplete | IncompleteExpired => "incomplete",
        _ => "expired",
    }
}

/// Pure comparison, unit-tested: local row vs the Stripe subscription.
pub fn compare(
    subscription_id: Uuid,
    local_status: &str,
    local_period_end: chrono::DateTime<chrono::Utc>,
    local_price_id: Option<&str>,
    stripe_sub: &stripe::Subscription,
) -> Vec<Mismatch> {
    compare_at(
        chrono::Utc::now(),
        subscription_id,
        local_status,
        local_period_end,
        local_price_id,
        stripe_sub,
    )
}

/// [`compare`] with the clock passed in, so a test can pin "now".
fn compare_at(
    now: chrono::DateTime<chrono::Utc>,
    subscription_id: Uuid,
    local_status: &str,
    local_period_end: chrono::DateTime<chrono::Utc>,
    local_price_id: Option<&str>,
    stripe_sub: &stripe::Subscription,
) -> Vec<Mismatch> {
    let stripe_id = stripe_sub.id.as_str().to_owned();
    let mut out = Vec::new();
    // A locally-cancelled row is the end state. The only drift worth
    // reporting is Stripe still billing it; period and price no longer matter.
    if local_status == "cancelled" {
        use stripe::SubscriptionStatus::*;
        let still_billing = matches!(stripe_sub.status, Active | PastDue | Trialing | Unpaid);
        // Ending on schedule: Stripe closes it at the period end, which may
        // lie a few minutes after the local sweep ended it.
        let ending_now = stripe_sub.status == Active
            && stripe_sub.cancel_at_period_end
            && stripe_sub.current_period_end <= now.timestamp();
        if still_billing && !ending_now {
            out.push(Mismatch {
                subscription_id,
                stripe_subscription_id: stripe_id,
                field: "status",
                local: local_status.to_string(),
                stripe: stripe_sub.status.as_str().to_string(),
            });
        }
        return out;
    }
    let stripe_status = map_status(stripe_sub.status);
    if stripe_status != local_status {
        out.push(Mismatch {
            subscription_id,
            stripe_subscription_id: stripe_id.clone(),
            field: "status",
            local: local_status.to_string(),
            stripe: stripe_status.to_string(),
        });
    }
    let stripe_end = stripe_sub.current_period_end;
    if (local_period_end.timestamp() - stripe_end).abs() > 60 {
        out.push(Mismatch {
            subscription_id,
            stripe_subscription_id: stripe_id.clone(),
            field: "current_period_end",
            local: local_period_end.to_rfc3339(),
            stripe: chrono::DateTime::from_timestamp(stripe_end, 0)
                .map(|d| d.to_rfc3339())
                .unwrap_or_default(),
        });
    }
    let stripe_price = stripe_sub
        .items
        .data
        .first()
        .and_then(|i| i.price.as_ref())
        .map(|p| p.id.as_str().to_owned());
    if let (Some(local), Some(stripe)) = (local_price_id, stripe_price.as_deref())
        && local != stripe
    {
        out.push(Mismatch {
            subscription_id,
            stripe_subscription_id: stripe_id,
            field: "price",
            local: local.to_string(),
            stripe: stripe.to_string(),
        });
    }
    out
}

#[derive(sqlx::FromRow)]
struct LocalSub {
    id: Uuid,
    tier_id: Uuid,
    status: String,
    current_period_end: chrono::DateTime<chrono::Utc>,
    stripe_subscription_id: String,
    /// The Stripe account the subscription lives on; `None` is the platform.
    stripe_account_id: Option<String>,
    /// The tier's price on that account, from `mm_tier_prices`.
    stripe_price_id: Option<String>,
}

/// One reconcile pass. Returns the run id. Without a Stripe client the
/// run is recorded as skipped (checked=0, error set) so the dashboard
/// shows why there is nothing to compare.
pub async fn run_once(state: &SharedState) -> Result<Uuid, ApiError> {
    let pool = crate::guards::pg_pool(state)?.clone();
    let run_id = Uuid::new_v4();
    sqlx::query("INSERT INTO mm_subscription_reconcile_runs (id) VALUES ($1)")
        .bind(run_id)
        .execute(&pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;

    let result = run_inner(state, &pool).await;
    let (checked, mismatches, error) = match result {
        Ok((checked, mismatches)) => (checked, mismatches, None),
        Err(e) => (0, Vec::new(), Some(e.to_string())),
    };
    let mismatches_json: Vec<Value> = mismatches
        .iter()
        .map(|m| {
            json!({
                "subscription_id": m.subscription_id,
                "stripe_subscription_id": m.stripe_subscription_id,
                "field": m.field,
                "local": m.local,
                "stripe": m.stripe,
            })
        })
        .collect();
    sqlx::query(
        "UPDATE mm_subscription_reconcile_runs
         SET finished_at = now(), checked = $2, mismatches = $3, error = $4
         WHERE id = $1",
    )
    .bind(run_id)
    .bind(checked as i32)
    .bind(serde_json::Value::Array(mismatches_json))
    .bind(error.as_deref())
    .execute(&pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(run_id)
}

async fn run_inner(
    state: &SharedState,
    pool: &PgPool,
) -> Result<(usize, Vec<Mismatch>), MMError> {
    if state.stripe_client.is_none() {
        return Err(MMError::api(
            ErrorCode::MonetizationDisabled,
            "no Stripe client configured; reconcile skipped",
        ));
    }
    // Live rows first: when there are more rows than one run checks, the
    // cancelled ones are the ones left out.
    let rows = sqlx::query_as::<_, LocalSub>(&format!(
        "SELECT s.id, s.tier_id, s.status, s.current_period_end, s.stripe_subscription_id,
                s.stripe_account_id, p.stripe_price_id
         FROM mm_subscriptions s
         JOIN mm_subscription_tiers t ON t.id = s.tier_id
         LEFT JOIN mm_tier_prices p
                ON p.tier_id = t.id
               AND p.stripe_account_id IS NOT DISTINCT FROM s.stripe_account_id
         WHERE s.stripe_subscription_id LIKE 'sub_%'
           AND (s.status IN ('active', 'past_due', 'incomplete')
                OR (s.status = 'cancelled'
                    AND s.cancelled_at > now() - make_interval(days => $2)))
           -- Its creator disconnected the account: nothing there to compare.
           -- A live row is marked when that happens; a row that had already
           -- ended is not, so the account itself is checked for it.
           AND s.disconnect_notice_sent_at IS NULL
           AND NOT (s.status = 'cancelled' AND {deauthorized})
         ORDER BY (s.status = 'cancelled'), s.updated_at
         LIMIT $1",
        deauthorized = crate::monetization::ACCOUNT_DEAUTHORIZED_SQL,
    ))
    .bind(MAX_CHECKED_PER_RUN)
    .bind(CANCELLED_LOOKBACK_DAYS as i32)
    .fetch_all(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if rows.len() as i64 == MAX_CHECKED_PER_RUN {
        tracing::warn!(
            limit = MAX_CHECKED_PER_RUN,
            "subscription reconcile hit its row limit; the rows past it were not checked"
        );
    }

    let clients = |account: Option<&str>| crate::stripe_accounts::stripe_client_for(state, account);
    Ok((rows.len(), check_rows(&clients, &rows).await))
}

/// The price the row's tier is sold at on the row's account, as Stripe may
/// show it: the stored one, or the tier's synthetic id when that is what
/// `stripe_sub` carries (a subscription from before the tier got a real
/// price keeps its placeholder).
fn tier_price(row: &LocalSub, stripe_sub: &stripe::Subscription) -> Option<String> {
    let synthetic = crate::stripe_accounts::synthetic_price_id(row.tier_id);
    let carried = stripe_sub
        .items
        .data
        .first()
        .and_then(|i| i.price.as_ref())
        .map(|p| p.id.as_str());
    if carried == Some(synthetic.as_str()) {
        Some(synthetic)
    } else {
        row.stripe_price_id.clone()
    }
}

/// Compares each row with Stripe, on the row's own account (`client_for`
/// gives the client for an account; `None` is the platform). A row that
/// cannot be checked becomes a mismatch of its own and the run carries on
/// with the next row; a `cancelled` row Stripe no longer has (404) is clean.
async fn check_rows(
    client_for: &(dyn Fn(Option<&str>) -> Option<stripe::Client> + Sync),
    rows: &[LocalSub],
) -> Vec<Mismatch> {
    let mut mismatches = Vec::new();
    for row in rows {
        let Ok(sid) = row.stripe_subscription_id.parse::<stripe::SubscriptionId>() else {
            mismatches.push(Mismatch {
                subscription_id: row.id,
                stripe_subscription_id: row.stripe_subscription_id.clone(),
                field: "parse",
                local: row.stripe_subscription_id.clone(),
                stripe: "not a Stripe subscription id (no sub_ prefix)".into(),
            });
            continue;
        };
        let Some(client) = client_for(row.stripe_account_id.as_deref()) else {
            tracing::error!(
                subscription_id = %row.id,
                account = row.stripe_account_id.as_deref().unwrap_or(""),
                "Stripe account stored on the row is not a valid account id"
            );
            mismatches.push(Mismatch {
                subscription_id: row.id,
                stripe_subscription_id: row.stripe_subscription_id.clone(),
                field: "account",
                local: row.stripe_account_id.clone().unwrap_or_default(),
                stripe: "not a valid Stripe account id".into(),
            });
            continue;
        };
        match stripe::Subscription::retrieve(&client, &sid, &[]).await {
            Ok(stripe_sub) => {
                mismatches.extend(compare(
                    row.id,
                    &row.status,
                    row.current_period_end,
                    tier_price(row, &stripe_sub).as_deref(),
                    &stripe_sub,
                ));
            }
            // Stripe no longer has it: for a row ended here, that is the end
            // state too, as everywhere a Stripe 404 counts as ended.
            Err(e) if row.status == "cancelled" && crate::monetization::stripe_not_found(&e) => {}
            Err(e) => mismatches.push(Mismatch {
                subscription_id: row.id,
                stripe_subscription_id: row.stripe_subscription_id.clone(),
                field: "retrieve",
                local: row.status.clone(),
                stripe: e.to_string(),
            }),
        }
    }
    mismatches
}

const FIRST_PASS_DELAY: Duration = Duration::from_secs(60);

fn schedule() -> tokio::time::Interval {
    tokio::time::interval_at(
        tokio::time::Instant::now() + FIRST_PASS_DELAY,
        Duration::from_secs(24 * 3600),
    )
}

/// First pass 60 s after startup (so a roll that restarts mm-core and the fake together does not race the fake's startup), then every 24 h.
pub fn spawn(state: SharedState) {
    tokio::spawn(async move {
        let mut tick = schedule();
        loop {
            tick.tick().await;
            match run_once(&state).await {
                Ok(run) => tracing::info!(run = %run, "subscription reconcile finished"),
                Err(e) => tracing::warn!(error = %e.0, "subscription reconcile failed"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stripe_sub(status: stripe::SubscriptionStatus, period_end: i64, price: &str) -> stripe::Subscription {
        let item: stripe::SubscriptionItem = serde_json::from_value(serde_json::json!({
            "id": "si_1",
            "object": "subscription_item",
            "created": 1700000000,
            "current_period_start": 1700000000,
            "current_period_end": period_end,
            "price": { "id": price, "object": "price", "active": true, "currency": "usd", "livemode": false, "type": "recurring", "unit_amount": 500 },
            "quantity": 1,
            "subscription": "sub_1",
            "tax_rates": []
        }))
        .expect("item fixture");
        let mut sub: stripe::Subscription = serde_json::from_value(serde_json::json!({
            "id": "sub_1",
            "object": "subscription",
            "automatic_tax": { "enabled": false, "liability": null, "status": null },
            "billing_cycle_anchor": 1700000000,
            "cancel_at_period_end": false,
            "canceled_at": null,
            "created": 1700000000,
            "currency": "usd",
            "current_period_start": 1700000000,
            "current_period_end": period_end,
            "customer": "cus_1",
            "items": { "object": "list", "data": [], "has_more": false, "url": "/v1/subscription_items" },
            "livemode": false,
            "metadata": {},
            "start_date": 1700000000,
            "status": "active"
        }))
        .expect("sub fixture");
        sub.status = status;
        sub.current_period_end = period_end;
        sub.items.data = vec![item];
        sub
    }

    #[test]
    fn compare_flags_status_period_and_price() {
        let id = Uuid::new_v4();
        let end = chrono::DateTime::from_timestamp(1700000000 + 86400, 0).unwrap();
        let sub = stripe_sub(stripe::SubscriptionStatus::PastDue, 1700000000 + 90000, "price_new");
        let out = compare(id, "active", end, Some("price_old"), &sub);
        let fields: Vec<&str> = out.iter().map(|m| m.field).collect();
        assert_eq!(fields, vec!["status", "current_period_end", "price"]);
        let clean = compare(id, "past_due", chrono::DateTime::from_timestamp(1700000000 + 90000, 0).unwrap(), Some("price_new"), &sub);
        assert!(clean.is_empty(), "matching rows produce no drift: {clean:?}");
    }

    fn cancelled_check(sub: &stripe::Subscription, now: i64) -> Vec<Mismatch> {
        // Period and price deliberately differ from Stripe's: a cancelled row
        // is only ever judged on whether Stripe still bills.
        compare_at(
            chrono::DateTime::from_timestamp(now, 0).unwrap(),
            Uuid::nil(),
            "cancelled",
            chrono::DateTime::from_timestamp(1600000000, 0).unwrap(),
            Some("price_old"),
            sub,
        )
    }

    #[test]
    fn a_cancelled_row_stripe_still_bills_is_a_mismatch() {
        use stripe::SubscriptionStatus::*;
        for (status, name) in [
            (Active, "active"),
            (PastDue, "past_due"),
            (Trialing, "trialing"),
            (Unpaid, "unpaid"),
        ] {
            let sub = stripe_sub(status, 1700000000 + 90000, "price_new");
            let out = cancelled_check(&sub, 1700000000);
            assert_eq!(out.len(), 1, "{name}: {out:?}");
            assert_eq!(out[0].field, "status");
            assert_eq!(out[0].local, "cancelled");
            assert_eq!(out[0].stripe, name);
        }
    }

    #[test]
    fn a_cancelled_row_stripe_ended_is_clean() {
        use stripe::SubscriptionStatus::*;
        for status in [Canceled, IncompleteExpired] {
            let sub = stripe_sub(status, 1700000000 + 90000, "price_new");
            let out = cancelled_check(&sub, 1700000000);
            assert!(out.is_empty(), "{status:?}: {out:?}");
        }
    }

    #[test]
    fn a_cancelled_row_stripe_is_ending_is_clean() {
        let now = 1700000000 + 10_000;
        let mut sub = stripe_sub(stripe::SubscriptionStatus::Active, now - 60, "price_new");
        sub.cancel_at_period_end = true;
        // Stripe ends it at the period end, which has just passed: on schedule.
        assert!(cancelled_check(&sub, now).is_empty());
        // The same subscription with its period still ahead is still billing.
        sub.current_period_end = now + 60;
        assert_eq!(cancelled_check(&sub, now).len(), 1);
        // And one not marked to end is billing whatever its period says.
        sub.current_period_end = now - 60;
        sub.cancel_at_period_end = false;
        assert_eq!(cancelled_check(&sub, now).len(), 1);
    }

    #[test]
    fn the_tier_synthetic_price_stands_for_the_tier() {
        let tier = Uuid::new_v4();
        let row = LocalSub {
            id: Uuid::nil(),
            tier_id: tier,
            status: "active".into(),
            current_period_end: chrono::Utc::now(),
            stripe_subscription_id: "sub_1".into(),
            stripe_account_id: None,
            stripe_price_id: Some("price_real".into()),
        };
        let active = stripe::SubscriptionStatus::Active;
        let synthetic = format!("price_{}", tier.simple());
        let price = |carried: &str| tier_price(&row, &stripe_sub(active, 1700000000, carried));
        assert_eq!(price(&synthetic), Some(synthetic.clone()));
        assert_eq!(price("price_other").as_deref(), Some("price_real"));
        let another_tier = format!("price_{}", Uuid::new_v4().simple());
        assert_eq!(price(&another_tier).as_deref(), Some("price_real"));
    }

    #[tokio::test]
    async fn an_unparsable_id_is_one_mismatch_and_the_run_goes_on() {
        let dead = stripe::Client::from_url("http://127.0.0.1:9/", "sk_test_dead");
        let row = |sid: &str| LocalSub {
            id: Uuid::nil(),
            tier_id: Uuid::nil(),
            status: "active".into(),
            current_period_end: chrono::Utc::now(),
            stripe_subscription_id: sid.into(),
            stripe_account_id: None,
            stripe_price_id: None,
        };
        let out = check_rows(&|_| Some(dead.clone()), &[row("subXlegacy"), row("sub_next")]).await;
        let fields: Vec<&str> = out.iter().map(|m| m.field).collect();
        assert_eq!(fields, vec!["parse", "retrieve"]);
        assert_eq!(out[0].local, "subXlegacy");
        assert_eq!(out[0].stripe, "not a Stripe subscription id (no sub_ prefix)");
    }

    #[tokio::test(start_paused = true)]
    async fn first_pass_waits_a_minute_then_runs_daily() {
        let start = tokio::time::Instant::now();
        let mut tick = schedule();
        let first = tick.tick().await;
        assert_eq!(first - start, Duration::from_secs(60));
        let second = tick.tick().await;
        assert_eq!(second - first, Duration::from_secs(24 * 3600));
    }
}

pub async fn latest_runs(state: &SharedState, limit: i64) -> Result<Value, ApiError> {
    let pool = crate::guards::pg_pool(state)?.clone();
    let rows = sqlx::query(
        "SELECT id, started_at, finished_at, checked, mismatches, error
         FROM mm_subscription_reconcile_runs ORDER BY started_at DESC LIMIT $1",
    )
    .bind(limit.clamp(1, 100))
    .fetch_all(&pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    use sqlx::Row;
    let runs: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.try_get::<Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
                "started_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("started_at").map(|d| d.to_rfc3339()).unwrap_or_default(),
                "finished_at": r.try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("finished_at").ok().flatten().map(|d| d.to_rfc3339()),
                "checked": r.try_get::<i32, _>("checked").unwrap_or(0),
                "mismatches": r.try_get::<Value, _>("mismatches").unwrap_or(json!([])),
                "error": r.try_get::<Option<String>, _>("error").ok().flatten(),
            })
        })
        .collect();
    Ok(json!({ "runs": runs }))
}
