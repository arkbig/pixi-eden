use crate::chezmoi::{ApplyFailureKind, Chezmoi};
use eden_core::atomic::remove_verified_regular;
use eden_core::atomic::{AtomicWrite, atomic_write, atomic_write_many};
use eden_core::lock::{LockKind, ShortLock};
use eden_core::safe_fs::{
    DirectoryHandle, ensure_owned_directory, validate_absolute_path, validate_canonical_path,
    validate_nfs_local_home, validate_owned_directory, validate_owned_regular_file,
};
use eden_core::{AppError, AppResult, ErrorKind};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

const INIT_STATE_VERSION: u32 = 1;
const SOURCE_MARKER: &str = ".source-init-v1";
const SHELL_FILES: &[(&str, &str)] = &[
    (".bashrc", "dot_bashrc"),
    (".bash_profile", "dot_bash_profile"),
    (".profile", "dot_profile"),
    (".bash_logout", "dot_bash_logout"),
    (".zshrc", "dot_zshrc"),
    (".zprofile", "dot_zprofile"),
    (".zlogin", "dot_zlogin"),
    (".zlogout", "dot_zlogout"),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitState {
    pub state_version: u32,
    pub account_home: PathBuf,
    pub local_home: PathBuf,
    pub source: PathBuf,
    pub persistent_state: PathBuf,
    pub cache: PathBuf,
    pub seeded_files: Vec<String>,
}

pub fn init_from_environment(local_home: &Path) -> AppResult<String> {
    let account_home = environment_path("HOME", None)?;
    let default_data_home = account_home.join(".local/share");
    let xdg_data_home = environment_path("XDG_DATA_HOME", Some(&default_data_home))?;
    if !local_home.exists() {
        confirm_missing_local_home(local_home)?;
    }
    init(&account_home, &xdg_data_home, local_home)
}

pub fn init(account_home: &Path, xdg_data_home: &Path, local_home: &Path) -> AppResult<String> {
    let account_home = validate_owned_directory(account_home).map_err(AppError::from)?;
    let local_home = validate_nfs_local_home(&account_home, local_home).map_err(AppError::from)?;
    ensure_owned_directory(xdg_data_home).map_err(AppError::from)?;
    let xdg_data_home = validate_canonical_path(xdg_data_home).map_err(AppError::from)?;
    let management_root =
        ensure_owned_directory(&xdg_data_home.join("eden-home")).map_err(AppError::from)?;
    let source = management_root.join("source");

    let state_root = ensure_owned_directory(&local_home.join(".local/state/eden-home"))
        .map_err(AppError::from)?;
    let cache =
        ensure_owned_directory(&local_home.join(".cache/eden-home")).map_err(AppError::from)?;
    let persistent_state = state_root.join("chezmoi-state.json");
    let state_file = state_root.join("init.json");
    let lock_path = state_root.join(".init.lock");
    let lock = match ShortLock::acquire(&lock_path, LockKind::State, "eden-home") {
        Ok(lock) => lock,
        Err(eden_core::lock::LockError::Unavailable {
            status: eden_core::lock::LockStatus::Stale,
            ..
        }) => {
            eden_core::lock::recover_stale_lock(&lock_path).map_err(AppError::from)?;
            ShortLock::acquire(&lock_path, LockKind::State, "eden-home").map_err(AppError::from)?
        }
        Err(error) => return Err(AppError::from(error)),
    };

    let operation = (|| -> AppResult<String> {
        let existing_state = if state_file.exists() {
            Some(load_state(&state_file)?)
        } else {
            None
        };
        if let Some(state) = &existing_state {
            validate_state_identity(
                state,
                &account_home,
                &local_home,
                &source,
                &persistent_state,
                &cache,
            )?;
            validate_owned_directory(&state.source).map_err(AppError::from)?;
            remove_source_marker_if_valid(&management_root, &state.source)?;
            return Ok(format!(
                "eden-home is already initialized for {}",
                local_home.display()
            ));
        }

        let source_marker = management_root.join(SOURCE_MARKER);
        let marker_existed = source_marker.exists() || fs::symlink_metadata(&source_marker).is_ok();
        if marker_existed {
            validate_source_marker(&source_marker, &source)?;
        } else if !source.exists() {
            atomic_write(AtomicWrite::new(
                &source_marker,
                source.as_os_str().as_encoded_bytes(),
                0o600,
            ))
            .map_err(AppError::from)?;
        }
        let source_existed = source.exists() && !marker_existed;
        let seeded_files = if source_existed {
            validate_owned_directory(&source).map_err(AppError::from)?;
            Vec::new()
        } else {
            ensure_owned_directory(&source).map_err(AppError::from)?;
            seed_source(&account_home, &source, marker_existed)?
        };

        let state = InitState {
            state_version: INIT_STATE_VERSION,
            account_home,
            local_home: local_home.clone(),
            source,
            persistent_state,
            cache,
            seeded_files,
        };
        let serialized = serde_json::to_vec_pretty(&state).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not encode eden-home state: {error}"),
            )
        })?;
        atomic_write(AtomicWrite::new(&state_file, &serialized, 0o600)).map_err(AppError::from)?;
        remove_source_marker_if_valid(&management_root, &state.source)?;
        if source_existed {
            Ok(format!(
                "eden-home initialized using the existing source at {}",
                state.source.display()
            ))
        } else {
            Ok(format!(
                "eden-home initialized for {} ({} files seeded)",
                local_home.display(),
                state.seeded_files.len()
            ))
        }
    })();
    match (operation, lock.release()) {
        (Ok(result), Ok(())) => Ok(result),
        (Err(original), Ok(())) => Err(original),
        (Ok(_), Err(release)) => Err(AppError::new(
            ErrorKind::System,
            format!("eden-home init completed but lock release failed: {release}"),
        )),
        (Err(original), Err(release)) => Err(AppError::new(
            original.kind(),
            format!("{original}; init lock release also failed: {release}"),
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyResultRecord {
    result_version: u32,
    outcome: String,
    exit_code: i32,
}

pub fn apply_from_environment(
    local_home_override: Option<&Path>,
    result_file: Option<&Path>,
    force: bool,
    dry_run: bool,
) -> AppResult<String> {
    if let Some(path) = result_file {
        validate_result_file_path(path)?;
    }
    let local_home = match local_home_override {
        Some(path) => path.to_path_buf(),
        None => match environment_path("HOME", None) {
            Ok(path) => path,
            Err(error) => {
                record_apply_result(result_file, "safety-failure", error.exit_code())?;
                return Err(error);
            }
        },
    };
    let local_home = match validate_owned_directory(&local_home).map_err(AppError::from) {
        Ok(path) => path,
        Err(error) => {
            record_apply_result(result_file, "safety-failure", error.exit_code())?;
            return Err(error);
        }
    };
    let state_file = local_home.join(".local/state/eden-home/init.json");
    let state = match load_state(&state_file) {
        Ok(state) => state,
        Err(error) => {
            record_apply_result(result_file, "safety-failure", error.exit_code())?;
            return Err(error);
        }
    };
    if let Err(error) = validate_apply_state(&state, &local_home) {
        record_apply_result(result_file, "safety-failure", error.exit_code())?;
        return Err(error);
    }
    apply_with_chezmoi(
        &state,
        &local_home,
        &Chezmoi::from_path(),
        result_file,
        force,
        dry_run,
    )
}

fn apply_with_chezmoi(
    state: &InitState,
    local_home: &Path,
    chezmoi: &Chezmoi,
    result_file: Option<&Path>,
    force: bool,
    dry_run: bool,
) -> AppResult<String> {
    if let Err(error) = validate_apply_state(state, local_home) {
        record_apply_result(result_file, "safety-failure", error.exit_code())?;
        return Err(error);
    }
    let state_file = local_home.join(".local/state/eden-home/init.json");
    let lock_path = state_file
        .parent()
        .expect("state file path has a parent")
        .join(".apply.lock");
    let lock = match ShortLock::acquire(&lock_path, LockKind::Apply, "eden-home") {
        Ok(lock) => lock,
        Err(eden_core::lock::LockError::Unavailable {
            status: eden_core::lock::LockStatus::Stale,
            ..
        }) => {
            if let Err(error) =
                eden_core::lock::recover_stale_lock(&lock_path).map_err(AppError::from)
            {
                record_apply_result(result_file, "safety-failure", error.exit_code())?;
                return Err(error);
            }
            match ShortLock::acquire(&lock_path, LockKind::Apply, "eden-home")
                .map_err(AppError::from)
            {
                Ok(lock) => lock,
                Err(error) => {
                    record_apply_result(result_file, "safety-failure", error.exit_code())?;
                    return Err(error);
                }
            }
        }
        Err(error) => {
            let error = AppError::from(error);
            record_apply_result(result_file, "safety-failure", error.exit_code())?;
            return Err(error);
        }
    };
    let apply = chezmoi.apply_classified(state, force, dry_run);
    match (apply, lock.release()) {
        (Ok(()), Ok(())) => {
            record_apply_result(result_file, "applied", 0)?;
            Ok(if dry_run {
                "eden-home apply dry-run completed".to_owned()
            } else {
                "eden-home apply completed".to_owned()
            })
        }
        (Err((kind, original)), Ok(())) => {
            let outcome = match kind {
                ApplyFailureKind::Conflict => "conflict",
                ApplyFailureKind::External => "external-failure",
            };
            record_apply_result(result_file, outcome, original.exit_code())?;
            Err(original)
        }
        (Ok(()), Err(release)) => {
            let error = AppError::new(
                ErrorKind::System,
                format!("eden-home apply completed but apply lock release failed: {release}"),
            );
            record_apply_result(result_file, "safety-failure", error.exit_code())?;
            Err(error)
        }
        (Err((_, original)), Err(release)) => {
            let error = AppError::new(
                ErrorKind::System,
                format!("{original}; apply lock release also failed: {release}"),
            );
            record_apply_result(result_file, "external-failure", error.exit_code())?;
            Err(error)
        }
    }
}

fn validate_result_file_path(path: &Path) -> AppResult {
    validate_absolute_path(path).map_err(AppError::from)?;
    let parent = path
        .parent()
        .ok_or_else(|| AppError::usage("result file path must have a parent directory"))?;
    validate_owned_directory(parent).map_err(AppError::from)?;
    Ok(())
}

fn record_apply_result(path: Option<&Path>, outcome: &str, exit_code: i32) -> AppResult {
    let Some(path) = path else {
        return Ok(());
    };
    validate_result_file_path(path)?;
    let record = ApplyResultRecord {
        result_version: 1,
        outcome: outcome.to_owned(),
        exit_code,
    };
    let serialized = serde_json::to_vec_pretty(&record).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode apply result: {error}"),
        )
    })?;
    atomic_write(AtomicWrite::new(path, &serialized, 0o600)).map_err(AppError::from)?;
    Ok(())
}

