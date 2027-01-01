//! Channels that an operator keeps out of MatrixMedia, or has closed for good (V099).
//!
//! `room_id` is always the Matrix id of the channel.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct BlockedChannel {
    pub room_id: String,
    pub name: Option<String>,
    pub blocked_by: String,
    pub blocked_at: DateTime<Utc>,
    /// Synapse was told to take everybody out. From here on there is no way back.
    pub closing_at: Option<DateTime<Utc>>,
    /// Synapse's number for that, once it has taken it on.
    pub delete_id: Option<String>,
    pub closed_at: Option<DateTime<Utc>>,
    /// Where its people were told that it is closed.
    pub notice_rooms: Vec<String>,
}

/// SQL: the channel of the recording `recording` (a table or its alias) is not blocked. The block is
/// asked and nothing is marked, so whatever else hides a recording goes on hiding it.
pub fn not_blocked_sql(recording: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM mm_blocked_channels bc JOIN mm_rooms bm ON bm.matrix_room_id = bc.room_id
                      WHERE bm.id = {recording}.room_id)"
    )
}

pub async fn get(pool: &PgPool, room_id: &str) -> sqlx::Result<Option<BlockedChannel>> {
    sqlx::query_as("SELECT * FROM mm_blocked_channels WHERE room_id = $1")
        .bind(room_id)
        .fetch_optional(pool)
        .await
}

/// Blocks a channel. One that is blocked already stays as it is, and only gets a name if it had none.
pub async fn block(pool: &PgPool, room_id: &str, name: Option<&str>, by: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO mm_blocked_channels (room_id, name, blocked_by) VALUES ($1, $2, $3)
         ON CONFLICT (room_id) DO UPDATE SET name = COALESCE(mm_blocked_channels.name, EXCLUDED.name)",
    )
    .bind(room_id)
    .bind(name)
    .bind(by)
    .execute(pool)
    .await?;
    Ok(())
}

/// From here on the block cannot be taken back. Returns whether that is new.
pub async fn begin_closing(pool: &PgPool, room_id: &str) -> sqlx::Result<bool> {
    let begun = sqlx::query("UPDATE mm_blocked_channels SET closing_at = now() WHERE room_id = $1 AND closing_at IS NULL")
        .bind(room_id)
        .execute(pool)
        .await?;
    Ok(begun.rows_affected() > 0)
}

