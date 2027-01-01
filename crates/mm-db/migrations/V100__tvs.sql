-- V100: the TV a person has approved, one for each person (mm-api's `tv`).
--
-- The row is the permission, the answer to "what plays where", and the off switch: without it the
-- TV gets nothing. Only the fingerprint of the TV's secret is here; the secret itself stays in the
-- memory of the page on the TV.
CREATE TABLE IF NOT EXISTS mm_tvs (
    user_id     TEXT        PRIMARY KEY,
    stream_id   TEXT        NOT NULL REFERENCES mm_streams (id) ON DELETE CASCADE,
    viewer_id   TEXT        NOT NULL UNIQUE,  -- on the media servers: viewer-{stream}-tv-{random}
    secret_hash BYTEA       NOT NULL UNIQUE CHECK (octet_length(secret_hash) = 32),  -- SHA-256
    name        TEXT        NOT NULL,         -- of the TV, as the phone calls it
    host_name   TEXT        NOT NULL,         -- of the host, as the phone shows it; may be empty
    shows       TEXT        NOT NULL DEFAULT 'connecting',  -- what the TV said last
    approved_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    seen_at     TIMESTAMPTZ NOT NULL DEFAULT now()  -- it asked, or a media server listed it
);
