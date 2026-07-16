-- Phase 11H: conservative, consent-gated replanning (docs/skill-runtime-reliability.md §5.3).
-- `replan_eligible` marks a step paused `awaiting_user` where the orchestrator's guard (the failed
-- step and every remaining planned step is `ReadOnly`/`Reversible`, never `Destructive`) passed —
-- the frontend only offers a "replan" affordance when this is true; `skill_resume` re-checks it
-- server-side rather than trusting the caller. `replanned_from` tags a fresh-tail step inserted by
-- a replan with the seq of the failed step it replaced, purely for observability (never read by
-- the orchestrator itself).

ALTER TABLE skill_steps ADD COLUMN replan_eligible INTEGER NOT NULL DEFAULT 0;
ALTER TABLE skill_steps ADD COLUMN replanned_from INTEGER;
