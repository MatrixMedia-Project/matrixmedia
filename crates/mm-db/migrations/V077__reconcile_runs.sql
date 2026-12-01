-- V077: subscription reconcile run reports (Twitch P0 #4, TWITCH-72).
--
-- One row per reconcile pass: how many Stripe-keyed subscriptions were
-- compared and the mismatches found (JSONB list of
-- {subscription_id, stripe_subscription_id, field, local, stripe}).
CREATE TABLE IF NOT EXISTS mm_subscription_reconcile_runs (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    started_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at TIMESTAMPTZ,
    checked     INT NOT NULL DEFAULT 0,
    mismatches  JSONB NOT NULL DEFAULT '[]'::jsonb,
    error       TEXT
);

CREATE TABLE IF NOT EXISTS mm_reconcile_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
