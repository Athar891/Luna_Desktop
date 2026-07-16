-- Phase 11F: additive persistence for runtime reliability (docs/skill-runtime-reliability.md §8.1).
-- No new tables, no destructive changes — `interrupted` and `skipped` are new *values* written
-- into the existing `status` TEXT columns, not a schema change.

ALTER TABLE skill_runs ADD COLUMN execution_id TEXT;
ALTER TABLE skill_runs ADD COLUMN started_at TEXT;
ALTER TABLE skill_runs ADD COLUMN finished_at TEXT;
ALTER TABLE skill_runs ADD COLUMN updated_at TEXT;

ALTER TABLE skill_steps ADD COLUMN started_at TEXT;
ALTER TABLE skill_steps ADD COLUMN finished_at TEXT;
ALTER TABLE skill_steps ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE skill_steps ADD COLUMN waiting_reason TEXT;
