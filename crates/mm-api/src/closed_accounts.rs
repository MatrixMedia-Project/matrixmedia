//! What happens here after somebody closed their Matrix account.
//!
//! An account is closed in the homeserver (Synapse: `deactivated`): in one of our apps, in
//! another Matrix app, or by an administrator. Nobody tells this server. So it asks about
//! everybody who has something here ([`candidates`]), every [`EVERY`], and cleans up after
//! those who are gone.
//!
//! Closed is only what Synapse clearly says ([`Account`]). Nothing is done at all unless the
//! owner of the admin token, who certainly exists, is seen as open; and nothing for new ones
//! while there are more of them than `closed_accounts.max_new_per_run`.
//!
//! At first sight, because it cannot wait: what they pay for is stopped, and what others pay
//! them (no further month; the paid one stays paid, nothing is held or given back); their
//! running broadcast ends; stream keys and links stop working; their recordings are hidden.
//! When the account opens again the recordings are shown again and they can be paid again.
//! Keys and links have to be made anew, and payments have to be started again by those who pay.
//!
//! [`WAIT`] later, asked once more right before, comes what cannot be undone: their
//! subscribers are told, and their personal data here is removed. After
//! `closed_accounts.keep_recordings_days` their recordings are deleted. Payment records stay.
//!
//! Every step can be repeated: what fails is tried again in the next check.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::StreamExt;
use sqlx::PgPool;

use crate::monetization::Stopped;
use crate::recording_files::{Deletion, delete_recording};
use crate::state::SharedState;
use mm_core::config::ClosedAccountsMode;
use mm_core::error::MMError;
use mm_core::http::SendTimed as _;
use mm_db::models::Recording;

const EVERY: Duration = Duration::from_secs(15 * 60);
/// The first check waits until the services around are up after a restart of all of them.
const FIRST_AFTER: Duration = Duration::from_secs(120);
/// How long after the first sight of a closed account comes what cannot be undone.
const WAIT: chrono::Duration = chrono::Duration::hours(24);
/// So long for the bot to send one message. After so many in a row that did not get through it
/// is the bot, not the subscriber: the others wait for the next check.
const TELL_WITHIN: Duration = Duration::from_secs(15);
const STOP_TELLING_AFTER: u32 = 3;
/// The recordings of one account that one check deletes.
const DELETE_AT_ONCE: i64 = 100;
/// How the suspension mark of a closed account is signed. The catalogue's reconcile sets the
/// same one (`catalogue::reconcile`). Only a mark signed like this is taken back.
const MARKED_BY: &str = "system";
const MARKED_BECAUSE: &str = "deactivated in Synapse";
/// So many questions to Synapse at once, and so long for one answer.
const ASK_AT_ONCE: usize = 8;
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// After so many questions in a row without an answer the rest is left for the next check.
const GIVE_UP_AFTER: u32 = 10;

/// SQL: everybody who has something here that ends with their account.
fn candidates() -> String {
    // Big tables, but each has an index that starts with the person.
    let [feed, seen, watched] =
        ["mm_feed_items", "mm_feed_impressions", "mm_user_interactions"].map(each_user_of);
    format!(
        "SELECT subscriber_user_id AS who FROM mm_subscriptions WHERE status IN ('active', 'past_due', 'incomplete')
         UNION SELECT creator_user_id FROM mm_subscriptions WHERE status IN ('active', 'past_due', 'incomplete')
         UNION SELECT host_user_id FROM mm_streams WHERE status = 'active'
         UNION SELECT host_user_id FROM mm_recordings WHERE status <> 'deleted'
         UNION SELECT user_id FROM mm_creator_profiles
         UNION SELECT user_id FROM mm_creator_follows
         UNION SELECT follower_user_id FROM mm_follow_rooms
         UNION SELECT user_id FROM mm_user_discovery_prefs
         UNION SELECT user_id FROM mm_badge_prefs
         UNION SELECT user_id FROM mm_web_pages
         UNION SELECT user_id FROM mm_creator_pages
         UNION SELECT creator_user_id FROM mm_tier_requests
         UNION SELECT subscriber_user_id FROM mm_tier_requests
         UNION SELECT user_id FROM mm_account_rooms
         UNION SELECT creator_user_id FROM mm_creator_defaults
         UNION SELECT creator_user_id FROM mm_creator_notify_prefs
         UNION SELECT creator_user_id FROM mm_creator_blocks
         UNION SELECT creator_user_id FROM mm_creator_keys
         UNION SELECT creator_user_id FROM mm_ingest_keys
         UNION SELECT creator_user_id FROM mm_ingest_recording
         UNION SELECT creator_user_id FROM mm_overlay_tokens
         UNION SELECT created_by FROM mm_share_grants WHERE revoked_at IS NULL AND expires_at > now()
         UNION {feed} UNION {seen} UNION {watched}
         UNION SELECT user_id FROM mm_closed_accounts WHERE reopened_at IS NULL"
    )
}

