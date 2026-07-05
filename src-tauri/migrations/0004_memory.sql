CREATE TABLE IF NOT EXISTS memories (
  id                     INTEGER PRIMARY KEY AUTOINCREMENT,
  category               TEXT NOT NULL, -- 'preference' | 'fact' | 'style' | 'summary'
  content                TEXT NOT NULL,
  source_conversation_id INTEGER,
  embedding              BLOB,
  created_at             TEXT NOT NULL DEFAULT (datetime('now'))
);