pub fn status_from_environment(local_home_override: Option<&Path>) -> AppResult<String> {
    let local_home = match local_home_override {
        Some(path) => path.to_path_buf(),
        None => environment_path("HOME", None)?,
    };
    let state_file = local_home.join(".local/state/eden-home/init.json");
    if !state_file.exists() {
        return Ok(format!(
            "state: uninitialized\nlocal home: {}\ninit state: missing ({})",
            local_home.display(),
            state_file.display()
        ));
    }
    let state = load_state(&state_file)?;
    validate_apply_state(&state, &local_home)?;
    status_for_state(&state, &local_home, &Chezmoi::from_path())
}

fn status_for_state(state: &InitState, local_home: &Path, chezmoi: &Chezmoi) -> AppResult<String> {
    validate_apply_state(state, local_home)?;
    let state_file = local_home.join(".local/state/eden-home/init.json");
    let inspection = match chezmoi.inspect(state) {
        Ok(inspection) => inspection,
        Err(error) => {
            return Ok(format!(
                "state: initialized\naccount home: {}\nlocal home: {}\nsource: {}\ninit state: {}\npersistent state: {}\ncache: {}\nchezmoi: unavailable ({error})",
                state.account_home.display(),
                state.local_home.display(),
                state.source.display(),
                state_file.display(),
                state.persistent_state.display(),
                state.cache.display()
            ));
        }
    };
    let managed = if inspection.managed.is_empty() {
        "  (none)".to_owned()
    } else {
        inspection
            .managed
            .lines()
            .map(|line| format!("  {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let changes = if inspection.changes.is_empty() {
        "  (none)".to_owned()
    } else {
        inspection
            .changes
            .lines()
            .map(|line| format!("  {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    Ok(format!(
        "state: initialized\naccount home: {}\nlocal home: {}\nsource: {}\ninit state: {}\npersistent state: {}\ncache: {}\nchezmoi: {}\nmanaged files:\n{}\nchanges:\n{}",
        state.account_home.display(),
        state.local_home.display(),
        state.source.display(),
        state_file.display(),
        state.persistent_state.display(),
        state.cache.display(),
        inspection.version,
        managed,
        changes
    ))
}

fn validate_apply_state(state: &InitState, local_home: &Path) -> AppResult {
    validate_nfs_local_home(&state.account_home, local_home).map_err(AppError::from)?;
    if state.local_home != local_home {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "local home does not match initialization: {} != {}",
                state.local_home.display(),
                local_home.display()
            ),
        ));
    }
    validate_owned_directory(&state.source).map_err(AppError::from)?;
    validate_owned_directory(&state.cache).map_err(AppError::from)?;
    let state_parent = state
        .persistent_state
        .parent()
        .ok_or_else(|| AppError::new(ErrorKind::User, "persistent state path has no parent"))?;
    validate_owned_directory(state_parent).map_err(AppError::from)?;
    if state.persistent_state.exists() {
        validate_owned_regular_file(&state.persistent_state).map_err(AppError::from)?;
    }
    Ok(())
}

