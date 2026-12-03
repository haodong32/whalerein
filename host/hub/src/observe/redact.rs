//! Redaction for diagnostics, logs and debug state.
//!
//! Redaction is defense in depth, not permission to log content. Callers must
//! still pass only short, structural summaries: never prompts, message bodies,
//! tool arguments, paths, endpoint descriptors, pairing material or
//! credentials.

use serde_json::Value;

/// Replacement marker for a redacted scalar.
pub const REDACTED: &str = "[REDACTED]";
/// Replacement marker for a private-key block.
pub const REDACTED_PRIVATE_KEY: &str = "[REDACTED PRIVATE KEY]";

const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "secret",
    "client_secret",
    "api_secret",
    "token",
    "access_token",
    "refresh_token",
    "id_token",
    "session_token",
    "pairing_token",
    "pairing_secret",
    "authorization",
    "proxy_authorization",
    "api_key",
    "apikey",
    "private_key",
    "secret_key",
    "access_key",
    "credential",
    "credentials",
    "cookie",
    "set_cookie",
    "mqtt_password",
];

const SENSITIVE_SUFFIXES: &[&str] = &[
    "_authorization",
    "_token",
    "_secret",
    "_password",
    "_passwd",
    "_credential",
    "_credentials",
    "_api_key",
    "_private_key",
    "_access_key",
];

/// Redact secrets from one free-form string while preserving its shape.
///
/// This is suitable for short summaries. It does not attempt to decide whether
/// arbitrary prose is sensitive; callers must not hand it message content.
pub fn redact_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut value = redact_pem_blocks(input);
    value = redact_url_userinfo(&value);
    value = redact_bearer_tokens(&value);
    redact_assignments(&value)
}

/// Redact every string and sensitive key in a JSON value in place.
pub fn redact_json(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if is_sensitive_key(key) {
                    *child = Value::String(REDACTED.to_string());
                } else {
                    redact_json(child);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_json(item);
            }
        }
        Value::String(text) => *text = redact_text(text),
        _ => {}
    }
}

/// True when a key name denotes a secret.
///
/// Matching is case-insensitive and treats `-`, `.` and spaces as `_`. Word
/// boundaries are normalized too, so `accessToken`, `access-token`,
/// `AccessToken` and `access_token` all denote the same sensitive key. Only
/// the closed lists below decide sensitivity: a generic key such as
/// `token_count`, `monkey` or `sort_key` stays visible.
pub fn is_sensitive_key(key: &str) -> bool {
    let normalized = normalize_key(key);
    SENSITIVE_KEYS.contains(&normalized.as_str())
        || SENSITIVE_SUFFIXES
            .iter()
            .any(|suffix| normalized.ends_with(suffix))
}

/// Normalize a key to lowercase `snake_case`, inserting `_` at camelCase and
/// acronym word boundaries.
///
/// The result is only used for membership checks against the closed sensitive
/// key lists, never written back into the input.
fn normalize_key(key: &str) -> String {
    let characters: Vec<char> = key.chars().collect();
    let mut normalized = String::with_capacity(key.len() + 4);
    for (index, character) in characters.iter().copied().enumerate() {
        if matches!(character, '-' | '.' | ' ') {
            push_key_separator(&mut normalized);
            continue;
        }
        if character.is_ascii_uppercase() {
            let previous = index.checked_sub(1).map(|previous| characters[previous]);
            let next = characters.get(index + 1).copied();
            let follows_word =
                previous.is_some_and(|value| value.is_ascii_lowercase() || value.is_ascii_digit());
            let ends_acronym = previous.is_some_and(|value| value.is_ascii_uppercase())
                && next.is_some_and(|value| value.is_ascii_lowercase());
            if follows_word || ends_acronym {
                push_key_separator(&mut normalized);
            }
            normalized.push(character.to_ascii_lowercase());
        } else {
            normalized.push(character.to_ascii_lowercase());
        }
    }
    normalized
}

fn push_key_separator(normalized: &mut String) {
    if !normalized.is_empty() && !normalized.ends_with('_') {
        normalized.push('_');
    }
}

fn is_ident_char(value: char) -> bool {
    value.is_ascii_alphanumeric() || value == '_' || value == '-'
}