/// SQL: every `user_id` in `table` once, from one entry of its index to that of the next
/// person. `SELECT DISTINCT` reads every row for that.
fn each_user_of(table: &str) -> String {
    format!(
        "(WITH RECURSIVE each AS (
              (SELECT user_id FROM {table} ORDER BY user_id LIMIT 1)
              UNION ALL
              SELECT (SELECT t.user_id FROM {table} t WHERE t.user_id > each.user_id ORDER BY t.user_id LIMIT 1)
                FROM each WHERE each.user_id IS NOT NULL
          ) SELECT user_id FROM each WHERE user_id IS NOT NULL)"
    )
}

/// What Synapse says about an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Account {
    Open,
    Closed,
    /// It does not know the account, or does not say. That changes nothing here.
    Unknown,
}

/// Whom a check looks at. Of these only the accounts of the own homeserver, and only those
/// who have something here.
#[derive(Debug, Clone, Copy)]
pub enum Whom<'a> {
    Everybody,
    Only(&'a [String]),
}

/// When to check.
pub fn schedule() -> tokio::time::Interval {
    let mut due = tokio::time::interval_at(tokio::time::Instant::now() + FIRST_AFTER, EVERY);
    due.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    due
}

/// The check of the background job.
pub async fn run(state: &SharedState) {
    if check(state, Whom::Everybody).await.complete {
        mm_core::metrics_global::CLOSED_ACCOUNTS_CHECKED_AT.set(chrono::Utc::now().timestamp());
    }
}

/// Is the account of `who` known here as closed?
pub(crate) async fn is_closed(pool: &PgPool, who: &str) -> Result<bool, MMError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mm_closed_accounts WHERE user_id = $1 AND reopened_at IS NULL)",
    )
    .bind(who)
    .fetch_one(pool)
    .await
    .map_err(db)
}

fn db(e: sqlx::Error) -> MMError {
    MMError::Database(e.to_string())
}

/// What a check found and did. In the mode `report`: what `on` would do.
#[derive(Debug, Default)]
pub struct Report {
    /// Everybody was looked at, and everything found was acted on.
    pub complete: bool,
    /// Closed since the last check.
    pub closed: Vec<String>,
    /// Newly closed as well, but too many at once: nothing was done.
    pub held: Vec<String>,
    /// Known as closed until now, and open again.
    pub reopened: Vec<String>,
    /// Only in the mode `report`: what the newly closed ones have here.
    pub would_touch: Vec<Touched>,
}

/// Synapse's admin interface.
struct Synapse<'a> {
    url: &'a str,
    token: &'a str,
}

impl Synapse<'_> {
    async fn get(&self, path: &str) -> Result<(reqwest::StatusCode, serde_json::Value), String> {
        let answer = mm_core::http::shared()
            .get(format!("{}{path}", self.url.trim_end_matches('/')))
            .bearer_auth(self.token)
            .timeout(ANSWER_WITHIN)
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| e.to_string())?;
        let status = answer.status();
        // The answer also holds contact details: it is never logged.
        Ok((status, answer.json().await.unwrap_or_default()))
    }

    /// `Err`: there was no answer, or none to be used (a refused token, a homeserver in trouble).
    async fn account(&self, user_id: &str) -> Result<Account, String> {
        let path = format!("/_synapse/admin/v2/users/{}", urlencoding::encode(user_id));
        let (status, body) = self.get(&path).await?;
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(Account::Unknown);
        }
        if status != reqwest::StatusCode::OK {
            return Err(format!("the homeserver answered {status}"));
        }
        // Older Synapse releases say 0 and 1.
        let closed = &body["deactivated"];
        Ok(match closed.as_bool().or_else(|| closed.as_i64().map(|n| n != 0)) {
            Some(true) => Account::Closed,
            Some(false) => Account::Open,
            None => Account::Unknown,
        })
    }

    /// Do the answers mean anything? Behind a proxy that hides the admin interface, or with
    /// another homeserver, every account looks unknown. The owner of the token is there.
    async fn can_be_believed(&self) -> Result<(), String> {
        let (status, body) = self.get("/_matrix/client/v3/account/whoami").await?;
        let Some(owner) = body["user_id"].as_str().filter(|_| status.is_success()) else {
            return Err(format!("the admin token was not accepted ({status})"));
        };
        match self.account(owner).await? {
            Account::Open => Ok(()),
            other => Err(format!("the owner of the admin token is {other:?} to the admin interface")),
        }
    }
}

