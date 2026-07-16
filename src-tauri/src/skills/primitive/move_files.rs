//! `move_files` — moves one file within a granted root. Reuses
//! `workmode::validate::resolve_within_root` wholesale rather than reimplementing path-escape
//! safety — the exact guard `workmode`'s own executor calls immediately before every filesystem
//! op, for the exact same reason: approval (Preview Mode) can arrive arbitrarily long after the
//! plan was generated, so the guard must run again right before the side effect.

use async_trait::async_trait;
use serde::Deserialize;

use crate::commands::actions::expand_tilde;
use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::{SkillContext, SkillError, SkillInput, SkillMetadata, SkillOutcome, VerificationResult};
use crate::workmode::validate::resolve_within_root;

pub struct MoveFilesSkill {
    metadata: SkillMetadata,
}

impl Default for MoveFilesSkill {
    fn default() -> Self {
        Self {
            metadata: SkillMetadata {
                name: "move_files",
                description: "Moves one file from `src` to `dst`, both relative to a granted `root` folder.",
                category: "file_system",
                risk: RiskLevel::Destructive,
                permission: PermissionSpec { category: "computer_control" },
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "root": { "type": "string" },
                        "src": { "type": "string" },
                        "dst": { "type": "string" }
                    },
                    "required": ["root", "src", "dst"]
                }),
                reversible: false,
                platforms: PlatformSupport::ALL,
                requires_frontmost_app: false,
            },
        }
    }
}

#[derive(Deserialize, Clone)]
struct MoveFilesInput {
    root: String,
    src: String,
    dst: String,
}

impl MoveFilesInput {
    fn parse(input: &SkillInput) -> Result<Self, SkillError> {
        serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid move_files input: {e}")))
    }
}

#[async_trait]
impl crate::skills::Skill for MoveFilesSkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    fn permission_scope(&self, input: &SkillInput) -> String {
        MoveFilesInput::parse(input).map(|i| i.root).unwrap_or_else(|_| "global".to_string())
    }

    async fn validate(&self, input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
        let parsed = MoveFilesInput::parse(input)?;
        let root = expand_tilde(&parsed.root);
        resolve_within_root(&root, &parsed.src).map_err(SkillError::PreconditionFailed)?;
        resolve_within_root(&root, &parsed.dst).map_err(SkillError::PreconditionFailed)?;
        Ok(())
    }

    async fn execute(&self, input: &SkillInput, _ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let parsed = MoveFilesInput::parse(input)?;
        let root = expand_tilde(&parsed.root);
        // Re-resolved here too, not trusted from `validate` — the same immediately-before-the-
        // side-effect discipline `workmode::execute` follows.
        let src_path = resolve_within_root(&root, &parsed.src).map_err(SkillError::PreconditionFailed)?;
        let dst_path = resolve_within_root(&root, &parsed.dst).map_err(SkillError::PreconditionFailed)?;
        if !src_path.exists() {
            return Err(SkillError::PreconditionFailed(format!("source does not exist: {}", src_path.display())));
        }
        if let Some(parent) = dst_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        }
        std::fs::rename(&src_path, &dst_path).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(SkillOutcome::success(format!("Moved {} to {}", src_path.display(), dst_path.display())))
    }

    async fn verify(&self, input: &SkillInput, _outcome: &SkillOutcome, _ctx: &SkillContext) -> VerificationResult {
        let Ok(parsed) = MoveFilesInput::parse(input) else {
            return VerificationResult::Unverified { reason: "could not re-parse input for verification".into() };
        };
        let root = expand_tilde(&parsed.root);
        let (Ok(src_path), Ok(dst_path)) = (resolve_within_root(&root, &parsed.src), resolve_within_root(&root, &parsed.dst)) else {
            return VerificationResult::Unverified { reason: "could not re-resolve paths for verification".into() };
        };
        if dst_path.exists() && !src_path.exists() {
            VerificationResult::Verified
        } else {
            VerificationResult::Failed { reason: "destination missing or source still present after move".into() }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::Skill;

    #[test]
    fn permission_scope_is_the_root() {
        let skill = MoveFilesSkill::default();
        let input = SkillInput(serde_json::json!({ "root": "~/Documents", "src": "a.txt", "dst": "b/a.txt" }));
        assert_eq!(skill.permission_scope(&input), "~/Documents");
    }

    #[test]
    fn permission_scope_falls_back_to_global_on_malformed_input() {
        let skill = MoveFilesSkill::default();
        let input = SkillInput(serde_json::json!({ "not": "the right shape" }));
        assert_eq!(skill.permission_scope(&input), "global");
    }

    #[test]
    fn input_parse_rejects_missing_fields() {
        let input = SkillInput(serde_json::json!({ "root": "~/Documents" }));
        assert!(MoveFilesInput::parse(&input).is_err());
    }
}
