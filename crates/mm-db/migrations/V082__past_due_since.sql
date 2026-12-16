-- V082: grace for a failed renewal counts from the failure, not the period end.
--
-- Stripe moves current_period_end forward when a renewal is attempted, so a grace
-- measured from the period end grants the whole unpaid month plus the grace days.
-- `past_due_since` records when the subscription went past_due; the entitlement,
-- tier-gate and badge predicates count the grace days from it.
--
-- Only the trigger writes the column (no application code does), so every path that
-- sets status (webhooks, reconcile, sweeps) is covered:
--   * entering past_due (insert, or from any other status) -> now()
--   * any other status                                      -> NULL
--   * a re-write of status = 'past_due' (a second failed payment, a resync) keeps the
--     first value, so a retry never extends the grace.
--
-- Re-runnable like every migration here: IF NOT EXISTS / OR REPLACE throughout.
--
-- LAST on purpose: the adoption probe in run_pg_migrations keys on the newest
-- migration's LAST statement being a `CREATE TABLE IF NOT EXISTS` (see
-- migration_registry_tests), so the marker table below stays last.

ALTER TABLE mm_subscriptions
    ADD COLUMN IF NOT EXISTS past_due_since TIMESTAMPTZ NULL;

CREATE OR REPLACE FUNCTION mm_subscriptions_set_past_due_since() RETURNS trigger AS $$
BEGIN
    IF NEW.status = 'past_due' THEN
        IF TG_OP = 'INSERT' OR OLD.status IS DISTINCT FROM 'past_due' THEN
            NEW.past_due_since := now();
        ELSE
            NEW.past_due_since := OLD.past_due_since;
        END IF;
    ELSE
        NEW.past_due_since := NULL;
    END IF;
    RETURN NEW;
END $$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS mm_subscriptions_past_due_since ON mm_subscriptions;
CREATE TRIGGER mm_subscriptions_past_due_since
    BEFORE INSERT OR UPDATE OF status ON mm_subscriptions
    FOR EACH ROW EXECUTE FUNCTION mm_subscriptions_set_past_due_since();

-- Rows already past_due when this ships: the grace counts from now, or from the
-- period end if that has passed. Never more than the rule before this (grace from
-- the period end): a row still in its period gets a fresh grace, and one whose old
-- grace already ran out stays ended.
UPDATE mm_subscriptions
   SET past_due_since = LEAST(now(), current_period_end)
 WHERE status = 'past_due'
   AND past_due_since IS NULL;

CREATE TABLE IF NOT EXISTS mm_past_due_since_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
