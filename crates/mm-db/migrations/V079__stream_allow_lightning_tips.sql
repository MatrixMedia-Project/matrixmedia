-- V079: the host's go-live switch "Allow Lightning tips".
--
-- FALSE makes POST /donations refuse the Lightning rail for this stream; card
-- tips are not affected. Streams from before this column, and apps that do not
-- send it, keep Lightning on.
--
-- Re-runnable. LAST on purpose: the adoption probe in run_pg_migrations keys on
-- the marker table this migration's last statement creates.
ALTER TABLE mm_streams ADD COLUMN IF NOT EXISTS allow_lightning_tips BOOLEAN NOT NULL DEFAULT TRUE;

CREATE TABLE IF NOT EXISTS mm_stream_lightning_tips_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
