//! The TV a person has approved (V100): one for each person, for one broadcast at a time.
//!
//! The row is the permission. All times are the database's, so that two servers, or one whose
//! clock was set, never disagree about how long a TV has been silent.
//!
//! Every question here ends after [`LIMIT`], and PostgreSQL itself ends it. Every TV asks every
//! ten seconds and nobody else needs this table: should it be locked for long, a question that is
//! only given up here would go on there and keep its connection, until none is left for anybody.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};

/// See the top of this file.
const LIMIT: &str = "SET LOCAL statement_timeout = '2s'";

async fn limited(pool: &PgPool) -> sqlx::Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query(LIMIT).execute(&mut *tx).await?;
    Ok(tx)
}

/// What is stored for a TV that was refused, in the place of what it says itself.
pub const NO_ACCESS: &str = "no_access";

/// A TV and what it was approved for. Its secret is not in here, and nobody gets it from here.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Tv {
    pub user_id: String,
    pub stream_id: String,
    pub viewer_id: String,
    pub name: String,
    pub host_name: String,
    /// What the TV said last, or [`NO_ACCESS`].
    pub shows: String,
    pub approved_at: DateTime<Utc>,
    /// So long it has neither asked nor been on the list of a media server.
    pub silent_secs: f64,
    // The broadcast, as it is now.
    pub room_id: String,
    pub host_user_id: String,
    pub title: Option<String>,
    pub media_type: String,
    pub encrypted: bool,
    pub active: bool,
    pub paused: bool,
}

impl Tv {
    /// Is there still a page that can go on to another broadcast? One that has heard its last word
    /// closes, and one that nobody has heard of for `silent` may be somebody else's by now.
    fn can_go_on(&self, silent: Duration) -> bool {
        self.active && self.shows != NO_ACCESS && self.silent_secs <= silent.as_secs_f64()
    }
}

const TV: &str = "
    SELECT t.user_id, t.stream_id, t.viewer_id, t.name, t.host_name, t.shows, t.approved_at,
           EXTRACT(EPOCH FROM now() - t.seen_at)::FLOAT8 AS silent_secs,
           r.matrix_room_id AS room_id, s.host_user_id, s.title, s.media_type, s.e2ee_enabled AS encrypted,
           s.status = 'active' AS active, s.paused_since IS NOT NULL AS paused
      FROM mm_tvs t
      JOIN mm_streams s ON s.id = t.stream_id
      JOIN mm_rooms r ON r.id = s.room_id";

/// What a person approves.
#[derive(Debug)]
pub struct NewTv<'a> {
    pub user_id: &'a str,
    pub stream_id: &'a str,
    /// Used only when something changes.
    pub viewer_id: &'a str,
    /// `None`: the TV the person already has, if it was heard of in the last [`Self::silent`].
    pub secret_hash: Option<&'a [u8; 32]>,
    pub silent: Duration,
    /// Empty: what is known already stays, if it is still about the same TV.
    pub name: &'a str,
    /// The same, if it is still the same broadcast.
    pub host_name: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approved {
    /// This TV had this broadcast already.
    Same,
    /// `old_viewer` is out and has to be hung up on.
    New { old_viewer: Option<String> },
    /// The person named no TV, and has none that could go on.
    NoTv,
    /// Somebody else has approved this TV.
    NotYours,
}

/// What [`approve`] would refuse now, without changing anything.
pub async fn refused(pool: &PgPool, new: &NewTv<'_>) -> sqlx::Result<Option<Approved>> {
    Ok(match new.secret_hash {
        None => {
            let own = of_person(pool, new.user_id).await?;
            (!own.is_some_and(|tv| tv.can_go_on(new.silent))).then_some(Approved::NoTv)
        }
        Some(hash) => {
            let tv = of_secret(pool, hash).await?;
            tv.is_some_and(|tv| tv.user_id != new.user_id).then_some(Approved::NotYours)
        }
    })
}

