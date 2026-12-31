-- V094: free tiers whose creator lets people in (mm-api's `tier_requests`).
--
-- Who pays gets in by paying, so only a free tier can have it.
ALTER TABLE mm_subscription_tiers
    ADD COLUMN IF NOT EXISTS needs_approval BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE mm_subscription_tiers DROP CONSTRAINT IF EXISTS mm_subscription_tiers_approval_check;
ALTER TABLE mm_subscription_tiers
    ADD CONSTRAINT mm_subscription_tiers_approval_check
    CHECK (NOT needs_approval OR price_cents = 0);

-- The creator has said yes to this person. Whoever had a tier before it was switched over keeps
-- it without: they must not get into a tier added below it later.
ALTER TABLE mm_subscriptions ADD COLUMN IF NOT EXISTS let_in BOOLEAN NOT NULL DEFAULT false;

-- Who asks to be let in. The row goes with the answer. The second UNIQUE is there for its index:
-- the list of a creator.
--
-- LAST on purpose: mm-db's adoption probe keys on the newest migration's LAST statement being a
-- `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests).
CREATE TABLE IF NOT EXISTS mm_tier_requests (
    id                 UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    creator_user_id    TEXT NOT NULL,
    subscriber_user_id TEXT NOT NULL,
    tier_id            UUID NOT NULL REFERENCES mm_subscription_tiers(id) ON DELETE CASCADE,
    note               TEXT,
    asked_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (subscriber_user_id, tier_id),
    UNIQUE (creator_user_id, id)
);
