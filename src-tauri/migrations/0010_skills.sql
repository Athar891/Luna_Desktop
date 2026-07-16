CREATE TABLE IF NOT EXISTS skill_runs (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  kind       TEXT NOT NULL,              -- 'single' | 'plan'
  request    TEXT,
  mode       TEXT NOT NULL,              -- 'auto' | 'preview'
  status     TEXT NOT NULL DEFAULT 'planned',
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS skill_steps (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id      INTEGER NOT NULL REFERENCES skill_runs(id) ON DELETE CASCADE,
  seq         INTEGER NOT NULL,
  skill_name  TEXT NOT NULL,
  input_json  TEXT NOT NULL,
  risk        TEXT NOT NULL,
  status      TEXT NOT NULL DEFAULT 'planned',  -- planned|running|done|verified|failed|skipped|cancelled
  outcome_json TEXT,
  error       TEXT,
  created_at  TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_skill_steps_run ON skill_steps(run_id);
