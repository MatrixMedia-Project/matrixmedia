-- V074: OBS overlay tokens + overlay event queue (Twitch P0 #5, TWITCH-58/59).
--
-- One overlay token per creator, hash-only at rest (V061 ingest-key
-- precedent): the plaintext is shown once in the create/rotate response and
-- exists nowhere in this schema. `kinds` lists the event kinds the token
-- may receive; `settings` carries studio overlay config (theme, minimum
-- amount, goal) rendered by the viewer overlay page.
--
-- mm_overlay_events is the delivery queue behind the token-authed SSE
-- stream: writers (donation success, new subscription, test alerts) append
-- creator-scoped rows; the stream polls by id cursor. Payloads contain only
-- overlay-safe fields (display name, amount, tier, message) — never chat or
-- room content.
--
-- LAST on purpose: the adoption probe keys on the newest migration's LAST
-- statement (see migration_adoption tests).
CREATE TABLE IF NOT EXISTS mm_overlay_tokens (
    id              UUID PRIMARY KEY,
    creator_user_id TEXT NOT NULL UNIQUE,
    token_hash      TEXT NOT NULL UNIQUE,
    token_prefix    TEXT NOT NULL,
    room_id         TEXT,
    kinds           TEXT NOT NULL DEFAULT 'tip,subscription,test',
    settings        JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at    TIMESTAMPTZ,
    revoked_at      TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_mm_overlay_tokens_hash ON mm_overlay_tokens (token_hash);

CREATE TABLE IF NOT EXISTS mm_overlay_events (
    id              BIGSERIAL PRIMARY KEY,
    creator_user_id TEXT NOT NULL,
    kind            TEXT NOT NULL,
    payload         JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_mm_overlay_events_creator_id ON mm_overlay_events (creator_user_id, id);

CREATE TABLE IF NOT EXISTS mm_overlay_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
