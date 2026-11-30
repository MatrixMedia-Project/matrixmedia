-- V068: stream pause mark. A paused stream stays status='active'; the mark
-- records since when and why (host pressed pause, or the publisher went away).
ALTER TABLE mm_streams ADD COLUMN IF NOT EXISTS paused_since TIMESTAMPTZ;
ALTER TABLE mm_streams ADD COLUMN IF NOT EXISTS pause_reason TEXT CHECK (pause_reason IN ('host','publisher_gone'));
CREATE INDEX IF NOT EXISTS mm_streams_paused ON mm_streams (paused_since) WHERE paused_since IS NOT NULL;
-- LAST statement: the adoption probe keys on this table.
CREATE TABLE IF NOT EXISTS mm_stream_pause_applied (
    id BOOLEAN PRIMARY KEY DEFAULT true CHECK (id), applied_at TIMESTAMPTZ NOT NULL DEFAULT now());
