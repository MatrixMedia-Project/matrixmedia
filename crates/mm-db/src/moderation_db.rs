//! Raw-PgPool data access for content moderation (E3).
//!
//! Backed by `db_pool` (the always-present `PgPool` on `AppState`),
//! matching the modern feature-module pattern (signups/feed_db/announcements).
//! Postgres-only; the moderation tables are never created in SQLite.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{FromRow, PgConnection, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct ModerationReport {
    pub id: Uuid,
    pub source: String,
    pub target_type: String,
    pub target_id: String,
    pub room_id: Option<String>,
    pub reported_user_id: Option<String>,
    pub reporter_id: Option<String>,
    pub reason: String,
    pub details: Option<String>,
    pub status: String,
    pub synapse_report_id: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub resolved_by: Option<String>,
    pub resolved_at: Option<DateTime<Utc>>,
    /// Somebody may be harmed who is a child ([`is_child_safety`]).
    pub child_safety: bool,
}

/// One of Synapse's two lists of reports. Each has numbers of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SynapseList {
    Messages,
    People,
}

pub struct NewReport<'a> {
    pub source: &'a str,
    pub target_type: &'a str,
    pub target_id: &'a str,
    pub room_id: Option<&'a str>,
    pub reported_user_id: Option<&'a str>,
    pub reporter_id: Option<&'a str>,
    pub reason: &'a str,
    pub details: Option<&'a str>,
    /// Its list and number in Synapse, when it was fetched from there.
    pub in_synapse: Option<(SynapseList, i64)>,
}

/// Is this about the safety of a child? The apps send "Child safety / CSAE" for the reason of that
/// name. Free text counts by its words, rather once too often: it only decides what is looked at
/// first.
pub fn is_child_safety(reason: &str, details: Option<&str>) -> bool {
    const WORDS: [&str; 18] = [
        "child", "childs", "children", "childrens", "kid", "kids", "minor", "minors", "underage",
        "underaged", "csae", "csam", "pedo", "pedophile", "pedophilia", "paedo", "paedophile",
        "paedophilia",
    ];
    [Some(reason), details]
        .into_iter()
        .flatten()
        .flat_map(|text| text.split(|c: char| !c.is_alphanumeric()))
        .any(|word| WORDS.iter().any(|w| word.eq_ignore_ascii_case(w)))
}

/// Insert a report, and with it the note that somebody has to be told ([`hand_out`]). One that
/// was fetched from Synapse before is not inserted again. Returns the new row id, or None for such
/// a one.
pub async fn insert_report(pool: &PgPool, r: &NewReport<'_>) -> sqlx::Result<Option<Uuid>> {
    let number_in = |list| r.in_synapse.and_then(|(l, id)| (l == list).then_some(id));
    sqlx::query_scalar(
        "WITH report AS (
             INSERT INTO mm_moderation_reports
               (source, target_type, target_id, room_id, reported_user_id, reporter_id, reason, details,
                synapse_report_id, synapse_user_report_id, child_safety)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
             ON CONFLICT DO NOTHING
             RETURNING id
         )
         INSERT INTO mm_moderation_untold (report_id) SELECT id FROM report RETURNING report_id",
    )
    .bind(r.source).bind(r.target_type).bind(r.target_id).bind(r.room_id)
    .bind(r.reported_user_id).bind(r.reporter_id).bind(r.reason).bind(r.details)
    .bind(number_in(SynapseList::Messages)).bind(number_in(SynapseList::People))
    .bind(is_child_safety(r.reason, r.details))
    .fetch_optional(pool)
    .await
}

/// Which of the reports `ids` of Synapse's `list` are here already.
pub async fn known_from_synapse(
    pool: &PgPool, list: SynapseList, ids: &[i64],
) -> sqlx::Result<HashSet<i64>> {
    let sql = match list {
        SynapseList::Messages => {
            "SELECT synapse_report_id FROM mm_moderation_reports
              WHERE source = 'matrix' AND synapse_report_id = ANY($1)"
        }
        SynapseList::People => {
            "SELECT synapse_user_report_id FROM mm_moderation_reports
              WHERE synapse_user_report_id = ANY($1)"
        }
    };
    let known: Vec<i64> = sqlx::query_scalar(sql).bind(ids).fetch_all(pool).await?;
    Ok(known.into_iter().collect())
}