/// Look at `whom` once, and clean up after those whose account is closed.
pub async fn check(state: &SharedState, whom: Whom<'_>) -> Report {
    static TOLD: AtomicBool = AtomicBool::new(false);
    let mut report = Report::default();
    let config = state.config();
    let mode = config.closed_accounts.mode;
    if mode == ClosedAccountsMode::Off {
        // Nothing to notice: the operator wants it like this.
        report.complete = true;
        return report;
    }
    let synapse = Synapse {
        url: &config.matrix.homeserver_url,
        token: &config.matrix.synapse_admin_token,
    };
    if synapse.token.is_empty() {
        if !TOLD.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "MM_SYNAPSE_ADMIN_TOKEN is not set: closed Matrix accounts are not noticed, and their subscriptions go on"
            );
        }
        return report;
    }
    if let Err(why) = synapse.can_be_believed().await {
        tracing::warn!(why, "closed accounts: not checked, the homeserver's answers cannot be relied on");
        return report;
    }
    let pool = &state.db_pool;
    let (candidates, known) =
        match who_to_ask(pool, &config.matrix.server_name, whom).await {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!(error = %e, "closed accounts: not checked, could not read whom to ask about");
                return report;
            }
        };
    let (answers, all) = ask_about(&synapse, candidates).await;

    let mut new = Vec::new();
    for (who, account) in &answers {
        match (account, known.contains(who)) {
            (Account::Closed, false) => new.push(who.clone()),
            (Account::Open, true) => report.reopened.push(who.clone()),
            _ => {}
        }
    }
    let limit = config.closed_accounts.max_new_per_run;
    if new.len() as u64 > limit {
        tracing::error!(
            accounts = ?new, limit,
            "closed accounts: more newly closed ones than one check may touch. None of them was touched; raise closed_accounts.max_new_per_run to confirm them"
        );
        // A report touches nobody, and the operator decides by it: it is about all of them.
        if mode == ClosedAccountsMode::Report {
            report.closed = new;
        } else {
            report.held = new;
        }
    } else {
        report.closed = new;
    }
    report.complete = all && report.held.is_empty();
    if mode == ClosedAccountsMode::Report {
        for who in &report.closed {
            match what_there_is(pool, who).await {
                Ok(touched) => {
                    tracing::info!(would_touch = ?touched, "closed accounts: only a report, nothing was changed");
                    report.would_touch.push(touched);
                }
                Err(e) => tracing::warn!(user_id = who, error = %e, "closed accounts: could not read what a closed account has here"),
            }
        }
        if !report.reopened.is_empty() {
            tracing::info!(reopened = ?report.reopened, "closed accounts: only a report, nothing was undone");
        }
        return report;
    }

    for who in &report.reopened {
        if let Err(e) = undo(state, who).await {
            tracing::warn!(user_id = who, error = %e, "closed accounts: could not undo for an account that is open again");
            report.complete = false;
        }
    }
    for who in &report.closed {
        if let Err(e) = remember(pool, who).await {
            tracing::warn!(user_id = who, error = %e, "closed accounts: could not remember a closed account");
            report.complete = false;
        }
    }
    let closed: Vec<&String> = answers
        .iter()
        .filter(|(who, account)| **account == Account::Closed && !report.held.contains(who))
        .map(|(who, _)| who)
        .collect();
    // First stop everybody's payments. What follows can take long, and must not keep others
    // paying.
    for who in &closed {
        report.complete &= stop(state, who).await;
    }
    for who in &closed {
        report.complete &= finish(state, &synapse, who, &config.closed_accounts).await;
    }
    if let Err(e) = take_names_off_views(pool, &closed).await {
        tracing::warn!(error = %e, "closed accounts: could not take the names off what they watched; trying again");
        report.complete = false;
    }
    report
}

/// Run one step for `who`. What it could not do is logged and tried again in the next check.
async fn step<T>(
    who: &str,
    what: &str,
    work: impl Future<Output = Result<T, MMError>>,
) -> Option<T> {
    match work.await {
        Ok(done) => Some(done),
        Err(e) => {
            tracing::warn!(user_id = who, step = what, error = %e, "closed accounts: a step failed; it is tried again in the next check");
            None
        }
    }
}

/// What cannot wait. True when nothing is left to be tried again.
async fn stop(state: &SharedState, who: &str) -> bool {
    let pool = &state.db_pool;
    // All of them, whatever happens to one: a broadcast that does not end must not keep
    // somebody paying.
    let done = [
        step(who, "mark", mark(state, who)).await.is_some(),
        step(who, "payments", stop_payments(state, who)).await.is_some_and(|all| all),
        step(who, "keys", revoke_keys(pool, who)).await.is_some(),
        step(who, "broadcast", end_broadcasts(state, who)).await.is_some(),
        step(who, "hide recordings", hide_recordings(pool, who)).await.is_some(),
    ];
    done.iter().all(|done| *done)
}