fn seed_source(account_home: &Path, source: &Path, recovering: bool) -> AppResult<Vec<String>> {
    let account = DirectoryHandle::open(account_home).map_err(AppError::from)?;
    let mut files = Vec::new();
    for (shell_name, source_name) in SHELL_FILES {
        let shell_path = account_home.join(shell_name);
        match fs::symlink_metadata(&shell_path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!("unsafe shell source file type: {}", shell_path.display()),
                ));
            }

            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(AppError::new(
                    ErrorKind::System,
                    format!("could not inspect {}: {error}", shell_path.display()),
                ));
            }
        }
        let mut file = account
            .open_regular_file(Path::new(shell_name))
            .map_err(AppError::from)?;
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not read {}: {error}", shell_path.display()),
            )
        })?;
        files.push((source.join(source_name), contents, shell_name.to_owned()));
    }

    let writes: Vec<_> = files
        .iter()
        .map(|(path, contents, _)| AtomicWrite::new(path, contents, 0o600))
        .collect();
    if recovering {
        for (path, _, _) in &files {
            reconcile_seed_backup(path)?;
        }
    }
    atomic_write_many(&writes).map_err(AppError::from)?;
    for (path, _, _) in &files {
        remove_seed_backup(path)?;
    }
    Ok(files
        .into_iter()
        .map(|(_, _, shell_name)| shell_name.to_owned())
        .collect())
}

