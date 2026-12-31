-- V092: the web page somebody names for themselves, on whatever site it is (mm-api's `web_page`,
-- which also checks the address). No row means none. It needs neither payments nor a creator
-- profile, so it has a table of its own.
--
-- LAST on purpose: mm-db's adoption probe keys on the newest migration's LAST statement being a
-- `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests).
CREATE TABLE IF NOT EXISTS mm_web_pages (
    user_id    TEXT PRIMARY KEY,
    url        TEXT NOT NULL CHECK (url LIKE 'https://%'),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