/// What cannot be undone, when its time has come. True when nothing is left to be tried again.
async fn finish(
    state: &SharedState,
    synapse: &Synapse<'_>,
    who: &str,
    config: &mm_core::config::ClosedAccountsConfig,
) -> bool {
    let pool = &state.db_pool;
    let Some(due) = step(who, "what is due", what_is_due(pool, who, config.keep_recordings_days)).await
    else {
        return false;
    };
    // Before their data: the message names them.
    let mut done = true;
    if due.tell {
        match still_closed(synapse, who).await {
            Some(true) => {
                let told = step(who, "tell subscribers", tell_subscribers(state, who)).await;
                done &= told.is_some_and(|all| all);
            }
            Some(false) => return true,
            None => return false,
        }
    }
    if !due.data && !due.recordings {
        return done;
    }
    // Asked again: telling many subscribers takes its time.
    match still_closed(synapse, who).await {
        Some(true) => {}
        Some(false) => return true,
        None => return false,
    }
    if due.data {
        done &= step(who, "personal data", remove_data(pool, who)).await.is_some();
    }
    if due.recordings {
        done &= step(who, "delete recordings", delete_recordings(state, who)).await.is_some_and(|all| all);
    }
    done
}

/// Asked right before a step that cannot be undone. `Some(false)`: open again, or unknown; the
/// next check sees the same and acts on it. `None`: there was no answer.
async fn still_closed(synapse: &Synapse<'_>, who: &str) -> Option<bool> {
    match synapse.account(who).await {
        Ok(account) => Some(account == Account::Closed),
        Err(e) => {
            tracing::warn!(user_id = who, error = e, "closed accounts: no second answer about an account, so nothing was removed");
            None
        }
    }
}

// ---- at first sight -----------------------------------------------------------------------

/// Mark them like a suspended account, so that everything that keeps those out keeps them out.
/// The mark of a moderator stays as it is.
async fn mark(state: &SharedState, who: &str) -> Result<(), MMError> {
    let marked = sqlx::query(
        "INSERT INTO mm_user_moderation (user_id, suspended, suspended_at, suspended_by, reason)
         VALUES ($1, true, now(), $2, $3)
         ON CONFLICT (user_id) DO UPDATE
            SET suspended = true, suspended_at = now(), suspended_by = $2, reason = $3
          WHERE NOT mm_user_moderation.suspended",
    )
    .bind(who)
    .bind(MARKED_BY)
    .bind(MARKED_BECAUSE)
    .execute(&state.db_pool)
    .await
    .map_err(db)?;
    if marked.rows_affected() > 0 {
        // Out of search as well.
        crate::catalogue::on_moderation(state, "suspend_user", who).await;
    }
    Ok(())
}

/// Stop what they pay for and what is paid to them, as a subscriber's own cancellation does.
/// Whoever paid them is remembered first, to be told. False when one of them is still running.
async fn stop_payments(state: &SharedState, who: &str) -> Result<bool, MMError> {
    // Nobody is told about a period that was over anyway: such a row only missed its end.
    let running: Vec<(uuid::Uuid, bool)> = sqlx::query_as(
        "SELECT id, creator_user_id = $1 AND (status = 'past_due'
                        OR (status = 'active' AND current_period_end > now()))
           FROM mm_subscriptions
          WHERE (subscriber_user_id = $1 OR creator_user_id = $1)
            AND (status IN ('past_due', 'incomplete')
                 OR (status = 'active' AND NOT cancel_at_period_end))
          ORDER BY created_at",
    )
    .bind(who)
    .fetch_all(&state.db_pool)
    .await
    .map_err(db)?;
    let mut all = true;
    for (id, tell) in running {
        if tell {
            sqlx::query(
                "INSERT INTO mm_closed_account_subscriptions (subscription_id, user_id)
                 VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(id)
            .bind(who)
            .execute(&state.db_pool)
            .await
            .map_err(db)?;
        }
        match crate::monetization::stop_for_closed_account(state, id).await {
            Ok(Stopped::ForGood) => tracing::info!(user_id = who, subscription_id = %id, "closed accounts: a subscription renews no more"),
            Ok(Stopped::OnlyHere) => {
                tracing::error!(user_id = who, subscription_id = %id, "closed accounts: a subscription ended here only. Its creator's Stripe account is disconnected; if it still runs there, its subscriber has to cancel it with Stripe");
                // They are not told that it is over, because it may not be.
                sqlx::query("DELETE FROM mm_closed_account_subscriptions WHERE subscription_id = $1")
                    .bind(id)
                    .execute(&state.db_pool)
                    .await
                    .map_err(db)?;
            }
            Err(e) => {
                tracing::error!(user_id = who, subscription_id = %id, error = %e, "closed accounts: a subscription could not be stopped and may still be charged; trying again");
                all = false;
            }
        }
    }
    Ok(all)
}