fn redact_pem_blocks(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(relative) = input[cursor..].find("-----BEGIN ") {
        let begin = cursor + relative;
        let label_start = begin + "-----BEGIN ".len();
        let Some(label_end_relative) = input[label_start..].find("-----") else {
            break;
        };
        let label = &input[label_start..label_start + label_end_relative];
        let header_end = label_start + label_end_relative + 5;
        if !label.contains("PRIVATE KEY") {
            output.push_str(&input[cursor..header_end]);
            cursor = header_end;
            continue;
        }

        let Some(end_relative) = input[header_end..].find("-----END ") else {
            // An incomplete private-key block must not leak its body.
            output.push_str(&input[cursor..begin]);
            output.push_str(REDACTED_PRIVATE_KEY);
            return output;
        };
        let end = header_end + end_relative;
        let end_label_start = end + "-----END ".len();
        let block_end = input[end_label_start..]
            .find("-----")
            .map(|relative| end_label_start + relative + 5)
            .unwrap_or(input.len());
        output.push_str(&input[cursor..begin]);
        output.push_str(REDACTED_PRIVATE_KEY);
        cursor = block_end;
    }
    output.push_str(&input[cursor..]);
    output
}

fn redact_url_userinfo(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(relative) = input[cursor..].find("://") {
        let authority_start = cursor + relative + 3;
        let remainder = &input[authority_start..];
        let authority_len = remainder
            .find(|value: char| {
                value == '/'
                    || value == '?'
                    || value == '#'
                    || value.is_whitespace()
                    || value == '"'
                    || value == '\''
            })
            .unwrap_or(remainder.len());
        let authority = &remainder[..authority_len];
        if let Some(at) = authority.rfind('@') {
            output.push_str(&input[cursor..authority_start]);
            output.push_str(REDACTED);
            output.push_str(&authority[at..]);
            cursor = authority_start + authority_len;
        } else {
            output.push_str(&input[cursor..authority_start]);
            cursor = authority_start;
        }
    }
    output.push_str(&input[cursor..]);
    output
}

fn redact_assignments(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut index = 0;
    while index < input.len() {
        let Some(character) = input[index..].chars().next() else {
            break;
        };
        let at_boundary = index == 0
            || !input[..index]
                .chars()
                .next_back()
                .is_some_and(is_ident_char);
        if !at_boundary || !is_ident_char(character) {
            index += character.len_utf8();
            continue;
        }

        let key_end = input[index..]
            .find(|value: char| !is_ident_char(value))
            .map(|relative| index + relative)
            .unwrap_or(input.len());
        let key = &input[index..key_end];
        if !is_sensitive_key(key) {
            index = key_end;
            continue;
        }

        let mut separator_at = key_end;
        if let Some(quote) = input[separator_at..].chars().next() {
            if quote == '"' || quote == '\'' {
                separator_at += quote.len_utf8();
            }
        }
        while separator_at < input.len() {
            let Some(character) = input[separator_at..].chars().next() else {
                break;
            };
            if character.is_whitespace() {
                separator_at += character.len_utf8();
            } else {
                break;
            }
        }
        let Some(separator) = input[separator_at..].chars().next() else {
            index = key_end;
            continue;
        };
        if separator != '=' && separator != ':' {
            index = key_end;
            continue;
        }
        let mut value_start = separator_at + separator.len_utf8();
        while value_start < input.len() {
            let Some(character) = input[value_start..].chars().next() else {
                break;
            };
            if is_inline_whitespace(character) {
                value_start += character.len_utf8();
            } else {
                break;
            }
        }

        let (value, consumed) = take_value(&input[value_start..], is_header_key(key));
        output.push_str(&input[cursor..index]);
        output.push_str(&input[index..value_start]);
        if value.is_empty() {
            // The value may be placed on the following, indented line(s). The
            // continuation is replaced below before the loop resumes.
        } else if value.trim_matches(|character| character == '"' || character == '\'') == REDACTED
        {
            output.push_str(value);
        } else if let Some(quote) = value
            .chars()
            .next()
            .filter(|quote| *quote == '"' || *quote == '\'')
        {
            output.push(quote);
            output.push_str(REDACTED);
            output.push(quote);
        } else {
            output.push_str(REDACTED);
        }
        index = value_start + consumed;
        if value.is_empty() || is_block_scalar(value) {
            // Consume every indented line that continues this value so a
            // secret split over lines cannot survive in the tail.
            if let Some(continuation) = continuation_block(&input[index..]) {
                output.push_str(&input[index..index + continuation.prefix_len]);
                output.push_str(REDACTED);
                index += continuation.consumed;
            }
        }
        cursor = index;
    }
    output.push_str(&input[cursor..]);
    output
}

