//! One error type. Every failure that a user could plausibly cause carries a
//! sentence explaining what to do about it, because a failure whose reason is
//! missing from the message costs more than the failure itself.

use std::fmt;

/// Why a call failed, where the answer changes what to do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ErrorKind {
    #[default]
    Other,
    /// The call ran past its deadline and was killed. Worth its own kind
    /// because asking again means waiting exactly as long again, which is the
    /// one failure where a retry costs more than it can possibly win.
    TimedOut,
    /// The CLI itself could not answer: a non-zero exit, or an error event in
    /// place of a message. Distinct from an answer that arrived and could not
    /// be parsed, which is what the retry exists for and which a model
    /// corrects readily when told what was wrong. Nothing about a refusal, a
    /// quota, or a crash is corrected by being asked the same thing again.
    CallFailed,
    /// A write failed locally, but the destination could not be reread to tell
    /// whether it landed. Repeating it blindly could duplicate the write.
    UncertainWrite,
    /// The process was told to stop while the call ran, and the call was
    /// killed. Nothing about the call went wrong, so nothing is retried or
    /// handed to a fallback: the next thing to do is stop.
    Interrupted,
    /// The push destination could not be verified before an attempt.
    PushDestination,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SparError {
    message: String,
    kind: ErrorKind,
}

impl SparError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: ErrorKind::Other,
        }
    }

    pub fn timed_out(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: ErrorKind::TimedOut,
        }
    }

    /// The CLI could not answer at all, as opposed to answering unusably.
    pub fn call_failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: ErrorKind::CallFailed,
        }
    }

    pub fn uncertain_write(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: ErrorKind::UncertainWrite,
        }
    }

    /// The process was told to stop while this ran.
    pub fn interrupted(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: ErrorKind::Interrupted,
        }
    }

    pub(crate) fn push_destination(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: ErrorKind::PushDestination,
        }
    }

    /// Replace the explanation without changing how callers classify the
    /// failure. Recovery checks use this after safely observing changed work:
    /// the call must not be retried, but its original failure kind still tells
    /// the workflow whether committed work can continue.
    pub fn with_message(&self, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: self.kind,
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Whether asking the same thing again could plausibly go better.
    pub fn worth_retrying(&self) -> bool {
        !matches!(
            self.kind,
            ErrorKind::TimedOut
                | ErrorKind::UncertainWrite
                | ErrorKind::Interrupted
                | ErrorKind::PushDestination
        )
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// The last line of a multi-line failure. Useful when a nested command's
    /// own error is the interesting part and the preamble is not.
    pub fn last_line(&self) -> &str {
        self.message.lines().next_back().unwrap_or(&self.message)
    }

    /// The line that says why a command failed: the last line on its stderr,
    /// or the exit status when stderr was empty. Any other error's last line.
    ///
    /// Not `last_line` for anything that may have printed a response:
    /// `proc::failure_message` puts stdout after stderr, and a paginated gh
    /// read that fails on a later page leaves the earlier pages on stdout.
    /// Their last line is somebody's comment, not gh's error.
    pub fn reason(&self) -> &str {
        let before_stdout = self
            .message
            .split("\n--- stdout ---")
            .next()
            .unwrap_or_default();
        before_stdout.lines().next_back().unwrap_or(before_stdout)
    }

    /// The first line, for one-line status output.
    pub fn first_line(&self) -> &str {
        self.message.lines().next().unwrap_or(&self.message)
    }
}

impl fmt::Display for SparError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SparError {}

impl From<std::io::Error> for SparError {
    fn from(e: std::io::Error) -> Self {
        SparError::new(e.to_string())
    }
}

impl From<serde_json::Error> for SparError {
    fn from(e: serde_json::Error) -> Self {
        SparError::new(format!("invalid JSON: {e}"))
    }
}

impl From<toml::de::Error> for SparError {
    fn from(e: toml::de::Error) -> Self {
        SparError::new(format!("invalid TOML: {e}"))
    }
}

pub type Result<T> = std::result::Result<T, SparError>;

/// Build a `SparError` with `format!` syntax.
#[macro_export]
macro_rules! spar_err {
    ($($arg:tt)*) => { $crate::error::SparError::new(format!($($arg)*)) };
}

/// Return early with a `SparError`.
#[macro_export]
macro_rules! bail {
    ($($arg:tt)*) => { return Err($crate::spar_err!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reason_is_the_last_line_on_stderr_and_not_a_page_on_stdout() {
        let e = SparError::new(
            "command failed (1): gh api --paginate x\n--- stderr ---\nwarning\nHTTP 502: Bad \
             Gateway\n--- stdout ---\n[{\"body\":\"private review feedback\"}]",
        );
        assert_eq!("HTTP 502: Bad Gateway", e.reason());
    }

    #[test]
    fn reason_is_the_exit_status_when_stderr_was_empty() {
        let e = SparError::new(
            "command failed (1): gh api --paginate x\n--- stdout ---\n[{\"body\":\"private\"}]",
        );
        assert_eq!("command failed (1): gh api --paginate x", e.reason());
    }

    #[test]
    fn reason_is_the_last_line_of_any_other_error() {
        assert_eq!("second", SparError::new("first\nsecond").reason());
        assert_eq!("", SparError::new("").reason());
    }
}
