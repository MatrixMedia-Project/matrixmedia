use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

/// Ad event types (IAB VAST 4.2 aligned).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdEvent {
    Decision,
    Impression,
    Quartile25,
    Quartile50,
    Quartile75,
    Completed,
    Skipped,
    Clicked,
    Error,
    /// Player viewability heartbeat (coverage/audibility signals). Carries no
    /// playback state on its own; judged by `viewability::meets_mrc_viewable`.
    Viewability,
}

impl AdEvent {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Impression => "impression",
            Self::Quartile25 => "quartile_25",
            Self::Quartile50 => "quartile_50",
            Self::Quartile75 => "quartile_75",
            Self::Completed => "completed",
            Self::Skipped => "skipped",
            Self::Clicked => "clicked",
            Self::Error => "error",
            Self::Viewability => "viewability",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "decision" => Some(Self::Decision),
            "impression" => Some(Self::Impression),
            "quartile_25" => Some(Self::Quartile25),
            "quartile_50" => Some(Self::Quartile50),
            "quartile_75" => Some(Self::Quartile75),
            // The short forms are what the SDK docs say ("click, skip, error").
            "completed" | "complete" => Some(Self::Completed),
            "skipped" | "skip" => Some(Self::Skipped),
            "clicked" => Some(Self::Clicked),
            "error" => Some(Self::Error),
            "viewability" => Some(Self::Viewability),
            _ => None,
        }
    }

    pub fn quartile_number(&self) -> Option<i32> {
        match self {
            Self::Quartile25 => Some(1),
            Self::Quartile50 => Some(2),
            Self::Quartile75 => Some(3),
            Self::Completed => Some(4),
            _ => None,
        }
    }
}

/// A single ad impression record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdImpression {
    pub id: String,
    pub impression_token: String,
    pub ad_id: String,
    pub stream_id: String,
    pub viewer_user_id: String,
    pub slot: String,
    pub owner_type: String,
    pub decided_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub skipped_at: Option<DateTime<Utc>>,
    pub clicked_at: Option<DateTime<Utc>>,
    pub error_at: Option<DateTime<Utc>>,
    pub watch_duration_secs: Option<i32>,
    pub quartile_reached: i32,
    pub viewport_visible: Option<bool>,
    pub audio_audible: Option<bool>,
    /// First player heartbeat meeting the MRC viewability rule, else `None`
    /// (served-but-undetermined). Stamped once, monotonically.
    pub viewable_at: Option<DateTime<Utc>>,
    /// Highest coverage observed across heartbeats (0–100).
    pub max_coverage_pct: Option<f32>,
    /// Server-side SFU enforcement timestamps (live proof).
    pub sfu_revoked_at: Option<DateTime<Utc>>,
    pub sfu_restored_at: Option<DateTime<Utc>>,
    /// HMAC challenge issued with the decision (P0 #A1). `None` on rows
    /// decided before V045 — those take the legacy accept-once path.
    pub challenge_nonce: Option<String>,
    /// Per-impression HMAC key. Same trust as the row itself (Postgres ACLs),
    /// never returned to clients.
    pub viewer_secret: Option<String>,
}

/// Delivery counts from [`ImpressionService::delivery_stats`].
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DeliveryStats {
    /// Every ad decision, shown or not.
    pub decisions: i64,
    /// Billable switches (MD1): what an advertiser pays for.
    pub impressions: i64,
    pub completions: i64,
    pub skips: i64,
    pub clicks: i64,
    /// Served impressions with player evidence of MRC viewability.
    /// Always a subset of `impressions`.
    pub viewables: i64,
    /// Mean watch time over impressions that have one; `None` when none do.
    pub avg_watch_secs: Option<f64>,
}

impl DeliveryStats {
    pub fn completion_rate(&self) -> f64 {
        self.rate(self.completions)
    }

    pub fn ctr(&self) -> f64 {
        self.rate(self.clicks)
    }

    /// Share of served impressions proven viewable. Undetermined impressions
    /// (no qualifying player signal) count as served, never as viewable.
    pub fn viewability_rate(&self) -> f64 {
        self.rate(self.viewables)
    }

    fn rate(&self, n: i64) -> f64 {
        if self.impressions > 0 { n as f64 / self.impressions as f64 } else { 0.0 }
    }
}

