use crate::home::InitState;
use eden_core::apply_scope;
use eden_core::state::{sha256_bytes, sha256_file};
use eden_core::{AppError, AppResult, ErrorKind};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const EXPECTED_VERSION: &str = "2.75.0";

#[derive(Debug)]
pub struct Chezmoi {
    program: OsString,
    /// Whether to tell chezmoi and its scripts that an apply is running.
    applying: bool,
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
            applying: false,
        }
    }

    /// Apply the source, refusing to touch any local file that chezmoi did not write.
    ///
    /// A dry run returns the changes that applying would make, and nothing otherwise.
    pub fn apply(
        &self,
        state: &InitState,
        force: bool,
        dry_run: bool,
    ) -> Result<Vec<u8>, (ApplyFailureKind, AppError)> {
        let applying = Self {
            program: self.program.clone(),
            applying: true,
        };
        applying.apply_source(state, force, dry_run)
    }

    fn apply_source(
        &self,
        state: &InitState,
        force: bool,
        dry_run: bool,
    ) -> Result<Vec<u8>, (ApplyFailureKind, AppError)> {
        let external = |error| (ApplyFailureKind::External, error);
        self.compatible_version().map_err(external)?;
        if !force {
            let changes = self.local_changes(state).map_err(external)?;
            if !changes.conflicts.is_empty() {
                return Err(conflict(state, &changes.conflicts));
            }
            // chezmoi would stop at a difference in permissions alone.
            if !changes.permissions.is_empty() && !dry_run {
                let mut command = self.command(state);
                command
                    .args([
                        "--force=true",
                        "apply",
                        "--recursive=false",
                        "--include=dirs,files",
                    ])
                    .args(&changes.permissions);
                run(command).map_err(external)?;
            }
        }
        let mut command = self.command(state);
        command
            // A dry run changes nothing, and the conflicts were ruled out above.
            .args((force || dry_run).then_some("--force=true"))
            // Without `--verbose`, a dry run is silent about what it would do.
            .args(
                dry_run
                    .then_some(["--dry-run=true", "--verbose=true", "--no-pager=true"])
                    .into_iter()
                    .flatten(),
            )
            .arg("apply")
            .stdin(Stdio::inherit());
        // A failure from here on is never a conflict, even if local files differ now: a script may
        // have changed them before it failed, and other targets may have been applied already. The
        // check above finds a real conflict on the next apply.
        if dry_run {
            preview(command)
        } else {
            run(command).map(|()| Vec::new())
        }
        .map_err(external)
    }

    pub fn inspect(&self, state: &InitState) -> AppResult<ChezmoiInspection> {
        Ok(ChezmoiInspection {
            version: self.compatible_version()?,
            managed: self.read(state, &["managed"])?,
            changes: self.read(state, &["status"])?,
        })
    }

    /// Find the local differences that applying the source would overwrite.
    fn local_changes(&self, state: &InitState) -> AppResult<LocalChanges> {
        let managed = self.read(state, &["managed", "--include=dirs"])?;
        let directories: BTreeSet<_> = managed.lines().collect();
        // chezmoi fails instead of reporting a file where the source has a directory.
        let blocked: Vec<_> = directories
            .iter()
            .filter(|target| {
                fs::metadata(state.local_home.join(target)).is_ok_and(|metadata| !metadata.is_dir())
            })
            .map(|target| (*target).to_owned())
            .collect();
        if !blocked.is_empty() {
            return Ok(LocalChanges {
                conflicts: blocked,
                permissions: Vec::new(),
            });
        }
        let mut changes = LocalChanges::default();
        let status = self.read(state, &["status"])?;
        if status.is_empty() {
            return Ok(changes);
        }
        let dump = self.read(state, &["state", "dump", "--format=json"])?;
        let written: StateDump = serde_json::from_str(&dump).map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not decode chezmoi persistent state: {error}"),
            )
        })?;
        for (local, apply, target) in status.lines().filter_map(parse_status_line) {
            if matches!(apply, ' ' | 'R') || (local, apply) == (' ', 'A') {
                continue;
            }
            let path = state.local_home.join(target);
            let is_directory = fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir());
            if apply == 'M'
                && (is_directory && directories.contains(target)
                    || !is_directory && self.has_source_contents(state, &path))
            {
                changes.permissions.push(path);
            } else if local != ' ' || !written.is_intact(&path) {
                changes.conflicts.push(target.to_owned());
            }
        }
        Ok(changes)
    }

    /// Whether a local file differs from the source in nothing but its permissions.
    fn has_source_contents(&self, state: &InitState, path: &Path) -> bool {
        let Ok(local) = sha256_file(path) else {
            return false;
        };
        self.command(state)
            .arg("cat")
            .arg(path)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|output| output.status.success() && sha256_bytes(&output.stdout) == local)
    }

    fn compatible_version(&self) -> AppResult<String> {
        let output = Command::new(&self.program)
            .arg("--version")
            .output()
            .map_err(|error| execution_error("chezmoi", error))?;
        if !output.status.success() {
            return Err(AppError::external("chezmoi --version", output.status));
        }
        let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let compatible = version
            .strip_prefix("chezmoi version v")
            .and_then(|version| version.split([',', ' ']).next())
            == Some(EXPECTED_VERSION);
        if !compatible {
            return Err(AppError::new(
                ErrorKind::External,
                format!(
                    "incompatible chezmoi version; expected v{EXPECTED_VERSION}, found {version}"
                ),
            ));
        }
        Ok(version)
    }

    fn read(&self, state: &InitState, arguments: &[&str]) -> AppResult<String> {
        let label = format!("chezmoi {}", arguments.join(" "));
        let output = self
            .command(state)
            .args(arguments)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .map_err(|error| execution_error(&label, error))?;
        if !output.status.success() {
            return Err(AppError::external(label, output.status));
        }
        // Leading spaces are significant in the status format.
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned())
    }

    /// Build a command confined to the eden-home source, state, and configuration.
    fn command(&self, state: &InitState) -> Command {
        let mut command = Command::new(&self.program);
        command
            .arg("--config")
            .arg(state.persistent_state.with_file_name("chezmoi.toml"))
            .arg("--source")
            .arg(&state.source)
            .arg("--destination")
            .arg(&state.local_home)
            .arg("--persistent-state")
            .arg(&state.persistent_state)
            .arg("--cache")
            .arg(&state.cache)
            .args(["--error-on-conflict=true", "--no-tty=true"])
            .env("HOME", &state.local_home)
            .env("XDG_CONFIG_HOME", state.local_home.join(".config"))
            .env("XDG_DATA_HOME", state.local_home.join(".local/share"))
            .env("XDG_STATE_HOME", state.local_home.join(".local/state"))
            .env("XDG_CACHE_HOME", state.local_home.join(".cache"));
        if self.applying {
            command.env(
                apply_scope::APPLY_VARIABLE,
                apply_scope::value(&state.local_home),
            );
        }
        command
    }
}

