//! Diagnostics for loading and validating a Starlark policy file.

use crate::ErrorLocation;
use crate::RuleError;
#[cfg(feature = "starlark")]
use codex_execpolicy_rules::TextPosition;
#[cfg(feature = "starlark")]
use codex_execpolicy_rules::TextRange;
#[cfg(feature = "starlark")]
use starlark::codemap::FileSpan;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

/// A failure to evaluate a policy file or validate its rules.
#[derive(Debug, Error)]
pub enum Error {
    #[cfg(feature = "starlark")]
    #[error("starlark error: {0}")]
    Starlark(starlark::Error),
    /// fork: a non-empty rule file in a build without the Starlark parser.
    #[cfg(not(feature = "starlark"))]
    #[error("exec policy rule files are not supported in this build: {0}")]
    Unsupported(String),
    #[error(transparent)]
    Rule(#[from] RuleError),
}

impl Error {
    /// Return the one-based source range when the failure has a span.
    pub fn location(&self) -> Option<ErrorLocation> {
        match self {
            #[cfg(feature = "starlark")]
            Error::Starlark(error) => error.span().map(error_location_from_file_span),
            #[cfg(not(feature = "starlark"))]
            Error::Unsupported(_) => None,
            Error::Rule(error) => error.location(),
        }
    }
}

/// Convert a parser span to the one-based coordinates used for policy diagnostics.
#[cfg(feature = "starlark")]
pub(crate) fn error_location_from_file_span(span: &FileSpan) -> ErrorLocation {
    let resolved = span.resolve_span();
    ErrorLocation {
        path: span.filename().to_string(),
        range: TextRange {
            start: TextPosition {
                line: resolved.begin.line + 1,
                column: resolved.begin.column + 1,
            },
            end: TextPosition {
                line: resolved.end.line + 1,
                column: resolved.end.column + 1,
            },
        },
    }
}
