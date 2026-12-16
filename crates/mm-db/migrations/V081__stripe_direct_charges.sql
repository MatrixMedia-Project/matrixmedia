-- V081: Stripe direct charges (charge mode per creator, per-account tier prices).
--
-- In direct mode every Stripe object for a creator's sale lives on the creator's
-- own connected account. Each Stripe-backed row records the account its objects
-- live on (NULL = the platform account). A creator keeps the mode they onboarded
-- with: accounts connected before this migration are destination-mode.
--
-- Re-runnable like every migration here: IF NOT EXISTS / ON CONFLICT throughout.
--
-- LAST on purpose: the adoption probe in run_pg_migrations keys on the newest
-- migration's LAST statement being a `CREATE TABLE IF NOT EXISTS` (see
-- migration_registry_tests), so the marker table below stays last.

ALTER TABLE mm_creator_profiles
    ADD COLUMN IF NOT EXISTS stripe_connect_mode TEXT NULL
        CHECK (stripe_connect_mode IN ('direct', 'destination')),
    ADD COLUMN IF NOT EXISTS stripe_account_pending_id TEXT NULL,
    ADD COLUMN IF NOT EXISTS stripe_pending_mode TEXT NULL
        CHECK (stripe_pending_mode IN ('direct', 'destination')),
    ADD COLUMN IF NOT EXISTS stripe_deauthorized_at TIMESTAMPTZ NULL;

-- Every account connected before direct charges existed is a destination account.
UPDATE mm_creator_profiles
   SET stripe_connect_mode = 'destination'
 WHERE stripe_connect_mode IS NULL
   AND stripe_account_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_creator_profiles_pending_account
    ON mm_creator_profiles (stripe_account_pending_id)
    WHERE stripe_account_pending_id IS NOT NULL;

ALTER TABLE mm_subscriptions
    ADD COLUMN IF NOT EXISTS stripe_account_id TEXT NULL,
    ADD COLUMN IF NOT EXISTS disconnect_notice_sent_at TIMESTAMPTZ NULL;

ALTER TABLE mm_donations
    ADD COLUMN IF NOT EXISTS stripe_account_id TEXT NULL;

-- One Stripe Price per tier per account. NULL account = the platform account
-- (destination mode, and every price created before this migration).
CREATE TABLE IF NOT EXISTS mm_tier_prices (
    tier_id           UUID NOT NULL REFERENCES mm_subscription_tiers(id) ON DELETE CASCADE,
    stripe_account_id TEXT NULL,
    stripe_price_id   TEXT NOT NULL,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_mm_tier_prices_tier_account
    ON mm_tier_prices (tier_id, COALESCE(stripe_account_id, ''));

INSERT INTO mm_tier_prices (tier_id, stripe_account_id, stripe_price_id)
SELECT id, NULL, stripe_price_id
  FROM mm_subscription_tiers
 WHERE stripe_price_id IS NOT NULL
ON CONFLICT DO NOTHING;

CREATE TABLE IF NOT EXISTS mm_stripe_direct_charges_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
