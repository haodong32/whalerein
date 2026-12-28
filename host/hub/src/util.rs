//! Small shared utilities.

use rand::RngCore;
use serde_json::Value;

const MAX_TOOL_SUMMARY_CHARS: usize = 120;

/// Extract a bounded, single-line display summary from raw tool arguments.
///
/// The returned string is display metadata only and must never be written to
/// logs or diagnostics.
pub fn summarize_tool_arguments(name: &str, args: Option<&Value>) -> Option<String> {
    let raw = args?;
    let parsed_owned;
    let obj = match raw {
        Value::Object(_) => raw,
        Value::String(text) => {
            parsed_owned = serde_json::from_str::<Value>(text).ok()?;
            if !parsed_owned.is_object() {
                return None;
            }
            &parsed_owned
        }
        _ => return None,
    };
    let lower = name.trim().to_ascii_lowercase();
    let candidate = match lower.as_str() {
        "bash" | "command" | "shell" | "exec" | "commandexecution" => obj
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| obj.get("command").and_then(Value::as_str))
            .or_else(|| obj.get("cmd").and_then(Value::as_str)),
        "read" | "edit" | "write" | "patch" | "view" | "filechange" => obj
            .get("file_path")
            .and_then(Value::as_str)
            .or_else(|| obj.get("path").and_then(Value::as_str)),
        "grep" | "glob" | "search" | "find" | "websearch" => obj
            .get("pattern")
            .and_then(Value::as_str)
            .or_else(|| obj.get("query").and_then(Value::as_str)),
        name if name == "mcptoolcall"
            || name.starts_with("mcp:")
            || name == "dynamictoolcall"
            || name.starts_with("dynamic:") =>
        {
            [
                "description",
                "query",
                "pattern",
                "path",
                "file_path",
                "title",
                "name",
            ]
            .into_iter()
            .find_map(|key| {
                obj.get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
            })
        }
        _ => None,
    }?;
    sanitize_single_line_summary(candidate)
}

fn sanitize_single_line_summary(value: &str) -> Option<String> {
    let line = value.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut out = String::new();
    let mut truncated = false;
    for (count, ch) in line.chars().enumerate() {
        let ch = if ch.is_control() { ' ' } else { ch };
        if count >= MAX_TOOL_SUMMARY_CHARS {
            truncated = true;
            break;
        }
        out.push(ch);
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }
    if truncated {
        Some(format!("{trimmed}…"))
    } else {
        Some(trimmed.to_owned())
    }
}

pub(crate) fn fill_random(bytes: &mut [u8]) {
    rand::rng().fill_bytes(bytes);
}

pub fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
/// Random lowercase hex string of `bytes` bytes.
pub(crate) fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    fill_random(&mut buffer);
    hex::encode(buffer)
}

pub fn random_bytes(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    fill_random(&mut bytes);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_hex_has_the_requested_length() {
        let value = random_hex(16);
        assert_eq!(value.len(), 32);
        assert_ne!(value, random_hex(16));
    }

    #[test]
    fn summarize_tool_arguments_handles_known_categories_and_bounds() {
        assert_eq!(
            summarize_tool_arguments(
                "bash",
                Some(&serde_json::json!({ "description": "Run tests", "command": "cargo test" }))
            )
            .as_deref(),
            Some("Run tests")
        );
        assert_eq!(
            summarize_tool_arguments(
                "commandExecution",
                Some(&serde_json::json!({ "command": "\n  ls -la\nsecond line" }))
            )
            .as_deref(),
            Some("ls -la")
        );
        assert_eq!(
            summarize_tool_arguments("shell", Some(&serde_json::json!({ "cmd": "pwd" })))
                .as_deref(),
            Some("pwd")
        );
        assert_eq!(
            summarize_tool_arguments(
                "read",
                Some(&serde_json::json!({ "file_path": "/tmp/example.rs" }))
            )
            .as_deref(),
            Some("/tmp/example.rs")
        );
        assert_eq!(
            summarize_tool_arguments("write", Some(&serde_json::json!({ "path": "a/b.txt" })))
                .as_deref(),
            Some("a/b.txt")
        );
        assert_eq!(
            summarize_tool_arguments("grep", Some(&serde_json::json!({ "pattern": "fn main" })))
                .as_deref(),
            Some("fn main")
        );
        assert_eq!(
            summarize_tool_arguments(
                "search",
                Some(&serde_json::Value::String(
                    r#"{"query":"tool_summary"}"#.into()
                ))
            )
            .as_deref(),
            Some("tool_summary")
        );
        // Dynamic tools share the MCP allowlist so their arguments are
        // summarized with the same bounded, keyed policy.
        assert_eq!(
            summarize_tool_arguments(
                "dynamic:workspace.read",
                Some(&serde_json::json!({ "path": "src/main.rs", "body": "not allowlisted" }))
            )
            .as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(
            summarize_tool_arguments(
                "dynamictoolcall",
                Some(&serde_json::json!({ "name": "lookup", "payload": "not allowlisted" }))
            )
            .as_deref(),
            Some("lookup")
        );
        assert_eq!(
            summarize_tool_arguments(
                "unknown_tool",
                Some(&serde_json::json!({ "command": "ls" }))
            ),
            None
        );
        assert_eq!(
            summarize_tool_arguments("bash", Some(&serde_json::Value::String("not-json".into()))),
            None
        );
        assert_eq!(
            summarize_tool_arguments("bash", Some(&serde_json::json!({ "command": "   \n\t " }))),
            None
        );
        let long = "a".repeat(MAX_TOOL_SUMMARY_CHARS + 20);
        let bounded =
            summarize_tool_arguments("bash", Some(&serde_json::json!({ "command": long })))
                .expect("bounded summary");
        assert!(bounded.ends_with('…'));
        assert_eq!(bounded.chars().count(), MAX_TOOL_SUMMARY_CHARS + 1);
        assert_eq!(
            summarize_tool_arguments(
                "fileChange",
                Some(&serde_json::json!({ "path": "src/lib.rs (+2)" }))
            )
            .as_deref(),
            Some("src/lib.rs (+2)")
        );
        assert_eq!(
            summarize_tool_arguments(
                "webSearch",
                Some(&serde_json::json!({ "query": "rust tokio select" }))
            )
            .as_deref(),
            Some("rust tokio select")
        );
        assert_eq!(
            summarize_tool_arguments(
                "mcp:github/search_issues",
                Some(&serde_json::json!({ "token": "secret", "query": "is:open label:bug" }))
            )
            .as_deref(),
            Some("is:open label:bug")
        );
        assert_eq!(
            summarize_tool_arguments(
                "mcpToolCall",
                Some(&serde_json::json!({ "token": "secret", "password": "hidden" }))
            ),
            None
        );
    }
}
