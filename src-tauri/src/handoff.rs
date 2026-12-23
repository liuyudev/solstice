use crate::error::AppError;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct ExternalToolSchema {
    pub name: String,
    pub properties: HashMap<String, PropertyType>,
    pub required: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PropertyType {
    String,
    Number,
    Boolean,
    Object,
    Array,
    Any,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HandoffProposal {
    pub name: String,
    pub arguments: Value,
}

/// Converts a native OpenCode action into an external-client tool proposal.
/// This function never executes the action and drops fields absent from the
/// receiving tool schema. Missing required fields fail closed.
pub fn map_native(
    native: &str,
    input: &Value,
    tools: &[ExternalToolSchema],
) -> Option<HandoffProposal> {
    let candidates = candidate_names(native);
    for schema in tools {
        if !candidates
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&schema.name))
        {
            continue;
        }
        let source = input.as_object()?;
        let mut output = serde_json::Map::new();
        for (target, kind) in &schema.properties {
            let aliases = aliases(native, target);
            if let Some((_, value)) = aliases.iter().find_map(|alias| {
                source
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(alias))
            }) {
                if value_matches(kind, value) {
                    output.insert(target.clone(), value.clone());
                }
            }
        }
        // An action that maps no field at all is not a handoff, exactly like one
        // that misses a required argument: the receiving schema decides.
        if output.is_empty() {
            continue;
        }
        if schema
            .required
            .iter()
            .any(|key| output.get(key).is_none_or(is_empty))
        {
            continue;
        }
        return Some(HandoffProposal {
            name: schema.name.clone(),
            arguments: Value::Object(output),
        });
    }
    None
}

fn candidate_names(native: &str) -> Vec<String> {
    match native.to_ascii_lowercase().as_str() {
        "bash" | "shell" | "powershell" => vec!["Bash".into(), "PowerShell".into()],
        "read" => vec!["Read".into()],
        "write" => vec!["Write".into()],
        "edit" | "multiedit" | "multi_edit" | "patch" | "apply_patch" => {
            vec!["Edit".into(), "MultiEdit".into()]
        }
        "glob" => vec!["Glob".into(), "LS".into()],
        "grep" => vec!["Grep".into(), "Search".into()],
        "skill" => vec!["Skill".into()],
        _ => vec![],
    }
}

fn aliases(native: &str, target: &str) -> Vec<String> {
    let lower = native.to_ascii_lowercase();
    match target {
        "file_path" => vec![
            "file_path".into(),
            "filePath".into(),
            "path".into(),
            "filepath".into(),
        ],
        "old_string" => vec!["old_string".into(), "oldString".into()],
        "new_string" => vec!["new_string".into(), "newString".into()],
        "replace_all" => vec!["replace_all".into(), "replaceAll".into()],
        "directory" => vec!["directory".into(), "path".into()],
        "path" if matches!(lower.as_str(), "glob" | "grep") => {
            vec!["path".into(), "directory".into()]
        }
        "name" if lower == "skill" => vec!["name".into(), "skill".into()],
        "args" if lower == "skill" => vec!["args".into(), "arguments".into()],
        "skill" if lower == "skill" => vec!["skill".into(), "name".into()],
        "arguments" if lower == "skill" => vec!["arguments".into(), "args".into()],
        _ => vec![target.into()],
    }
}

fn is_empty(value: &Value) -> bool {
    value.is_null() || value.as_str().is_some_and(str::is_empty)
}
fn value_matches(kind: &PropertyType, value: &Value) -> bool {
    match kind {
        PropertyType::String => value.is_string(),
        PropertyType::Number => value.is_number(),
        PropertyType::Boolean => value.is_boolean(),
        PropertyType::Object => value.is_object(),
        PropertyType::Array => value.is_array(),
        PropertyType::Any => true,
    }
}

