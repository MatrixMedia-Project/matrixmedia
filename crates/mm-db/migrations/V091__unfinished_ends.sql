-- V091: ends of broadcasts that have begun and are not finished. The row comes with the write
-- that ends the stream and goes when everybody has been told. One that is still here when
-- mm-core starts was cut off by the stop before it, and is finished then (mm-api's
-- `stream_lifecycle`).
--
-- LAST on purpose: mm-db's adoption probe keys on the newest migration's LAST statement being a
-- `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests).
CREATE TABLE IF NOT EXISTS mm_unfinished_ends (
    stream_id TEXT PRIMARY KEY REFERENCES mm_streams(id) ON DELETE CASCADE,
    begun_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    withhold  BOOLEAN NOT NULL,              -- its recordings are hidden and not announced
    reason    TEXT,                          -- why it ended, for the viewers
    sent      TEXT[] NOT NULL DEFAULT '{}'   -- the messages that are out, so none goes twice
);