/// One indented block that continues a sensitive assignment value.
struct Continuation {
    /// Byte length from the value position through the header line and the
    /// first content line's indent.
    prefix_len: usize,
    /// Byte length of the consumed block, excluding the following line break.
    consumed: usize,
}

/// Find an indented block that follows a sensitive assignment.
///
/// Both a value on the next line:
///
/// ```text
/// password:
///   hunter2
/// ```
///
/// and a YAML block scalar (`password: |`) place the secret in indented
/// continuation lines. A block scalar header may carry a trailing comment
/// (`password: |2 # note`); the comment ends the header line but does not end
/// the block. Blank lines are allowed inside the block. A non-indented line
/// ends it. The header, first line break and indent are preserved so the shape
/// of the surrounding text is unchanged.
fn continuation_block(input: &str) -> Option<Continuation> {
    let mut cursor = 0;
    while let Some(character) = input[cursor..].chars().next() {
        if is_inline_whitespace(character) {
            cursor += character.len_utf8();
        } else {
            break;
        }
    }
    if input[cursor..].starts_with('#') {
        cursor += line_content_len(&input[cursor..]);
    }
    cursor += line_break_len(&input[cursor..])?;

    let mut prefix_len = 0;
    let mut consumed = 0;
    let mut saw_content = false;
    loop {
        let indent = leading_whitespace(&input[cursor..]);
        let content_start = cursor + indent;
        let content_len = line_content_len(&input[content_start..]);
        if indent == 0 && content_len > 0 {
            break;
        }
        if content_len > 0 {
            if !saw_content {
                prefix_len = content_start;
            }
            saw_content = true;
            consumed = content_start + content_len;
        }
        let line_end = content_start + content_len;
        match line_break_len(&input[line_end..]) {
            Some(length) => cursor = line_end + length,
            None => break,
        }
    }
    saw_content.then_some(Continuation {
        prefix_len,
        consumed,
    })
}

fn leading_whitespace(input: &str) -> usize {
    input
        .chars()
        .take_while(|character| is_inline_whitespace(*character))
        .map(char::len_utf8)
        .sum()
}

/// Whitespace that can indent or pad a value without ending its line.
fn is_inline_whitespace(character: char) -> bool {
    character.is_whitespace() && character != '\n' && character != '\r'
}

fn line_content_len(input: &str) -> usize {
    input.find(['\n', '\r']).unwrap_or(input.len())
}

fn line_break_len(input: &str) -> Option<usize> {
    if input.starts_with("\r\n") {
        Some(2)
    } else if input.starts_with('\n') || input.starts_with('\r') {
        Some(1)
    } else {
        None
    }
}

/// YAML block scalar indicators introduce an indented multiline value.
///
/// A block scalar header is `|` or `>` followed by an optional chomping
/// indicator (`+` or `-`) and an optional explicit indentation indicator
/// (`1`-`9`), in either order. YAML permits all of `|`, `|-`, `|+`, `|2`,
/// `|2-`, `|-2`, `|+2`, `>2`, `>2+`, and so on; every such form must consume
/// its indented body so a multiline secret cannot bypass redaction.
fn is_block_scalar(value: &str) -> bool {
    let mut characters = value.trim().chars();
    if !matches!(characters.next(), Some('|' | '>')) {
        return false;
    }
    let mut chomping = false;
    let mut indentation = false;
    for character in characters {
        match character {
            '+' | '-' if !chomping => chomping = true,
            '1'..='9' if !indentation => indentation = true,
            _ => return false,
        }
    }
    true
}

