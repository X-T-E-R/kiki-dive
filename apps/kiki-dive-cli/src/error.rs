//! Coded process errors shared by the binary and its library modules.

use std::fmt;

use kiki_dive_runtime::cli::{ExitStatusCode, machine_error};

/// Boxed error type used across the CLI binary and library modules.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Error with an explicit process exit code and machine-readable code.
#[derive(Debug)]
pub struct CodedError {
    pub exit: ExitStatusCode,
    pub code: &'static str,
    pub detail: String,
    pub announce: bool,
}

impl CodedError {
    pub fn status(exit: ExitStatusCode, announce: bool) -> Self {
        Self {
            exit,
            code: exit.name(),
            detail: machine_error(exit),
            announce,
        }
    }

    pub fn with_detail(
        exit: ExitStatusCode,
        code: &'static str,
        detail: impl Into<String>,
        announce: bool,
    ) -> Self {
        Self {
            exit,
            code,
            detail: detail.into(),
            announce,
        }
    }
}

impl fmt::Display for CodedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for CodedError {}

/// Interrupt error rendered as a silent SIGINT exit.
pub fn interrupted() -> Error {
    Box::new(CodedError::with_detail(
        ExitStatusCode::SigInt,
        "interrupted",
        "Interrupted",
        true,
    ))
}
