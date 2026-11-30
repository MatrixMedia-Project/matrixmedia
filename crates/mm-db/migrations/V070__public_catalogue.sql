-- V070: public discovery catalogue (Search & Recommendations plan, task
-- C1 / TWITCH-41). One row per public, discoverable resource — local or
-- remote — read by Search and by recommendation candidate generation.
-- Only public + discoverable content may ever be written here.
--
-- `mm_streams.discoverable` is the owner unlist switch (default TRUE:
-- public streams on public rooms are discoverable; owners can unlist).
--
-- Re-runnable: IF NOT EXISTS throughout. Marker table LAST (probe).
ALTER TABLE mm_streams ADD COLUMN IF NOT EXISTS discoverable BOOLEAN NOT NULL DEFAULT TRUE;

CREATE TABLE IF NOT EXISTS mm_public_catalogue (
    origin_server   TEXT NOT NULL,
    kind            TEXT NOT NULL,  -- live | vod | room | creator | category
    resource_id     TEXT NOT NULL,
    room_id         TEXT,
    host_user_id    TEXT,
    title           TEXT,
    category_id     UUID,
    category_slug   TEXT,
    tags            TEXT[] NOT NULL DEFAULT '{}',
    language        TEXT,
    content_rating  TEXT NOT NULL DEFAULT 'general',
    min_tier_level  INTEGER,
    status          TEXT NOT NULL DEFAULT 'live',  -- live | available | stale
    thumbnail_hint  TEXT,
    viewer_count    INTEGER NOT NULL DEFAULT 0,
    provenance      TEXT NOT NULL DEFAULT 'local',  -- local|feed|directory|catalog|publicrooms
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at      TIMESTAMPTZ,
    PRIMARY KEY (origin_server, kind, resource_id)
);

CREATE INDEX IF NOT EXISTS idx_mm_catalogue_kind_status
    ON mm_public_catalogue (kind, status, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_mm_catalogue_host
    ON mm_public_catalogue (host_user_id);
CREATE INDEX IF NOT EXISTS idx_mm_catalogue_category
    ON mm_public_catalogue (category_slug);

CREATE TABLE IF NOT EXISTS mm_public_catalogue_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