/// Their keys and links work without signing in.
async fn revoke_keys(pool: &PgPool, who: &str) -> Result<(), MMError> {
    for revoke in [
        "UPDATE mm_ingest_keys SET revoked_at = now() WHERE creator_user_id = $1 AND revoked_at IS NULL",
        "UPDATE mm_creator_keys SET revoked_at = now() WHERE creator_user_id = $1 AND revoked_at IS NULL",
        "UPDATE mm_overlay_tokens SET revoked_at = now() WHERE creator_user_id = $1 AND revoked_at IS NULL",
        "UPDATE mm_share_grants SET revoked_at = now() WHERE created_by = $1 AND revoked_at IS NULL",
    ] {
        sqlx::query(revoke).bind(who).execute(pool).await.map_err(db)?;
    }
    Ok(())
}

/// End their running broadcasts as a moderator does: the recording is kept, but not shown.
async fn end_broadcasts(state: &SharedState, who: &str) -> Result<(), MMError> {
    let live: Vec<String> =
        sqlx::query_scalar("SELECT id FROM mm_streams WHERE host_user_id = $1 AND status = 'active'")
            .bind(who)
            .fetch_all(&state.db_pool)
            .await
            .map_err(db)?;
    for stream in live {
        // The end answers with all it hides, also with what a moderator had hidden before.
        let before: Vec<String> =
            sqlx::query_scalar("SELECT id FROM mm_recordings WHERE stream_id = $1 AND hidden")
                .bind(&stream)
                .fetch_all(&state.db_pool)
                .await
                .map_err(db)?;
        let hidden = crate::moderation::actuate_force_stop_stream(state, &stream).await.map_err(|e| e.0)?;
        let ours: Vec<String> = hidden.into_iter().filter(|id| !before.contains(id)).collect();
        sqlx::query(
            "INSERT INTO mm_closed_account_recordings (recording_id, user_id)
             SELECT unnest($1::text[]), $2 ON CONFLICT DO NOTHING",
        )
        .bind(&ours)
        .bind(who)
        .execute(&state.db_pool)
        .await
        .map_err(db)?;
    }
    Ok(())
}

async fn hide_recordings(pool: &PgPool, who: &str) -> Result<(), MMError> {
    sqlx::query(
        "WITH hidden AS (
             UPDATE mm_recordings SET hidden = true, hidden_at = now()
              WHERE host_user_id = $1 AND NOT hidden AND status <> 'deleted'
             RETURNING id
         )
         INSERT INTO mm_closed_account_recordings (recording_id, user_id)
         SELECT id, $1 FROM hidden ON CONFLICT DO NOTHING",
    )
    .bind(who)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(db)
}

// ---- what cannot be undone ----------------------------------------------------------------

#[derive(sqlx::FromRow)]
struct Due {
    tell: bool,
    data: bool,
    recordings: bool,
}

/// SQL: the subscriptions `i`, `s` of the closed account `c` whose subscriber still has to be
/// told. Not yet for one that could not be stopped, not at all for a subscriber whose own account
/// is closed, and no more after two weeks: who could not be told by then cannot be told.
const TO_TELL: &str = "mm_closed_account_subscriptions i
    JOIN mm_subscriptions s ON s.id = i.subscription_id
    JOIN mm_closed_accounts c ON c.user_id = i.user_id
    WHERE i.user_id = $1 AND i.told_at IS NULL
      AND c.first_seen_at > now() - interval '14 days'
      AND (s.cancel_at_period_end OR s.status = 'cancelled')
      AND NOT EXISTS (SELECT 1 FROM mm_closed_accounts gone
                       WHERE gone.user_id = s.subscriber_user_id AND gone.reopened_at IS NULL)";

async fn what_is_due(pool: &PgPool, who: &str, keep_recordings_days: u64) -> Result<Due, MMError> {
    sqlx::query_as(&format!(
        "SELECT c.first_seen_at <= $2 AND EXISTS (SELECT 1 FROM {TO_TELL}) AS tell,
                c.first_seen_at <= $2 AND c.data_removed_at IS NULL AS data,
                COALESCE(c.first_seen_at <= $3, false)
                    AND EXISTS (SELECT 1 FROM mm_recordings
                                 WHERE host_user_id = $1 AND status <> 'deleted') AS recordings
           FROM mm_closed_accounts c WHERE c.user_id = $1 AND c.reopened_at IS NULL"
    ))
    .bind(who)
    .bind(chrono::Utc::now() - WAIT)
    .bind(recordings_go_if_seen_before(keep_recordings_days))
    .fetch_optional(pool)
    .await
    .map(|due| due.unwrap_or(Due { tell: false, data: false, recordings: false }))
    .map_err(db)
}

