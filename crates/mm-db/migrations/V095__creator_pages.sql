-- V095: the page of a creator that anybody can open (mm-api's `creator_page`). No row, or
-- `shown = false`: there is no such page. `watch_links`: whoever opens it may also watch what the
-- creator has shared with a link for everybody.
--
-- LAST on purpose: mm-db's adoption probe keys on the newest migration's LAST statement being a
-- `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests).
CREATE TABLE IF NOT EXISTS mm_creator_pages (
    user_id     TEXT PRIMARY KEY,
    shown       BOOLEAN NOT NULL DEFAULT FALSE,
    watch_links BOOLEAN NOT NULL DEFAULT FALSE,
    about       TEXT NOT NULL DEFAULT '' CHECK (char_length(about) <= 300),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