/// Differences between the local home and the source that chezmoi does not resolve by itself.
#[derive(Debug, Default)]
struct LocalChanges {
    /// Targets whose local contents would be lost.
    conflicts: Vec<String>,
    /// Targets that differ in permissions alone.
    permissions: Vec<PathBuf>,
}

/// What chezmoi recorded about the targets that it wrote.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StateDump {
    #[serde(default)]
    entry_state: BTreeMap<PathBuf, WrittenEntry>,
}

#[derive(Deserialize)]
struct WrittenEntry {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "contentsSHA256")]
    contents_sha256: Option<String>,
}

impl StateDump {
    /// Whether chezmoi wrote everything at this path and nobody changed it since.
    ///
    /// chezmoi replaces or removes a directory with all of its contents, but reports only the
    /// directory itself.
    fn is_intact(&self, path: &Path) -> bool {
        let (Ok(metadata), Some(entry)) = (fs::symlink_metadata(path), self.entry_state.get(path))
        else {
            return false;
        };
        if metadata.is_dir() {
            entry.kind == "dir"
                && fs::read_dir(path).is_ok_and(|mut entries| {
                    entries.all(|entry| entry.is_ok_and(|entry| self.is_intact(&entry.path())))
                })
        } else if metadata.is_symlink() {
            entry.kind == "symlink"
                && fs::read_link(path).is_ok_and(|link| {
                    entry.contents_sha256.as_deref()
                        == Some(&sha256_bytes(link.as_os_str().as_bytes()))
                })
        } else {
            entry.kind == "file"
                && sha256_file(path)
                    .is_ok_and(|actual| entry.contents_sha256.as_deref() == Some(&actual))
        }
    }
}

