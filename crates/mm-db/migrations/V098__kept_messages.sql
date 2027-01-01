-- V098: messages about the safety of a child, as they were before a moderator deleted them.
--
-- Synapse forgets the words of a deleted message after seven days, and the authorities may ask for
-- them later. They are in a table of their own and not in the list of actions, because that one is
-- append-only and these have to go again when the time for keeping them is over.
CREATE TABLE IF NOT EXISTS mm_moderation_kept_messages (
    event_id  TEXT        PRIMARY KEY,
    room_id   TEXT        NOT NULL,
    author    TEXT        NOT NULL,
    event     TEXT        NOT NULL,  -- JSON as Synapse gave it; JSONB would refuse \u0000 in it
    kept_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