fn reconcile_seed_backup(path: &Path) -> AppResult {
    let backup = append_suffix(path, ".bak");
    if !backup.exists() && fs::symlink_metadata(&backup).is_err() {
        return Ok(());
    }
    if path.exists() || fs::symlink_metadata(path).is_ok() {
        let hash = eden_core::state::sha256_file(&backup).map_err(AppError::from)?;
        remove_verified_regular(&backup, &hash).map_err(AppError::from)
    } else {
        let hash = eden_core::state::sha256_file(&backup).map_err(AppError::from)?;
        eden_core::atomic::restore_verified_backup(path, &backup, &hash, None)
            .map_err(AppError::from)
    }
}

fn remove_seed_backup(path: &Path) -> AppResult {
    let backup = append_suffix(path, ".bak");
    if !backup.exists() && fs::symlink_metadata(&backup).is_err() {
        return Ok(());
    }
    let hash = eden_core::state::sha256_file(&backup).map_err(AppError::from)?;
    remove_verified_regular(&backup, &hash).map_err(AppError::from)
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn validate_source_marker(marker: &Path, source: &Path) -> AppResult {
    validate_owned_regular_file(marker).map_err(AppError::from)?;
    let contents = fs::read(marker).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!(
                "could not read source transaction marker {}: {error}",
                marker.display()
            ),
        )
    })?;
    if contents != source.as_os_str().as_encoded_bytes() {
        return Err(AppError::new(
            ErrorKind::User,
            "source transaction marker points to a different path",
        ));
    }
    Ok(())
}

