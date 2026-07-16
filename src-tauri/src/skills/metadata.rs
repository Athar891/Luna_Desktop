//! `SkillMetadata` and the types it's built from. See `docs/skill-engine.md` §3.2.

use serde::Serialize;

/// How much trust a step requires before the engine will run it. Net-new to the codebase — today
/// risk is only encoded implicitly by permission category. Exists explicitly here because the
/// engine's safety flow (`docs/skill-engine.md` §9) branches on it directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    /// Never mutates anything the user can lose. Skips consent beyond AX trust where relevant.
    ReadOnly,
    /// Mutates state, but undoing it is straightforward (launching an app, revealing a file).
    Reversible,
    /// Mutates state in a way that's hard or impossible to undo cleanly (clicking, typing,
    /// moving files). Requires preview + highlight + explicit approval in Preview Mode.
    Destructive,
}

impl RiskLevel {
    /// The riskiest of two levels — used by `CompositeSkill` to derive its own metadata's risk
    /// as the max risk of its sub-skills.
    pub fn max(self, other: RiskLevel) -> RiskLevel {
        use RiskLevel::*;
        match (self, other) {
            (Destructive, _) | (_, Destructive) => Destructive,
            (Reversible, _) | (_, Reversible) => Reversible,
            (ReadOnly, ReadOnly) => ReadOnly,
        }
    }
}

/// The `(category, scope)` pair a skill gates on via `permissions::is_granted`. `scope` may
/// contain no placeholder (a fixed scope, e.g. `"screen"`) or be filled in per-invocation by the
/// skill itself (e.g. a folder path, an app bundle id) — `SkillMetadata` only names the category.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct PermissionSpec {
    pub category: &'static str,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct PlatformSupport {
    pub macos: bool,
    pub windows: bool,
}

impl PlatformSupport {
    pub const MACOS_ONLY: PlatformSupport = PlatformSupport { macos: true, windows: false };
    pub const ALL: PlatformSupport = PlatformSupport { macos: true, windows: true };

    pub fn supports_current_platform(&self) -> bool {
        if cfg!(target_os = "macos") {
            self.macos
        } else {
            self.windows
        }
    }
}

/// Static description of one `Skill` — discoverable via `SkillRegistry::list()`, never mutated
/// after a skill is registered.
#[derive(Debug, Clone, Serialize)]
pub struct SkillMetadata {
    pub name: &'static str,
    pub description: &'static str,
    pub category: &'static str,
    pub risk: RiskLevel,
    pub permission: PermissionSpec,
    pub input_schema: serde_json::Value,
    pub reversible: bool,
    pub platforms: PlatformSupport,
    /// Whether this skill's own contract requires an existing, observable frontmost window before
    /// it can do its job at all (e.g. `click_element` resolves a target *in* that window) — as
    /// opposed to a skill that works fine with nothing open yet (`launch_app`) or doesn't depend on
    /// window focus at all (`move_files`). Gates `skills::runtime::failure::AppPresenceDetector`
    /// (11.5G, `docs/world-model.md` §8): applying that check to every skill unconditionally would
    /// misclassify "nothing is open yet, and that's fine" as a false-positive `AppClosed` failure —
    /// see that detector's own doc comment for the exact scenario (`launch_app` as a plan's first
    /// step). Set conservatively — `true` only where the precondition is unambiguous; skills whose
    /// dependency on window focus is real but less direct default to `false` rather than risk an
    /// unverified false positive (see `HANDOFF.md` for the specific per-skill reasoning).
    pub requires_frontmost_app: bool,
}

#[cfg(test)]
mod tests {
    use super::RiskLevel::*;

    #[test]
    fn destructive_always_wins() {
        assert_eq!(Destructive.max(ReadOnly), Destructive);
        assert_eq!(ReadOnly.max(Destructive), Destructive);
        assert_eq!(Destructive.max(Reversible), Destructive);
    }

    #[test]
    fn reversible_beats_read_only() {
        assert_eq!(Reversible.max(ReadOnly), Reversible);
        assert_eq!(ReadOnly.max(Reversible), Reversible);
    }

    #[test]
    fn read_only_is_the_floor() {
        assert_eq!(ReadOnly.max(ReadOnly), ReadOnly);
    }
}
