-- V069: stream/VOD discovery metadata (Twitch parity: categories, tags,
-- language, content rating) — Wave 0 of the Search & Recommendations plan
-- (WorkingDirectory/plans/2026-11-27-search-recommendations-implementation-plan.md,
-- tasks A1+A2 / TWITCH-37+39).
--
-- Streams and recordings gain the fields discovery, search and
-- recommendations filter on. Ratings also get a per-creator default and a
-- moderator force flag (a forced rating cannot be removed by the creator).
-- Categories gain a stable slug (+ optional external id) so two servers
-- can match the same category.
--
-- Re-runnable: IF NOT EXISTS / guarded throughout. The marker table is
-- the LAST statement on purpose (adoption probe keys on it).
ALTER TABLE mm_streams ADD COLUMN IF NOT EXISTS category_id UUID;
ALTER TABLE mm_streams ADD COLUMN IF NOT EXISTS tags TEXT[] NOT NULL DEFAULT '{}';
ALTER TABLE mm_streams ADD COLUMN IF NOT EXISTS language TEXT;
ALTER TABLE mm_streams ADD COLUMN IF NOT EXISTS content_rating TEXT NOT NULL DEFAULT 'general';
ALTER TABLE mm_streams ADD COLUMN IF NOT EXISTS rating_forced BOOLEAN NOT NULL DEFAULT FALSE;

ALTER TABLE mm_recordings ADD COLUMN IF NOT EXISTS category_id UUID;
ALTER TABLE mm_recordings ADD COLUMN IF NOT EXISTS tags TEXT[] NOT NULL DEFAULT '{}';
ALTER TABLE mm_recordings ADD COLUMN IF NOT EXISTS language TEXT;
ALTER TABLE mm_recordings ADD COLUMN IF NOT EXISTS content_rating TEXT NOT NULL DEFAULT 'general';
ALTER TABLE mm_recordings ADD COLUMN IF NOT EXISTS rating_forced BOOLEAN NOT NULL DEFAULT FALSE;

ALTER TABLE mm_content_categories ADD COLUMN IF NOT EXISTS slug TEXT;
ALTER TABLE mm_content_categories ADD COLUMN IF NOT EXISTS external_id TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS idx_mm_content_categories_slug
    ON mm_content_categories (slug) WHERE slug IS NOT NULL;

ALTER TABLE mm_creator_defaults ADD COLUMN IF NOT EXISTS default_content_rating TEXT NOT NULL DEFAULT 'general';
ALTER TABLE mm_creator_defaults ADD COLUMN IF NOT EXISTS default_category_id UUID;
ALTER TABLE mm_creator_defaults ADD COLUMN IF NOT EXISTS default_language TEXT;

-- Seed category list (owner of the shared list per categories-tags spec:
-- start with a seed list in the repo).
INSERT INTO mm_content_categories (id, name, description, slug, display_order)
VALUES
    (gen_random_uuid(), 'Just Chatting', 'Talk, Q&A and community streams', 'just-chatting', 10),
    (gen_random_uuid(), 'Music', 'Live music, DJ sets and production', 'music', 20),
    (gen_random_uuid(), 'Gaming', 'Gameplay and esports', 'gaming', 30),
    (gen_random_uuid(), 'Education', 'Teaching, talks and workshops', 'education', 40),
    (gen_random_uuid(), 'Technology', 'Software, hardware and science', 'technology', 50),
    (gen_random_uuid(), 'Art', 'Drawing, making and design', 'art', 60),
    (gen_random_uuid(), 'Sports', 'Sports and fitness', 'sports', 70),
    (gen_random_uuid(), 'News', 'News and current events', 'news', 80),
    (gen_random_uuid(), 'Other', 'Everything else', 'other', 90)
ON CONFLICT (slug) WHERE slug IS NOT NULL DO NOTHING;

CREATE TABLE IF NOT EXISTS mm_stream_metadata_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