fn remove_source_marker_if_valid(management_root: &Path, source: &Path) -> AppResult {
    let marker = management_root.join(SOURCE_MARKER);
    if !marker.exists() && fs::symlink_metadata(&marker).is_err() {
        return Ok(());
    }
    validate_source_marker(&marker, source)?;
    let hash = eden_core::state::sha256_file(&marker).map_err(AppError::from)?;
    remove_verified_regular(&marker, &hash).map_err(AppError::from)
}

fn load_state(path: &Path) -> AppResult<InitState> {
    validate_owned_regular_file(path).map_err(AppError::from)?;
    let (parent, name) = split_file(path)?;
    let directory = DirectoryHandle::open(parent).map_err(AppError::from)?;
    let mut file = directory.open_regular_file(name).map_err(AppError::from)?;
    let mut serialized = Vec::new();
    file.read_to_end(&mut serialized).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not read {}: {error}", path.display()),
        )
    })?;
    let state: InitState = serde_json::from_slice(&serialized).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("invalid eden-home state {}: {error}", path.display()),
        )
    })?;
    if state.state_version != INIT_STATE_VERSION {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "unsupported eden-home state version: {}",
                state.state_version
            ),
        ));
    }
    Ok(state)
}

fn validate_state_identity(
    state: &InitState,
    account_home: &Path,
    local_home: &Path,
    source: &Path,
    persistent_state: &Path,
    cache: &Path,
) -> AppResult {
    let paths = [
        (&state.account_home, account_home, "account home"),
        (&state.local_home, local_home, "local home"),
        (&state.source, source, "source"),
        (
            &state.persistent_state,
            persistent_state,
            "persistent state",
        ),
        (&state.cache, cache, "cache"),
    ];
    for (saved, expected, label) in paths {
        if saved != expected {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "cannot change {label} during re-initialization: {} != {}",
                    saved.display(),
                    expected.display()
                ),
            ));
        }
    }
    Ok(())
}

fn environment_path(name: &str, default: Option<&Path>) -> AppResult<PathBuf> {
    let value = match env::var_os(name) {
        Some(value) => PathBuf::from(value),
        None => default
            .map(Path::to_path_buf)
            .ok_or_else(|| AppError::new(ErrorKind::User, format!("{name} is not set")))?,
    };
    if !value.is_absolute() {
        return Err(AppError::new(
            ErrorKind::Usage,
            format!("{name} must be an absolute path: {}", value.display()),
        ));
    }
    Ok(value)
}

fn confirm_missing_local_home(local_home: &Path) -> AppResult {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "local home must exist before non-interactive init: {}",
                local_home.display()
            ),
        ));
    }
    create_missing_local_home_after_confirmation(local_home, io::stdin().lock(), io::stderr())
}

fn create_missing_local_home_after_confirmation(
    local_home: &Path,
    mut input: impl BufRead,
    mut output: impl Write,
) -> AppResult {
    writeln!(output, "[eden-home] local home does not exist.").map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not write confirmation prompt: {error}"),
        )
    })?;
    write!(output, "Create {}? [y/N] ", local_home.display()).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not write confirmation prompt: {error}"),
        )
    })?;
    output.flush().map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not flush confirmation prompt: {error}"),
        )
    })?;
    let mut answer = String::new();
    input.read_line(&mut answer).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("could not read confirmation: {error}"),
        )
    })?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        return Err(AppError::new(
            ErrorKind::User,
            "local home creation was declined",
        ));
    }
    let parent = local_home
        .parent()
        .ok_or_else(|| AppError::new(ErrorKind::Usage, "local home has no parent directory"))?;
    let canonical_parent = fs::canonicalize(parent).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!(
                "could not resolve local home parent {}: {error}",
                parent.display()
            ),
        )
    })?;
    if canonical_parent != parent {
        return Err(AppError::new(
            ErrorKind::User,
            format!("local home parent is not canonical: {}", parent.display()),
        ));
    }
    fs::create_dir(local_home).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not create {}: {error}", local_home.display()),
        )
    })?;
    Ok(())
}