/// What a message about a new report says of it.
#[derive(Debug, Clone, FromRow)]
pub struct Untold {
    pub target_type: String,
    pub target_id: String,
    pub room_id: Option<String>,
    pub reported_user_id: Option<String>,
    pub child_safety: bool,
}

/// Hands every report nobody was told about to each of `ways`. What still waits for a way that is
/// gone, such as a mistyped address, is handed out again: rather told twice than never.
pub async fn hand_out(pool: &PgPool, ways: &[String]) -> sqlx::Result<()> {
    sqlx::query(
        "WITH new AS (
             DELETE FROM mm_moderation_untold WHERE report_id IN
                 (SELECT report_id FROM mm_moderation_untold FOR UPDATE SKIP LOCKED)
             RETURNING report_id
         ), again AS (
             DELETE FROM mm_moderation_tellings WHERE way <> ALL($1) RETURNING report_id
         )
         INSERT INTO mm_moderation_tellings (report_id, way)
         SELECT r.report_id, way
           FROM (SELECT report_id FROM new UNION SELECT report_id FROM again) r, unnest($1) AS way
         ON CONFLICT DO NOTHING",
    )
    .bind(ways)
    .execute(pool)
    .await?;
    Ok(())
}

/// Takes what is to be told by `way` now, child safety first. It counts as told when the
/// transaction is committed. What another server has taken meanwhile is left to it, and what a
/// moderator has dealt with is no news any more.
pub async fn take_for(tx: &mut PgConnection, way: &str) -> sqlx::Result<Vec<Untold>> {
    sqlx::query_as(
        "WITH taken AS (
             DELETE FROM mm_moderation_tellings WHERE way = $1 AND report_id IN
                 (SELECT report_id FROM mm_moderation_tellings
                   WHERE way = $1 AND next_at <= now() FOR UPDATE SKIP LOCKED)
             RETURNING report_id
         )
         SELECT r.target_type, r.target_id, r.room_id, r.reported_user_id, r.child_safety
           FROM mm_moderation_reports r JOIN taken ON taken.report_id = r.id
          WHERE r.status = 'open'
          ORDER BY r.child_safety DESC, r.created_at, r.id",
    )
    .bind(way)
    .fetch_all(tx)
    .await
}

/// `way` did not work: what waits for it is tried again after `minutes`.
pub async fn put_off(pool: &PgPool, way: &str, minutes: i32) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE mm_moderation_tellings SET next_at = now() + make_interval(mins => $2)
          WHERE way = $1 AND next_at <= now()",
    )
    .bind(way)
    .bind(minutes)
    .execute(pool)
    .await?;
    Ok(())
}

/// The queue: open reports about the safety of a child first, then the newest.
pub async fn list_reports(
    pool: &PgPool, status: Option<&str>, limit: i64, offset: i64,
) -> sqlx::Result<Vec<ModerationReport>> {
    match status {
        Some(s) => sqlx::query_as::<_, ModerationReport>(
            "SELECT * FROM mm_moderation_reports WHERE status = $1
             ORDER BY (status = 'open' AND child_safety) DESC, created_at DESC LIMIT $2 OFFSET $3",
        ).bind(s).bind(limit).bind(offset).fetch_all(pool).await,
        None => sqlx::query_as::<_, ModerationReport>(
            "SELECT * FROM mm_moderation_reports
             ORDER BY (status = 'open' AND child_safety) DESC, created_at DESC LIMIT $1 OFFSET $2",
        ).bind(limit).bind(offset).fetch_all(pool).await,
    }
}

