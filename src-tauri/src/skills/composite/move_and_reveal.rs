//! `move_and_reveal` — moves a file, then reveals its new location in Finder. The Finder-flavored
//! composite proof: two different primitives (`move_files` + `reveal_in_finder`) sequenced into
//! "move this, then show me where it landed."

use std::sync::Arc;

use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::primitive::{MoveFilesSkill, RevealInFinderSkill};
use crate::skills::SkillMetadata;

use super::{CompositeSkill, CompositeStep};

fn joined_dst_path(v: &serde_json::Value) -> serde_json::Value {
    let root = v.get("root").and_then(|s| s.as_str()).unwrap_or("");
    let dst = v.get("dst").and_then(|s| s.as_str()).unwrap_or("");
    let path = std::path::Path::new(root).join(dst).to_string_lossy().into_owned();
    serde_json::json!({ "path": path })
}

pub fn build() -> CompositeSkill {
    let metadata = SkillMetadata {
        name: "move_and_reveal",
        description: "Moves a file from `src` to `dst` (both relative to `root`), then reveals its new location in Finder.",
        category: "composite",
        risk: RiskLevel::ReadOnly, // overwritten by CompositeSkill::new to the max of its steps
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
        platforms: PlatformSupport::MACOS_ONLY,
        requires_frontmost_app: false, // pure file-system + Finder-reveal, no dependency on window focus
    };

    let steps = vec![
        CompositeStep {
            skill: Arc::new(MoveFilesSkill::default()),
            input_mapper: |v| v.clone(),
            wait_for_settle_before: false,
        },
        CompositeStep { skill: Arc::new(RevealInFinderSkill::default()), input_mapper: joined_dst_path, wait_for_settle_before: false },
    ];

    CompositeSkill::new(metadata, steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_root_and_dst_into_one_path() {
        let input = serde_json::json!({ "root": "~/Documents", "src": "a.txt", "dst": "Archive/a.txt" });
        let mapped = joined_dst_path(&input);
        assert_eq!(mapped["path"], "~/Documents/Archive/a.txt");
    }
}
