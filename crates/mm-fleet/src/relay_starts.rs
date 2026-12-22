//! The brake on renting relays that never come up.
//!
//! A relay that does not answer in time is destroyed and, while there is demand, the next one
//! is rented. With a broken image that would go on for as long as anybody watches. So the
//! failed starts of each provider are counted, and from the second one in a row on nothing is
//! rented from it for a while ([`pause_after`]). A relay that answers sets the count back to 0,
//! and so does an operator's passing Test connection.
//!
//! The count is not kept anywhere: it is read back from `mm_fleet_ops_audit`, where every
//! failed start is one row. That makes it survive a restart of the runner, gives the operator
//! the history, and leaves one source of truth. The pause it leads to is one more reason a
//! zone is held ([`crate::placement_db::cooldowns`]), so placement skips it and the heartbeat
//! shows it like any other.

use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use sqlx::PgPool;

/// Who writes these rows.
const ACTOR: &str = "mm-fleet-runner";
const FAILED: &str = "relay_start_failed";
const ANSWERED: &str = "relay_start_answered";
const RESET: &str = "relay_start_pause_lifted";

/// The hold reason of a pause, next to the stored `capacity` and `quota`.
pub const HOLD_REASON: &str = "failed_starts";

/// The error kind the pause has in a provider's status line: it ends by itself.
pub const STATUS_KIND: &str = "transient";

const FIRST_PAUSE_MINUTES: i64 = 30;
const LONGEST_PAUSE_MINUTES: i64 = 8 * 60;

/// How long a provider is left alone after `failures` failed starts in a row: not at all after
/// one, then 30 minutes, 1, 2, 4 and at most 8 hours, counted from the last failure.
pub fn pause_after(failures: i64) -> Option<Duration> {
    if failures < 2 {
        return None;
    }
    let doublings = u32::try_from(failures - 2).unwrap_or(u32::MAX).min(16);
    let minutes = FIRST_PAUSE_MINUTES * (1_i64 << doublings);
    Some(Duration::minutes(minutes.min(LONGEST_PAUSE_MINUTES)))
}

/// A provider whose last starts all failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedStarts {
    pub provider_id: String,
    /// Failed starts since the last relay that answered, or the last reset.
    pub failures: i64,
    pub last_failed_at: DateTime<Utc>,
}

impl FailedStarts {
    /// When renting from this provider may go on; `None` when it is not paused.
    pub fn paused_until(&self) -> Option<DateTime<Utc>> {
        pause_after(self.failures).map(|pause| self.last_failed_at + pause)
    }

    /// The pause in an operator's words, for the provider's status line.
    pub fn describe(&self, until: DateTime<Utc>) -> String {
        format!(
            "Renting relays is paused until {}: the last {} relays never answered. \
             A passing Test connection ends the pause.",
            until.format("%Y-%m-%d %H:%M UTC"),
            self.failures
        )
    }
}

/// Records that a relay never answered. `machine` is the cloud's own id for it, so asking
/// again about the same machine (its teardown could not be ordered yet) adds nothing: `false`.
pub async fn record_failed(
    pool: &PgPool,
    provider_id: &str,
    node_id: &str,
    machine: &str,
    waited: Duration,
) -> sqlx::Result<bool> {
    let n = sqlx::query(
        "INSERT INTO mm_fleet_ops_audit (actor, action, target, reason, detail)
         SELECT $1, $2, $3, 'the relay never answered', $4
          WHERE NOT EXISTS (SELECT 1 FROM mm_fleet_ops_audit
                             WHERE target = $3 AND action = $2 AND detail->>'machine' = $5)",
    )
    .bind(ACTOR)
    .bind(FAILED)
    .bind(provider_id)
    .bind(json!({"node_id": node_id, "machine": machine, "waited_secs": waited.num_seconds()}))
    .bind(machine)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n == 1)
}

/// Records that a relay of this provider answered. Writes only when there are failures to end,
/// so a healthy fleet adds no rows.
pub async fn record_answered(
    pool: &PgPool,
    provider_id: &str,
    node_id: &str,
) -> sqlx::Result<bool> {
    end_streak(
        pool,
        provider_id,
        ANSWERED,
        "a relay answered",
        Some(node_id),
    )
    .await
}

