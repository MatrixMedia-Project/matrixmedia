-- V072: recommendation measurement (plan task R2 / TWITCH-47) + user
-- discovery preferences (R3).
--
-- Impressions are first-party only and never leave the homeserver.
-- Raw rows are pruned at 90 days by the metric job (aggregates kept in
-- queries, not a table, for v1).
--
-- Marker table LAST (adoption probe).
CREATE TABLE IF NOT EXISTS mm_feed_impressions (
    id            BIGSERIAL PRIMARY KEY,
    user_id       TEXT NOT NULL,
    catalogue_id  TEXT NOT NULL,  -- (origin_server, kind, resource_id) joined by ':'
    surface       TEXT NOT NULL,  -- for_you | trending | category | related | search
    rank_position INTEGER NOT NULL,
    ranker_id     TEXT NOT NULL DEFAULT 'for_you_v1',
    shown_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_mm_feed_impressions_user_time
    ON mm_feed_impressions (user_id, shown_at DESC);
CREATE INDEX IF NOT EXISTS idx_mm_feed_impressions_surface_time
    ON mm_feed_impressions (surface, shown_at DESC);

CREATE TABLE IF NOT EXISTS mm_user_discovery_prefs (
    user_id         TEXT PRIMARY KEY,
    personalisation BOOLEAN NOT NULL DEFAULT TRUE,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Clicks join views/likes/shares as a first-class interaction.
ALTER TABLE mm_user_interactions DROP CONSTRAINT IF EXISTS mm_user_interactions_action_type_check;
ALTER TABLE mm_user_interactions ADD CONSTRAINT mm_user_interactions_action_type_check
    CHECK (action_type IN ('view', 'like', 'share', 'click'));

CREATE TABLE IF NOT EXISTS mm_feed_impressions_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
