use std::fmt;
use std::process::ExitStatus;

pub mod atomic;
pub mod lease;
pub mod lock;
pub mod safe_fs;
pub mod state;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILURE: i32 = 1;
pub const EXIT_USAGE: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    User,
    Usage,
    System,
    External,
    NotImplemented,
}

impl ErrorKind {
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::Usage => EXIT_USAGE,
            Self::User | Self::System | Self::External | Self::NotImplemented => EXIT_FAILURE,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::User => "user error",
            Self::Usage => "usage error",
            Self::System => "system error",
            Self::External => "external command error",
            Self::NotImplemented => "not implemented",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppError {
    kind: ErrorKind,
    message: String,
    exit_code_override: Option<i32>,
}

impl AppError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            exit_code_override: None,
        }
    }

    pub fn not_implemented(command: impl fmt::Display) -> Self {
        Self::new(
            ErrorKind::NotImplemented,
            format!("{command} is not implemented yet"),
        )
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Usage, message)
    }

    pub fn external(command: impl fmt::Display, status: ExitStatus) -> Self {
        let exit_code = child_exit_code(status);
        Self {
            kind: ErrorKind::External,
            message: format!("{command} exited with status {exit_code}"),
            exit_code_override: Some(exit_code),
        }
    }

    pub const fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub const fn exit_code(&self) -> i32 {
        match self.exit_code_override {
            Some(code) => code,
            None => self.kind.exit_code(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.kind.label(), self.message)
    }
}

impl std::error::Error for AppError {}

pub type AppResult<T = ()> = Result<T, AppError>;

pub fn child_exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;

            128 + status.signal().unwrap_or(1)
        }
        #[cfg(not(unix))]
        {
            EXIT_FAILURE
        }
    })
}

pub fn report_error(program: &str, error: &AppError) {
    eprintln!("[{program}] ERROR {}", error);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_error_kinds_to_contract_exit_codes() {
        assert_eq!(ErrorKind::User.exit_code(), EXIT_FAILURE);
        assert_eq!(ErrorKind::System.exit_code(), EXIT_FAILURE);
        assert_eq!(ErrorKind::External.exit_code(), EXIT_FAILURE);
        assert_eq!(ErrorKind::NotImplemented.exit_code(), EXIT_FAILURE);
        assert_eq!(ErrorKind::Usage.exit_code(), EXIT_USAGE);
    }

    #[test]
    fn keeps_error_message_out_of_debug_formatting() {
        let error = AppError::new(ErrorKind::System, "credential was redacted");

        assert_eq!(error.message(), "credential was redacted");
        assert_eq!(error.to_string(), "system error: credential was redacted");
    }
}
