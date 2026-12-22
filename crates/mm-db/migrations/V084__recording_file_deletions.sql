-- V084: files of deleted recordings that the media server still has to delete.
--
-- A recording's files are on mm-switch, which may be down, or still making the MP4, when the
-- recording is deleted. The row is written together with the 'deleted' status and removed once
-- mm-switch has confirmed that the files are gone (see mm_api::recording_files).
--
-- Recordings deleted before this migration get no row: their files are left alone.
--
-- LAST on purpose: the adoption probe in run_pg_migrations keys on this table (see
-- migration_registry_tests).

CREATE TABLE IF NOT EXISTS mm_recording_file_deletions (
    recording_id    TEXT PRIMARY KEY,
    requested_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts        INT NOT NULL DEFAULT 0,
    last_attempt_at TIMESTAMPTZ,
    last_error      TEXT
);
