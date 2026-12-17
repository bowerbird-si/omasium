//! Structured configuration diagnostics and value provenance tracking.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;
use thiserror::Error;

/// Severity level for a configuration diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Warning,
    Error,
}

/// Machine-readable category of a configuration diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticKind {
    IoError,
    SyntaxError,
    RuntimeError,
    SandboxViolation,
    ResourceLimitExceeded,
    UnsupportedVersion,
    InvalidType,
    InvalidValue,
    UnknownField,
    UnknownAction,
    UnknownProfile,
    UnknownWorkspace,
    DuplicateWorkspace,
    DuplicateDesktopMapping,
    KeybindingConflict,
    InvalidChord,
    GlobalKeyInvalid,
    SecurityViolation,
    UiOverrideShadowed,
}

/// Detailed diagnostic reporting source file, line when available, field path, and reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigDiagnostic {
    pub severity: DiagnosticSeverity,
    pub kind: DiagnosticKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub message: String,
}

impl ConfigDiagnostic {
    #[must_use]
    pub fn error(
        kind: DiagnosticKind,
        file: Option<PathBuf>,
        line: Option<u32>,
        field: Option<impl Into<String>>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity: DiagnosticSeverity::Error,
            kind,
            file,
            line,
            field: field.map(Into::into),
            message: message.into(),
        }
    }

    #[must_use]
    pub fn warning(
        kind: DiagnosticKind,
        file: Option<PathBuf>,
        line: Option<u32>,
        field: Option<impl Into<String>>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity: DiagnosticSeverity::Warning,
            kind,
            file,
            line,
            field: field.map(Into::into),
            message: message.into(),
        }
    }

    #[must_use]
    pub const fn is_error(&self) -> bool {
        matches!(self.severity, DiagnosticSeverity::Error)
    }
}

impl fmt::Display for ConfigDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let level = match self.severity {
            DiagnosticSeverity::Error => "error",
            DiagnosticSeverity::Warning => "warning",
        };
        write!(f, "{level}")?;
        if let Some(file) = &self.file {
            write!(f, " [{}", file.display())?;
            if let Some(line) = self.line {
                write!(f, ":{line}")?;
            }
            write!(f, "]")?;
        } else if let Some(line) = self.line {
            write!(f, " [line {line}]")?;
        }
        if let Some(field) = &self.field {
            write!(f, " ({field})")?;
        }
        write!(f, ": {}", self.message)
    }
}

/// Provenance of an effective configuration setting.
///
/// Precedence order (`docs/configuration.md`):
/// `Default` < `UiOverride` < `LuaFile`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ValueSource {
    /// Built-in Omasium default value.
    Default,
    /// User preference persisted from the UI (below explicit Lua settings).
    UiOverride {
        #[serde(skip_serializing_if = "Option::is_none")]
        file: Option<PathBuf>,
    },
    /// Explicitly specified inside the user's Lua configuration file.
    LuaFile {
        file: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        line: Option<u32>,
    },
}

impl ValueSource {
    #[must_use]
    pub const fn is_lua(&self) -> bool {
        matches!(self, Self::LuaFile { .. })
    }

    #[must_use]
    pub const fn is_ui_override(&self) -> bool {
        matches!(self, Self::UiOverride { .. })
    }

    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Default)
    }
}

/// Explanation for a single setting (`omasium config get <field>`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExplainedValue {
    pub field: String,
    pub value: serde_json::Value,
    pub source: ValueSource,
    /// Whether the UI should direct edits to the Lua file rather than persisting an override.
    pub managed_by_lua: bool,
}

/// Top-level error returned by fallible configuration operations.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("configuration validation failed with {0} error(s)")]
    ValidationFailed(usize),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid UI override for `{field}`: {reason}")]
    InvalidUiOverride { field: String, reason: String },
}
