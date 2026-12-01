//! Media type normalization at the Host cache boundary.
//!
//! Adapters and older history entries can carry an empty value, a parameterized
//! value (`image/png; charset=binary`) or a non-ASCII/control value. Core
//! rejects an empty media type, so caching one turns every retry into a
//! permanent failure. The Host normalizes once before upload and again before
//! serving a cache hit, falling back to `application/octet-stream`.

/// The only media type the Host caches when the source value is unusable.
pub const FALLBACK_MEDIA_TYPE: &str = "application/octet-stream";
/// Maximum accepted length of the raw value, including parameters.
const MAX_MEDIA_TYPE_BYTES: usize = 128;

/// Normalize one source media type into a cache-safe essence.
///
/// * trim surrounding whitespace
/// * strip parameters (`;` and everything after)
/// * lowercase the essence
/// * reject non-ASCII, control characters, an over-long value or a malformed
///   `type/subtype`
/// * return `application/octet-stream` when nothing valid remains
pub fn normalize_media_type(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() || value.len() > MAX_MEDIA_TYPE_BYTES {
        return FALLBACK_MEDIA_TYPE.to_string();
    }
    if !value.is_ascii() || value.chars().any(char::is_control) {
        return FALLBACK_MEDIA_TYPE.to_string();
    }
    let essence = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !valid_essence(&essence) {
        return FALLBACK_MEDIA_TYPE.to_string();
    }
    essence
}

fn valid_essence(essence: &str) -> bool {
    let Some((top, sub)) = essence.split_once('/') else {
        return false;
    };
    !top.is_empty()
        && !sub.is_empty()
        && !sub.contains('/')
        && top.bytes().all(is_token)
        && sub.bytes().all(is_token)
}

fn is_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_empty_parameterized_and_mixed_case_values() {
        assert_eq!(normalize_media_type(""), FALLBACK_MEDIA_TYPE);
        assert_eq!(normalize_media_type("   "), FALLBACK_MEDIA_TYPE);
        assert_eq!(normalize_media_type(" image/png "), "image/png");
        assert_eq!(
            normalize_media_type("image/png; charset=binary"),
            "image/png"
        );
        assert_eq!(normalize_media_type("IMAGE/PNG"), "image/png");
        assert_eq!(
            normalize_media_type("text/plain;charset=utf-8"),
            "text/plain"
        );
    }

    #[test]
    fn rejects_non_ascii_control_overlong_and_malformed_values() {
        assert_eq!(normalize_media_type("image/照片"), FALLBACK_MEDIA_TYPE);
        assert_eq!(normalize_media_type("image/png\u{7}"), FALLBACK_MEDIA_TYPE);
        assert_eq!(
            normalize_media_type("not-a-media-type"),
            FALLBACK_MEDIA_TYPE
        );
        assert_eq!(normalize_media_type("image/"), FALLBACK_MEDIA_TYPE);
        assert_eq!(normalize_media_type("/png"), FALLBACK_MEDIA_TYPE);
        assert_eq!(normalize_media_type("image/png/extra"), FALLBACK_MEDIA_TYPE);
        let long = format!("image/{}", "x".repeat(MAX_MEDIA_TYPE_BYTES));
        assert_eq!(normalize_media_type(&long), FALLBACK_MEDIA_TYPE);
        let parameter = format!("image/png; {}", "x".repeat(MAX_MEDIA_TYPE_BYTES));
        assert_eq!(normalize_media_type(&parameter), FALLBACK_MEDIA_TYPE);
        assert_eq!(
            normalize_media_type("image/png; charset=照片"),
            FALLBACK_MEDIA_TYPE
        );
    }
}
