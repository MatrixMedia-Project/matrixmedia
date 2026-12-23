//! Migration V085 clears the links of existing ads by the rule new ones are stored under
//! ([`mm_ads::clean_click_through`]), as far as SQL can tell, and keeps what it removed.
//!
//! Its own test binary: re-applying a migration works on every ad in the database, and
//! cargo runs test binaries one after the other.

use mm_ads::clean_click_through;
use mm_db::test_support::require_or_try_pool;
use sqlx::PgPool;

/// What an ad could have been stored with, and whether V085 leaves it.
const LINKS: [(&str, bool); 29] = [
    ("https://a.example", true),
    ("HTTPS://A.example/Path?q=%20#top", true),
    ("https://m\u{fc}nchen.example/stra\u{df}e", true),
    ("https://a.example:8443/x", true),
    ("https://[2001:db8::1]:8443/", true),
    ("https://a.example/@:8443/", true),
    ("https://a.example?u@:8443", true),
    ("https://user:word@a.example/", true),
    ("https://:word@a.example/", true),
    ("https://a@:b@a.example/", true),
    ("http://a.example/landing", false),
    ("javascript:alert(1)", false),
    ("data:text/html,x", false),
    ("a.example", false),
    ("https:a.example", false),
    ("https://", false),
    ("https:///a.example", false),
    ("https://?q", false),
    ("https://:8443/x", false),
    ("https://:8443", false),
    ("https://:", false),
    ("https://@/x", false),
    ("https://user:word@/x", false),
    ("https://user:word@:8443/x", false),
    ("https://a@b@:8443", false),
    (" https://a.example", false),
    ("https://a.example/a b", false),
    ("https://a.example/a\nb", false),
    ("https://a.example/\u{7f}", false),
];

/// Links only a URL parser refuses. V085 leaves them, and the server does not hand them out.
const LEFT: [&str; 3] = [
    "https://a.example:port/",
    "https://a.example:99999/",
    "https://a%2fb.example/",
];

async fn ad(pool: &PgPool, tag: &str, link: Option<&str>) -> String {
    let id = format!("{tag}-{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO mm_ad_creatives (id, owner_type, owner_id, title, placement, duration_secs,
                                      storage_key, file_size_bytes, click_through_url, status, updated_at)
         VALUES ($1, 'creator', '@a:hs', 'link', 'any', 15, 'k', 0, $2, 'ready', now() - interval '1 day')",
    )
    .bind(&id)
    .bind(link)
    .execute(pool)
    .await
    .expect("seed an ad");
    id
}

/// (the ad's link, whether the ad was touched, the links kept for it)
async fn read(pool: &PgPool, id: &str) -> (Option<String>, bool, Vec<String>) {
    let (link, touched) = sqlx::query_as(
        "SELECT click_through_url, updated_at > now() - interval '1 hour' FROM mm_ad_creatives WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("the ad stays");
    let kept = sqlx::query_scalar(
        "SELECT click_through_url FROM mm_ad_removed_links WHERE creative_id = $1 ORDER BY removed_at",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .expect("read the kept links");
    (link, touched, kept)
}

/// The state before V085: it is not recorded as applied.
async fn apply_v085(pool: &PgPool) {
    sqlx::query("DELETE FROM mm_schema_migrations WHERE name = 'V085_ad_link_cleanup'")
        .execute(pool)
        .await
        .expect("forget V085");
    mm_db::run_pg_migrations(pool).await.expect("apply V085");
}

#[tokio::test]
async fn links_that_are_not_https_are_removed_and_kept_aside() {
    let Some(pool) = require_or_try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    mm_db::run_pg_migrations(&pool).await.expect("migrations");
    let tag = format!("link-{}", uuid::Uuid::new_v4().simple());

    let at_limit = format!("https://a.example/{}", "\u{e9}".repeat((2048 - 18) / 2));
    let over_limit = format!("{at_limit}x");
    assert_eq!((at_limit.len(), over_limit.len()), (2048, 2049));
    // Every space and control character there is, the no-break space included. Postgres stores
    // no NUL.
    let spaced: Vec<String> = ('\u{1}'..=char::MAX)
        .filter(|c| c.is_whitespace() || c.is_control())
        .map(|c| format!("https://a.example/{c}"))
        .collect();
    assert!(spaced.iter().any(|link| link.ends_with('\u{a0}')));
    let mut links = LINKS.to_vec();
    links.extend([(at_limit.as_str(), true), (over_limit.as_str(), false)]);
    links.extend(spaced.iter().map(|link| (link.as_str(), false)));

    let mut seeded = vec![];
    for (link, stays) in links {
        assert_eq!(clean_click_through(link).is_some(), stays, "the server's own rule: {link:?}");
        seeded.push((ad(&pool, &tag, Some(link)).await, link, stays));
    }
    let none = ad(&pool, &tag, None).await;
    let empty = ad(&pool, &tag, Some("")).await;
    let mut left = vec![];
    for link in LEFT {
        assert_eq!(clean_click_through(link), None, "{link:?}");
        left.push((ad(&pool, &tag, Some(link)).await, link));
    }

    apply_v085(&pool).await;
    for (id, link, stays) in &seeded {
        let want = if *stays {
            (Some(link.to_string()), false, vec![])
        } else {
            (None, true, vec![link.to_string()])
        };
        assert_eq!(read(&pool, id).await, want, "{link:?}");
    }
    assert_eq!(read(&pool, &none).await, (None, false, vec![]));
    assert_eq!(read(&pool, &empty).await, (None, true, vec![]), "an empty text is no link to ask about");
    for (id, link) in &left {
        assert_eq!(read(&pool, id).await, (Some(link.to_string()), false, vec![]));
    }

    // Applied again, as after a crash before it was recorded: nothing is lost or kept twice.
    let (id, link, _) = seeded.iter().find(|(_, _, stays)| !stays).expect("a removed link");
    apply_v085(&pool).await;
    assert_eq!(read(&pool, id).await, (None, true, vec![link.to_string()]));

    sqlx::query("DELETE FROM mm_ad_creatives WHERE id LIKE $1 || '-%'")
        .bind(&tag)
        .execute(&pool)
        .await
        .expect("clean up");
}
