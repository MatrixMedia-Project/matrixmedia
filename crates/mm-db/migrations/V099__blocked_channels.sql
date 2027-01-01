-- V099: channels that an operator keeps out of MatrixMedia, or has closed for good.
--
-- A row means: nobody broadcasts in the channel or subscribes to it, its recordings are not shown, and
-- it is in no search and no Feed. It is asked where that happens, so nothing else has to be changed,
-- and without the row everything is as before. With `closed_at` Matrix lets nobody of this server in
-- any more. That cannot be taken back, and neither can the row once `closing_at` is set.
CREATE TABLE IF NOT EXISTS mm_blocked_channels (
    room_id         TEXT        PRIMARY KEY,  -- Matrix id
    name            TEXT,                     -- as it was then; of a closed channel Synapse forgets it
    blocked_by      TEXT        NOT NULL,
    blocked_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    closing_at      TIMESTAMPTZ,              -- Synapse was told to take everybody out
    delete_id       TEXT,                     -- its number for that, once it has taken it on
    closed_at       TIMESTAMPTZ,              -- and has done it
    notice_rooms    TEXT[]      NOT NULL DEFAULT '{}'  -- where its people were told that it is closed
);

-- The subscriptions that were stopped with a channel, and who of them has been told. They have to be told
-- also when the channel is unblocked before that, so this does not go with the block.
CREATE TABLE IF NOT EXISTS mm_blocked_channel_subscriptions (
    subscription_id  UUID        PRIMARY KEY REFERENCES mm_subscriptions (id) ON DELETE CASCADE,
    room_id          TEXT        NOT NULL,
    channel_name     TEXT,
    unfinished       BOOLEAN     NOT NULL,                -- it was not paid yet
    stopped_at       TIMESTAMPTZ NOT NULL DEFAULT now(),  -- the last try to stop it
    may_go_on        BOOLEAN     NOT NULL DEFAULT false,  -- at Stripe: its creator has disconnected it
    told_at          TIMESTAMPTZ,
    tries            INTEGER     NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_mm_blocked_channel_subscriptions_room
    ON mm_blocked_channel_subscriptions (room_id) WHERE told_at IS NULL;

-- What was locked as a file of a channel (SHA-256 of its content). Synapse unlocks the same content
-- everywhere, so "unlock" on one message must know of these.
--
-- LAST on purpose: mm-db's adoption probe keys on the newest migration's LAST statement being a
-- `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests).
CREATE TABLE IF NOT EXISTS mm_locked_channel_files (
    room_id  TEXT NOT NULL,
    hash     TEXT NOT NULL,
    PRIMARY KEY (hash, room_id)
);
