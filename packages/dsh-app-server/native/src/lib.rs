#[cfg(windows)]
mod security;
#[cfg(windows)]
pub use security::OwnerAccess;

pub const PIPE_BASE: &str = r"\\.\pipe\dsh-app-server-";

pub fn valid_endpoint_id(id: &str) -> bool {
    id.len() == 17
        && id.as_bytes()[8] == b'-'
        && id
            .bytes()
            .enumerate()
            .all(|(index, byte)| index == 8 || matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::valid_endpoint_id;

    #[test]
    fn accepts_only_the_local_endpoint_id() {
        assert!(valid_endpoint_id("1234abcd-0123abcd"));
        assert!(!valid_endpoint_id("1234abcd/0123abcd"));
        assert!(!valid_endpoint_id("A234abcd-0123abcd"));
        assert!(!valid_endpoint_id("1234abcd-0123abcd.txt"));
    }
}
