use crate::home::InitState;
use eden_core::{AppError, AppResult, ErrorKind};
use std::ffi::OsString;
use std::process::{Command, Stdio};

pub const EXPECTED_VERSION: &str = "2.75.0";

#[derive(Debug)]
pub struct Chezmoi {
    program: OsString,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChezmoiInspection {
    pub version: String,
    pub managed: String,
    pub changes: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyFailureKind {
    Conflict,
    External,
}

impl Chezmoi {
    pub fn from_path() -> Self {
        Self::new("chezmoi")
    }

    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
        }
    }

    pub fn verify_version(&self) -> AppResult {
        let output = Command::new(&self.program)
            .arg("--version")
            .output()
            .map_err(|error| {
                AppError::new(
                    ErrorKind::External,
                    format!("could not execute chezmoi: {error}"),
                )
            })?;
        if !output.status.success() {
            return Err(AppError::external("chezmoi --version", output.status));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !stdout.starts_with(&format!("chezmoi version v{EXPECTED_VERSION}")) {
            return Err(AppError::new(
                ErrorKind::External,
                format!(
                    "incompatible chezmoi version; expected v{EXPECTED_VERSION}, found {}",
                    stdout.trim()
                ),
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn apply(&self, state: &InitState, force: bool, dry_run: bool) -> AppResult {
        self.apply_classified(state, force, dry_run)
            .map_err(|(_, error)| error)
    }

    pub fn apply_classified(
        &self,
        state: &InitState,
        force: bool,
        dry_run: bool,
    ) -> Result<(), (ApplyFailureKind, AppError)> {
        if let Err(error) = self.verify_version() {
            return Err((ApplyFailureKind::External, error));
        }
        let status = Command::new(&self.program)
            .args(build_apply_arguments(state, force, dry_run))
            .env("HOME", &state.local_home)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|error| {
                (
                    ApplyFailureKind::External,
                    AppError::new(
                        ErrorKind::External,
                        format!("could not execute chezmoi apply: {error}"),
                    ),
                )
            })?;
        if status.success() {
            Ok(())
        } else {
            let error = AppError::external("chezmoi apply", status);
            let kind =
                if !force && error.exit_code() == 1 && self.detect_destination_conflict(state) {
                    ApplyFailureKind::Conflict
                } else {
                    ApplyFailureKind::External
                };
            Err((kind, error))
        }
    }

    fn detect_destination_conflict(&self, state: &InitState) -> bool {
        let Ok(status_output) = self.read_only_command(state, &["status"], "chezmoi status") else {
            return false;
        };
        status_output
            .lines()
            .any(|line| line.as_bytes().first().is_some_and(|byte| *byte != b' '))
    }

    pub fn inspect(&self, state: &InitState) -> AppResult<ChezmoiInspection> {
        let version = self.version_line()?;
        if !version.starts_with(&format!("chezmoi version v{EXPECTED_VERSION}")) {
            return Err(AppError::new(
                ErrorKind::External,
                format!(
                    "incompatible chezmoi version; expected v{EXPECTED_VERSION}, found {}",
                    version.trim()
                ),
            ));
        }
        let managed = self.read_only_command(state, &["managed"], "chezmoi managed")?;
        let changes = self.read_only_command(state, &["status"], "chezmoi status")?;
        Ok(ChezmoiInspection {
            version,
            managed,
            changes,
        })
    }

    fn version_line(&self) -> AppResult<String> {
        let output = Command::new(&self.program)
            .arg("--version")
            .output()
            .map_err(|error| {
                AppError::new(
                    ErrorKind::External,
                    format!("could not execute chezmoi: {error}"),
                )
            })?;
        if !output.status.success() {
            return Err(AppError::external("chezmoi --version", output.status));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn read_only_command(
        &self,
        state: &InitState,
        command: &[&str],
        label: &str,
    ) -> AppResult<String> {
        let output = Command::new(&self.program)
            .args(build_global_arguments(state))
            .args(command)
            .env("HOME", &state.local_home)
            .output()
            .map_err(|error| {
                AppError::new(
                    ErrorKind::External,
                    format!("could not execute {label}: {error}"),
                )
            })?;
        if !output.status.success() {
            return Err(AppError::external(label, output.status));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }
}

fn build_apply_arguments(state: &InitState, force: bool, dry_run: bool) -> Vec<OsString> {
    let mut arguments = build_global_arguments(state);
    if force {
        arguments.push(OsString::from("--force=true"));
    }
    if dry_run {
        arguments.push(OsString::from("--dry-run=true"));
    }
    arguments.push(OsString::from("apply"));
    arguments
}

fn build_global_arguments(state: &InitState) -> Vec<OsString> {
    vec![
        OsString::from("--source"),
        state.source.as_os_str().to_owned(),
        OsString::from("--destination"),
        state.local_home.as_os_str().to_owned(),
        OsString::from("--persistent-state"),
        state.persistent_state.as_os_str().to_owned(),
        OsString::from("--cache"),
        state.cache.as_os_str().to_owned(),
        OsString::from("--error-on-conflict=true"),
        OsString::from("--no-tty=true"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_core::child_exit_code;
    use eden_test_support::TestContext;
    use std::fs;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn state(context: &TestContext) -> InitState {
        let account_home = context.home().to_path_buf();
        let local_home = context.root().join("local-home");
        let source = context.root().join("source");
        let persistent_state = local_home.join("state");
        let cache = local_home.join("cache");
        for path in [&local_home, &source, &cache] {
            fs::create_dir_all(path).unwrap();
        }
        InitState {
            state_version: 1,
            account_home,
            local_home,
            source,
            persistent_state,
            cache,
            seeded_files: Vec::new(),
        }
    }

    #[test]
    fn constructs_fixed_arguments_as_an_array() {
        let context = TestContext::new();
        let state = state(&context);
        let arguments = build_apply_arguments(&state, true, true);
        let arguments: Vec<_> = arguments
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect();

        assert_eq!(
            arguments,
            [
                "--source",
                state.source.to_str().unwrap(),
                "--destination",
                state.local_home.to_str().unwrap(),
                "--persistent-state",
                state.persistent_state.to_str().unwrap(),
                "--cache",
                state.cache.to_str().unwrap(),
                "--error-on-conflict=true",
                "--no-tty=true",
                "--force=true",
                "--dry-run=true",
                "apply",
            ]
        );
    }

    #[test]
    fn rejects_incompatible_chezmoi_before_apply() {
        let context = TestContext::new();
        let fake = context.fake_command("chezmoi", "printf 'chezmoi version v9.9.9\\n'");
        let runner = Chezmoi::new(fake);

        let error = runner.apply(&state(&context), false, false).unwrap_err();

        assert_eq!(error.exit_code(), 1);
        assert!(error.to_string().contains("incompatible chezmoi version"));
    }

    #[test]
    fn returns_external_exit_status_without_shell_reinterpretation() {
        let context = TestContext::new();
        let fake = context.fake_command(
            "chezmoi",
            r#"
if [ "${1:-}" = "--version" ]; then
  printf 'chezmoi version v2.75.0\n'
  exit 0
fi
printf '<%s>\n' "$@"
printf 'conflict\n' >&2
exit 17
"#,
        );
        let runner = Chezmoi::new(fake);

        let error = runner.apply(&state(&context), false, false).unwrap_err();

        assert_eq!(error.exit_code(), 17);
        assert!(error.to_string().contains("chezmoi apply"));
    }

    #[test]
    fn maps_signaled_external_command_to_conventional_status() {
        let status = ExitStatus::from_raw(15);

        assert_eq!(child_exit_code(status), 143);
    }

    #[test]
    fn inspection_reports_managed_files_and_changes() {
        let context = TestContext::new();
        let fake = context.fake_command(
            "chezmoi",
            r#"
if [ "${1:-}" = "--version" ]; then
  printf 'chezmoi version v2.75.0\n'
  exit 0
fi
case "${*}" in
  *" managed") printf '.bashrc\n.zshrc\n' ;;
  *" status") printf 'M .bashrc\n' ;;
  *) exit 31 ;;
esac
"#,
        );

        let inspection = Chezmoi::new(fake).inspect(&state(&context)).unwrap();

        assert_eq!(inspection.managed, ".bashrc\n.zshrc");
        assert_eq!(inspection.changes, "M .bashrc");
    }
}