/// Split a line of `chezmoi status` into its two columns and the target.
///
/// The first column is the difference between what chezmoi last wrote and the local target, and
/// the second one is what applying would do. chezmoi reports nothing in the first column for a
/// target that it never wrote.
fn parse_status_line(line: &str) -> Option<(char, char, &str)> {
    let mut columns = line.chars();
    Some((columns.next()?, columns.next()?, line.get(3..)?))
}

/// Run `chezmoi apply` with its output visible.
fn run(mut command: Command) -> AppResult {
    let status = command
        .status()
        .map_err(|error| execution_error("chezmoi apply", error))?;
    if status.success() {
        Ok(())
    } else {
        Err(AppError::external("chezmoi apply", status))
    }
}

/// Run a dry `chezmoi apply` and collect what it prints, so that a reader that closes early ends
/// this program quietly instead of failing chezmoi.
fn preview(mut command: Command) -> AppResult<Vec<u8>> {
    let output = command
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| execution_error("chezmoi apply", error))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(AppError::external("chezmoi apply", output.status))
    }
}

fn conflict(state: &InitState, conflicts: &[String]) -> (ApplyFailureKind, AppError) {
    (ApplyFailureKind::Conflict, conflict_error(state, conflicts))
}

fn conflict_error(state: &InitState, conflicts: &[String]) -> AppError {
    AppError::new(
        ErrorKind::User,
        format!(
            "local files in {} differ from the source and were not written by eden-home: {}; nothing was applied. Merge your changes into {}, or discard them with `eden-home apply --local-home {} --force`",
            state.local_home.display(),
            conflicts.join(", "),
            state.source.display(),
            state.local_home.display()
        ),
    )
}

fn execution_error(label: &str, error: std::io::Error) -> AppError {
    AppError::new(
        ErrorKind::External,
        format!("could not execute {label}: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_core::child_exit_code;
    use eden_test_support::TestContext;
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
        }
    }

    /// A fake that answers `status` and `state dump` and delegates `apply` to the given script.
    ///
    /// The source has one directory, `.dir`, and every file in it contains `source`.
    fn fake(context: &TestContext, status: &str, written: &str, apply: &str) -> Chezmoi {
        Chezmoi::new(context.fake_command(
            "chezmoi",
            &format!(
                r#"
if [ "${{1:-}}" = "--version" ]; then
  printf 'chezmoi version v2.75.0, commit abc\n'
  exit 0
fi
case "$*" in
  *" managed --include=dirs") echo .dir ;;
  *" cat "*) printf source ;;
  *" status") printf '%s' '{status}' ;;
  *" state dump --format=json") printf '%s' '{{"configState":{{}},"entryState":{{{written}}}}}' ;;
  *) {apply} ;;
