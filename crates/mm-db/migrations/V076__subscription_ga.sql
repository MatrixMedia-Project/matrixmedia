-- V076: subscription GA lifecycle fields (Twitch P0 #4, TWITCH-70/73).
--
-- cancel_at_period_end records a pending cancellation (access continues
-- to the period end; resume clears it). last_invoice_* is the newest
-- hosted invoice (receipt) captured from invoice webhooks for subscriber
-- self-service.
ALTER TABLE mm_subscriptions ADD COLUMN IF NOT EXISTS cancel_at_period_end BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE mm_subscriptions ADD COLUMN IF NOT EXISTS last_invoice_id TEXT;
ALTER TABLE mm_subscriptions ADD COLUMN IF NOT EXISTS last_invoice_url TEXT;

CREATE TABLE IF NOT EXISTS mm_subscriptions_ga_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