/// `None`: they are never deleted. Never sooner than [`WAIT`].
fn recordings_go_if_seen_before(keep_days: u64) -> Option<chrono::DateTime<chrono::Utc>> {
    let days = i64::try_from(keep_days).ok().filter(|days| *days > 0)?;
    chrono::Utc::now().checked_sub_signed(chrono::Duration::try_days(days)?)
}

/// Tell each of their subscribers once. False when somebody could not be told.
async fn tell_subscribers(state: &SharedState, who: &str) -> Result<bool, MMError> {
    let Some(bot) = &state.subscriber_notifier else {
        tracing::warn!(user_id = who, "closed accounts: there is no bot to tell the subscribers");
        return Ok(false);
    };
    let name: Option<String> =
        sqlx::query_scalar("SELECT display_name FROM mm_creator_profiles WHERE user_id = $1")
            .bind(who)
            .fetch_optional(&state.db_pool)
            .await
            .map_err(db)?;
    type Subscriber = (String, Option<chrono::DateTime<chrono::Utc>>, Vec<uuid::Uuid>, bool);
    let subscribers: Vec<Subscriber> = sqlx::query_as(&format!(
        "SELECT s.subscriber_user_id,
                max(s.current_period_end) FILTER (WHERE s.status = 'active' AND s.current_period_end > now()),
                array_agg(i.subscription_id),
                bool_or(NOT s.is_free)
           FROM {TO_TELL} GROUP BY s.subscriber_user_id ORDER BY s.subscriber_user_id"
    ))
    .bind(who)
    .fetch_all(&state.db_pool)
    .await
    .map_err(db)?;
    let mut all = true;
    let mut failed_in_a_row = 0;
    for (subscriber, ends, subscriptions, has_paid) in subscribers {
        let text = crate::account_notices::closed_account_notice(name.as_deref(), who, ends, has_paid);
        let sent = tokio::time::timeout(TELL_WITHIN, bot.sender.send(&subscriber, &text))
            .await
            .unwrap_or_else(|_| Err("no answer in time".into()));
        if let Err(e) = sent {
            tracing::warn!(user_id = who, subscriber, error = e, "closed accounts: a subscriber could not be told; trying again");
            all = false;
            failed_in_a_row += 1;
            if failed_in_a_row >= STOP_TELLING_AFTER {
                break;
            }
            continue;
        }
        failed_in_a_row = 0;
        sqlx::query(
            "UPDATE mm_closed_account_subscriptions SET told_at = now() WHERE subscription_id = ANY($1)",
        )
        .bind(&subscriptions)
        .execute(&state.db_pool)
        .await
        .map_err(db)?;
    }
    Ok(all)
}

/// Remove what is stored about the person; their name on what they watched goes in
/// [`take_names_off_views`]. Ads that were counted stay counted, without a name. What stays:
/// records of payments, the profile's Stripe account (its events still come), other people's
/// blocks of them, the mark that keeps the account out, and the terms they accepted when they
/// signed up.
async fn remove_data(pool: &PgPool, who: &str) -> Result<(), MMError> {
    let mut tx = pool.begin().await.map_err(db)?;
    for remove in [
        "DELETE FROM mm_creator_follows WHERE user_id = $1",
        "DELETE FROM mm_follow_rooms WHERE follower_user_id = $1",
        "DELETE FROM mm_feed_items WHERE user_id = $1",
        "DELETE FROM mm_feed_impressions WHERE user_id = $1",
        "DELETE FROM mm_user_interactions WHERE user_id = $1",
        "DELETE FROM mm_user_discovery_prefs WHERE user_id = $1",
        "DELETE FROM mm_badge_prefs WHERE user_id = $1",
        "DELETE FROM mm_web_pages WHERE user_id = $1",
        "DELETE FROM mm_creator_pages WHERE user_id = $1",
        "DELETE FROM mm_tier_requests WHERE creator_user_id = $1 OR subscriber_user_id = $1",
        "DELETE FROM mm_account_rooms WHERE user_id = $1",
        "DELETE FROM mm_creator_defaults WHERE creator_user_id = $1",
        "DELETE FROM mm_creator_notify_prefs WHERE creator_user_id = $1",
        "DELETE FROM mm_creator_blocks WHERE creator_user_id = $1",
        "DELETE FROM mm_ingest_recording WHERE creator_user_id = $1",
        "DELETE FROM mm_ingest_keys WHERE creator_user_id = $1",
        "DELETE FROM mm_creator_keys WHERE creator_user_id = $1",
        "DELETE FROM mm_overlay_tokens WHERE creator_user_id = $1",
        "DELETE FROM mm_overlay_events WHERE creator_user_id = $1",
        "UPDATE mm_ad_impressions SET viewer_user_id = 'closed-' || id WHERE viewer_user_id = $1",
        "UPDATE mm_room_stream_hosts
            SET allowed_user_ids = array_remove(allowed_user_ids, $1), updated_at = now()
          WHERE $1 = ANY(allowed_user_ids)",
        "UPDATE mm_creator_profiles
            SET display_name = user_id, lightning_address = NULL, updated_at = now()
          WHERE user_id = $1",
        "UPDATE mm_closed_accounts SET data_removed_at = now() WHERE user_id = $1",
    ] {
        sqlx::query(remove).bind(who).execute(&mut *tx).await.map_err(db)?;
    }
    tx.commit().await.map_err(db)?;
    tracing::info!(user_id = who, "closed accounts: personal data removed");
    Ok(())
}

