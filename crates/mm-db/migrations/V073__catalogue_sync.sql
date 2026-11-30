-- V073: catalogue sync support (plan task F3 / TWITCH-52).
--
-- Tombstones let the /_mm/federation/v1/catalog delta endpoint tell
-- peers about deletions, not just upserts. Per-peer pull cursors
-- persist each peer's last-seen timestamp so restarts resume cleanly.
--
-- Marker table LAST (adoption probe).
CREATE TABLE IF NOT EXISTS mm_catalogue_tombstones (
    origin_server TEXT NOT NULL,
    kind          TEXT NOT NULL,
    resource_id   TEXT NOT NULL,
    deleted_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (origin_server, kind, resource_id)
);

CREATE TABLE IF NOT EXISTS mm_catalogue_peers (
    origin_server TEXT PRIMARY KEY,
    last_seen_at  TIMESTAMPTZ NOT NULL DEFAULT 'epoch',
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS mm_catalogue_sync_migrated (
    id BOOLEAN PRIMARY KEY DEFAULT true,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
