-- V078: the optional creator platform fee defaults to 0.
--
-- mm_creator_profiles.platform_fee_pct came in with DEFAULT 0.10 (V004). Creator
-- rows are always written with the configured fee, and the configured default is
-- now 0.0 (creators keep everything unless the operator chooses a fee), so the
-- column default changes to match. Existing rows keep the fee they were created
-- with: lowering an existing creator's fee is the operator's call, not a
-- migration's.
--
-- Re-runnable: SET DEFAULT is idempotent. LAST on purpose: the adoption probe in
-- run_pg_migrations keys on the marker table this migration's last statement
-- creates.
ALTER TABLE mm_creator_profiles ALTER COLUMN platform_fee_pct SET DEFAULT 0;

CREATE TABLE IF NOT EXISTS mm_fee_default_zero_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
