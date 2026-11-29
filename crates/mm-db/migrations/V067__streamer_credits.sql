-- V067: media path states, module 2 (streamer credits).
--
-- The account (`mm_broadcaster_wallet`, V035) gains two operator decisions:
-- `keep_active` (an operator flag) and `minus_allowance_minor` (how far below
-- zero this account may run; NULL = the server-wide setting). The ledger gains
-- `actor`: who made a deposit or an adjustment. A usage event records why it
-- was not charged (`waived_reason`), and a stream records when its relays were
-- stopped (`relays_stopped_at`). `mm_billing_state` is a single row that says
-- since when charging is on (NULL = billing is off) and when it was last switched
-- off. `mm_credit_notices` holds
-- the notices sent to a streamer about their balance (at most one open notice
-- per user and kind), and `mm_account_rooms` the room each streamer receives
-- them in.
--
-- Re-runnable like every migration here: IF NOT EXISTS throughout.
--
-- LAST on purpose: mm-db's adoption probe keys on the newest migration's
-- LAST statement being a `CREATE TABLE IF NOT EXISTS` (see
-- migration_registry_tests).
ALTER TABLE mm_broadcaster_wallet ADD COLUMN IF NOT EXISTS keep_active BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE mm_broadcaster_wallet ADD COLUMN IF NOT EXISTS minus_allowance_minor BIGINT
    CHECK (minus_allowance_minor IS NULL OR minus_allowance_minor >= 0);      -- NULL = the server-wide setting
ALTER TABLE mm_wallet_transactions ADD COLUMN IF NOT EXISTS actor TEXT;       -- who made a deposit or adjustment
-- Why a usage event was not charged. The only value written is 'billing_off'. No
-- CHECK: adding one scans this, the largest table here, under an exclusive lock.
ALTER TABLE mm_usage_events ADD COLUMN IF NOT EXISTS waived_reason TEXT;
ALTER TABLE mm_streams ADD COLUMN IF NOT EXISTS relays_stopped_at TIMESTAMPTZ;
CREATE TABLE IF NOT EXISTS mm_billing_state (
    id BOOLEAN PRIMARY KEY DEFAULT true CHECK (id), charging_since TIMESTAMPTZ,    -- NULL = billing is off
    stopped_at TIMESTAMPTZ);                                                        -- last switch-off; NULL = never
CREATE TABLE IF NOT EXISTS mm_credit_notices (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id TEXT NOT NULL, kind TEXT NOT NULL,
    message TEXT NOT NULL CHECK (length(message) > 0),
    position_minor BIGINT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    delivered_at TIMESTAMPTZ, cleared_at TIMESTAMPTZ);
CREATE UNIQUE INDEX IF NOT EXISTS mm_credit_notices_one_open
    ON mm_credit_notices (user_id, kind) WHERE cleared_at IS NULL;
CREATE TABLE IF NOT EXISTS mm_account_rooms (                                   -- LAST statement
    user_id TEXT PRIMARY KEY, room_id TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
