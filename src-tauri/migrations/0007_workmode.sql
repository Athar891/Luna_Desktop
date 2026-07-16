CREATE TABLE IF NOT EXISTS workmode_sessions (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  root       TEXT NOT NULL,
  mode       TEXT NOT NULL,
  request    TEXT,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS workmode_ops (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id INTEGER NOT NULL REFERENCES workmode_sessions(id) ON DELETE CASCADE,
  kind       TEXT NOT NULL,
  src        TEXT,
  dst        TEXT,
  status     TEXT NOT NULL DEFAULT 'planned',
  error      TEXT,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_workmode_ops_session ON workmode_ops(session_id);
