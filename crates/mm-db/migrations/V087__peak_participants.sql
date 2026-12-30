-- V087: the most seats a stream had at one time, in a field of its own.
--
-- participant_count is the number of seats taken now. Statistics read it as the peak, which was
-- right only as long as a seat was hardly ever given back. Now a viewer's seat is freed when they
-- are gone, so participant_count goes down and the peak needs its own field.
--
-- For the streams there are, participant_count is the best number known: it is what the statistics
-- showed so far.
--
-- Re-runnable. LAST on purpose: the adoption probe in run_pg_migrations keys on the marker table
-- this migration's last statement creates.
ALTER TABLE mm_streams ADD COLUMN IF NOT EXISTS peak_participants INTEGER NOT NULL DEFAULT 0;

UPDATE mm_streams SET peak_participants = participant_count
 WHERE peak_participants < participant_count;

CREATE TABLE IF NOT EXISTS mm_peak_participants_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