/// Synapse has not begun to close it: it is only blocked.
pub async fn stop_closing(pool: &PgPool, room_id: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE mm_blocked_channels SET closing_at = NULL
          WHERE room_id = $1 AND closed_at IS NULL AND delete_id IS NULL AND notice_rooms = '{}'",
    )
    .bind(room_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Synapse has taken it on. Kept at once: as long as it only waits for its turn, Synapse does not name
/// it to somebody who asks by the channel.
pub async fn set_delete_id(pool: &PgPool, room_id: &str, delete_id: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE mm_blocked_channels SET delete_id = $2 WHERE room_id = $1")
        .bind(room_id)
        .bind(delete_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Where the people of a channel that is being closed are told of it. A second try makes a second one.
pub async fn add_notice_room(pool: &PgPool, room_id: &str, notice: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE mm_blocked_channels SET notice_rooms = array_append(notice_rooms, $2)
          WHERE room_id = $1 AND NOT $2 = ANY(notice_rooms)",
    )
    .bind(room_id)
    .bind(notice)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_closed(pool: &PgPool, room_id: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE mm_blocked_channels SET closed_at = COALESCE(closed_at, now()) WHERE room_id = $1")
        .bind(room_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The channels that Synapse was told to close and that are not known to be closed.
pub async fn being_closed(pool: &PgPool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT room_id FROM mm_blocked_channels WHERE closing_at IS NOT NULL AND closed_at IS NULL ORDER BY closing_at",
    )
    .fetch_all(pool)
    .await
}

/// Takes a block back, unless the channel is closed or on its way there. Returns whether it did.
pub async fn unblock(pool: &PgPool, room_id: &str) -> sqlx::Result<bool> {
    let gone = sqlx::query("DELETE FROM mm_blocked_channels WHERE room_id = $1 AND closing_at IS NULL")
        .bind(room_id)
        .execute(pool)
        .await?;
    Ok(gone.rows_affected() > 0)
}

pub async fn running_broadcasts(pool: &PgPool, room_id: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT s.id FROM mm_streams s JOIN mm_rooms m ON m.id = s.room_id
          WHERE m.matrix_room_id = $1 AND s.status = 'active'",
    )
    .bind(room_id)
    .fetch_all(pool)
    .await
}

/// A subscription to one channel that goes on by itself.
#[derive(Debug, Clone, FromRow)]
pub struct Renewing {
    pub id: Uuid,
    pub subscriber: String,
}

/// The rows `s` of subscriptions to a channel that go on by themselves, with their tier `t`.
///
/// What its tier is for says what a subscription is for. Where it was bought does not: a tier for
/// all channels of a creator is no subscription to this one.
const RENEWING: &str = "mm_subscriptions s JOIN mm_subscription_tiers t ON t.id = s.tier_id
           AND (s.status IN ('past_due', 'incomplete') OR (s.status = 'active' AND NOT s.cancel_at_period_end))";

pub async fn renewing_subscriptions(pool: &PgPool, room_id: &str) -> sqlx::Result<Vec<Renewing>> {
    let sql = format!(
        "SELECT s.id, s.subscriber_user_id AS subscriber
           FROM {RENEWING} WHERE t.room_id = $1 ORDER BY s.created_at"
    );
    sqlx::query_as(&sql).bind(room_id).fetch_all(pool).await
}

/// Writes down that this subscription is being stopped. Before it is, so that its subscriber is told of it
/// whatever comes between. Returns whether it is only an unfinished payment. `None`: there is nothing to
/// stop any more. It has ended since, or somebody has taken the block back.
pub async fn begin_stopping(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<bool>> {
    let sql = format!(
        "INSERT INTO mm_blocked_channel_subscriptions (subscription_id, room_id, channel_name, unfinished)
         SELECT s.id, b.room_id, b.name, s.status = 'incomplete'
           FROM {RENEWING} JOIN mm_blocked_channels b ON b.room_id = t.room_id
          WHERE s.id = $1
         ON CONFLICT (subscription_id) DO UPDATE
            SET room_id = EXCLUDED.room_id, channel_name = EXCLUDED.channel_name, unfinished = EXCLUDED.unfinished,
                stopped_at = now(), may_go_on = false, told_at = NULL, tries = 0
         RETURNING unfinished"
    );
    sqlx::query_scalar(&sql).bind(id).fetch_optional(pool).await
}

/// It was ended here only, and may go on at Stripe.
pub async fn it_may_go_on(pool: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("UPDATE mm_blocked_channel_subscriptions SET may_go_on = true WHERE subscription_id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Somebody who does not know yet that their subscription was stopped.
#[derive(Debug, Clone, FromRow)]
pub struct ToTell {
    pub id: Uuid,
    pub subscriber: String,
    pub is_free: bool,
    pub may_go_on: bool,
    /// The end of what is paid, when it is not over.
    pub paid_until: Option<DateTime<Utc>>,
}

/// The rows `n` of those who are to be told, with their subscription `s`. For a day: whoever cannot be
/// reached by then does not want to hear from the bot. An unfinished payment that has ended was no
/// subscription yet.
const TO_TELL: &str = "mm_blocked_channel_subscriptions n JOIN mm_subscriptions s ON s.id = n.subscription_id
           AND n.told_at IS NULL AND n.stopped_at > now() - interval '1 day'
           AND ((s.status = 'active' AND s.cancel_at_period_end) OR (s.status = 'cancelled' AND NOT n.unfinished))";

/// Those who were tried least come first, so that nobody is in the way of the others.
pub async fn to_tell(pool: &PgPool, room_id: &str) -> sqlx::Result<Vec<ToTell>> {
    let sql = format!(
        "SELECT s.id, s.subscriber_user_id AS subscriber, s.is_free, n.may_go_on,
                CASE WHEN s.status = 'active' AND s.current_period_end > now()
                     THEN s.current_period_end END AS paid_until
           FROM {TO_TELL} WHERE n.room_id = $1 ORDER BY n.tries, n.stopped_at"
    );
    sqlx::query_as(&sql).bind(room_id).fetch_all(pool).await
}

/// The channels with somebody to tell that are not blocked any more.
pub async fn unblocked_with_somebody_to_tell(pool: &PgPool) -> sqlx::Result<Vec<(String, Option<String>)>> {
    let sql = format!(
        "SELECT n.room_id, max(n.channel_name) FROM {TO_TELL}
          WHERE NOT EXISTS (SELECT 1 FROM mm_blocked_channels b WHERE b.room_id = n.room_id)
          GROUP BY n.room_id"
    );
    sqlx::query_as(&sql).fetch_all(pool).await
}

/// Before the message is sent, so that nobody gets it twice. `false`: somebody else is just telling them.
pub async fn begin_telling(pool: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    let ours = sqlx::query(
        "UPDATE mm_blocked_channel_subscriptions SET told_at = now(), tries = tries + 1
          WHERE subscription_id = $1 AND told_at IS NULL",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(ours.rows_affected() > 0)
}

pub async fn was_not_told(pool: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("UPDATE mm_blocked_channel_subscriptions SET told_at = NULL WHERE subscription_id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The blocked channels in which something still runs, or somebody is still to be told: it began in the
/// moment of the block, or did not work then. Not those that were blocked just now, which are still being
/// worked on.
pub async fn with_something_left(pool: &PgPool) -> sqlx::Result<Vec<BlockedChannel>> {
    let sql = format!(
        "SELECT b.* FROM mm_blocked_channels b
          WHERE b.blocked_at < now() - interval '2 minutes'
            AND (EXISTS (SELECT 1 FROM mm_streams st JOIN mm_rooms m ON m.id = st.room_id
                          WHERE m.matrix_room_id = b.room_id AND st.status = 'active')
                 OR EXISTS (SELECT 1 FROM {RENEWING} WHERE t.room_id = b.room_id)
                 OR EXISTS (SELECT 1 FROM {TO_TELL} WHERE n.room_id = b.room_id))
          ORDER BY b.blocked_at"
    );
    sqlx::query_as(&sql).fetch_all(pool).await
}

/// The report because of which a channel was blocked or closed last.
pub async fn report_of(pool: &PgPool, room_id: &str) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar(
        "SELECT report_id FROM mm_moderation_actions
          WHERE target_type = 'room' AND target_id = $1 AND action_type IN ('block_channel', 'close_channel')
            AND report_id IS NOT NULL
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(room_id)
    .fetch_optional(pool)
    .await
}

/// What a moderator should know of a channel before they decide.
#[derive(Debug, Clone, Default, Serialize, FromRow)]
pub struct InUse {
    pub broadcasts: i64,
    pub recordings: i64,
    pub subscribers: i64,
}

pub async fn in_use(pool: &PgPool, room_id: &str) -> sqlx::Result<InUse> {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM mm_streams s JOIN mm_rooms m ON m.id = s.room_id
                  WHERE m.matrix_room_id = $1 AND s.status = 'active') AS broadcasts,
                (SELECT count(*) FROM mm_recordings r JOIN mm_rooms m ON m.id = r.room_id
                  WHERE m.matrix_room_id = $1 AND r.status <> 'deleted') AS recordings,
                (SELECT count(DISTINCT s.subscriber_user_id)
                   FROM mm_subscriptions s JOIN mm_subscription_tiers t ON t.id = s.tier_id
                  WHERE t.room_id = $1 AND s.status IN ('active', 'past_due')) AS subscribers",
    )
    .bind(room_id)
    .fetch_one(pool)
    .await
}

/// Is this a room that the server itself has made, to tell people something?
pub async fn is_our_own(pool: &PgPool, room_id: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mm_follow_rooms WHERE room_id = $1
              UNION ALL SELECT 1 FROM mm_account_rooms WHERE room_id = $1
              UNION ALL SELECT 1 FROM mm_report_rooms WHERE room_id = $1
              UNION ALL SELECT 1 FROM mm_blocked_channels WHERE $1 = ANY(notice_rooms))",
    )
    .bind(room_id)
    .fetch_one(pool)
    .await
}

/// Remembers what was locked as a file of this channel.
pub async fn remember_locked_files(pool: &PgPool, room_id: &str, hashes: &[String]) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO mm_locked_channel_files (room_id, hash) SELECT $1, unnest($2::text[])
         ON CONFLICT DO NOTHING",
    )
    .bind(room_id)
    .bind(hashes)
    .execute(pool)
    .await?;
    Ok(())
}
