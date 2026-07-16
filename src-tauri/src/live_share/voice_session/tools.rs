//! The structured guidance action protocol (spec Phase 6): four function tools the Realtime
//! model can call, instead of parsing free-form JSON out of assistant text. Plain audio with no
//! function call is the implicit fifth case, `Respond` — nothing to dispatch, the model is just
//! talking.
//!
//! **Coordinates are never part of this protocol.** `Guide::target_description` is semantic
//! intent only (e.g. "General sidebar item") — the controller resolves it against real AX
//! geometry via `TargetResolver`/`CoordinateMapper`; the model can never supply trusted bounds.

use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq)]
pub enum GuidanceAction {
    Guide { instruction: String, target_description: String },
    AskClarification { question: String },
    TaskComplete { message: String },
    EndSession { message: String },
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ToolParseError {
    #[error("unknown tool \"{0}\"")]
    UnknownTool(String),
    #[error("malformed arguments for \"{tool}\": {reason}")]
    MalformedArguments { tool: String, reason: String },
}

fn required_str(args: &Value, field: &str, tool: &str) -> Result<String, ToolParseError> {
    args.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| ToolParseError::MalformedArguments { tool: tool.into(), reason: format!("missing or empty \"{field}\"") })
}

/// Parses one `response.function_call_arguments.done` event's `(name, arguments)` into a
/// [`GuidanceAction`]. `arguments` is the raw JSON string the model produced.
pub fn parse_tool_call(name: &str, arguments: &str) -> Result<GuidanceAction, ToolParseError> {
    let args: Value = serde_json::from_str(arguments)
        .map_err(|e| ToolParseError::MalformedArguments { tool: name.into(), reason: format!("invalid JSON: {e}") })?;
    match name {
        "guide" => Ok(GuidanceAction::Guide {
            instruction: required_str(&args, "instruction", name)?,
            target_description: required_str(&args, "target_description", name)?,
        }),
        "ask_clarification" => Ok(GuidanceAction::AskClarification { question: required_str(&args, "question", name)? }),
        "task_complete" => Ok(GuidanceAction::TaskComplete { message: required_str(&args, "message", name)? }),
        "end_session" => Ok(GuidanceAction::EndSession { message: required_str(&args, "message", name)? }),
        other => Err(ToolParseError::UnknownTool(other.to_string())),
    }
}

