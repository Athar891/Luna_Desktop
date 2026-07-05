-- Phase 0: settings only. Later phases add conversations, messages, memories,
-- permissions, activity_log, reminders, connectors, connector_items.
CREATE TABLE IF NOT EXISTS settings (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
