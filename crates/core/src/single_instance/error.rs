//! Typed failures for the single-instance guard (`LTH-8700..8799`).
//!
//! These are not `DblError` variants: the guard is its own module with its own
//! code range (`docs/architecture/error-codes.md`), so it never edits `error.rs`.
//! Messages are English, carry no secret and name no path that could contain one.

use std::fmt;

/// The app lock could not be created or read.
pub const CODE_LOCK_FAILED: &str = "LTH-8701";
/// The "show" socket could not be created.
pub const CODE_SOCKET_FAILED: &str = "LTH-8702";
/// The running app did not answer a "show" request within the bound.
pub const CODE_NO_ANSWER: &str = "LTH-8703";

/// A failure while guarding a data home.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SingleInstanceError {
    /// The lock file could not be created.
    LockFailed {
        /// Why creating or locking the file failed.
        reason: String,
    },
    /// The local socket could not be bound.
    SocketFailed {
        /// Why the bind failed (for example a `sun_path` length limit).
        reason: String,
    },
    /// The running app held the lock but did not answer shortly.
    NoAnswer {
        /// How long the sender waited, in milliseconds.
        waited_ms: u64,
    },
}

impl SingleInstanceError {
    /// Stable `LTH-xxxx` code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::LockFailed { .. } => CODE_LOCK_FAILED,
            Self::SocketFailed { .. } => CODE_SOCKET_FAILED,
            Self::NoAnswer { .. } => CODE_NO_ANSWER,
        }
    }

    /// Friendly English message, safe to print.
    pub fn user_message(&self) -> String {
        match self {
            Self::LockFailed { .. } => {
                "Localith could not create its single-instance lock, so it started anyway. \
                 Another copy may open a second window."
                    .to_owned()
            }
            Self::SocketFailed { .. } => {
                "Localith could not open its single-instance channel, so it started anyway. \
                 Another copy may open a second window."
                    .to_owned()
            }
            Self::NoAnswer { waited_ms } => format!(
                "Localith is already running for this data home but did not answer within \
                 {waited_ms} ms. Use the window that is already open."
            ),
        }
    }

    /// The stable code together with the message, as the CLI and logs print it.
    pub fn diagnostic(&self) -> String {
        format!("[{}] {}", self.code(), self.user_message())
    }
}

impl fmt::Display for SingleInstanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.diagnostic())
    }
}

impl std::error::Error for SingleInstanceError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Vec<SingleInstanceError> {
        vec![
            SingleInstanceError::LockFailed {
                reason: "denied".to_owned(),
            },
            SingleInstanceError::SocketFailed {
                reason: "too long".to_owned(),
            },
            SingleInstanceError::NoAnswer { waited_ms: 3000 },
        ]
    }

    #[test]
    fn every_variant_has_a_code_in_range_and_a_message() {
        for err in all() {
            let code = err.code();
            assert!(code.starts_with("LTH-87"), "code out of range: {code}");
            assert!(!err.user_message().is_empty());
            assert!(err.diagnostic().starts_with('['));
            assert!(err.diagnostic().contains(code));
            // Display is the diagnostic; the std Error impl is present.
            assert_eq!(format!("{err}"), err.diagnostic());
            let _: &dyn std::error::Error = &err;
        }
    }

    #[test]
    fn codes_are_unique_and_stable() {
        assert_eq!(CODE_LOCK_FAILED, "LTH-8701");
        assert_eq!(CODE_SOCKET_FAILED, "LTH-8702");
        assert_eq!(CODE_NO_ANSWER, "LTH-8703");
        let codes: Vec<&str> = all().iter().map(|e| e.code()).collect();
        assert_eq!(
            codes,
            vec![CODE_LOCK_FAILED, CODE_SOCKET_FAILED, CODE_NO_ANSWER]
        );
    }

    #[test]
    fn no_answer_names_the_wait() {
        let msg = SingleInstanceError::NoAnswer { waited_ms: 3000 }.user_message();
        assert!(msg.contains("3000"));
    }
}