/// Take the names of those in `closed` whose data was removed off the broadcasts they watched.
/// The views still count. A broadcast has to be over: while it runs, the name says who still has
/// to be cut off. So this comes again in every check, and for all of them at once, because no
/// index of the table starts with the person.
async fn take_names_off_views(pool: &PgPool, closed: &[&String]) -> Result<(), MMError> {
    sqlx::query(
        "UPDATE mm_participants p SET user_id = 'closed-' || p.id
           FROM mm_closed_accounts c, mm_streams s
          WHERE p.user_id = ANY($1) AND c.user_id = p.user_id
            AND c.data_removed_at IS NOT NULL AND c.reopened_at IS NULL
            AND s.id = p.stream_id AND s.status <> 'active'",
    )
    .bind(closed)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(db)
}

/// False when some are left for the next check.
async fn delete_recordings(state: &SharedState, who: &str) -> Result<bool, MMError> {
    // Not through `Database::get_recording`: it does not see hidden ones, and these are.
    let rows = sqlx::query(
        "SELECT * FROM mm_recordings WHERE host_user_id = $1 AND status <> 'deleted'
          ORDER BY created_at LIMIT $2",
    )
    .bind(who)
    .bind(DELETE_AT_ONCE)
    .fetch_all(&state.db_pool)
    .await
    .map_err(db)?;
    let mut all = (rows.len() as i64) < DELETE_AT_ONCE;
    for row in &rows {
        let recording = Recording::from_pg_row(row).map_err(db)?;
        match delete_recording(state, &recording, Deletion::Finished).await {
            Ok(()) => tracing::info!(user_id = who, recording_id = recording.id, "closed accounts: recording deleted"),
            Err(e) => {
                tracing::warn!(user_id = who, recording_id = recording.id, error = %e, "closed accounts: a recording could not be deleted; trying again");
                all = false;
            }
        }
    }
    Ok(all)
}

// ---- open again ---------------------------------------------------------------------------

/// Take back what can be taken back. New keys and links they make themselves, and their own
/// payments start again only when they subscribe again. Those of their subscribers were stopped at
/// Stripe too: they are listed in the log.
async fn undo(state: &SharedState, who: &str) -> Result<(), MMError> {
    let mut tx = state.db_pool.begin().await.map_err(db)?;
    let stopped: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT s.id FROM mm_closed_account_subscriptions i
           JOIN mm_subscriptions s ON s.id = i.subscription_id
          WHERE i.user_id = $1 AND s.status = 'active' AND s.cancel_at_period_end",
    )
    .bind(who)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    let unmarked = sqlx::query(
        "UPDATE mm_user_moderation SET suspended = false, suspended_at = NULL
          WHERE user_id = $1 AND suspended AND suspended_by = $2 AND reason = $3",
    )
    .bind(who)
    .bind(MARKED_BY)
    .bind(MARKED_BECAUSE)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    // Not one that a moderator hid as well in the meantime.
    sqlx::query(
        "UPDATE mm_recordings r SET hidden = false, hidden_at = NULL
           FROM mm_closed_account_recordings i
          WHERE i.user_id = $1 AND i.recording_id = r.id AND r.hidden
            AND NOT EXISTS (SELECT 1 FROM mm_moderation_actions a
                             WHERE a.target_type = 'recording' AND a.target_id = r.id
                               AND a.action_type = 'hide_recording' AND a.created_at >= i.hidden_at)",
    )
    .bind(who)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    for forget in [
        "DELETE FROM mm_closed_account_recordings WHERE user_id = $1",
        "DELETE FROM mm_closed_account_subscriptions WHERE user_id = $1",
        "UPDATE mm_closed_accounts SET reopened_at = now() WHERE user_id = $1",
    ] {
        sqlx::query(forget).bind(who).execute(&mut *tx).await.map_err(db)?;
    }
    tx.commit().await.map_err(db)?;
    tracing::warn!(
        user_id = who, subscriptions = ?stopped,
        "closed accounts: an account is open again. These subscriptions to it still end with the paid period, unless their subscribers resume them"
    );
    if unmarked.rows_affected() > 0 {
        crate::catalogue::on_moderation(state, "unsuspend_user", who).await;
    }
    Ok(())
}

