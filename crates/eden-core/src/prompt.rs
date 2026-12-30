use crate::safe_fs::{path_is_occupied, validate_nfs_local_home, validate_owned_directory};
use crate::{AppError, AppResult, ErrorKind};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// Whether a question can be shown to the user and answered.
pub fn is_interactive() -> bool {
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

/// Require confirmation of an action, which `flag` grants without a terminal.
pub fn confirm(program: &str, question: &str, flag: &str) -> AppResult {
    if !is_interactive() {
        return Err(AppError::usage(format!(
            "{flag} is required when not interactive: {question}"
        )));
    }
    confirm_with(program, question, io::stdin().lock(), io::stderr())
}

/// Ask a question on the terminal and return the trimmed, lowercase answer.
pub fn ask(program: &str, question: &str) -> AppResult<String> {
    ask_with(program, question, io::stdin().lock(), io::stderr())
}

/// Validate the machine-local home, offering to create a missing one on a terminal.
pub fn resolve_local_home(
    program: &str,
    account_home: &Path,
    local_home: &Path,
    may_ask: bool,
) -> AppResult<PathBuf> {
    if !path_is_occupied(local_home) {
        let question = format!("Create the local home {}?", local_home.display());
        if !may_ask || !is_interactive() {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "the local home must be created beforehand when not interactive: {}",
                    local_home.display()
                ),
            ));
        }
        confirm_with(program, &question, io::stdin().lock(), io::stderr())?;
        create_local_home(local_home)?;
    }
    Ok(validate_nfs_local_home(
        &validate_owned_directory(account_home)?,
        local_home,
    )?)
}

/// Create only the final directory, because a missing parent suggests a mistyped path.
fn create_local_home(local_home: &Path) -> AppResult {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(local_home)
        .map_err(|error| {
            AppError::new(
                ErrorKind::User,
                format!("could not create {}: {error}", local_home.display()),
            )
        })
}

fn confirm_with(
    program: &str,
    question: &str,
    input: impl BufRead,
    output: impl Write,
) -> AppResult {
    let answer = ask_with(program, &format!("{question} [y/N]"), input, output)?;
    if matches!(answer.as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err(AppError::new(ErrorKind::User, "cancelled"))
    }
}

fn ask_with(
    program: &str,
    question: &str,
    mut input: impl BufRead,
    mut output: impl Write,
) -> AppResult<String> {
    let mut answer = String::new();
    write!(output, "[{program}] {question} ")
        .and_then(|()| output.flush())
        .and_then(|()| input.read_line(&mut answer))
        .map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not ask for confirmation: {error}"),
            )
        })?;
    Ok(answer.trim().to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_an_explicit_yes_confirms() {
        for (answer, accepted) in [
            ("y\n", true),
            ("YES\n", true),
            ("\n", false),
            ("", false),
            ("no\n", false),
        ] {
            let mut output = Vec::new();
            let result = confirm_with("eden", "Continue?", answer.as_bytes(), &mut output);
            assert_eq!(result.is_ok(), accepted, "{answer:?}");
            assert_eq!(output, b"[eden] Continue? [y/N] ");
        }
    }

    #[test]
    fn a_missing_local_home_is_never_created_without_asking() {
        let context = TestContext::new();
        let local_home = context.root().join("local");

        assert!(resolve_local_home("eden", context.home(), &local_home, false).is_err());
        assert!(!local_home.exists());
    }

    #[test]
    fn a_created_local_home_is_private_and_needs_an_existing_parent() {
        let context = TestContext::new();
        let local_home = context.root().join("local");
        assert!(create_local_home(&context.root().join("missing/local")).is_err());

        create_local_home(&local_home).unwrap();

        let mode = fs::metadata(&local_home).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        resolve_local_home("eden", context.home(), &local_home, false).unwrap();
    }
}