pub async fn get_report(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<ModerationReport>> {
    sqlx::query_as::<_, ModerationReport>("SELECT * FROM mm_moderation_reports WHERE id = $1")
        .bind(id).fetch_optional(pool).await
}

pub async fn set_report_status(
    pool: &PgPool, id: Uuid, status: &str, resolved_by: &str,
) -> sqlx::Result<bool> {
    let res = sqlx::query(
        "UPDATE mm_moderation_reports
         SET status = $1, resolved_by = $2, resolved_at = now(), updated_at = now()
         WHERE id = $3",
    ).bind(status).bind(resolved_by).bind(id).execute(pool).await?;
    Ok(res.rows_affected() > 0)
}

/// Has anybody reported this because of the safety of a child?
pub async fn is_child_safety_target(
    pool: &PgPool, target_type: &str, target_id: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mm_moderation_reports
                         WHERE target_type = $1 AND target_id = $2 AND child_safety)",
    ).bind(target_type).bind(target_id).fetch_one(pool).await
}

/// Must a file stay locked, whatever becomes of the message `but_not`? Yes, when the same file (by its
/// content or its address) is part of another message that was about the safety of a child, or when
/// all files of its `owner` were locked; both are in the list of actions. And when the same content
/// was locked as a file of a channel.
pub async fn must_stay_locked(
    pool: &PgPool, uri: &str, hash: Option<&str>, owner: Option<&str>, but_not: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM mm_moderation_actions
              WHERE target_type = 'event' AND target_id <> $4 AND metadata @> '{\"child_safety\": true}'
                AND (metadata @> jsonb_build_object('hashes', jsonb_build_array($2::text))
                     OR metadata @> jsonb_build_object('files', jsonb_build_array($1::text))
                     OR metadata @> jsonb_build_object('files_unclear', jsonb_build_array($1::text))
                     OR metadata @> jsonb_build_object('files_locked_before', jsonb_build_array($1::text)))
             UNION ALL
             SELECT 1 FROM mm_moderation_actions
              WHERE target_type = 'user' AND target_id = $3 AND action_type = 'lock_user_files'
             UNION ALL
             SELECT 1 FROM mm_locked_channel_files WHERE hash = $2)",
    ).bind(uri).bind(hash).bind(owner).bind(but_not).fetch_one(pool).await
}

/// Keeps a message as it was before it is deleted. What is kept already stays as it is: after the
/// deletion the homeserver may know less of it.
pub async fn keep_message(
    pool: &PgPool, event_id: &str, room_id: &str, author: &str, event: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO mm_moderation_kept_messages (event_id, room_id, author, event)
         VALUES ($1, $2, $3, $4) ON CONFLICT (event_id) DO NOTHING",
    ).bind(event_id).bind(room_id).bind(author).bind(event).execute(pool).await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct ModerationAction {
    pub id: Uuid,
    pub report_id: Option<Uuid>,
    pub action_type: String,
    pub target_type: String,
    pub target_id: String,
    pub operator_id: String,
    pub reason: String,
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

pub struct NewAction<'a> {
    pub report_id: Option<Uuid>,
    pub action_type: &'a str,
    pub target_type: &'a str,
    pub target_id: &'a str,
    pub operator_id: &'a str,
    pub reason: &'a str,
    pub metadata: serde_json::Value,
}

/// A recording as an operator may delete it: also one that is hidden, or of a blocked channel.
pub async fn any_recording(pool: &PgPool, id: &str) -> sqlx::Result<Option<crate::models::Recording>> {
    let row = sqlx::query("SELECT * FROM mm_recordings WHERE id = $1").bind(id).fetch_optional(pool).await?;
    row.map(|row| crate::models::Recording::from_pg_row(&row)).transpose()
}

/// Append an immutable audit row. There is intentionally no update/delete fn.
pub async fn append_action(pool: &PgPool, a: &NewAction<'_>) -> sqlx::Result<Uuid> {
    let row: (Uuid,) = sqlx::query_as(
        "INSERT INTO mm_moderation_actions
           (report_id, action_type, target_type, target_id, operator_id, reason, metadata)
         VALUES ($1,$2,$3,$4,$5,$6,$7) RETURNING id",
    )
    .bind(a.report_id).bind(a.action_type).bind(a.target_type).bind(a.target_id)
    .bind(a.operator_id).bind(a.reason).bind(&a.metadata)
    .fetch_one(pool).await?;
    Ok(row.0)
}

