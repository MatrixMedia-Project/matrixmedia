-- V083: recordings get the strictest tier that applied when they were made.
--
-- Viewers of a recording are checked against mm_recordings.min_tier_level. It used to be a
-- copy of the stream's own column, without the gate on the stream, a gate on the recording
-- and the creator's default for recordings. New recordings are stored with the strictest of
-- these; this brings the existing ones in line.
--
--   * A tier only ever goes up.
--   * Gates count only when they belong to the recording's host.
--   * The creator's default counts only when it was last saved before the recording was made.
--     A default saved later says nothing about older recordings.
--   * Recordings still being made are included: they become ready without another check.
--
-- LAST on purpose: the adoption probe in run_pg_migrations keys on the newest migration's
-- LAST statement being a `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests), so the
-- marker table below stays last.

UPDATE mm_recordings r
   SET min_tier_level = p.new_tier
  FROM (
        SELECT r.id,
               GREATEST(
                   s.min_tier_level,
                   gs.min_tier_level,
                   gr.min_tier_level,
                   CASE WHEN d.updated_at <= r.created_at THEN d.default_recording_min_tier END
               ) AS new_tier
          FROM mm_recordings r
          LEFT JOIN mm_streams s ON s.id = r.stream_id
          LEFT JOIN mm_content_gates gs
                 ON gs.content_type = 'stream' AND gs.content_id = r.stream_id
                AND gs.creator_user_id = r.host_user_id
          LEFT JOIN mm_content_gates gr
                 ON gr.content_type = 'recording' AND gr.content_id = r.id
                AND gr.creator_user_id = r.host_user_id
          LEFT JOIN mm_creator_defaults d ON d.creator_user_id = r.host_user_id
         WHERE r.status <> 'deleted'
       ) p
 WHERE p.id = r.id
   AND p.new_tier > COALESCE(r.min_tier_level, 0);

CREATE TABLE IF NOT EXISTS mm_recording_tier_backfill_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
