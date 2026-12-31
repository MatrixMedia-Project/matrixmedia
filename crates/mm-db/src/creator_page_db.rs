//! The page of a creator that anybody can open (V095), and what of theirs stands on it.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

/// What the creator has chosen for it.
#[derive(Debug, Clone, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct CreatorPage {
    pub shown: bool,
    /// Whoever opens the page may also watch what was shared with a link for everybody.
    pub watch_links: bool,
    pub about: String,
}

pub async fn own(pool: &PgPool, user_id: &str) -> sqlx::Result<CreatorPage> {
    sqlx::query_as("SELECT shown, watch_links, about FROM mm_creator_pages WHERE user_id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map(Option::unwrap_or_default)
}

/// What is `None` stays as it is, also when two changes come at the same time.
pub async fn change(
    pool: &PgPool,
    user_id: &str,
    shown: Option<bool>,
    watch_links: Option<bool>,
    about: Option<&str>,
) -> sqlx::Result<CreatorPage> {
    sqlx::query_as(
        "INSERT INTO mm_creator_pages AS p (user_id, shown, watch_links, about)
         VALUES ($1, COALESCE($2, false), COALESCE($3, false), COALESCE($4, ''))
         ON CONFLICT (user_id) DO UPDATE
            SET shown = COALESCE($2, p.shown), watch_links = COALESCE($3, p.watch_links),
                about = COALESCE($4, p.about), updated_at = now()
         RETURNING shown, watch_links, about",
    )
    .bind(user_id)
    .bind(shown)
    .bind(watch_links)
    .bind(about)
    .fetch_one(pool)
    .await
}

/// The page as others see it: none before it is switched on, and none while the person is
/// suspended or their Matrix account is known here as closed.
pub async fn shown(pool: &PgPool, user_id: &str) -> sqlx::Result<Option<CreatorPage>> {
    sqlx::query_as(
        "SELECT shown, watch_links, about FROM mm_creator_pages p
          WHERE user_id = $1 AND shown
            AND NOT EXISTS (SELECT 1 FROM mm_user_moderation m
                             WHERE m.user_id = p.user_id AND m.suspended)
            AND NOT EXISTS (SELECT 1 FROM mm_closed_accounts c
                             WHERE c.user_id = p.user_id AND c.reopened_at IS NULL)",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
}

/// A broadcast or a recording on the page.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OnPage {
    pub id: String,
    pub title: Option<String>,
    /// The name of its channel.
    pub channel: Option<String>,
    pub started_at: DateTime<Utc>,
    pub duration_ms: Option<i64>,
    /// Who may see it. `None`: everybody in the channel.
    pub tier_level: Option<i32>,
    /// Where the file of a recording lies, for its preview picture.
    pub storage_key: Option<String>,
    /// The link its host has made for everybody. Only when the page may use it.
    pub link: Option<String>,
}

/// The broadcast of `user_id` that runs now, if the page may show it. Its tier is the one the search
/// knows; [`crate::monetization_db::tier_to_watch`] says what is asked for at the door.
pub async fn live(pool: &PgPool, origin: &str, user_id: &str, links: bool) -> sqlx::Result<Option<OnPage>> {
    let sql = format!(
        "SELECT s.id, s.title, room.title AS channel, s.started_at, NULL::bigint AS duration_ms,
                NULLIF(c.min_tier_level, 0) AS tier_level, NULL::text AS storage_key, {link} AS link
           FROM {public}
           JOIN mm_streams s ON s.id = c.resource_id
          WHERE c.kind = 'live' AND s.status = 'active' AND s.content_rating <> 'mature' {gate}
          ORDER BY s.started_at DESC LIMIT 1",
        link = link_for_everybody_sql("stream", "s"),
        public = PUBLIC,
        gate = crate::catalog_db::visibility_gate_sql("c", "$1"),
    );
    sqlx::query_as(&sql).bind(origin).bind(user_id).bind(links).fetch_optional(pool).await
}

/// The latest recording of `user_id` that the page may show.
pub async fn last_recording(
    pool: &PgPool,
    origin: &str,
    user_id: &str,
    links: bool,
) -> sqlx::Result<Option<OnPage>> {
    let sql = format!(
        "SELECT r.id, COALESCE(r.title, s.title) AS title, room.title AS channel, s.started_at,
                r.duration_ms, NULLIF(GREATEST(c.min_tier_level, r.min_tier_level), 0) AS tier_level,
                CASE WHEN r.storage_backend = 'local' THEN r.storage_key END AS storage_key,
                {link} AS link
           FROM {public}
           JOIN mm_recordings r ON r.id = c.resource_id
           JOIN mm_streams s ON s.id = r.stream_id
          WHERE c.kind = 'vod' AND s.content_rating <> 'mature' {gate}
          ORDER BY s.started_at DESC, r.created_at DESC LIMIT 1",
        link = link_for_everybody_sql("recording", "r"),
        public = PUBLIC,
        gate = crate::catalog_db::visibility_gate_sql("c", "$1"),
    );
    sqlx::query_as(&sql).bind(origin).bind(user_id).bind(links).fetch_optional(pool).await
}

/// What the public search has of the creator `$2` on the server `$1`, with the name of the channel.
const PUBLIC: &str = "(SELECT * FROM mm_public_catalogue WHERE origin_server = $1 AND host_user_id = $2) c
           LEFT JOIN mm_public_catalogue room
                  ON room.origin_server = $1 AND room.kind = 'room' AND room.resource_id = c.room_id";

/// SQL: the link to `t` that the page may show, as `$3` says. The one place that decides who may
/// watch from the page without an account.
///
/// Only a link that its host has made for everybody, and that is still good. A link for one person
/// never counts. What has a price is not given away by a free link beside it. Nothing is made for
/// the page, so that a link the host takes back is gone here too. The tier is asked again when
/// somebody joins, as for every link.
///
/// Both are pasted as they are: the kind of a share grant and an alias, never input.
fn link_for_everybody_sql(kind: &str, t: &str) -> String {
    format!(
        "(SELECT g.id::text FROM mm_share_grants g
           WHERE $3 AND g.kind = '{kind}' AND g.target_id = {t}.id AND {t}.link_access = 'public'
             AND g.created_by = {t}.host_user_id
             AND g.revoked_at IS NULL AND g.consumed_at IS NULL AND g.expires_at > now()
             AND g.share_type = CASE WHEN {t}.paywall_price_sats > 0 THEN 'SHARE_FOR_ALL_PAID'
                                     ELSE 'SHARE_FOR_ALL_FREE' END
             AND COALESCE(c.min_tier_level, 0) = 0 AND COALESCE({t}.min_tier_level, 0) = 0
           ORDER BY g.expires_at DESC, g.id LIMIT 1)"
    )
}
