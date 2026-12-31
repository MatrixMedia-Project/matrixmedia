-- V093: tiers that cost nothing (mm-api's `monetization::start_free`).
--
-- `is_free` stands on the subscription: nobody pays for it and Stripe knows nothing of it. It is
-- not read from the price of its tier, so that a row without a Stripe id is never taken for free
-- because something went wrong.
ALTER TABLE mm_subscription_tiers
    DROP CONSTRAINT IF EXISTS mm_subscription_tiers_price_cents_check;
ALTER TABLE mm_subscription_tiers
    ADD CONSTRAINT mm_subscription_tiers_price_cents_check
    CHECK (price_cents = 0 OR (price_cents >= 99 AND price_cents <= 4999));

ALTER TABLE mm_subscriptions ADD COLUMN IF NOT EXISTS is_free BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE mm_subscriptions DROP CONSTRAINT IF EXISTS mm_subscriptions_free_check;
ALTER TABLE mm_subscriptions
    ADD CONSTRAINT mm_subscriptions_free_check
    CHECK (NOT is_free OR stripe_subscription_id IS NULL);

-- LAST on purpose: the adoption probe in run_pg_migrations keys on the marker table this
-- migration's last statement creates.
CREATE TABLE IF NOT EXISTS mm_free_tiers_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
