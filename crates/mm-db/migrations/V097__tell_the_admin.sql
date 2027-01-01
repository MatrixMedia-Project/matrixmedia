-- V097: reports go to people, each in a way of their own (mm-api's `reports`).

-- The bot's private room with somebody who is told about reports. Apart from mm_account_rooms,
-- where the same person may be told about their own streaming credits.
CREATE TABLE IF NOT EXISTS mm_report_rooms (
    user_id    TEXT PRIMARY KEY,
    room_id    TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- What is still to be told, for each way (`person:@ana:example.org`, `email:ana@example.org`,
-- `room:!ops:example.org`). A new report comes from mm_moderation_untold and gets a row for each
-- way; the row goes when the message is out. So one way that does not work holds up no other.
--
-- LAST on purpose: mm-db's adoption probe keys on the newest migration's LAST statement being a
-- `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests).
CREATE TABLE IF NOT EXISTS mm_moderation_tellings (
    report_id UUID NOT NULL REFERENCES mm_moderation_reports (id) ON DELETE CASCADE,
    way       TEXT NOT NULL,
    next_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (report_id, way)
);