/// Service for impression tracking.
pub struct ImpressionService {
    pool: PgPool,
}

impl ImpressionService {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Record a new ad decision (server-side, always logged).
    ///
    /// `challenge` carries the HMAC nonce + per-impression secret issued to the
    /// viewer; it is persisted so completion can be verified (P0 #A1). Pass
    /// `None` only for rows that must stay challenge-free (tests, legacy paths).
    pub async fn record_decision(
        &self,
        impression_token: &str,
        ad_id: &str,
        stream_id: &str,
        viewer_user_id: &str,
        slot: &str,
        owner_type: &str,
        challenge: Option<(&str, &str)>,
    ) -> Result<String, sqlx::Error> {
        let id = uuid::Uuid::new_v4().to_string();
        let (nonce, secret) = challenge.unzip();
        sqlx::query(
            "INSERT INTO mm_ad_impressions \
             (id, impression_token, ad_id, stream_id, viewer_user_id, slot, owner_type, decided_at, challenge_nonce, viewer_secret) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, now(), $8, $9)",
        )
        .bind(&id)
        .bind(impression_token)
        .bind(ad_id)
        .bind(stream_id)
        .bind(viewer_user_id)
        .bind(slot)
        .bind(owner_type)
        .bind(nonce)
        .bind(secret)
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// Update impression with an event.
    pub async fn update_event(
        &self,
        impression_token: &str,
        event: AdEvent,
    ) -> Result<(), sqlx::Error> {
        match event {
            AdEvent::Impression => {
                sqlx::query(
                    "UPDATE mm_ad_impressions SET started_at = now() WHERE impression_token = $1 AND started_at IS NULL",
                )
                .bind(impression_token)
                .execute(&self.pool)
                .await?;
            }
            // An ad ends once, as a completion or a skip, whichever is reported first: the
            // iOS player calls `/ad-complete` after a skip too, and a row with both counts
            // in both of `delivery_stats`' rates. Guarded in the UPDATE, so it holds
            // against a concurrent report.
            AdEvent::Completed => {
                sqlx::query(
                    "UPDATE mm_ad_impressions SET completed_at = now(), quartile_reached = 4 \
                     WHERE impression_token = $1 AND skipped_at IS NULL",
                )
                .bind(impression_token)
                .execute(&self.pool)
                .await?;
            }
            AdEvent::Skipped => {
                sqlx::query(
                    "UPDATE mm_ad_impressions SET skipped_at = now() \
                     WHERE impression_token = $1 AND completed_at IS NULL",
                )
                .bind(impression_token)
                .execute(&self.pool)
                .await?;
            }
            AdEvent::Clicked => {
                sqlx::query(
                    "UPDATE mm_ad_impressions SET clicked_at = now() WHERE impression_token = $1",
                )
                .bind(impression_token)
                .execute(&self.pool)
                .await?;
            }
            AdEvent::Error => {
                sqlx::query(
                    "UPDATE mm_ad_impressions SET error_at = now() WHERE impression_token = $1",
                )
                .bind(impression_token)
                .execute(&self.pool)
                .await?;
            }
            AdEvent::Quartile25 | AdEvent::Quartile50 | AdEvent::Quartile75 => {
                if let Some(q) = event.quartile_number() {
                    sqlx::query(
                        "UPDATE mm_ad_impressions SET quartile_reached = GREATEST(quartile_reached, $1) WHERE impression_token = $2",
                    )
                    .bind(q)
                    .bind(impression_token)
                    .execute(&self.pool)
                    .await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Record SFU permission revocation (server-side proof).
    pub async fn record_sfu_revoked(
        &self,
        impression_token: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE mm_ad_impressions SET sfu_revoked_at = now() WHERE impression_token = $1",
        )
        .bind(impression_token)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record SFU permission restoration (server-side proof).
    pub async fn record_sfu_restored(
        &self,
        impression_token: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE mm_ad_impressions SET sfu_restored_at = now() WHERE impression_token = $1",
        )
        .bind(impression_token)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Server-attested watch time: how long the viewer's pipe carried the ad,
    /// clamped to the creative's length. Written at switch-back, only for a
    /// billable switch (`sfu_revoked_at` set, MD1), and it overwrites any
    /// client-reported value.
    pub async fn record_server_watch(
        &self,
        impression_token: &str,
        carried: std::time::Duration,
    ) -> Result<(), sqlx::Error> {
        let secs = i32::try_from(carried.as_secs()).unwrap_or(i32::MAX);
        sqlx::query(
            "UPDATE mm_ad_impressions i SET watch_duration_secs = LEAST($2, c.duration_secs) \
             FROM mm_ad_creatives c \
             WHERE c.id = i.ad_id AND i.impression_token = $1 AND i.sfu_revoked_at IS NOT NULL",
        )
        .bind(impression_token)
        .bind(secs)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record one player viewability heartbeat.
    ///
    /// The MRC rule is judged in Rust ([`crate::viewability::meets_mrc_viewable`]);
    /// SQL only stamps `viewable_at` once (first qualifying signal) and tracks
    /// the running coverage maximum. A heartbeat that does not qualify still
    /// records coverage/audibility — the impression stays served, counted in
    /// `impressions` but never in `viewables`.
    /// `audible` is `None` when the heartbeat omits it: the stored value is
    /// kept (`COALESCE`), never defaulted, so a partial heartbeat cannot
    /// clobber an earlier report.
    pub async fn record_viewability(
        &self,
        impression_token: &str,
        coverage_pct: f32,
        audible: Option<bool>,
        continuous_visible_secs: f32,
    ) -> Result<(), sqlx::Error> {
        let signal = crate::viewability::ViewabilitySignal {
            coverage_pct,
            audible: audible.unwrap_or(false),
            continuous_visible_secs,
        };
        let s = signal.clamped();
        let qualifies = crate::viewability::meets_mrc_viewable(signal);
        sqlx::query(
            "UPDATE mm_ad_impressions SET \
                 max_coverage_pct = GREATEST(COALESCE(max_coverage_pct, 0.0), $2), \
                 audio_audible = COALESCE($3, audio_audible), \
                 viewable_at = CASE WHEN $4 AND viewable_at IS NULL THEN now() ELSE viewable_at END \
             WHERE impression_token = $1",
        )
        .bind(impression_token)
        .bind(s.coverage_pct)
        .bind(audible)
        .bind(qualifies)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Client-reported playback position, the fallback where the server cannot
    /// attest (no billable switch). Keeps the furthest point reported, clamped
    /// to the creative's length. Never touches an attested impression.
    pub async fn record_client_position(
        &self,
        impression_token: &str,
        position_secs: i32,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE mm_ad_impressions i SET watch_duration_secs = \
                 GREATEST(COALESCE(i.watch_duration_secs, 0), LEAST(GREATEST($2, 0), c.duration_secs)) \
             FROM mm_ad_creatives c \
             WHERE c.id = i.ad_id AND i.impression_token = $1 AND i.sfu_revoked_at IS NULL",
        )
        .bind(impression_token)
        .bind(position_secs)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Delivery counts for one creative, or the whole platform with `None`.
    ///
    /// An impression is a billable switch (`sfu_revoked_at` set, MD1), not a
    /// decision. Completions, skips, clicks and watch time are counted among
    /// impressions only, so the rates derived from them stay rates.
    pub async fn delivery_stats(&self, ad_id: Option<&str>) -> Result<DeliveryStats, sqlx::Error> {
        sqlx::query_as::<_, DeliveryStats>(
            "SELECT \
                 COUNT(*) AS decisions, \
                 COUNT(*) FILTER (WHERE sfu_revoked_at IS NOT NULL) AS impressions, \
                 COUNT(*) FILTER (WHERE sfu_revoked_at IS NOT NULL AND completed_at IS NOT NULL) AS completions, \
                 COUNT(*) FILTER (WHERE sfu_revoked_at IS NOT NULL AND skipped_at IS NOT NULL) AS skips, \
                 COUNT(*) FILTER (WHERE sfu_revoked_at IS NOT NULL AND clicked_at IS NOT NULL) AS clicks, \
                 COUNT(*) FILTER (WHERE sfu_revoked_at IS NOT NULL AND viewable_at IS NOT NULL) AS viewables, \
                 (AVG(watch_duration_secs) FILTER (WHERE sfu_revoked_at IS NOT NULL))::float8 AS avg_watch_secs \
             FROM mm_ad_impressions \
             WHERE $1::text IS NULL OR ad_id = $1",
        )
        .bind(ad_id)
        .fetch_one(&self.pool)
        .await
    }

    /// Get impression by token.
    pub async fn get_by_token(
        &self,
        token: &str,
    ) -> Result<Option<AdImpression>, sqlx::Error> {
        let row = sqlx::query_as::<_, ImpressionRow>(
            "SELECT * FROM mm_ad_impressions WHERE impression_token = $1",
        )
        .bind(token)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(Into::into))
    }

    /// Whether the viewer is in an ad break on this stream: an ad was decided for them that
    /// has not been reported as completed, skipped or failed. An app that was closed during
    /// an ad reports nothing, so a break counts for at most five minutes.
    pub async fn has_active_ad_break(
        &self,
        stream_id: &str,
        viewer_user_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM mm_ad_impressions \
             WHERE stream_id = $1 AND viewer_user_id = $2 \
             AND completed_at IS NULL AND skipped_at IS NULL AND error_at IS NULL \
             AND decided_at > now() - interval '5 minutes'",
        )
        .bind(stream_id)
        .bind(viewer_user_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(count > 0)
    }

    /// List impressions for an ad (for advertiser audit).
    pub async fn list_by_ad(
        &self,
        ad_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<AdImpression>, sqlx::Error> {
        let rows = sqlx::query_as::<_, ImpressionRow>(
            "SELECT * FROM mm_ad_impressions WHERE ad_id = $1 ORDER BY decided_at DESC LIMIT $2 OFFSET $3",
        )
        .bind(ad_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }
}

#[derive(sqlx::FromRow)]
struct ImpressionRow {
    id: String,
    impression_token: String,
    ad_id: String,
    stream_id: String,
    viewer_user_id: String,
    slot: String,
    owner_type: String,
    decided_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    skipped_at: Option<DateTime<Utc>>,
    clicked_at: Option<DateTime<Utc>>,
    error_at: Option<DateTime<Utc>>,
    watch_duration_secs: Option<i32>,
    quartile_reached: i32,
    viewport_visible: Option<bool>,
    audio_audible: Option<bool>,
    viewable_at: Option<DateTime<Utc>>,
    max_coverage_pct: Option<f32>,
    sfu_revoked_at: Option<DateTime<Utc>>,
    sfu_restored_at: Option<DateTime<Utc>>,
    challenge_nonce: Option<String>,
    viewer_secret: Option<String>,
}

impl From<ImpressionRow> for AdImpression {
    fn from(r: ImpressionRow) -> Self {
        Self {
            id: r.id,
            impression_token: r.impression_token,
            ad_id: r.ad_id,
            stream_id: r.stream_id,
            viewer_user_id: r.viewer_user_id,
            slot: r.slot,
            owner_type: r.owner_type,
            decided_at: r.decided_at,
            started_at: r.started_at,
            completed_at: r.completed_at,
            skipped_at: r.skipped_at,
            clicked_at: r.clicked_at,
            error_at: r.error_at,
            watch_duration_secs: r.watch_duration_secs,
            quartile_reached: r.quartile_reached,
            viewport_visible: r.viewport_visible,
            audio_audible: r.audio_audible,
            viewable_at: r.viewable_at,
            max_coverage_pct: r.max_coverage_pct,
            sfu_revoked_at: r.sfu_revoked_at,
            sfu_restored_at: r.sfu_restored_at,
            challenge_nonce: r.challenge_nonce,
            viewer_secret: r.viewer_secret,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AdEvent;

    /// `/ads/events` ends the ad on skip or completion, and its own doc names the
    /// short forms. Rejecting them here answered 400 before the switch-back ran.
    #[test]
    fn the_short_skip_and_complete_forms_parse() {
        assert_eq!(AdEvent::from_str("skip"), Some(AdEvent::Skipped));
        assert_eq!(AdEvent::from_str("complete"), Some(AdEvent::Completed));
    }

    #[test]
    fn the_long_forms_every_shipped_client_sends_still_parse() {
        assert_eq!(AdEvent::from_str("skipped"), Some(AdEvent::Skipped));
        assert_eq!(AdEvent::from_str("completed"), Some(AdEvent::Completed));
    }

    #[test]
    fn the_viewability_heartbeat_parses_and_round_trips() {
        assert_eq!(AdEvent::from_str("viewability"), Some(AdEvent::Viewability));
        assert_eq!(AdEvent::Viewability.as_str(), "viewability");
    }
}