/// Approvals of one person take turns. The lock is on their name, because at first there is no
/// row to lock.
pub async fn approve(pool: &PgPool, new: &NewTv<'_>) -> sqlx::Result<Approved> {
    let mut tx = limited(pool).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('mm_tvs ' || $1, 0))")
        .bind(new.user_id)
        .execute(&mut *tx)
        .await?;
    let old_hash: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT secret_hash FROM mm_tvs WHERE user_id = $1 FOR UPDATE")
            .bind(new.user_id)
            .fetch_optional(&mut *tx)
            .await?;
    let old: Option<Tv> = sqlx::query_as(&format!("{TV} WHERE t.user_id = $1"))
        .bind(new.user_id)
        .fetch_optional(&mut *tx)
        .await?;
    let hash = match (new.secret_hash, &old_hash, &old) {
        (Some(hash), ..) => hash.to_vec(),
        (None, Some(hash), Some(tv)) if tv.can_go_on(new.silent) => hash.clone(),
        (None, ..) => return Ok(Approved::NoTv),
    };
    let same_tv = old.as_ref().filter(|_| old_hash.as_ref() == Some(&hash));
    let same = same_tv.filter(|tv| tv.stream_id == new.stream_id);
    let or = |new: &str, known: Option<&String>| match known {
        Some(known) if new.is_empty() => known.clone(),
        _ => new.to_string(),
    };
    let name = or(new.name, same_tv.map(|tv| &tv.name));
    let host_name = or(new.host_name, same.map(|tv| &tv.host_name));
    if same.is_some() {
        sqlx::query(
            "UPDATE mm_tvs SET name = $2, host_name = $3, seen_at = now(),
                               shows = CASE WHEN shows = $4 THEN 'connecting' ELSE shows END
              WHERE user_id = $1",
        )
        .bind(new.user_id)
        .bind(name)
        .bind(host_name)
        .bind(NO_ACCESS)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(Approved::Same);
    }
    let stored = sqlx::query(
        "INSERT INTO mm_tvs (user_id, stream_id, viewer_id, secret_hash, name, host_name)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (user_id) DO UPDATE SET
             stream_id = EXCLUDED.stream_id, viewer_id = EXCLUDED.viewer_id,
             secret_hash = EXCLUDED.secret_hash, name = EXCLUDED.name,
             host_name = EXCLUDED.host_name, shows = 'connecting', approved_at = now(), seen_at = now()",
    )
    .bind(new.user_id)
    .bind(new.stream_id)
    .bind(new.viewer_id)
    .bind(hash)
    .bind(name)
    .bind(host_name)
    .execute(&mut *tx)
    .await;
    match stored {
        Ok(_) => tx.commit().await?,
        Err(e) if e.as_database_error().is_some_and(|e| e.constraint() == Some("mm_tvs_secret_hash_key")) => {
            return Ok(Approved::NotYours);
        }
        Err(e) => return Err(e),
    }
    Ok(Approved::New { old_viewer: old.map(|tv| tv.viewer_id) })
}

pub async fn of_person(pool: &PgPool, user_id: &str) -> sqlx::Result<Option<Tv>> {
    let mut tx = limited(pool).await?;
    sqlx::query_as(&format!("{TV} WHERE t.user_id = $1")).bind(user_id).fetch_optional(&mut *tx).await
}

pub async fn of_secret(pool: &PgPool, secret_hash: &[u8; 32]) -> sqlx::Result<Option<Tv>> {
    let mut tx = limited(pool).await?;
    sqlx::query_as(&format!("{TV} WHERE t.secret_hash = $1"))
        .bind(&secret_hash[..])
        .fetch_optional(&mut *tx)
        .await
}

/// The TV asks how things stand, and says what it `shows` of the broadcast `of`. That counts only
/// while it still has this one: the person may have sent it another meanwhile. The answer has what
/// it said before.
pub async fn asked(
    pool: &PgPool,
    secret_hash: &[u8; 32],
    shows: &str,
    of: Option<&str>,
) -> sqlx::Result<Option<Tv>> {
    let mut tx = limited(pool).await?;
    let tv = sqlx::query_as(&format!(
        "WITH asked AS (UPDATE mm_tvs
                           SET seen_at = now(),
                               shows = CASE WHEN stream_id = $3 AND shows <> $4 THEN $2
                                            ELSE shows END
                         WHERE secret_hash = $1
                        RETURNING user_id)
         {TV} JOIN asked ON asked.user_id = t.user_id"
    ))
    .bind(&secret_hash[..])
    .bind(shows)
    .bind(of)
    .bind(NO_ACCESS)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(tv)
}