/// The `tools` array for `session.update` — the single source of truth for the schema the model
/// is offered, kept next to the parser above so the two can never drift apart silently.
pub fn tool_definitions() -> Value {
    json!([
        {
            "type": "function",
            "name": "guide",
            "description": "Tell the user what to do next and identify the one on-screen element to highlight. Luna matches it against the real screen and highlights it — never supply coordinates.",
            "parameters": {
                "type": "object",
                "properties": {
                    "instruction": { "type": "string", "description": "What to say to the user, e.g. \"Click General on the left.\"" },
                    "target_description": {
                        "type": "string",
                        "description": "The literal visible text label of the target element, exactly as shown on screen (e.g. \"General\", \"Displays\", \"Appearance\", \"About\") — this is matched against the real screen, so describing the element instead of naming it weakens matching (avoid \"General sidebar item\", \"Display settings option\", \"Appearance settings section\", \"About button\"). If a word like \"button\" or \"section\" is literally part of the visible text (e.g. \"Control Center\"), keep it — the rule is never to add words that aren't visibly there, not to avoid those words entirely. Only when the target has no readable visible text, use the shortest distinctive visible description instead (e.g. \"search icon\")."
                    }
                },
                "required": ["instruction", "target_description"]
            }
        },
        {
            "type": "function",
            "name": "ask_clarification",
            "description": "Ask the user a clarifying question when their goal or the current screen is ambiguous, instead of guessing.",
            "parameters": {
                "type": "object",
                "properties": { "question": { "type": "string" } },
                "required": ["question"]
            }
        },
        {
            "type": "function",
            "name": "task_complete",
            "description": "Call this when the user's current task is finished. Live Share stays active — you will ask if they need anything else.",
            "parameters": {
                "type": "object",
                "properties": { "message": { "type": "string", "description": "A short completion message, e.g. \"Done. Can I help you with anything else?\"" } },
                "required": ["message"]
            }
        },
        {
            "type": "function",
            "name": "end_session",
            "description": "Call this only when the user has clearly declined further help after being asked (e.g. \"No, that's all\"). Says goodbye and ends Live Share.",
            "parameters": {
                "type": "object",
                "properties": { "message": { "type": "string", "description": "A short goodbye." } },
                "required": ["message"]
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_guide_call() {
        let action = parse_tool_call("guide", r#"{"instruction":"Click General.","target_description":"General sidebar item"}"#).unwrap();
        assert_eq!(action, GuidanceAction::Guide { instruction: "Click General.".into(), target_description: "General sidebar item".into() });
    }

    #[test]
    fn parses_all_four_tools() {
        assert_eq!(
            parse_tool_call("ask_clarification", r#"{"question":"Which app do you mean?"}"#).unwrap(),
            GuidanceAction::AskClarification { question: "Which app do you mean?".into() }
        );
        assert_eq!(
            parse_tool_call("task_complete", r#"{"message":"Done."}"#).unwrap(),
            GuidanceAction::TaskComplete { message: "Done.".into() }
        );
        assert_eq!(
            parse_tool_call("end_session", r#"{"message":"Goodbye!"}"#).unwrap(),
            GuidanceAction::EndSession { message: "Goodbye!".into() }
        );
    }

    #[test]
    fn unknown_tool_name_is_rejected() {
        assert_eq!(parse_tool_call("delete_files", "{}"), Err(ToolParseError::UnknownTool("delete_files".into())));
    }

    #[test]
    fn missing_required_field_is_rejected() {
        let err = parse_tool_call("guide", r#"{"instruction":"Click General."}"#).unwrap_err();
        assert!(matches!(err, ToolParseError::MalformedArguments { .. }));
    }

    #[test]
    fn empty_string_field_is_rejected() {
        let err = parse_tool_call("task_complete", r#"{"message":"   "}"#).unwrap_err();
        assert!(matches!(err, ToolParseError::MalformedArguments { .. }));
    }

    #[test]
    fn malformed_json_is_rejected_not_panicking() {
        let err = parse_tool_call("guide", "not json").unwrap_err();
        assert!(matches!(err, ToolParseError::MalformedArguments { .. }));
    }

    #[test]
    fn tool_definitions_name_every_parseable_tool_exactly_once() {
        let defs = tool_definitions();
        let names: Vec<&str> = defs.as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["guide", "ask_clarification", "task_complete", "end_session"]);
    }

    // ---- Phase 9H.3.1: guide contract hardening (literal visible label) ----

    fn guide_def() -> Value {
        tool_definitions().as_array().unwrap().iter().find(|d| d["name"] == "guide").unwrap().clone()
    }

    fn target_description_doc(def: &Value) -> String {
        def["parameters"]["properties"]["target_description"]["description"].as_str().unwrap().to_string()
    }

    #[test]
    fn contract_instructs_preferring_exact_visible_text() {
        let doc = target_description_doc(&guide_def());
        assert!(doc.contains("literal visible text"), "contract must instruct the model to prefer the literal visible text: {doc:?}");
    }

    #[test]
    fn contract_distinguishes_spoken_instruction_from_target_description() {
        let def = guide_def();
        let instruction_doc = def["parameters"]["properties"]["instruction"]["description"].as_str().unwrap();
        let target_doc = target_description_doc(&def);
        assert!(instruction_doc.contains("What to say to the user"), "instruction field must remain about spoken text: {instruction_doc:?}");
        assert!(target_doc.contains("matched against the real screen"), "target_description field must be framed as resolver-matching text: {target_doc:?}");
    }

    #[test]
    fn contract_includes_correct_literal_label_example_for_general() {
        let doc = target_description_doc(&guide_def());
        assert!(doc.contains("\"General\""), "must show \"General\" as a correct literal-label example: {doc:?}");
    }

    #[test]
    fn contract_includes_correct_literal_label_example_for_displays() {
        let doc = target_description_doc(&guide_def());
        assert!(doc.contains("\"Displays\""), "must show \"Displays\" as a correct literal-label example: {doc:?}");
    }

    #[test]
    fn contract_discourages_general_sidebar_item() {
        let doc = target_description_doc(&guide_def());
        assert!(doc.contains("General sidebar item"), "must discourage the descriptive-phrase pattern the Phase 9H.3 audit found: {doc:?}");
    }

    #[test]
    fn contract_discourages_display_settings_option() {
        let doc = target_description_doc(&guide_def());
        assert!(doc.contains("Display settings option"), "must discourage this descriptive-phrase pattern: {doc:?}");
    }

    #[test]
    fn contract_does_not_universally_ban_words_that_may_genuinely_appear_in_a_label() {
        let doc = target_description_doc(&guide_def());
        assert!(doc.contains("Control Center"), "must document that a discouraged word stays when it's genuinely part of the visible label: {doc:?}");
        assert!(
            !doc.to_lowercase().contains("never use the word"),
            "must not phrase the rule as a universal word ban: {doc:?}"
        );
    }

    #[test]
    fn contract_defines_a_fallback_for_targets_without_readable_text() {
        let doc = target_description_doc(&guide_def());
        assert!(doc.contains("no readable visible text"), "must define a fallback for unlabeled targets: {doc:?}");
    }

    #[test]
    fn contract_still_requires_exactly_one_target_description_per_guide_call() {
        let def = guide_def();
        let required: Vec<&str> = def["parameters"]["required"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(required, vec!["instruction", "target_description"], "guide must require exactly one instruction and one target_description");
    }

    #[test]
    fn natural_spoken_guidance_example_remains_in_the_instruction_field() {
        let def = guide_def();
        let instruction_doc = def["parameters"]["properties"]["instruction"]["description"].as_str().unwrap();
        assert!(instruction_doc.contains("Click General on the left."), "natural spoken guidance must remain allowed/exampled: {instruction_doc:?}");
    }

    // ---- Phase 9H.3.1: target_description preservation end to end ----

    #[test]
    fn literal_target_description_reaches_target_intent_unchanged() {
        let action = parse_tool_call("guide", r#"{"instruction":"Click General.","target_description":"General"}"#).unwrap();
        let GuidanceAction::Guide { target_description, .. } = action else { panic!("expected Guide") };
        let intent = crate::target_resolver::TargetIntent::new(target_description).unwrap();
        assert_eq!(intent.query(), "General", "target_description must reach TargetIntent.query with no semantic expansion");
    }

    #[test]
    fn genuinely_visible_word_in_the_label_is_not_stripped() {
        // "Control" must never be dropped merely because it resembles a discouraged descriptive
        // word ("control") elsewhere in the contract — the contract rule is model-facing prompt
        // guidance only, never a runtime word-stripping transformation.
        let action = parse_tool_call("guide", r#"{"instruction":"Open Control Center.","target_description":"Control Center"}"#).unwrap();
        let GuidanceAction::Guide { target_description, .. } = action else { panic!("expected Guide") };
        assert_eq!(target_description, "Control Center");
        let intent = crate::target_resolver::TargetIntent::new(target_description).unwrap();
        assert_eq!(intent.query(), "Control Center");
    }
}
