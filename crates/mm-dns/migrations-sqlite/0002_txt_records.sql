-- The TXT records `POST /acme/present` made and nobody has removed yet, so that
-- `POST /acme/cleanup` can delete them after a restart as well.
--
-- Applied idempotently by `Store::open` on every startup, like 0001.

CREATE TABLE IF NOT EXISTS txt_records (
  record_id TEXT PRIMARY KEY,        -- the DNS provider's id
  httpreq_user TEXT NOT NULL,
  fqdn TEXT NOT NULL,                -- normalized
  value TEXT NOT NULL,               -- the challenge digest, public in DNS while it exists
  created_at INTEGER NOT NULL        -- unix secs
);

CREATE INDEX IF NOT EXISTS txt_records_user ON txt_records(httpreq_user);
