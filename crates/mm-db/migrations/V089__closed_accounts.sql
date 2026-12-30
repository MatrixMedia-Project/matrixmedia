-- V089: accounts whose Matrix account was closed (Synapse: deactivated), and what was done
-- here because of it. See mm-api's `closed_accounts`.
CREATE TABLE IF NOT EXISTS mm_closed_accounts (
    user_id         TEXT PRIMARY KEY,
    first_seen_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    data_removed_at TIMESTAMPTZ,  -- their personal data here was removed
    reopened_at     TIMESTAMPTZ   -- the account is open again; what could be undone was undone
);

-- Read for every closed account in every check.
CREATE INDEX IF NOT EXISTS idx_recordings_host ON mm_recordings (host_user_id);
CREATE INDEX IF NOT EXISTS idx_share_grants_created_by ON mm_share_grants (created_by);

-- What the clean-up itself hid or set to end, so that it is undone, or its subscriber told,
-- for these and nothing else: a recording can be hidden by a moderator, and a subscription
-- cancelled by its subscriber.
CREATE TABLE IF NOT EXISTS mm_closed_account_recordings (
    recording_id TEXT PRIMARY KEY,
    user_id      TEXT NOT NULL REFERENCES mm_closed_accounts(user_id) ON DELETE CASCADE,
    hidden_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_closed_account_recordings_user ON mm_closed_account_recordings (user_id);

-- LAST on purpose: mm-db's adoption probe keys on the newest migration's LAST statement being a
-- `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests).
CREATE TABLE IF NOT EXISTS mm_closed_account_subscriptions (
    subscription_id UUID PRIMARY KEY,
    user_id         TEXT NOT NULL REFERENCES mm_closed_accounts(user_id) ON DELETE CASCADE,
    stopped_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    told_at         TIMESTAMPTZ        -- its subscriber was told
);