/// Return one assignment value and its byte length. Header values can contain
/// spaces (`Bearer token`, cookie pairs), so they are consumed to end of line.
fn take_value(input: &str, whole_line: bool) -> (&str, usize) {
    let Some(first) = input.chars().next() else {
        return ("", 0);
    };
    if first == '"' || first == '\'' {
        let mut escaped = false;
        for (offset, character) in input.char_indices().skip(1) {
            if escaped {
                escaped = false;
                continue;
            }
            if character == '\\' {
                escaped = true;
                continue;
            }
            if character == first {
                let end = offset + character.len_utf8();
                return (&input[..end], end);
            }
        }
        return (input, input.len());
    }
    if first == '[' {
        let end = input
            .find(']')
            .map(|index| index + 1)
            .unwrap_or(input.len());
        return (&input[..end], end);
    }
    let end = if whole_line {
        whole_line_end(input)
    } else {
        input
            .find(|character: char| {
                character.is_whitespace()
                    || matches!(character, ',' | ';' | '&' | '}' | ']' | '"' | '\'')
            })
            .unwrap_or(input.len())
    };
    (&input[..end], end)
}

fn whole_line_end(input: &str) -> usize {
    for (index, character) in input.char_indices() {
        if character == '\n' || character == '\r' {
            return index;
        }
        if character.is_whitespace() {
            let rest = &input[index + character.len_utf8()..];
            let rest = rest.trim_start();
            if starts_with_assignment(rest) {
                return index;
            }
        }
    }
    input.len()
}

fn starts_with_assignment(input: &str) -> bool {
    let key_end = input
        .find(|character: char| !is_ident_char(character))
        .unwrap_or(input.len());
    if key_end == 0 {
        return false;
    }
    let mut rest = &input[key_end..];
    if let Some(quote) = rest.chars().next() {
        if quote == '"' || quote == '\'' {
            rest = &rest[quote.len_utf8()..];
        }
    }
    let rest = rest.trim_start();
    rest.starts_with('=') || rest.starts_with(':')
}

fn is_header_key(key: &str) -> bool {
    let normalized = normalize_key(key);
    matches!(
        normalized.as_str(),
        "authorization" | "proxy_authorization" | "cookie" | "set_cookie"
    ) || normalized.ends_with("_authorization")
}

