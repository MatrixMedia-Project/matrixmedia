-- V080: labelled scoped creator keys (plugin platform Phase 1).
--
-- Additive beside mm_ingest_keys (V061), which stays the creator's single
-- primary stream key, bit-identical in behaviour. Labelled keys give each
-- external program (bridge, phone, webhook consumer) its own revocable
-- credential: revoking one row never touches the primary key or siblings.
-- Only the SHA-256 hash is stored; plaintext is shown once at create/rotate.
--
-- Re-runnable like every migration here: IF NOT EXISTS throughout.
--
-- LAST on purpose: mm-db's adoption probe keys on the newest migration's
-- LAST statement being a `CREATE TABLE IF NOT EXISTS` (see
-- migration_registry_tests). V080 creates the `mm_creator_keys_migrated`
-- marker table in its LAST statement, so a V080 that died partway —
-- marker table not yet created — is not adopted.
CREATE TABLE IF NOT EXISTS mm_creator_keys (
    id              UUID PRIMARY KEY,
    creator_user_id TEXT NOT NULL,
    label           TEXT NOT NULL,
    key_hash        TEXT NOT NULL UNIQUE,   -- hex SHA-256 of the full key; NO plaintext column
    key_prefix      TEXT NOT NULL,          -- first 16 chars, masked display only (as V061)
    scopes          TEXT NOT NULL,          -- canonical comma-set; e.g. 'ingest.publish'
    default_room_id TEXT,                   -- ingest keys only; NULL otherwise
    plugin_id       TEXT,                   -- NULL = hand-made key; set by installs (later phase)
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at    TIMESTAMPTZ,
    expires_at      TIMESTAMPTZ,            -- NULL = no expiry
    revoked_at      TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_mm_creator_keys_hash
    ON mm_creator_keys (key_hash);
CREATE INDEX IF NOT EXISTS idx_mm_creator_keys_creator_active
    ON mm_creator_keys (creator_user_id) WHERE revoked_at IS NULL;

CREATE TABLE IF NOT EXISTS mm_creator_keys_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
