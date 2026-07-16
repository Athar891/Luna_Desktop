CREATE TABLE IF NOT EXISTS connectors (
  key        TEXT PRIMARY KEY,
  connected  INTEGER NOT NULL DEFAULT 0,
  scope      TEXT,
  last_sync  TEXT,
  summary    TEXT
);

CREATE TABLE IF NOT EXISTS connector_items (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  connector_key TEXT NOT NULL,
  title         TEXT NOT NULL,
  content       TEXT,
  url           TEXT,
  synced_at     TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_connector_items_key ON connector_items(connector_key);