esac
"#
            ),
        ))
    }

    #[test]
    fn confines_chezmoi_to_the_eden_home_configuration() {
        let context = TestContext::new();
        let state = state(&context);
        let log = context.root().join("log");
        let apply = format!(
            "{{ printf '<%s>\n' \"$@\"; printf 'config=%s home=%s\napply=%s\n' \"$XDG_CONFIG_HOME\" \"$HOME\" \"$EDEN_HOME_APPLY\"; }} > '{}'",
            log.display()
        );

        fake(&context, "", "", &apply)
            .apply(&state, true, true)
            .unwrap();

        let log = fs::read_to_string(log).unwrap();
        let local_home = state.local_home.display();
        for expected in [
            format!("<--config>\n<{local_home}/chezmoi.toml>\n"),
            format!("<--source>\n<{}>\n", state.source.display()),
            format!("<--destination>\n<{local_home}>\n"),
            format!(
                "<--persistent-state>\n<{}>\n",
                state.persistent_state.display()
            ),
            format!("<--cache>\n<{}>\n", state.cache.display()),
            "<--force=true>\n<--dry-run=true>\n<--verbose=true>\n<--no-pager=true>\n<apply>\n"
                .to_owned(),
            format!("config={local_home}/.config home={local_home}\n"),
            format!("apply={}:{local_home}\n", std::process::id()),
        ] {
            assert!(log.contains(&expected), "missing {expected:?} in {log}");
        }
        // With this flag, chezmoi 2.75.0 fails to apply a source with scripts a second time.
        assert!(!log.contains("--less-interactive"), "{log}");
    }

    fn written(entries: &[(&Path, &str, Option<&str>)]) -> String {
        entries
            .iter()
            .map(|(path, kind, contents)| {
                let contents = contents
                    .map(|contents| {
                        format!(
                            ",\"contentsSHA256\":\"{}\"",
                            sha256_bytes(contents.as_bytes())
                        )
                    })
                    .unwrap_or_default();
                format!("\"{}\":{{\"type\":\"{kind}\"{contents}}}", path.display())
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn only_contents_that_would_be_lost_are_conflicts() {
        let context = TestContext::new();
        let state = state(&context);
        let home = &state.local_home;
        for (name, contents) in [
            (".written", "old"),
            (".unmanaged", "mine"),
            (".edited", "mine"),
            (".same", "source"),
            (".removed", "mine"),
        ] {
            fs::write(home.join(name), contents).unwrap();
        }
        fs::create_dir(home.join(".dir")).unwrap();
        let status = " M .written\n M .unmanaged\n A .new\n R script.sh\nMM .edited\nDA .deleted\nMM .same\n M .dir\n D .removed";
        let entries = written(&[(&home.join(".written"), "file", Some("old"))]);

        let changes = fake(&context, status, &entries, "exit 9")
            .local_changes(&state)
            .unwrap();

        assert_eq!(
            changes.conflicts,
            [".unmanaged", ".edited", ".deleted", ".removed"]
        );
        assert_eq!(changes.permissions, [home.join(".same"), home.join(".dir")]);
    }

    #[test]
    fn a_directory_is_replaced_only_when_nothing_in_it_is_the_users() {
        let context = TestContext::new();
        let state = state(&context);
        let old = state.local_home.join(".old");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("file"), "old").unwrap();
        std::os::unix::fs::symlink("file", old.join("link")).unwrap();
        let entries = written(&[
            (&old, "dir", None),
            (&old.join("file"), "file", Some("old")),
            (&old.join("link"), "symlink", Some("file")),
        ]);
        for status in [" M .old", " D .old"] {
            let conflicts = || {
                fake(&context, status, &entries, "exit 9")
                    .local_changes(&state)
                    .unwrap()
                    .conflicts
            };
            assert!(conflicts().is_empty());

            fs::write(old.join("mine"), "").unwrap();
            assert_eq!(conflicts(), [".old"]);
            fs::remove_file(old.join("mine")).unwrap();

            fs::write(old.join("file"), "edited").unwrap();
            assert_eq!(conflicts(), [".old"]);
            fs::write(old.join("file"), "old").unwrap();
        }
    }

    #[test]
    fn a_file_in_place_of_a_directory_is_a_conflict() {
        let context = TestContext::new();
        let state = state(&context);
        fs::write(state.local_home.join(".dir"), "mine").unwrap();

        let (kind, error) = fake(&context, "unreachable", "", "exit 9")
            .apply(&state, false, false)
            .unwrap_err();

        assert_eq!(kind, ApplyFailureKind::Conflict);
        assert!(error.message().contains(".dir"));
    }

    #[test]
    fn a_never_written_local_file_stops_the_apply_unless_forced() {
        let context = TestContext::new();
        let state = state(&context);
        let applied = context.root().join("applied");
        let apply = format!("touch '{}'", applied.display());
        let runner = fake(&context, " M .bashrc", "", &apply);

        let (kind, error) = runner.apply(&state, false, false).unwrap_err();
        assert_eq!(kind, ApplyFailureKind::Conflict);
        assert!(error.message().contains(".bashrc"));
        assert!(!applied.exists());

        runner.apply(&state, true, false).unwrap();
        assert!(applied.exists());
    }

    #[test]
    fn a_dry_run_returns_what_applying_would_change() {
        let context = TestContext::new();
        let state = state(&context);
        let runner = fake(&context, "", "", "printf 'diff --git a/.new b/.new\\n'");

        let preview = runner.apply(&state, false, true).unwrap();
        assert_eq!(preview, b"diff --git a/.new b/.new\n");
        assert!(runner.apply(&state, false, false).unwrap().is_empty());
    }

    #[test]
    fn a_failing_script_is_not_a_conflict() {
        let context = TestContext::new();
        let (kind, error) = fake(&context, " R fail.sh", "", "exit 1")
            .apply(&state(&context), false, false)
            .unwrap_err();

        assert_eq!(kind, ApplyFailureKind::External);
        assert_eq!(error.exit_code(), 1);
    }

    #[test]
    fn a_script_that_changes_a_managed_file_and_fails_is_not_a_conflict() {
        let context = TestContext::new();
        let state = state(&context);
        let bashrc = state.local_home.join(".bashrc");
        // The status reports the file as changed locally once the script has run.
        let status = format!(
            "'\"$([ ! -e '{}' ] || echo 'MM .bashrc')\"'",
            bashrc.display()
        );
        let runner = fake(
            &context,
            &status,
            "",
            &format!("echo mine >'{}'; exit 3", bashrc.display()),
        );

        let (kind, error) = runner.apply(&state, false, false).unwrap_err();

        assert_eq!(kind, ApplyFailureKind::External);
        assert_eq!(error.exit_code(), 3);
        // The change is one for the next apply, which stops before it starts.
        let (kind, _) = runner.apply(&state, false, false).unwrap_err();
        assert_eq!(kind, ApplyFailureKind::Conflict);
    }

    #[test]
    fn rejects_incompatible_chezmoi_before_apply() {
        let context = TestContext::new();
        let fake = context.fake_command("chezmoi", "printf 'chezmoi version v2.75.01\\n'");
        let runner = Chezmoi::new(fake);

        let (_, error) = runner.apply(&state(&context), false, false).unwrap_err();

        assert_eq!(error.exit_code(), 1);
        assert!(error.to_string().contains("incompatible chezmoi version"));
    }

    #[test]
    fn returns_the_external_exit_status() {
        let context = TestContext::new();
        let (_, error) = fake(&context, "", "", "exit 17")
            .apply(&state(&context), false, false)
            .unwrap_err();

        assert_eq!(error.exit_code(), 17);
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
  *" status") printf ' M .bashrc\n' ;;
  *) exit 31 ;;
esac
"#,
        );

        let inspection = Chezmoi::new(fake).inspect(&state(&context)).unwrap();

        assert_eq!(inspection.managed, ".bashrc\n.zshrc");
        assert_eq!(inspection.changes, " M .bashrc");
    }
}
