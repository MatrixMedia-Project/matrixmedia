-- V096: reports of people from Synapse, child safety, and who still has to be told.
--
-- Synapse counts reports of messages and of people separately, so each list has its own number
-- here: the same number in both lists is two reports.
ALTER TABLE mm_moderation_reports ADD COLUMN IF NOT EXISTS synapse_user_report_id BIGINT;
ALTER TABLE mm_moderation_reports ADD COLUMN IF NOT EXISTS child_safety BOOLEAN NOT NULL DEFAULT FALSE;

-- What is open already is looked at in the same order (the words of moderation_db's
-- `is_child_safety`).
UPDATE mm_moderation_reports SET child_safety = TRUE
 WHERE status = 'open'
   AND concat_ws(' ', reason, details) ~* '\m(childs?|children|childrens|kids?|minors?|underaged?|csae|csam|pa?edo|pa?edophil(e|ia))\M';

CREATE UNIQUE INDEX IF NOT EXISTS uq_mod_reports_synapse_user
    ON mm_moderation_reports (synapse_user_report_id)
    WHERE synapse_user_report_id IS NOT NULL;

-- Reports nobody has been told about yet. A row is written together with its report and goes when
-- the message is out. Reports from before this migration are not in it: they are not news.
--
-- LAST on purpose: mm-db's adoption probe keys on the newest migration's LAST statement being a
-- `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests).
CREATE TABLE IF NOT EXISTS mm_moderation_untold (
    report_id UUID PRIMARY KEY REFERENCES mm_moderation_reports (id) ON DELETE CASCADE
);
