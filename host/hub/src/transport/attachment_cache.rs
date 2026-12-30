//! Stable content cache keys for committed attachment occurrences.
//!
//! A key is a domain-separated SHA-256 over the session identity and the
//! native attachment identity (store id, media type and declared byte length).
//! It is deterministic across history reads and Host restarts, so a client can
//! reuse one verified local copy instead of re-downloading the same occurrence
//! after every history refresh.
//!
//! The key is an opaque digest: it never encodes a Host path, display name or
//! secret, and it is not an authorization token. A read still needs the sealed
//! occurrence reference, which the Host re-issues per response.

use sha2::{Digest, Sha256};

use crate::types::NativeAttachmentRef;

/// Domain separation for attachment cache keys.
const DOMAIN: &[u8] = b"whalerein/attachment-cache/v1";

/// Derive the stable cache key of one native occurrence in a session.
pub fn cache_key(session_id: &str, native: &NativeAttachmentRef) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN);
    hash_field(&mut hasher, session_id.as_bytes());
    hash_field(&mut hasher, native.attachment_id.as_bytes());
    hash_field(&mut hasher, native.media_type.as_bytes());
    // The declared length is part of the identity: two different objects that
    // share a store id (a re-written file, for example) must not collide.
    hasher.update(native.bytes.unwrap_or_default().to_be_bytes());
    hex::encode(hasher.finalize())
}

/// Length-prefix one field so concatenated inputs stay unambiguous.
fn hash_field(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native(id: &str) -> NativeAttachmentRef {
        NativeAttachmentRef {
            attachment_id: id.into(),
            media_type: "image/png".into(),
            width: Some(4),
            height: Some(3),
            bytes: Some(9),
            name: Some("private-name.png".into()),
        }
    }

    #[test]
    fn the_key_is_stable_across_equal_occurrences() {
        assert_eq!(
            cache_key("s1", &native("sha256:a")),
            cache_key("s1", &native("sha256:a"))
        );
        assert_eq!(
            cache_key("s1", &native("sha256:a")).len(),
            64,
            "the key is a lowercase hex SHA-256 digest"
        );
    }

    #[test]
    fn the_key_binds_the_session_and_the_whole_native_identity() {
        let base = cache_key("s1", &native("sha256:a"));
        assert_ne!(base, cache_key("s2", &native("sha256:a")));
        assert_ne!(base, cache_key("s1", &native("sha256:b")));
        let mut other_media = native("sha256:a");
        other_media.media_type = "image/jpeg".into();
        assert_ne!(base, cache_key("s1", &other_media));
        let mut other_bytes = native("sha256:a");
        other_bytes.bytes = Some(10);
        assert_ne!(base, cache_key("s1", &other_bytes));
    }

    #[test]
    fn adjacent_field_values_do_not_collide() {
        // Length-prefixing means "ab"+"c" and "a"+"bc" are different inputs.
        assert_ne!(cache_key("ab", &native("c")), cache_key("a", &native("bc")));
    }

    #[test]
    fn the_key_never_carries_a_path_or_display_name() {
        let mut with_name = native("sha256:a");
        with_name.name = Some("/Users/private/demo.png".into());
        let key = cache_key("s1", &with_name);
        assert!(!key.contains("demo"));
        assert!(!key.contains("Users"));
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