/// Store for the TV what its person is told about it.
pub async fn says(pool: &PgPool, viewer_id: &str, shows: &str) -> sqlx::Result<()> {
    let mut tx = limited(pool).await?;
    sqlx::query("UPDATE mm_tvs SET shows = $2 WHERE viewer_id = $1")
        .bind(viewer_id)
        .bind(shows)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// The page with this secret closes. Returns whom to hang up on.
pub async fn closes(pool: &PgPool, secret_hash: &[u8; 32]) -> sqlx::Result<Option<String>> {
    let mut tx = limited(pool).await?;
    let viewer = sqlx::query_scalar("DELETE FROM mm_tvs WHERE secret_hash = $1 RETURNING viewer_id")
        .bind(&secret_hash[..])
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(viewer)
}

/// The person's TV is out. Returns whom to hang up on.
pub async fn stop(pool: &PgPool, user_id: &str) -> sqlx::Result<Option<String>> {
    let mut tx = limited(pool).await?;
    let viewer = sqlx::query_scalar("DELETE FROM mm_tvs WHERE user_id = $1 RETURNING viewer_id")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(viewer)
}

/// The TVs among these viewer ids.
pub async fn among(pool: &PgPool, viewers: &[&str]) -> sqlx::Result<Vec<Tv>> {
    if viewers.is_empty() {
        return Ok(Vec::new());
    }
    let mut tx = limited(pool).await?;
    sqlx::query_as(&format!("{TV} WHERE t.viewer_id = ANY($1)")).bind(viewers).fetch_all(&mut *tx).await
}

/// The TVs that are there: those among `listed`, and those heard of in the last `silent`. A TV that
/// is just connecting again, or that cannot show the broadcast now, is on no list.
pub async fn there(pool: &PgPool, listed: &[&str], silent: Duration) -> sqlx::Result<Vec<Tv>> {
    let mut tx = limited(pool).await?;
    sqlx::query_as(&format!(
        "{TV} WHERE t.viewer_id = ANY($1) OR t.seen_at > now() - make_interval(secs => $2)"
    ))
    .bind(listed)
    .bind(silent.as_secs_f64())
    .fetch_all(&mut *tx)
    .await
}

/// Does a TV of `user_id` play the broadcast? One that is `silent` for longer does not count.
pub async fn plays_for(
    pool: &PgPool,
    user_id: &str,
    stream_id: &str,
    silent: Duration,
) -> sqlx::Result<bool> {
    let mut tx = limited(pool).await?;
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mm_tvs
                         WHERE user_id = $1 AND stream_id = $2
                           AND seen_at > now() - make_interval(secs => $3))",
    )
    .bind(user_id)
    .bind(stream_id)
    .bind(silent.as_secs_f64())
    .fetch_one(&mut *tx)
    .await
}

/// A media server lists these viewers. Returns how many of them are TVs.
pub async fn seen(pool: &PgPool, viewers: &[&str]) -> sqlx::Result<u64> {
    if viewers.is_empty() {
        return Ok(0);
    }
    let mut tx = limited(pool).await?;
    let done = sqlx::query("UPDATE mm_tvs SET seen_at = now() WHERE viewer_id = ANY($1)")
        .bind(viewers)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(done.rows_affected())
}

/// Every TV is out. Returns whom to hang up on.
pub async fn forget_all(pool: &PgPool) -> sqlx::Result<Vec<String>> {
    let mut tx = limited(pool).await?;
    let viewers = sqlx::query_scalar("DELETE FROM mm_tvs RETURNING viewer_id").fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(viewers)
}

/// Forget the TVs that have been silent for `gone` (`None`: nobody could have heard of them), and
/// those whose broadcast has been over for `over`: until then a TV can still hear that it is.
/// Returns how many.
pub async fn tidy(pool: &PgPool, gone: Option<Duration>, over: Duration) -> sqlx::Result<u64> {
    let mut tx = limited(pool).await?;
    let done = sqlx::query(
        "DELETE FROM mm_tvs t USING mm_streams s
          WHERE s.id = t.stream_id
            AND (t.seen_at < now() - make_interval(secs => $1)
                 OR (s.status <> 'active'
                     AND COALESCE(s.ended_at, t.seen_at) < now() - make_interval(secs => $2)))",
    )
    .bind(gone.map(|gone| gone.as_secs_f64()))
    .bind(over.as_secs_f64())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(done.rows_affected())
}

/// How many TVs play now, for the metrics.
pub async fn count(pool: &PgPool, silent: Duration) -> sqlx::Result<i64> {
    let mut tx = limited(pool).await?;
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM mm_tvs t JOIN mm_streams s ON s.id = t.stream_id
          WHERE s.status = 'active' AND t.shows IN ('playing', 'paused') AND t.seen_at > now() - make_interval(secs => $1)",
    )
    .bind(silent.as_secs_f64())
    .fetch_one(&mut *tx)
    .await
}
