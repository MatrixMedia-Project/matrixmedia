-- V088: record broadcasts that come from an encoder (OBS, over WHIP).
--
-- Whoever broadcasts from an app presses record there. An encoder has no such button, so its
-- creator decides once, beside the stream keys. Off until then: no row is off.
--
-- A table of its own rather than columns on mm_creator_defaults, because it also says why the
-- last such broadcast was not recorded. Nobody presses anything, so nobody is there to be told.
--
-- LAST on purpose: mm-db's adoption probe keys on the newest migration's LAST statement being a
-- `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests).
CREATE TABLE IF NOT EXISTS mm_ingest_recording (
    creator_user_id TEXT PRIMARY KEY,
    enabled         BOOLEAN NOT NULL DEFAULT false,
    problem         TEXT,          -- why the last one was not recorded; NULL when it was
    problem_at      TIMESTAMPTZ,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
