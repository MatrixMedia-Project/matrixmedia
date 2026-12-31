//! The web page somebody names for themselves (V092). mm-api's `web_page` checks the address.

use sqlx::PgPool;

/// What `user_id` has entered.
pub async fn own(pool: &PgPool, user_id: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT url FROM mm_web_pages WHERE user_id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await
}

/// What others see of it: nothing while the person is suspended, as somebody is whose Matrix
/// account was found closed (mm-api's `closed_accounts`).
pub async fn shown(pool: &PgPool, user_id: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT url FROM mm_web_pages w
          WHERE user_id = $1
            AND NOT EXISTS (SELECT 1 FROM mm_user_moderation m
                             WHERE m.user_id = w.user_id AND m.suspended)",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
}

/// `None` removes it.
pub async fn set(pool: &PgPool, user_id: &str, url: Option<&str>) -> sqlx::Result<()> {
    let change = match url {
        Some(url) => sqlx::query(
            "INSERT INTO mm_web_pages (user_id, url) VALUES ($1, $2)
             ON CONFLICT (user_id) DO UPDATE SET url = EXCLUDED.url, updated_at = now()",
        )
        .bind(user_id)
        .bind(url),
        None => sqlx::query("DELETE FROM mm_web_pages WHERE user_id = $1").bind(user_id),
    };
    change.execute(pool).await.map(|_| ())
}
