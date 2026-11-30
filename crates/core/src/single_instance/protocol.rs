//! The one message the "show" channel carries, and the bounds on it.
//!
//! The channel is a single line of text: `show <version>`. There are no
//! commands, paths or secrets, so a peer can never ask the app to do anything
//! beyond bringing its window up. Parsing is strict: anything else is ignored,
//! and both the size and the read time are bounded.

use std::time::Duration;

/// The only verb the channel accepts.
pub const SHOW_VERB: &str = "show";

/// Longest message accepted, in bytes. `show <semver>` is far smaller; the
/// bound only stops a hostile peer from streaming forever.
pub const MAX_MESSAGE_BYTES: usize = 64;

/// How long the running app keeps a connection open to read one message.
pub const RECEIVE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a second launch waits for the running app before giving up.
pub const SHOW_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

/// One decoded request from a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShowRequest {
    /// Version string the sender reported (for the "restart required" notice).
    /// Bounded to a token; it is informational only.
    pub version: String,
}

impl ShowRequest {
    /// Serialises the request into the one accepted wire form.
    pub fn encode(&self) -> Vec<u8> {
        format!("{SHOW_VERB} {}\n", self.version).into_bytes()
    }

    /// Parses a received byte buffer. Returns `None` for anything but
    /// `show <token>` within [`MAX_MESSAGE_BYTES`].
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_MESSAGE_BYTES {
            return None;
        }
        let text = std::str::from_utf8(bytes).ok()?;
        let line = text.trim_end_matches(['\r', '\n']);
        let mut parts = line.splitn(2, ' ');
        let verb = parts.next()?;
        if verb != SHOW_VERB {
            return None;
        }
        let version = parts.next().unwrap_or_default();
        if !valid_version_token(version) {
            return None;
        }
        Some(Self {
            version: version.to_owned(),
        })
    }
}

/// A version token: printable, no whitespace, short. Empty is allowed (an older
/// or very early sender may not name a version).
fn valid_version_token(version: &str) -> bool {
    version.len() <= 40
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_show_request_round_trips() {
        let req = ShowRequest {
            version: "0.4.5".to_owned(),
        };
        let bytes = req.encode();
        assert_eq!(bytes, b"show 0.4.5\n");
        assert_eq!(ShowRequest::decode(&bytes), Some(req));
    }

    #[test]
    fn an_empty_version_is_accepted() {
        assert_eq!(
            ShowRequest::decode(b"show\n"),
            Some(ShowRequest {
                version: String::new()
            })
        );
    }

    #[test]
    fn other_verbs_and_junk_are_rejected() {
        assert_eq!(ShowRequest::decode(b"quit\n"), None);
        assert_eq!(ShowRequest::decode(b"show ; rm -rf /\n"), None);
        assert_eq!(ShowRequest::decode(b""), None);
        assert_eq!(ShowRequest::decode(b"sho\n"), None);
        // no command injection surface: only `show` ever parses
        assert_eq!(ShowRequest::decode(b"show a b"), None);
    }

    #[test]
    fn oversize_messages_are_rejected() {
        let mut big = b"show ".to_vec();
        big.extend(std::iter::repeat_n(b'1', MAX_MESSAGE_BYTES));
        assert_eq!(ShowRequest::decode(&big), None);
    }

    #[test]
    fn the_version_token_is_bounded_and_printable() {
        assert_eq!(
            ShowRequest::decode(b"show 0.4.4-rc.1+build_7"),
            Some(ShowRequest {
                version: "0.4.4-rc.1+build_7".to_owned()
            })
        );
        let long = format!("show {}", "1".repeat(41));
        assert_eq!(ShowRequest::decode(long.as_bytes()), None);
        assert_eq!(ShowRequest::decode(b"show tab\there"), None);
    }

    #[test]
    fn bounds_are_small() {
        const {
            assert!(MAX_MESSAGE_BYTES <= 64);
        }
        assert!(RECEIVE_TIMEOUT <= Duration::from_secs(2));
        assert!(SHOW_REQUEST_TIMEOUT <= Duration::from_secs(3));
    }
}