/// Ends the pause because an operator's Test connection passed.
pub async fn lift(pool: &PgPool, provider_id: &str) -> sqlx::Result<bool> {
    end_streak(pool, provider_id, RESET, "Test connection passed", None).await
}

async fn end_streak(
    pool: &PgPool,
    provider_id: &str,
    action: &str,
    reason: &str,
    node_id: Option<&str>,
) -> sqlx::Result<bool> {
    let n = sqlx::query(&format!(
        "INSERT INTO mm_fleet_ops_audit (actor, action, target, reason, detail)
         SELECT $1, $2, $3, $4, $5
          WHERE EXISTS (SELECT 1 FROM mm_fleet_ops_audit a WHERE a.target = $3 AND {OPEN_FAILURE})"
    ))
    .bind(ACTOR)
    .bind(action)
    .bind(provider_id)
    .bind(reason)
    .bind(json!({"node_id": node_id}))
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n == 1)
}

/// An audit row `a` that is a failed start with nothing after it that ended the streak.
const OPEN_FAILURE: &str = "a.action = 'relay_start_failed'
     AND a.id > COALESCE((SELECT max(e.id) FROM mm_fleet_ops_audit e
                           WHERE e.target = a.target
                             AND e.action IN ('relay_start_answered', 'relay_start_pause_lifted')), 0)";

/// Every live provider with failed starts and no answer since.
pub async fn failed_starts(pool: &PgPool) -> sqlx::Result<Vec<FailedStarts>> {
    let rows: Vec<(String, i64, DateTime<Utc>)> = sqlx::query_as(&format!(
        "SELECT p.id, count(*), max(a.at)
           FROM mm_fleet_providers p
           JOIN mm_fleet_ops_audit a ON a.target = p.id
          WHERE p.deleted_at IS NULL AND {OPEN_FAILURE}
          GROUP BY p.id
          ORDER BY p.id"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(provider_id, failures, last_failed_at)| FailedStarts {
            provider_id,
            failures,
            last_failed_at,
        })
        .collect())
}

/// The pause of one provider, if it is paused now.
pub async fn pause_of(
    pool: &PgPool,
    provider_id: &str,
) -> sqlx::Result<Option<(FailedStarts, DateTime<Utc>)>> {
    let now = Utc::now();
    Ok(failed_starts(pool)
        .await?
        .into_iter()
        .find(|f| f.provider_id == provider_id)
        .and_then(|f| f.paused_until().map(|until| (f, until)))
        .filter(|(_, until)| *until > now))
}

/// Writes the pause into the provider's status line, which the provider page shows. The verdict
/// itself stays: the token and the account are fine. Changes an existing row only; the next
/// check writes the line again for as long as the pause lasts.
pub async fn show_pause(pool: &PgPool, provider_id: &str) -> sqlx::Result<()> {
    let Some((failed, until)) = pause_of(pool, provider_id).await? else {
        return Ok(());
    };
    let text = failed.describe(until);
    tracing::error!(provider = %provider_id, failures = failed.failures, %until, "{text}");
    sqlx::query(
        "UPDATE mm_fleet_provider_status
            SET last_error = $2, last_error_kind = $3, last_error_at = $4
          WHERE provider_id = $1",
    )
    .bind(provider_id)
    .bind(text)
    .bind(STATUS_KIND)
    .bind(failed.last_failed_at)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pause_starts_at_the_second_failure_and_doubles_up_to_eight_hours() {
        let minutes: Vec<Option<i64>> = [0, 1, 2, 3, 4, 5, 6, 7, 100, i64::MAX]
            .into_iter()
            .map(|n| pause_after(n).map(|d| d.num_minutes()))
            .collect();
        assert_eq!(
            minutes,
            [
                None,
                None,
                Some(30),
                Some(60),
                Some(120),
                Some(240),
                Some(480),
                Some(480),
                Some(480),
                Some(480)
            ]
        );
    }

    /// `OPEN_FAILURE` spells the action names out; they must stay the ones that are written.
    #[test]
    fn the_query_names_the_actions_that_are_written() {
        for action in [FAILED, ANSWERED, RESET] {
            assert!(OPEN_FAILURE.contains(&format!("'{action}'")), "{action}");
        }
    }
}
