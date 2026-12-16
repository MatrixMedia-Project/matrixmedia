-- V071: search indexes over the public catalogue (Search plan task S1 /
-- TWITCH-43). Full-text (tsvector) + trigram (typo tolerance) over the
-- fields a viewer types: title, host, category, tags.
--
-- pg_trgm is a trusted extension since Postgres 13, so the database
-- owner can create it; if that ever fails the migrator aborts loudly and
-- the operator grants it once (search degrades are handled in code by
-- falling back when the trigram indexes are absent — see catalog_db).
--
-- Marker table LAST (adoption probe).
CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- Note: tags are matched via ANY/ILIKE in the query — array_to_string is
-- not immutable, so tags cannot join the generated tsvector.
ALTER TABLE mm_public_catalogue
    ADD COLUMN IF NOT EXISTS search_tsv tsvector
    GENERATED ALWAYS AS (
        setweight(to_tsvector('simple', coalesce(title, '')), 'A') ||
        setweight(to_tsvector('simple', coalesce(host_user_id, '')), 'B') ||
        setweight(to_tsvector('simple', coalesce(category_slug, '')), 'B')
    ) STORED;

CREATE INDEX IF NOT EXISTS idx_mm_catalogue_search_tsv
    ON mm_public_catalogue USING GIN (search_tsv);
CREATE INDEX IF NOT EXISTS idx_mm_catalogue_title_trgm
    ON mm_public_catalogue USING GIN (title gin_trgm_ops);
CREATE INDEX IF NOT EXISTS idx_mm_catalogue_host_trgm
    ON mm_public_catalogue USING GIN (host_user_id gin_trgm_ops);

CREATE TABLE IF NOT EXISTS mm_search_indexes_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
