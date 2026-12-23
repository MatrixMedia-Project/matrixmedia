use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

/// Ad placement slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdSlot {
    PreRoll,
    MidRoll,
    PostRoll,
    Any,
}

impl AdSlot {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PreRoll => "pre_roll",
            Self::MidRoll => "mid_roll",
            Self::PostRoll => "post_roll",
            Self::Any => "any",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "pre_roll" => Some(Self::PreRoll),
            "mid_roll" => Some(Self::MidRoll),
            "post_roll" => Some(Self::PostRoll),
            "any" => Some(Self::Any),
            _ => None,
        }
    }

    /// Whether this slot matches a requested slot.
    pub fn matches(&self, requested: AdSlot) -> bool {
        *self == AdSlot::Any || *self == requested
    }
}

/// Who owns the ad creative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerType {
    Creator,
    Platform,
}

impl OwnerType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Creator => "creator",
            Self::Platform => "platform",
        }
    }
}

/// Ad creative status (V044). `status` is the single gate the decision engine reads
/// (`status = 'ready'`); the rules that move it live in `crate::lifecycle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdStatus {
    /// Created; no media uploaded yet.
    Draft,
    /// The first conversion is queued or running; nothing live yet.
    Processing,
    Ready,
    /// The newest conversion failed and nothing converted is live.
    Failed,
    Paused,
    Deleted,
}

impl AdStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Processing => "processing",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Paused => "paused",
            Self::Deleted => "deleted",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Draft, Self::Processing, Self::Ready, Self::Failed, Self::Paused, Self::Deleted]
            .into_iter()
            .find(|v| v.as_str() == s)
    }
}

/// An ad creative (video file + metadata).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdCreative {
    pub id: String,
    pub owner_type: String,
    pub owner_id: String,
    pub title: String,
    pub placement: String,
    pub duration_secs: i32,
    pub storage_key: String,
    pub storage_backend: String,
    pub cdn_url: Option<String>,
    pub mime_type: String,
    pub file_size_bytes: i64,
    pub click_through_url: Option<String>,
    pub categories: serde_json::Value,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The longest link an ad may carry, in bytes.
pub const MAX_CLICK_THROUGH_BYTES: usize = 2048;

/// `raw`, when it is a link an ad may send viewers to: `https://` and a host, no spaces or
/// control characters, at most [`MAX_CLICK_THROUGH_BYTES`]. Else `None`.
///
/// Asked where a link is stored and again where one is handed out, so an ad whose link was
/// stored before links were checked plays without it. Migration V085 cleared such links as far
/// as SQL can tell them.
pub fn clean_click_through(raw: &str) -> Option<&str> {
    // Both are checked, the text as it is stored and the URL it is read as.
    let (scheme, rest) = raw.split_at_checked("https://".len())?;
    let written_out = scheme.eq_ignore_ascii_case("https://")
        && !rest.starts_with('/')
        && raw.len() <= MAX_CLICK_THROUGH_BYTES
        && !raw.chars().any(|c| c.is_whitespace() || c.is_control());
    let url = reqwest::Url::parse(raw).ok()?;
    let is_https = url.scheme() == "https" && url.host_str().is_some_and(|h| !h.is_empty());
    (written_out && is_https).then_some(raw)
}

/// Service for CRUD operations on ad creatives.
pub struct CreativeService {
    pool: PgPool,
}

