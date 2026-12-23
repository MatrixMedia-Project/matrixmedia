-- deploy/sql/mm_caption_worker_role.sql
-- mm-caption-worker's database identity. The worker opens video files from users with ffmpeg,
-- so it gets the few columns it needs and nothing else.
-- Idempotent. ensure_caption_role (deploy/lib/up.sh) runs it at every install, upgrade and
-- restore, once mm-core has migrated, and sets the password afterwards.
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'mm_caption_worker') THEN
        CREATE ROLE mm_caption_worker LOGIN;
    END IF;
END $$;

-- The worker's pool has 4 connections; twice that covers a restart that overlaps the old
-- process. A leak must not be able to starve mm-core of connections.
ALTER ROLE mm_caption_worker CONNECTION LIMIT 8;
GRANT USAGE ON SCHEMA public TO mm_caption_worker;
-- Where the recording is.
GRANT SELECT (id, storage_key) ON mm_recordings TO mm_caption_worker;
-- The queue: read it, and set the outcome of a job. The claim's FOR UPDATE needs UPDATE on
-- one column, which this is.
GRANT SELECT ON mm_recording_captions TO mm_caption_worker;
GRANT UPDATE (status, error, updated_at) ON mm_recording_captions TO mm_caption_worker;
-- The worker runs no migrations. Revoking on every run keeps it that way.
REVOKE ALL ON mm_schema_migrations FROM mm_caption_worker;
