-- V090: where to ask whether the invoice of a paid share link is paid.
--
-- The money goes from the visitor's wallet to the creator's; this server sees none of it. Many
-- wallet services name an address with each invoice where anybody who has it can ask whether it
-- is paid (LUD-21). A claim has a row here only when its wallet service does.
--
-- `asked_at` keeps the questions apart: every visitor with the link can cause one.
--
-- LAST on purpose: mm-db's adoption probe keys on the newest migration's LAST statement being a
-- `CREATE TABLE IF NOT EXISTS` (see migration_registry_tests).
CREATE TABLE IF NOT EXISTS mm_paywall_checks (
    claim_id   UUID PRIMARY KEY REFERENCES mm_paywall_claims(id) ON DELETE CASCADE,
    verify_url TEXT NOT NULL,
    asked_at   TIMESTAMPTZ
);
