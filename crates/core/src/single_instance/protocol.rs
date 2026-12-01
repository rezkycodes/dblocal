//! The two messages the local channel carries, and the bounds on them.
//!
//! The channel is a single line of text: `show <version>` or
//! `autostart <version>`. There are no other verbs, no paths and no secrets, so
//! a peer can never ask the app to do anything beyond bringing its window up or
//! running the login-instance pass. Parsing is strict; both the size and the
//! read time are bounded.

use std::time::Duration;

/// Ask the running app to show its window.
pub const SHOW_VERB: &str = "show";
/// Ask the running app to start its autostart-flagged instances, without
/// opening or raising a window.
pub const AUTOSTART_VERB: &str = "autostart";

/// Longest message accepted, in bytes. Both verbs with a semver are far
/// smaller; the bound only stops a hostile peer from streaming forever.
pub const MAX_MESSAGE_BYTES: usize = 64;

/// How long the running app waits for the one message from a peer.
///
/// Each connection is read on its own thread, so this only bounds how long a
/// silent peer holds that thread; the accept loop keeps serving meanwhile. On
/// Unix it is applied as the socket read timeout; on Windows (where pipe timeouts
/// are unsupported) the per-connection thread blocking in `read` is the bound.
pub const RECEIVE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the running app waits for the peer to read its `ok` acknowledgement.
///
/// The reply is one short write on the peer's own thread; a peer that never reads
/// cannot pin the accept loop, and its thread ends when the write is refused or
/// the connection is dropped.
pub const SEND_TIMEOUT: Duration = Duration::from_millis(500);

/// How long a second launch waits for the running app before giving up.
pub const SHOW_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

/// Poll interval while a bounded read or connect waits.
pub const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// One decoded message from a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShowRequest {
    /// `show <version>`: open or raise the window.
    Show {
        /// Version string the sender reported (for the "restart required"
        /// notice). Informational only.
        version: String,
    },
    /// `autostart <version>`: run the login-instance pass, quietly.
    Autostart {
        /// Version string the sender reported. Informational only.
        version: String,
    },
}

impl ShowRequest {
    /// Builds a `show` request for this build.
    pub fn show(version: impl Into<String>) -> Self {
        Self::Show {
            version: version.into(),
        }
    }

    /// Builds an `autostart` request for this build.
    pub fn autostart(version: impl Into<String>) -> Self {
        Self::Autostart {
            version: version.into(),
        }
    }

    /// The version the sender reported.
    pub fn version(&self) -> &str {
        match self {
            Self::Show { version } | Self::Autostart { version } => version,
        }
    }

    /// Serialises the request into the one accepted wire form.
    pub fn encode(&self) -> Vec<u8> {
        let (verb, version) = match self {
            Self::Show { version } => (SHOW_VERB, version),
            Self::Autostart { version } => (AUTOSTART_VERB, version),
        };
        format!("{verb} {version}\n").into_bytes()
    }

    /// Parses a received byte buffer. Returns `None` for anything but one of
    /// the two verbs with a version token, within [`MAX_MESSAGE_BYTES`].
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_MESSAGE_BYTES {
            return None;
        }
        let text = std::str::from_utf8(bytes).ok()?;
        let line = text.trim_end_matches(['\r', '\n']);
        let mut parts = line.splitn(2, ' ');
        let verb = parts.next()?;
        let version = parts.next().unwrap_or_default();
        if !valid_version_token(version) {
            return None;
        }
        let version = version.to_owned();
        match verb {
            SHOW_VERB => Some(Self::Show { version }),
            AUTOSTART_VERB => Some(Self::Autostart { version }),
            _ => None,
        }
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
    fn both_requests_round_trip() {
        let show = ShowRequest::show("0.4.5");
        assert_eq!(show.encode(), b"show 0.4.5\n");
        assert_eq!(ShowRequest::decode(&show.encode()), Some(show));

        let auto = ShowRequest::autostart("0.4.5");
        assert_eq!(auto.encode(), b"autostart 0.4.5\n");
        assert_eq!(ShowRequest::decode(&auto.encode()), Some(auto));
    }

    #[test]
    fn an_empty_version_is_accepted() {
        assert_eq!(
            ShowRequest::decode(b"show\n"),
            Some(ShowRequest::Show {
                version: String::new()
            })
        );
        assert_eq!(
            ShowRequest::decode(b"autostart\n"),
            Some(ShowRequest::Autostart {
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
        assert_eq!(ShowRequest::decode(b"autostartx\n"), None);
        // no command injection surface: only the two verbs ever parse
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
            Some(ShowRequest::Show {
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
        assert!(SEND_TIMEOUT <= Duration::from_secs(1));
        assert!(SHOW_REQUEST_TIMEOUT <= Duration::from_secs(3));
        assert!(POLL_INTERVAL <= Duration::from_millis(50));
    }
}