/// What a closed account has here.
#[derive(Debug, sqlx::FromRow)]
pub struct Touched {
    pub user_id: String,
    /// Subscriptions of theirs that have not ended, and those to them.
    pub pays_for: i64,
    pub is_paid_by: i64,
    pub recordings: i64,
    pub running_broadcasts: i64,
}

async fn what_there_is(pool: &PgPool, who: &str) -> sqlx::Result<Touched> {
    sqlx::query_as(
        "SELECT $1 AS user_id,
                (SELECT count(*) FROM mm_subscriptions WHERE subscriber_user_id = $1
                    AND status IN ('active', 'past_due', 'incomplete')) AS pays_for,
                (SELECT count(*) FROM mm_subscriptions WHERE creator_user_id = $1
                    AND status IN ('active', 'past_due', 'incomplete')) AS is_paid_by,
                (SELECT count(*) FROM mm_recordings WHERE host_user_id = $1
                    AND status <> 'deleted') AS recordings,
                (SELECT count(*) FROM mm_streams WHERE host_user_id = $1
                    AND status = 'active') AS running_broadcasts",
    )
    .bind(who)
    .fetch_one(pool)
    .await
}

// ---- who is closed ------------------------------------------------------------------------

/// Whom to ask about, and who of them is known as closed.
async fn who_to_ask(
    pool: &PgPool,
    server_name: &str,
    whom: Whom<'_>,
) -> sqlx::Result<(BTreeSet<String>, BTreeSet<String>)> {
    let only = match whom {
        Whom::Everybody => None,
        Whom::Only(whom) => Some(whom),
    };
    let candidates: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT who FROM ({}) c WHERE $1::text[] IS NULL OR who = ANY($1)",
        candidates()
    ))
    .bind(only)
    .fetch_all(pool)
    .await?;
    let known: Vec<String> =
        sqlx::query_scalar("SELECT user_id FROM mm_closed_accounts WHERE reopened_at IS NULL")
            .fetch_all(pool)
            .await?;
    // The own homeserver cannot speak for the accounts of others.
    let ours = |who: &String| who.split_once(':').is_some_and(|(_, server)| server == server_name);
    Ok((candidates.into_iter().filter(ours).collect(), known.into_iter().collect()))
}

/// Ask Synapse about each of `whom`. The answers in order, and whether there was one for all.
async fn ask_about(
    synapse: &Synapse<'_>,
    whom: BTreeSet<String>,
) -> (std::collections::BTreeMap<String, Account>, bool) {
    let all = whom.len();
    let mut questions = futures::stream::iter(whom)
        .map(|who| async move {
            let answer = synapse.account(&who).await;
            (who, answer)
        })
        .buffer_unordered(ASK_AT_ONCE);
    let mut answers = std::collections::BTreeMap::new();
    let mut silent_in_a_row = 0;
    while let Some((who, answer)) = questions.next().await {
        match answer {
            Ok(account) => {
                silent_in_a_row = 0;
                answers.insert(who, account);
            }
            Err(e) => {
                tracing::debug!(user_id = who, error = e, "closed accounts: no answer about an account");
                silent_in_a_row += 1;
                if silent_in_a_row >= GIVE_UP_AFTER {
                    break;
                }
            }
        }
    }
    if answers.len() < all {
        tracing::warn!(
            asked_about = all, answered = answers.len(),
            "closed accounts: the homeserver did not answer about everybody; the rest waits for the next check"
        );
    }
    let everybody = answers.len() == all;
    (answers, everybody)
}

/// A closed account is seen for the first time, or once more after it was open again.
async fn remember(pool: &PgPool, who: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO mm_closed_accounts (user_id) VALUES ($1)
         ON CONFLICT (user_id) DO UPDATE
            SET first_seen_at = now(), data_removed_at = NULL, reopened_at = NULL",
    )
    .bind(who)
    .execute(pool)
    .await
    .map(|_| ())
}