pub async fn list_actions_for_target(
    pool: &PgPool, target_type: &str, target_id: &str, limit: i64,
) -> sqlx::Result<Vec<ModerationAction>> {
    sqlx::query_as::<_, ModerationAction>(
        "SELECT * FROM mm_moderation_actions
         WHERE target_type = $1 AND target_id = $2
         ORDER BY created_at DESC LIMIT $3",
    ).bind(target_type).bind(target_id).bind(limit).fetch_all(pool).await
}

pub async fn list_actions_for_report(pool: &PgPool, report_id: Uuid) -> sqlx::Result<Vec<ModerationAction>> {
    sqlx::query_as::<_, ModerationAction>(
        "SELECT * FROM mm_moderation_actions WHERE report_id = $1 ORDER BY created_at DESC",
    ).bind(report_id).fetch_all(pool).await
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct UserModeration {
    pub user_id: String,
    pub suspended: bool,
    pub suspended_at: Option<DateTime<Utc>>,
    pub suspended_by: Option<String>,
    pub reason: Option<String>,
}

pub async fn set_user_suspended(
    pool: &PgPool, user_id: &str, suspended: bool, by: &str, reason: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO mm_user_moderation (user_id, suspended, suspended_at, suspended_by, reason)
         VALUES ($1, $2, CASE WHEN $2 THEN now() ELSE NULL END, $3, $4)
         ON CONFLICT (user_id) DO UPDATE SET
           suspended = EXCLUDED.suspended,
           suspended_at = CASE WHEN EXCLUDED.suspended THEN now() ELSE NULL END,
           suspended_by = EXCLUDED.suspended_by,
           reason = EXCLUDED.reason",
    ).bind(user_id).bind(suspended).bind(by).bind(reason).execute(pool).await?;
    Ok(())
}

pub async fn is_user_suspended(pool: &PgPool, user_id: &str) -> sqlx::Result<bool> {
    let row: Option<(bool,)> = sqlx::query_as(
        "SELECT suspended FROM mm_user_moderation WHERE user_id = $1",
    ).bind(user_id).fetch_optional(pool).await?;
    Ok(row.map(|t| t.0).unwrap_or(false))
}

/// Why somebody may not watch a host's broadcasts, whatever they pay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutOut {
    /// A moderator suspended the account.
    Suspended,
    /// The host blocked them.
    Blocked,
}

/// Who of `users` is suspended, or blocked by `host` (`None`: blocks do not count).
pub async fn shut_out(
    pool: &PgPool, host: Option<&str>, users: &[&str],
) -> sqlx::Result<Vec<(String, ShutOut)>> {
    let rows: Vec<(String, bool)> = sqlx::query_as(
        "SELECT u.id, m.user_id IS NOT NULL
           FROM unnest($2::TEXT[]) AS u(id)
           LEFT JOIN mm_user_moderation m ON m.user_id = u.id AND m.suspended
           LEFT JOIN mm_creator_blocks b ON b.creator_user_id = $1 AND b.blocked_user_id = u.id
          WHERE m.user_id IS NOT NULL OR b.blocked_user_id IS NOT NULL",
    ).bind(host).bind(users).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|(user, suspended)| {
            (user, if suspended { ShutOut::Suspended } else { ShutOut::Blocked })
        })
        .collect())
}

pub async fn get_user_moderation(pool: &PgPool, user_id: &str) -> sqlx::Result<Option<UserModeration>> {
    sqlx::query_as::<_, UserModeration>("SELECT * FROM mm_user_moderation WHERE user_id = $1")
        .bind(user_id).fetch_optional(pool).await
}

#[cfg(test)]
mod tests {
    use super::is_child_safety;

    #[test]
    fn child_safety_is_known_by_the_words_of_the_apps_and_by_free_text() {
        for reason in ["Child safety / CSAE", "CSAM", "she is a minor", "that's a child's picture"] {
            assert!(is_child_safety(reason, None), "{reason}");
        }
        assert!(is_child_safety("Something else", Some("looks underage")));
        for reason in ["Spam", "Harassment / abuse", "childish jokes", "a minority", ""] {
            assert!(!is_child_safety(reason, None), "{reason}");
        }
    }
}
