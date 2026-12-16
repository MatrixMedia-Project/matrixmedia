-- V075: tier-badge opt-out prefs (Twitch P0 #6, TWITCH-64).
--
-- Subscription status becomes visible to a room through chat badges, so
-- the opt-out ships with the feature: a user who hides their tier badge
-- shows no tier badge to anyone (creator/moderator role badges are
-- room-public and unaffected). One row per user; absence means visible.
CREATE TABLE IF NOT EXISTS mm_badge_prefs (
    user_id         TEXT PRIMARY KEY,
    hide_tier_badge BOOLEAN NOT NULL DEFAULT false,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS mm_badge_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
