//! Error classes and stable exit codes for `recupdate`, matching `recab`'s
//! contract (`tools/recab/src/error.rs`). Front ends read `class` and `code`
//! from JSON `failed` events and exit statuses, never message wording.

use serde::Serialize;

/// Generic exit status when an error carries no explicit class.
pub const EXIT_CODE_GENERIC: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    /// Needs root privileges.
    Permission,
    /// UEFI / efivarfs or required boot backend unavailable.
    BackendUnavailable,
    /// Refused by policy/verification/state, invalid config, serial mismatch,
    /// insufficient space, or bad invocation.
    StateOrDetection,
    /// Failure after `applying.json` was recorded (mutation may have started).
    PartialUpdate,
    /// Cooperative cancellation (`--stop-on-stdin-close` or SIGINT/SIGTERM).
    Stopped,
}

impl ErrorClass {
    pub fn name(self) -> &'static str {
        match self {
            ErrorClass::Permission => "permission",
            ErrorClass::BackendUnavailable => "backend_unavailable",
            ErrorClass::StateOrDetection => "state_or_detection",
            ErrorClass::PartialUpdate => "partial_update",
            ErrorClass::Stopped => "stopped",
        }
    }

    pub fn code(self) -> u8 {
        match self {
            ErrorClass::Permission => 13,
            ErrorClass::BackendUnavailable => 20,
            ErrorClass::StateOrDetection => 21,
            ErrorClass::PartialUpdate => 22,
            ErrorClass::Stopped => 23,
        }
    }
}

#[derive(Debug)]
struct ClassifiedError {
    class: ErrorClass,
    message: String,
}

impl std::fmt::Display for ClassifiedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ClassifiedError {}

pub fn classified(class: ErrorClass, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ClassifiedError {
        class,
        message: message.into(),
    })
}

pub fn refuse(message: impl Into<String>) -> anyhow::Error {
    classified(ErrorClass::StateOrDetection, message)
}

pub fn permission(message: impl Into<String>) -> anyhow::Error {
    classified(ErrorClass::Permission, message)
}

pub fn unavailable(message: impl Into<String>) -> anyhow::Error {
    classified(ErrorClass::BackendUnavailable, message)
}

pub fn partial(message: impl Into<String>) -> anyhow::Error {
    classified(ErrorClass::PartialUpdate, message)
}

pub fn error_class(error: &anyhow::Error) -> Option<ErrorClass> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ClassifiedError>().map(|e| e.class))
}

pub fn stable_exit_code(error: &anyhow::Error) -> u8 {
    error_class(error)
        .map(ErrorClass::code)
        .unwrap_or(EXIT_CODE_GENERIC)
}

/// One-line JSON `failed` event matching `docs/event.schema.json`.
pub fn failed_json(error: &anyhow::Error) -> String {
    let line = format!("{error:#}")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let line = if line.is_empty() {
        "failed".to_owned()
    } else {
        line
    };
    let class = error_class(error);
    let code = stable_exit_code(error);
    serde_json::json!({
        "event": "failed",
        "error": line,
        "class": class.map(ErrorClass::name),
        "code": code,
    })
    .to_string()
}