fn split_file(path: &Path) -> AppResult<(&Path, &Path)> {
    let parent = path
        .parent()
        .ok_or_else(|| AppError::new(ErrorKind::User, "state path has no parent"))?;
    let name = path
        .file_name()
        .map(Path::new)
        .ok_or_else(|| AppError::new(ErrorKind::User, "state path has no file name"))?;
    Ok((parent, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;
    use std::os::unix::fs::PermissionsExt;

    fn paths(context: &TestContext) -> (PathBuf, PathBuf, PathBuf) {
        let account_home = context.home().to_path_buf();
        let xdg_data_home = context.root().join("xdg-data-init");
        let local_home = context.root().join("local-home");
        std::fs::create_dir(&local_home).unwrap();
        (account_home, xdg_data_home, local_home)
    }

    #[test]
    fn init_seeds_eight_existing_files_and_is_idempotent() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        for (name, _) in SHELL_FILES {
            std::fs::write(account_home.join(name), format!("source {name}")).unwrap();
        }

        init(&account_home, &xdg_data_home, &local_home).unwrap();
        let state_file = local_home.join(".local/state/eden-home/init.json");
        let state = load_state(&state_file).unwrap();
        assert_eq!(state.seeded_files.len(), SHELL_FILES.len());
        assert_eq!(
            std::fs::read(state.source.join("dot_bashrc")).unwrap(),
            b"source .bashrc"
        );
        init(&account_home, &xdg_data_home, &local_home).unwrap();
        assert_eq!(load_state(&state_file).unwrap(), state);
    }

    #[test]
    fn existing_source_is_preserved() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        let source = ensure_owned_directory(&xdg_data_home.join("eden-home/source")).unwrap();
        let marker = source.join("custom");
        std::fs::write(&marker, b"keep").unwrap();

        init(&account_home, &xdg_data_home, &local_home).unwrap();

        assert_eq!(std::fs::read(marker).unwrap(), b"keep");
        assert!(!source.join("dot_bashrc").exists());
    }

    #[test]
    fn rejects_symlink_and_special_source_files_before_seeding() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        let target = context.write_fixture("target", "target");
        std::os::unix::fs::symlink(target, account_home.join(".bashrc")).unwrap();

        assert!(init(&account_home, &xdg_data_home, &local_home).is_err());
        assert!(!xdg_data_home.join("eden-home/source/dot_bashrc").exists());
        assert!(xdg_data_home.join("eden-home/source").exists());
        assert!(xdg_data_home.join("eden-home/.source-init-v1").exists());

        std::fs::remove_file(account_home.join(".bashrc")).unwrap();
        std::fs::write(account_home.join(".bashrc"), b"unreadable").unwrap();
        std::fs::set_permissions(
            account_home.join(".bashrc"),
            fs::Permissions::from_mode(0o0),
        )
        .unwrap();
        assert!(init(&account_home, &xdg_data_home, &local_home).is_err());
        assert!(xdg_data_home.join("eden-home/source").exists());

        std::fs::remove_file(account_home.join(".bashrc")).unwrap();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            account_home.join(".profile"),
            rustix::fs::Mode::from_raw_mode(0o600),
        )
        .unwrap();
        assert!(init(&account_home, &xdg_data_home, &local_home).is_err());
        assert!(xdg_data_home.join("eden-home/source").exists());
    }

    #[test]
    fn rejects_equal_local_home() {
        let context = TestContext::new();
        let xdg_data_home = context.root().join("xdg-data-init");

        assert!(init(context.home(), &xdg_data_home, context.home()).is_err());
    }

    #[test]
    fn interactive_confirmation_creates_only_after_approval() {
        let context = TestContext::new();
        let local_home = context.root().join("interactive-local-home");
        let mut prompt = Vec::new();

        create_missing_local_home_after_confirmation(&local_home, b"yes\n".as_slice(), &mut prompt)
            .unwrap();

        assert!(local_home.is_dir());
        assert!(String::from_utf8(prompt).unwrap().contains("Create"));
    }

    #[test]
    fn concurrent_apply_is_rejected_without_running_chezmoi() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        init(&account_home, &xdg_data_home, &local_home).unwrap();
        let state = load_state(&local_home.join(".local/state/eden-home/init.json")).unwrap();
        let lock = ShortLock::acquire(
            &local_home.join(".local/state/eden-home/.apply.lock"),
            LockKind::Apply,
            "eden-home",
        )
        .unwrap();
        let fake = context.fake_command("chezmoi", "printf 'should not run' >&2; exit 99");

        let error =
            apply_with_chezmoi(&state, &local_home, &Chezmoi::new(fake), None, false, false)
                .unwrap_err();

        assert_eq!(error.exit_code(), 1);
        lock.release().unwrap();
    }

    #[test]
    fn source_edits_are_applied_on_each_run_and_force_is_forwarded() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        std::fs::write(account_home.join(".bashrc"), b"first").unwrap();
        init(&account_home, &xdg_data_home, &local_home).unwrap();
        let state = load_state(&local_home.join(".local/state/eden-home/init.json")).unwrap();
        let log = context.root().join("chezmoi-args");
        let script = format!(
            r#"
if [ "${{1:-}}" = "--version" ]; then
  printf 'chezmoi version v2.75.0\n'
  exit 0
fi
printf '%s\n' "$*" >> '{}'
source_path=
destination_path=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --source) source_path=$2; shift 2 ;;
    --destination) destination_path=$2; shift 2 ;;
    *) shift ;;
  esac