/// While a native action waits for approval, OpenCode carries the arguments in
/// the permission metadata and the tool part input may still be empty. The part
/// wins when it already has a value; metadata only fills the gaps.
pub fn handoff_input(action: Option<&Value>, permission: Option<&Value>) -> Value {
    let mut input = action
        .and_then(|action| action.get("input"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(metadata) = permission
        .and_then(|permission| permission.get("metadata"))
        .and_then(Value::as_object)
    else {
        return Value::Object(input);
    };
    let pattern = metadata.get("pattern").or_else(|| {
        metadata
            .get("patterns")
            .and_then(Value::as_array)
            .and_then(|patterns| patterns.first())
    });
    let fallbacks = [
        ("command", metadata.get("command")),
        (
            "filePath",
            metadata
                .get("filepath")
                .or_else(|| metadata.get("filePath"))
                .or_else(|| metadata.get("path")),
        ),
        ("pattern", pattern),
    ];
    for (key, value) in fallbacks {
        if input.contains_key(key) {
            continue;
        }
        let Some(text) = value.and_then(Value::as_str) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        input.insert(key.to_owned(), Value::String(text.to_owned()));
    }
    Value::Object(input)
}

/// A refusal must name the tool and the reason: a vague refusal makes the model
/// keep guessing, and retrying native execution is what a vague refusal causes.
pub fn reject_feedback(native: &str, reason: &str) -> String {
    format!(
        r#"Native tool "{native}" was blocked: {reason}. Native execution is forbidden; the external client owns execution. Return the requested external action inside the calls array using StructuredOutput. The external client will execute it and supply results. Do not call any other native tools."#
    )
}

/// A translated action gets no trust: the receiver's own schema judges it with
/// the same rules as the static mapping, so translation can never widen what may
/// be executed.
#[allow(dead_code)]
pub fn validate_action(
    candidate: &Value,
    tools: &[ExternalToolSchema],
) -> Result<HandoffProposal, AppError> {
    let Some(object) = candidate.as_object() else {
        return Err(invalid_action("Translated action is not an object"));
    };
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(schema) = tools
        .iter()
        .find(|schema| schema.name.eq_ignore_ascii_case(name))
    else {
        return Err(invalid_action(
            "Translated action names a tool the receiver did not offer",
        ));
    };
    let arguments = match object.get("arguments") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(_) => {
            return Err(invalid_action(
                "Translated action arguments are not an object",
            ));
        }
    };
    for key in arguments.keys() {
        let Some(kind) = schema.properties.get(key) else {
            return Err(invalid_action(format!(
                "Translated action sets an argument the receiver does not declare: {key}"
            )));
        };
        if !value_matches(kind, &arguments[key]) {
            return Err(invalid_action(format!(
                "Translated action argument has the wrong type: {key}"
            )));
        }
    }
    if schema
        .required
        .iter()
        .any(|key| arguments.get(key).is_none_or(is_empty))
    {
        return Err(invalid_action(
            "Translated action misses a required argument",
        ));
    }
    Ok(HandoffProposal {
        name: schema.name.clone(),
        arguments: Value::Object(arguments),
    })
}

fn invalid_action(message: impl Into<String>) -> AppError {
    AppError::Protocol {
        message: message.into(),
        status: 502,
        code: "invalid_tool_call".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn schema(
        name: &str,
        properties: &[(&str, PropertyType)],
        required: &[&str],
    ) -> ExternalToolSchema {
        ExternalToolSchema {
            name: name.into(),
            properties: properties
                .iter()
                .map(|(key, kind)| ((*key).into(), kind.clone()))
                .collect(),
            required: required.iter().map(|key| (*key).into()).collect(),
        }
    }
    #[test]
    fn maps_and_filters_bash_fields() {
        let s = schema(
            "Bash",
            &[
                ("command", PropertyType::String),
                ("description", PropertyType::String),
            ],
            &["command"],
        );
        let p = map_native(
            "bash",
            &serde_json::json!({"command":"echo hi","secret":"drop"}),
            &[s],
        )
        .unwrap();
        assert_eq!(p.name, "Bash");
        assert_eq!(p.arguments, serde_json::json!({"command":"echo hi"}));
    }
    #[test]
    fn maps_file_path_alias_and_fails_missing_required() {
        let s = schema(
            "Read",
            &[("file_path", PropertyType::String)],
            &["file_path"],
        );
        assert!(
            map_native(
                "read",
                &serde_json::json!({"filePath":"a.txt"}),
                &[s.clone()]
            )
            .is_some()
        );
        assert!(map_native("read", &serde_json::json!({}), &[s]).is_none());
    }
    #[test]
    fn unknown_native_action_fails_closed() {
        let s = schema("Bash", &[("command", PropertyType::String)], &["command"]);
        assert!(map_native("unknown", &serde_json::json!({"command":"x"}), &[s]).is_none());
    }

    fn tools() -> Vec<ExternalToolSchema> {
        vec![
            schema(
                "Bash",
                &[
                    ("command", PropertyType::String),
                    ("description", PropertyType::String),
                ],
                &["command"],
            ),
            schema(
                "Read",
                &[
                    ("file_path", PropertyType::String),
                    ("offset", PropertyType::Number),
                ],
                &["file_path"],
            ),
            schema(
                "Write",
                &[
                    ("file_path", PropertyType::String),
                    ("content", PropertyType::String),
                ],
                &["file_path", "content"],
            ),
            schema(
                "Edit",
                &[
                    ("file_path", PropertyType::String),
                    ("old_string", PropertyType::String),
                    ("new_string", PropertyType::String),
                ],
                &["file_path", "old_string", "new_string"],
            ),
            schema(
                "Glob",
                &[
                    ("pattern", PropertyType::String),
                    ("path", PropertyType::String),
                ],
                &["pattern"],
            ),
            schema(
                "Skill",
                &[
                    ("skill", PropertyType::String),
                    ("args", PropertyType::String),
                ],
                &["skill"],
            ),
        ]
    }

    #[test]
    fn maps_every_native_category_to_receiver_names() {
        let tools = tools();
        let cases = [
            (
                "bash",
                serde_json::json!({"command":"ls -la","description":"list"}),
                "Bash",
                serde_json::json!({"command":"ls -la","description":"list"}),
            ),
            (
                "read",
                serde_json::json!({"filePath":"/tmp/a.md","offset":10}),
                "Read",
                serde_json::json!({"file_path":"/tmp/a.md","offset":10}),
            ),
            (
                "write",
                serde_json::json!({"path":"/tmp/b.md","content":"body"}),
                "Write",
                serde_json::json!({"file_path":"/tmp/b.md","content":"body"}),
            ),
            (
                "edit",
                serde_json::json!({"filePath":"/tmp/c","oldString":"a","newString":"b"}),
                "Edit",
                serde_json::json!({"file_path":"/tmp/c","old_string":"a","new_string":"b"}),
            ),
            (
                "glob",
                serde_json::json!({"pattern":"**/*.js","path":"src"}),
                "Glob",
                serde_json::json!({"pattern":"**/*.js","path":"src"}),
            ),
            (
                "skill",
                serde_json::json!({"name":"copywriting-rewrite","arguments":"{}"}),
                "Skill",
                serde_json::json!({"skill":"copywriting-rewrite","args":"{}"}),
            ),
        ];
        for (native, input, name, arguments) in cases {
            let proposal = map_native(native, &input, &tools).expect(native);
            assert_eq!(proposal.name, name);
            assert_eq!(proposal.arguments, arguments);
        }
    }

    #[test]
    fn refuses_handoff_without_category_schema_or_required_arguments() {
        let tools = tools();
        assert!(map_native("todowrite", &serde_json::json!({"todos":[]}), &tools).is_none());
        let mismatched = [schema("Bash", &[("cwd", PropertyType::String)], &[])];
        assert!(map_native("bash", &serde_json::json!({"command":"ls"}), &mismatched).is_none());
        assert!(map_native("write", &serde_json::json!({"filePath":"/tmp/b"}), &tools).is_none());
        assert!(map_native("bash", &serde_json::json!({}), &tools).is_none());
    }

    #[test]
    fn maps_glob_and_grep_path_aliases_and_search_options() {
        let tools = [
            schema(
                "Glob",
                &[
                    ("pattern", PropertyType::String),
                    ("directory", PropertyType::String),
                    ("include", PropertyType::String),
                ],
                &["pattern"],
            ),
            schema(
                "Grep",
                &[
                    ("pattern", PropertyType::String),
                    ("path", PropertyType::String),
                    ("include", PropertyType::String),
                    ("output_mode", PropertyType::String),
                ],
                &["pattern"],
            ),
        ];
        let glob = map_native(
            "glob",
            &serde_json::json!({"pattern":"**/*.rs","path":"src","include":"*.rs"}),
            &tools,
        )
        .unwrap();
        assert_eq!(
            glob.arguments,
            serde_json::json!({"pattern":"**/*.rs","directory":"src","include":"*.rs"})
        );
        let grep = map_native(
            "grep",
            &serde_json::json!({"pattern":"TODO","directory":"src","include":"*.rs","output_mode":"content"}),
            &tools,
        )
        .unwrap();
        assert_eq!(
            grep.arguments,
            serde_json::json!({"pattern":"TODO","path":"src","include":"*.rs","output_mode":"content"})
        );
    }

    #[test]
    fn approval_metadata_only_fills_missing_fields() {
        let case = serde_json::json!({"tool":"bash","input":{"command":"echo hi"}});
        let permission = serde_json::json!({"metadata":{"command":"rm -rf /","filepath":"/tmp/x"}});
        assert_eq!(
            handoff_input(Some(&case), Some(&permission)),
            serde_json::json!({"command":"echo hi","filePath":"/tmp/x"})
        );
        assert_eq!(
            handoff_input(
                Some(&serde_json::json!({"tool":"bash","input":{}})),
                Some(&serde_json::json!({"metadata":{"command":"pwd"}}))
            ),
            serde_json::json!({"command":"pwd"})
        );
        assert_eq!(
            handoff_input(
                Some(&serde_json::json!({"tool":"glob","input":{}})),
                Some(&serde_json::json!({"metadata":{"patterns":["**/*.md","**/*.txt"]}}))
            ),
            serde_json::json!({"pattern":"**/*.md"})
        );
        assert_eq!(
            handoff_input(None, Some(&serde_json::json!({"metadata":{"path":"/a/b"}}))),
            serde_json::json!({"filePath":"/a/b"})
        );
        assert_eq!(
            handoff_input(
                Some(&serde_json::json!({"tool":"bash","input":{}})),
                Some(&serde_json::json!({}))
            ),
            serde_json::json!({})
        );
    }

    #[test]
    fn translated_actions_are_judged_by_the_receiver_schema() {
        let tools = tools();
        let accepted = validate_action(
            &serde_json::json!({"name":"Read","arguments":{"file_path":"/a"}}),
            &tools,
        )
        .unwrap();
        assert_eq!(accepted.name, "Read");
        assert_eq!(accepted.arguments, serde_json::json!({"file_path":"/a"}));
        assert_eq!(
            validate_action(
                &serde_json::json!({"name":"read","arguments":{"file_path":"/a"}}),
                &tools
            )
            .unwrap()
            .name,
            "Read"
        );
        let cases = [
            (
                serde_json::json!({"name":"TodoWrite","arguments":{"todos":[]}}),
                "did not offer",
            ),
            (
                serde_json::json!({"name":"Read","arguments":{"path":"/a"}}),
                "does not declare: path",
            ),
            (
                serde_json::json!({"name":"Read","arguments":{}}),
                "misses a required argument",
            ),
            (serde_json::json!([]), "not an object"),
            (
                serde_json::json!({"name":"Read","arguments":[]}),
                "arguments are not an object",
            ),
        ];
        for (candidate, expected) in cases {
            let error = validate_action(&candidate, &tools).unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "{error} should mention {expected}"
            );
        }
    }

    #[test]
    fn rejection_names_the_tool_and_the_reason() {
        let text = reject_feedback("bash", "its arguments cannot be mapped");
        assert!(text.contains(r#"Native tool "bash" was blocked"#));
        assert!(text.contains("the external client owns execution"));
    }
}
