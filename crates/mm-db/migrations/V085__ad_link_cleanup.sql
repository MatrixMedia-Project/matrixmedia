-- V085: an ad's link is an https link or none.
--
-- mm-core now stores and hands out only links that mm_ads::clean_click_through takes. This
-- clears the ones stored before: every other scheme (http included), links without a host or
-- with spaces or control characters, and links over 2048 bytes. The ads themselves stay and
-- keep playing.
--
-- It clears no link that mm-core takes, but it does not find every link that mm-core refuses:
-- a pattern is no URL parser. A port that is no port number, a host name that is not valid or
-- a missing host next to a backslash are left here. mm-core does not hand such a link out.
--
-- A removed link is kept in mm_ad_removed_links, so that the operator can ask the ad's owner
-- for an https one (docs/operations-runbook.md, "Links Removed from Ads"). An empty text is
-- cleared too and not kept: it never was a link.
--
-- Copying and clearing are one statement: no link is cleared without being kept.
--
-- LAST on purpose: the adoption probe in run_pg_migrations keys on the newest migration's
-- LAST statement being a `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests), so the
-- marker table below stays last. mm_ad_removed_links cannot be the marker: it has to exist
-- before the cleanup.

CREATE TABLE IF NOT EXISTS mm_ad_removed_links (
    creative_id       TEXT NOT NULL REFERENCES mm_ad_creatives(id) ON DELETE CASCADE,
    click_through_url TEXT NOT NULL,
    removed_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (creative_id, removed_at)
);

WITH bad AS (
    SELECT id, click_through_url
      FROM mm_ad_creatives
     WHERE click_through_url !~* '^https://'
        -- No host: nothing, or only a user name ("user@") or a port (":8443"), before the path.
        OR click_through_url ~* '^https://([^/?#\\]*@)?(:[^/?#\\@]*)?([/?#]|$)'
        -- Spaces and control characters, by number: what [[:space:]] and [[:cntrl:]] mean
        -- beyond ASCII depends on the database's locale (the no-break space is often missing).
        OR click_through_url ~ '[\u0001-\u0020\u007f-\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]'
        OR octet_length(click_through_url) > 2048
       FOR UPDATE
), kept AS (
    INSERT INTO mm_ad_removed_links (creative_id, click_through_url)
    SELECT id, click_through_url FROM bad WHERE click_through_url <> ''
)
UPDATE mm_ad_creatives c
   SET click_through_url = NULL, updated_at = now()
  FROM bad
 WHERE c.id = bad.id;

CREATE TABLE IF NOT EXISTS mm_ad_link_cleanup_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