done
cp "$source_path/dot_bashrc" "$destination_path/.bashrc"
"#,
            log.display()
        );
        let chezmoi = Chezmoi::new(context.fake_command("chezmoi", &script));

        let result_file = context.root().join("apply-result.json");
        apply_with_chezmoi(
            &state,
            &local_home,
            &chezmoi,
            Some(&result_file),
            true,
            false,
        )
        .unwrap();
        let recorded: ApplyResultRecord =
            serde_json::from_slice(&std::fs::read(&result_file).unwrap()).unwrap();
        assert_eq!(recorded.outcome, "applied");
        assert_eq!(recorded.exit_code, 0);
        assert_eq!(std::fs::read(local_home.join(".bashrc")).unwrap(), b"first");
        std::fs::write(state.source.join("dot_bashrc"), b"second").unwrap();
        apply_with_chezmoi(&state, &local_home, &chezmoi, None, true, false).unwrap();
        assert_eq!(
            std::fs::read(local_home.join(".bashrc")).unwrap(),
            b"second"
        );
        assert!(
            std::fs::read_to_string(log)
                .unwrap()
                .contains("--force=true")
        );
    }

    #[test]
    fn init_resumes_a_source_directory_left_by_an_interruption() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        std::fs::write(account_home.join(".bashrc"), b"seeded").unwrap();
        let management_root = ensure_owned_directory(&xdg_data_home.join("eden-home")).unwrap();
        let source = ensure_owned_directory(&management_root.join("source")).unwrap();
        std::fs::write(source.join("dot_bashrc"), b"partial").unwrap();
        std::fs::write(source.join("dot_bashrc.bak"), b"older").unwrap();
        atomic_write(AtomicWrite::new(
            &management_root.join(SOURCE_MARKER),
            source.as_os_str().as_encoded_bytes(),
            0o600,
        ))
        .unwrap();

        init(&account_home, &xdg_data_home, &local_home).unwrap();

        assert_eq!(std::fs::read(source.join("dot_bashrc")).unwrap(), b"seeded");
        assert!(!source.join("dot_bashrc.bak").exists());
        assert!(!management_root.join(SOURCE_MARKER).exists());
    }

    #[test]
    fn concurrent_init_is_rejected_without_changing_source() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        std::fs::write(account_home.join(".bashrc"), b"seeded").unwrap();
        let state_root =
            ensure_owned_directory(&local_home.join(".local/state/eden-home")).unwrap();
        let lock = ShortLock::acquire(&state_root.join(".init.lock"), LockKind::State, "eden-home")
            .unwrap();

        assert!(init(&account_home, &xdg_data_home, &local_home).is_err());
        assert!(!xdg_data_home.join("eden-home/source/dot_bashrc").exists());
        lock.release().unwrap();
    }

    #[test]
    fn status_reports_initialized_paths_even_without_chezmoi() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        init(&account_home, &xdg_data_home, &local_home).unwrap();

        let missing = Chezmoi::new(context.root().join("missing-chezmoi"));
        let state = load_state(&local_home.join(".local/state/eden-home/init.json")).unwrap();
        let status = status_for_state(&state, &local_home, &missing).unwrap();

        assert!(status.contains("state: initialized"));
        assert!(status.contains("chezmoi: unavailable"));
        assert!(status.contains("persistent state:"));
        assert!(status.contains("cache:"));
    }

    #[test]
    fn apply_recovers_a_verified_stale_short_lock() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        init(&account_home, &xdg_data_home, &local_home).unwrap();
        let state = load_state(&local_home.join(".local/state/eden-home/init.json")).unwrap();
        let lock_path = local_home.join(".local/state/eden-home/.apply.lock");
        std::fs::create_dir(&lock_path).unwrap();
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .unwrap()
            .trim()
            .to_owned();
        let record = serde_json::json!({
            "token": "stale-apply",
            "kind": "apply",
            "machine_id": "eden-home",
            "pid": 999_999_999,
            "boot_id": boot_id,
            "process_start_ticks": 1,
            "owner_uid": eden_core::safe_fs::current_uid(),
            "acquired_unix_ms": 1
        });
        std::fs::write(
            lock_path.join("record.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let fake = context.fake_command(
            "chezmoi",
            "if [ \"${1:-}\" = --version ]; then printf 'chezmoi version v2.75.0\\n'; fi",
        );

        apply_with_chezmoi(&state, &local_home, &Chezmoi::new(fake), None, false, true).unwrap();

        assert!(!lock_path.exists());
    }

    #[test]
    fn records_conflict_and_external_failure_in_result_file() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        init(&account_home, &xdg_data_home, &local_home).unwrap();
        let state = load_state(&local_home.join(".local/state/eden-home/init.json")).unwrap();
        let conflict_chezmoi = context.fake_command(
            "chezmoi-conflict",
            r#"
if [ "${1:-}" = "--version" ]; then
  printf 'chezmoi version v2.75.0\n'
  exit 0
fi
case "$*" in
  *" status") printf 'MM .bashrc\n'; exit 0 ;;
  *) exit 1 ;;
esac
"#,
        );
        let conflict_result = context.root().join("conflict-result.json");
        let err = apply_with_chezmoi(
            &state,
            &local_home,
            &Chezmoi::new(conflict_chezmoi),
            Some(&conflict_result),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 1);
        let parsed: ApplyResultRecord =
            serde_json::from_slice(&std::fs::read(&conflict_result).unwrap()).unwrap();
        assert_eq!(parsed.outcome, "conflict");
        assert_eq!(parsed.exit_code, 1);

        let crash_chezmoi = context.fake_command(
            "chezmoi-crash",
            r#"
if [ "${1:-}" = "--version" ]; then
  printf 'chezmoi version v2.75.0\n'
  exit 0
fi
exit 1
"#,
        );
        let crash_result = context.root().join("crash-result.json");
        let err = apply_with_chezmoi(
            &state,
            &local_home,
            &Chezmoi::new(crash_chezmoi),
            Some(&crash_result),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 1);
        let parsed: ApplyResultRecord =
            serde_json::from_slice(&std::fs::read(&crash_result).unwrap()).unwrap();
        assert_eq!(parsed.outcome, "external-failure");
        assert_eq!(parsed.exit_code, 1);
    }
}