impl CreativeService {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The pool the conversion queue shares (`mm_ads::conversion_db` takes `&PgPool`).
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Creatives an owner still has (anything but deleted), for `advertising.max_ads_per_creator`.
    pub async fn count_live_by_owner(&self, owner_type: &str, owner_id: &str) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT count(*) FROM mm_ad_creatives WHERE owner_type = $1 AND owner_id = $2 AND status <> 'deleted'",
        )
        .bind(owner_type)
        .bind(owner_id)
        .fetch_one(&self.pool)
        .await
    }

    pub async fn create(&self, creative: &AdCreative) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO mm_ad_creatives (id, owner_type, owner_id, title, placement, duration_secs, \
             storage_key, storage_backend, cdn_url, mime_type, file_size_bytes, click_through_url, \
             categories, status, created_at, updated_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)",
        )
        .bind(&creative.id)
        .bind(&creative.owner_type)
        .bind(&creative.owner_id)
        .bind(&creative.title)
        .bind(&creative.placement)
        .bind(creative.duration_secs)
        .bind(&creative.storage_key)
        .bind(&creative.storage_backend)
        .bind(&creative.cdn_url)
        .bind(&creative.mime_type)
        .bind(creative.file_size_bytes)
        .bind(&creative.click_through_url)
        .bind(&creative.categories)
        .bind(&creative.status)
        .bind(creative.created_at)
        .bind(creative.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get(&self, id: &str) -> Result<Option<AdCreative>, sqlx::Error> {
        let row = sqlx::query_as::<_, AdCreativeRow>(
            "SELECT * FROM mm_ad_creatives WHERE id = $1 AND status != 'deleted'",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(Into::into))
    }

    /// Like `get`, but a deleted creative is returned too (for callers that must tell
    /// "deleted" from "never existed").
    pub async fn get_any(&self, id: &str) -> Result<Option<AdCreative>, sqlx::Error> {
        let row = sqlx::query_as::<_, AdCreativeRow>("SELECT * FROM mm_ad_creatives WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(Into::into))
    }

    pub async fn list_by_owner(
        &self,
        owner_type: &str,
        owner_id: &str,
    ) -> Result<Vec<AdCreative>, sqlx::Error> {
        let rows = sqlx::query_as::<_, AdCreativeRow>(
            "SELECT * FROM mm_ad_creatives WHERE owner_type = $1 AND owner_id = $2 AND status != 'deleted' \
             ORDER BY created_at DESC",
        )
        .bind(owner_type)
        .bind(owner_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// List all ready ads matching a placement slot.
    pub async fn list_ready_for_slot(
        &self,
        owner_type: &str,
        owner_id: Option<&str>,
        placement: &str,
    ) -> Result<Vec<AdCreative>, sqlx::Error> {
        let rows = if let Some(oid) = owner_id {
            sqlx::query_as::<_, AdCreativeRow>(
                "SELECT * FROM mm_ad_creatives \
                 WHERE owner_type = $1 AND owner_id = $2 AND status = 'ready' \
                 AND (placement = $3 OR placement = 'any') \
                 ORDER BY created_at DESC",
            )
            .bind(owner_type)
            .bind(oid)
            .bind(placement)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query_as::<_, AdCreativeRow>(
                "SELECT * FROM mm_ad_creatives \
                 WHERE owner_type = $1 AND status = 'ready' \
                 AND (placement = $2 OR placement = 'any') \
                 ORDER BY created_at DESC",
            )
            .bind(owner_type)
            .bind(placement)
            .fetch_all(&self.pool)
            .await?
        };
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// List ALL ads (admin view) regardless of owner.
    pub async fn list_all(&self, limit: i64) -> Result<Vec<AdCreative>, sqlx::Error> {
        let rows = sqlx::query_as::<_, AdCreativeRow>(
            "SELECT * FROM mm_ad_creatives WHERE status != 'deleted' ORDER BY created_at DESC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// Partial update of an ad creative. Only non-None fields are updated; an empty
    /// `click_through_url` removes the link. A deleted creative is never touched. Returns the rows changed: 0 when the id is unknown or the creative is deleted.
    pub async fn update(
        &self,
        id: &str,
        title: Option<&str>,
        placement: Option<&str>,
        status: Option<&str>,
        click_through_url: Option<&str>,
        categories: Option<&serde_json::Value>,
        duration_secs: Option<i32>,
        cdn_url: Option<&str>,
        file_size_bytes: Option<i64>,
        mime_type: Option<&str>,
    ) -> Result<u64, sqlx::Error> {
        // Build dynamic SET clauses. Simple approach: always update all fields
        // using COALESCE to keep existing values when new value is NULL.
        let done = sqlx::query(
            "UPDATE mm_ad_creatives SET \
             title = COALESCE($2, title), \
             placement = COALESCE($3, placement), \
             status = COALESCE($4, status), \
             click_through_url = CASE WHEN $5 = '' THEN NULL ELSE COALESCE($5, click_through_url) END, \
             categories = COALESCE($6, categories), \
             duration_secs = COALESCE($7, duration_secs), \
             cdn_url = COALESCE($8, cdn_url), \
             file_size_bytes = COALESCE($9, file_size_bytes), \
             mime_type = COALESCE($10, mime_type), \
             updated_at = now() \
             WHERE id = $1 AND status <> 'deleted'",
        )
        .bind(id)
        .bind(title)
        .bind(placement)
        .bind(status)
        .bind(click_through_url)
        .bind(categories)
        .bind(duration_secs)
        .bind(cdn_url)
        .bind(file_size_bytes)
        .bind(mime_type)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }
}

// Internal row type for sqlx mapping.
#[derive(sqlx::FromRow)]
struct AdCreativeRow {
    id: String,
    owner_type: String,
    owner_id: String,
    title: String,
    placement: String,
    duration_secs: i32,
    storage_key: String,
    storage_backend: String,
    cdn_url: Option<String>,
    mime_type: String,
    file_size_bytes: i64,
    click_through_url: Option<String>,
    categories: serde_json::Value,
    status: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl From<AdCreativeRow> for AdCreative {
    fn from(r: AdCreativeRow) -> Self {
        Self {
            id: r.id,
            owner_type: r.owner_type,
            owner_id: r.owner_id,
            title: r.title,
            placement: r.placement,
            duration_secs: r.duration_secs,
            storage_key: r.storage_key,
            storage_backend: r.storage_backend,
            cdn_url: r.cdn_url,
            mime_type: r.mime_type,
            file_size_bytes: r.file_size_bytes,
            click_through_url: r.click_through_url,
            categories: r.categories,
            status: r.status,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

#[cfg(test)]
mod click_through_tests {
    use super::{MAX_CLICK_THROUGH_BYTES, clean_click_through};

    #[test]
    fn an_https_link_with_a_host_is_kept_as_it_was_written() {
        let longest = format!("https://a.example/{}", "x".repeat(MAX_CLICK_THROUGH_BYTES - 18));
        assert_eq!(longest.len(), MAX_CLICK_THROUGH_BYTES);
        for link in [
            "https://a.example",
            "HTTPS://A.example/Path",
            "https://a.example:8443/p?q=%20&r=1#top",
            "https://m\u{fc}nchen.example/stra\u{df}e",
            "https://[2001:db8::1]/",
            longest.as_str(),
        ] {
            assert_eq!(clean_click_through(link), Some(link));
        }
    }

    #[test]
    fn anything_else_is_no_link() {
        let too_long = format!("https://a.example/{}", "x".repeat(MAX_CLICK_THROUGH_BYTES - 17));
        for link in [
            "",
            "https",
            "https://",
            "https:///a.example",
            "https://?q",
            "https:a.example",
            "https:\\\\a.example",
            "http://a.example",
            "ftp://a.example",
            "javascript:alert(1)",
            "JavaScript://a.example/%0aalert(1)",
            "data:text/html,x",
            "//a.example",
            "a.example",
            " https://a.example",
            "https://a.example ",
            "https://a.example/a b",
            "https://a.example/a\nb",
            "ht\ttps://a.example",
            "https://a.example/\u{a0}",
            "https://a.example/\u{0}",
            "https://a.example:port",
            "h\u{fc}ttps:/a",
            too_long.as_str(),
        ] {
            assert_eq!(clean_click_through(link), None, "{link:?}");
        }
    }
}
