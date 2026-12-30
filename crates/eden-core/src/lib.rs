use std::fmt;
use std::io::{self, Write};
use std::process::ExitStatus;

pub mod apply_scope;
pub mod atomic;
pub mod environment;
pub mod lease;
pub mod lock;
pub mod machine;
pub mod process;
pub mod prompt;
pub mod safe_fs;
pub mod state;

pub const EXIT_FAILURE: i32 = 1;
pub const EXIT_USAGE: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    User,
    Usage,
    System,
    External,
}

impl ErrorKind {
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::Usage => EXIT_USAGE,
            Self::User | Self::System | Self::External => EXIT_FAILURE,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::User => "user error",
            Self::Usage => "usage error",
            Self::System => "system error",
            Self::External => "external command error",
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

/// Combine an operation with the cleanup that must follow it, reporting both failures.
pub fn finish_with<T, E: fmt::Display>(
    result: AppResult<T>,
    cleanup: Result<(), E>,
    cleanup_name: &str,
) -> AppResult<T> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(cleanup)) => Err(AppError::new(
            ErrorKind::System,
            format!("the operation completed, but {cleanup_name} failed: {cleanup}"),
        )),
        (Err(mut original), Err(cleanup)) => {
            original.message = format!(
                "{}; {cleanup_name} also failed: {cleanup}",
                original.message
            );
            Err(original)
        }
    }
}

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
    // The exit status still reports the failure when nobody reads the message.
    let _ = writeln!(io::stderr(), "[{program}] ERROR {error}");
}

/// Print to standard output, where a reader that closed early, as `head` does, ends the output.
pub fn print_stdout(contents: &[u8]) -> AppResult {
    let mut stdout = io::stdout().lock();
    printed(stdout.write_all(contents).and_then(|()| stdout.flush()))
}

/// Judge the result of writing output, for which a closed pipe is no failure.
pub fn printed(written: io::Result<()>) -> AppResult {
    match written {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(AppError::new(
            ErrorKind::System,
            format!("could not write the output: {error}"),
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_error_kinds_to_contract_exit_codes() {
        assert_eq!(ErrorKind::User.exit_code(), EXIT_FAILURE);
        assert_eq!(ErrorKind::System.exit_code(), EXIT_FAILURE);
        assert_eq!(ErrorKind::External.exit_code(), EXIT_FAILURE);
        assert_eq!(ErrorKind::Usage.exit_code(), EXIT_USAGE);
    }

    #[test]
    fn finish_with_keeps_the_original_failure_and_reports_the_cleanup() {
        let failed = || AppError::new(ErrorKind::System, "unlock");
        assert_eq!(finish_with(Ok(1), Ok::<(), AppError>(()), "x").unwrap(), 1);
        assert!(finish_with(Ok(1), Err(failed()), "x").is_err());

        let error = finish_with::<(), _>(Err(AppError::usage("bad")), Err(failed()), "x");
        let error = error.unwrap_err();
        assert_eq!(error.exit_code(), EXIT_USAGE);
        assert!(error.message().contains("bad") && error.message().contains("unlock"));
    }

    #[test]
    fn only_a_closed_pipe_is_no_output_failure() {
        assert!(printed(Ok(())).is_ok());
        assert!(printed(Err(io::ErrorKind::BrokenPipe.into())).is_ok());
        let error = printed(Err(io::ErrorKind::StorageFull.into())).unwrap_err();
        assert_eq!(error.exit_code(), EXIT_FAILURE);
    }

    #[test]
    fn keeps_error_message_out_of_debug_formatting() {
        let error = AppError::new(ErrorKind::System, "credential was redacted");

        assert_eq!(error.message(), "credential was redacted");
        assert_eq!(error.to_string(), "system error: credential was redacted");
    }
}