fn redact_bearer_tokens(input: &str) -> String {
    let lowercase = input.to_ascii_lowercase();
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(relative) = lowercase[cursor..].find("bearer") {
        let start = cursor + relative;
        let boundary = start == 0
            || !lowercase[..start]
                .chars()
                .next_back()
                .is_some_and(is_ident_char);
        if !boundary {
            output.push_str(&input[cursor..start + "bearer".len()]);
            cursor = start + "bearer".len();
            continue;
        }

        let after_scheme = start + "bearer".len();
        let remainder = &input[after_scheme..];
        let whitespace = remainder.len() - remainder.trim_start().len();
        if whitespace == 0 {
            output.push_str(&input[cursor..after_scheme]);
            cursor = after_scheme;
            continue;
        }

        let token_start = after_scheme + whitespace;
        let token_len = input[token_start..]
            .find(|character: char| {
                character.is_whitespace() || matches!(character, ',' | ';' | '"' | '\'' | '}' | ']')
            })
            .unwrap_or(input.len() - token_start);
        output.push_str(&input[cursor..token_start]);
        if token_len == 0 || input[token_start..].starts_with(REDACTED) {
            output.push_str(&input[token_start..token_start + token_len]);
        } else {
            output.push_str(REDACTED);
        }
        cursor = token_start + token_len;
    }
    output.push_str(&input[cursor..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn assignments_and_bearer_tokens_are_redacted() {
        let input = concat!(
            "Authorization: Bearer top-secret-token ",
            "password=\"hunter2\" ",
            "access-token=abc123 ",
            "api_key: sk-live ",
            "safe_field=visible"
        );
        let output = redact_text(input);
        assert!(!output.contains("top-secret-token"));
        assert!(!output.contains("hunter2"));
        assert!(!output.contains("abc123"));
        assert!(!output.contains("sk-live"));
        assert!(output.contains("safe_field=visible"));
        assert!(output.matches(REDACTED).count() >= 4);
        assert_eq!(redact_text(&output), output);
    }

    #[test]
    fn urls_and_private_keys_are_redacted() {
        let url = "broker mqtt://host-user:host-password@broker.example:8883/path";
        let output = redact_text(url);
        assert!(!output.contains("host-password"));
        assert!(output.contains("broker.example:8883"));

        let label = "PRIVATE KEY";
        let pem = format!(
            "before\n-----BEGIN RSA {label}-----\nMIIEow\n-----END RSA {label}-----\nafter"
        );
        let output = redact_text(&pem);
        assert!(!output.contains("MIIEow"));
        assert!(output.contains(REDACTED_PRIVATE_KEY));
        assert!(output.starts_with("before\n"));
        assert!(output.ends_with("\nafter"));

        let incomplete = format!("-----BEGIN {label}-----\nMIIEow");
        assert!(!redact_text(&incomplete).contains("MIIEow"));
    }

    #[test]
    fn json_redaction_masks_only_sensitive_keys() {
        let mut value = json!({
            "password": "hunter2",
            "nested": {
                "access-token": "abc123",
                "notes": "Authorization: Bearer top-secret"
            },
            "trace_id": "0123456789abcdef",
            "error_code": "store_write_failed",
            "count": 7
        });
        redact_json(&mut value);
        assert_eq!(value["password"], REDACTED);
        assert_eq!(value["nested"]["access-token"], REDACTED);
        assert_eq!(value["trace_id"], "0123456789abcdef");
        assert_eq!(value["error_code"], "store_write_failed");
        assert_eq!(value["count"], 7);
        assert!(!value.to_string().contains("hunter2"));
        assert!(!value.to_string().contains("top-secret"));
    }

    #[test]
    fn proxy_authorization_is_redacted_as_a_header_and_assignment() {
        for input in [
            "Proxy-Authorization: Basic dXNlcjpwYXNz",
            "proxy_authorization=Basic dXNlcjpwYXNz",
            "Proxy-Authorization: dXNlcjpwYXNz",
            "proxyAuthorization: Basic dXNlcjpwYXNz",
            "X-Proxy-Authorization: Basic dXNlcjpwYXNz",
            "{\"proxyAuthorization\":\"Basic dXNlcjpwYXNz\"}",
        ] {
            let output = redact_text(input);
            assert!(!output.contains("dXNlcjpwYXNz"), "{input} -> {output}");
            assert!(output.contains(REDACTED), "{input} -> {output}");
            assert_eq!(redact_text(&output), output, "not idempotent: {output}");
        }

        let mut value = json!({"Proxy-Authorization": "Basic dXNlcjpwYXNz"});
        redact_json(&mut value);
        assert_eq!(value["Proxy-Authorization"], REDACTED);
    }

    #[test]
    fn camel_case_secret_keys_are_redacted_without_over_reaching() {
        let input = concat!(
            "accessToken=at-secret ",
            "clientSecret: cs-secret ",
            "refreshToken=rt-secret ",
            "apiKey=ak-secret ",
            "secretKey=sk-secret ",
            "privateKey=pk-secret ",
            "APIKey=api-secret ",
            "MQTTPassword=mqtt-secret ",
            "tokenCount=3 ",
            "monkey=banana ",
            "sortKey=name"
        );
        let output = redact_text(input);
        for secret in [
            "at-secret",
            "cs-secret",
            "rt-secret",
            "ak-secret",
            "sk-secret",
            "pk-secret",
            "api-secret",
            "mqtt-secret",
        ] {
            assert!(!output.contains(secret), "{secret} leaked: {output}");
        }
        for visible in ["tokenCount=3", "monkey=banana", "sortKey=name"] {
            assert!(output.contains(visible), "{visible} lost: {output}");
        }
        assert_eq!(redact_text(&output), output);

        let mut value = json!({
            "accessToken": "at-secret",
            "clientSecret": "cs-secret",
            "refreshToken": "rt-secret",
            "apiKey": "ak-secret",
            "secretKey": "sk-secret",
            "privateKey": "pk-secret",
            "tokenCount": 3,
            "monkey": "banana"
        });
        redact_json(&mut value);
        for key in [
            "accessToken",
            "clientSecret",
            "refreshToken",
            "apiKey",
            "secretKey",
            "privateKey",
        ] {
            assert_eq!(value[key], REDACTED, "{key} was not redacted");
        }
        assert_eq!(value["tokenCount"], 3);
        assert_eq!(value["monkey"], "banana");
    }

    #[test]
    fn indented_multiline_assignment_values_are_redacted() {
        let input = concat!(
            "password:\n  hunter2\n",
            "clientSecret:\n\ttabbed-secret\n",
            "refreshToken: |\n  block-one\n  block-two\n",
            "note:\n  keep-me\n",
            "next=ok"
        );
        let output = redact_text(input);
        for secret in ["hunter2", "tabbed-secret", "block-one", "block-two"] {
            assert!(!output.contains(secret), "{secret} leaked: {output}");
        }
        assert!(output.contains("note:\n  keep-me"), "{output}");
        assert!(output.contains("next=ok"), "{output}");
        assert_eq!(redact_text(&output), output, "not idempotent: {output}");

        let crlf = redact_text("password:\r\n  hunter2\r\nnext=ok");
        assert!(!crlf.contains("hunter2"), "{crlf}");
        assert_eq!(redact_text(&crlf), crlf);
    }

    #[test]
    fn diagnostics_redacts_yaml_block_scalar_indentation_indicators() {
        // YAML allows the chomping indicator and the explicit indentation
        // indicator in either order. Every form opens a block scalar body, so
        // the body must be consumed rather than merely its header.
        for indicator in [
            "|2", "|2-", "|-2", "|2+", "|+2", "|9", ">2", ">2-", ">-2", ">+2",
        ] {
            let input = format!("password: {indicator}\n  block-secret\nnext=ok");
            let output = redact_text(&input);
            assert!(
                !output.contains("block-secret"),
                "{indicator} leaked its body: {output}"
            );
            assert!(output.contains("next=ok"), "{indicator}: {output}");
            assert_eq!(
                redact_text(&output),
                output,
                "{indicator} is not idempotent: {output}"
            );
        }

        // Digits outside YAML's `1`-`9` indentation range, repeated indicators
        // and unrelated text are not block scalar headers.
        for value in ["|0", "|10", "|+-", "|-+", "|22", "x|2", ""] {
            assert!(
                !is_block_scalar(value),
                "{value} must not be a block scalar"
            );
        }

        // Non-sensitive keys keep their block scalars, and a plain scalar that
        // merely contains `|` is not a block scalar.
        for untouched in [
            "note: |2\n  visible\nnext=ok",
            "summary: >-\n  visible prose\nnext=ok",
            "query: a|b\nnext=ok",
            "token_count: 3\nmonkey: banana\nsort_key: name",
        ] {
            assert_eq!(redact_text(untouched), untouched, "{untouched}");
        }
    }

    #[test]
    fn diagnostics_redacts_yaml_block_scalar_header_comments() {
        // A comment terminates the block scalar header, not the block itself.
        for header in [
            "| # note",
            "> # note",
            "|2 # note",
            "|2- # note",
            "|-2 # note",
            "|+2  # note",
            ">2- # note",
        ] {
            let input = format!("password: {header}\n  comment-secret\nnext=ok");
            let output = redact_text(&input);
            assert!(
                !output.contains("comment-secret"),
                "{header} leaked its body: {output}"
            );
            assert!(
                output.contains("# note"),
                "{header} lost its header comment: {output}"
            );
            assert!(output.contains("next=ok"), "{header}: {output}");
            assert_eq!(
                redact_text(&output),
                output,
                "{header} is not idempotent: {output}"
            );
        }

        // The comment must not re-enable redaction of unrelated following
        // content, and a commented non-sensitive header stays intact.
        let input = "password: | # note\n  secret-value\nnote: | # note\n  keep-me\nnext=ok";
        let output = redact_text(input);
        assert!(!output.contains("secret-value"), "{output}");
        assert!(output.contains("note: | # note\n  keep-me"), "{output}");
        assert_eq!(redact_text(&output), output, "not idempotent: {output}");

        // A `#` in the value position is only a comment when whitespace
        // separates it from the key, so `password=#hunter2` still redacts.
        let output = redact_text("password=#hunter2");
        assert!(!output.contains("hunter2"), "{output}");
    }
}
