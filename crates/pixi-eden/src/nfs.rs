use crate::PruneArgs;
use crate::paths::{Installation, discover};
use crate::runtime::shell_quote;
use crate::transaction::{remove_temporary_files, to_json};
use eden_core::atomic::{AtomicWrite, TEMPORARY_PREFIX, atomic_write};
use eden_core::lock::{LockKind, ShortLock};
use eden_core::machine::detect_machine_id;
use eden_core::prompt::confirm;
use eden_core::safe_fs::{
    ensure_owned_directory, read_owned_file, try_path_is_occupied, validate_canonical_path,
    validate_owned_directory,
};
use eden_core::state::{
    HomeMode, State, load_peer, sha256_bytes, sha256_file, sha256_is_well_formed,
};
use eden_core::{AppError, AppResult, ErrorKind, finish_with};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const SHARED_ROOT: &str = "pixi-eden-nfs";
pub const MACHINES: &str = "machines";
const RELEASES: &str = "releases";
const CURRENT: &str = "current.json";
const BINARY: &str = "pixi-eden";
const MANIFEST: &str = "manifest.json";
const FORMAT: &str = "pixi-eden-release-v1";
const STAGE_PREFIX: &str = ".stage-";
const PRUNE_PREFIX: &str = ".prune-";

/// Describes one immutable release directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseManifest {
    format: String,
    version: String,
    target_os: String,
    target_arch: String,
    binary_sha256: String,
}

/// The release that new and updated machines use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedRelease {
    pub current_version: String,
    pub current_manifest_sha256: String,
    pub release_dir: PathBuf,
}

impl SharedRelease {
    pub fn binary(&self) -> PathBuf {
        self.release_dir.join(BINARY)
    }
}

/// The registry location, which is fixed because every host must find it.
pub fn shared_root(account_home: &Path) -> PathBuf {
    account_home.join(".local/state").join(SHARED_ROOT)
}

pub fn installation(shared_root: &Path, machine_id: &str) -> Installation {
    Installation::new(shared_root.join(MACHINES).join(machine_id))
}

/// Whether any host installed or published into this account home.
pub fn is_in_use(shared_root: &Path) -> AppResult<bool> {
    Ok(try_path_is_occupied(&shared_root.join(CURRENT))?
        || !registered_machines(shared_root)?.is_empty())
}

/// Whether an unfinished first install left releases that belong to no machine.
pub fn is_abandoned(shared_root: &Path) -> AppResult<bool> {
    Ok(!release_directories(shared_root)?.is_empty()
        && registered_machines(shared_root)?.is_empty())
}

/// Run an operation while no other host installs, prunes, or uninstalls.
pub fn exclusively<T>(
    shared_root: &Path,
    operation: impl FnOnce(&ShortLock) -> AppResult<T>,
) -> AppResult<T> {
    let parent = shared_root
        .parent()
        .expect("the shared root is inside the account home");
    ensure_owned_directory(parent)?;
    let lock = ShortLock::acquire(
        &parent.join(".pixi-eden-nfs-operation.lock"),
        LockKind::Operation,
    )?;
    finish_with(
        operation(&lock),
        lock.release(),
        "NFS operation lock release",
    )
}

/// The complete command that updates this installation.
pub fn update_command(state: &State) -> String {
    reinstall_command(state, "merge")
}

/// The complete command that restores the managed files of this installation.
pub fn repair_command(state: &State) -> String {
    reinstall_command(state, "initialize")
}

fn reinstall_command(state: &State, mode: &str) -> String {
    let mut command = "pixi-eden install".to_owned();
    if state.home_mode == HomeMode::Nfs {
        command.push_str(&format!(
            " --home-mode nfs --local-home {}",
            shell_quote(state.local_home.as_os_str())
        ));
    }
    command.push_str(&format!(" --reinstall-mode {mode}"));
    if detect_machine_id().as_ref() != Some(&state.machine_id) {
        command.push_str(&format!(" --machine-id {}", state.machine_id));
    }
    command
}

/// The shared release version when it differs from what this machine runs.
pub fn drift(state: &State) -> Option<String> {
    if state.home_mode != HomeMode::Nfs {
        return None;
    }
    let shared = read_current(&shared_root(&state.account_home)).ok()?;
    (shared.current_version != state.release.local_payload_version)
        .then_some(shared.current_version)
}

/// The current release when it is newer than the given version.
pub fn newer_release(shared_root: &Path, version: &str) -> AppResult<Option<SharedRelease>> {
    if !try_path_is_occupied(&shared_root.join(CURRENT))? {
        return Ok(None);
    }
    let current = read_current(shared_root)?;
    let is_newer = parse_version(&current.current_version)? > parse_version(version)?;
    Ok(is_newer.then_some(current))
}

/// Publish a binary as the current release. The caller holds the operation lock.
pub fn publish(shared_root: &Path, version: &str, binary: &[u8]) -> AppResult<SharedRelease> {
    parse_version(version)?;
    let releases = ensure_owned_directory(&shared_root.join(RELEASES))?;
    remove_interrupted_directories(shared_root)?;
    let current_path = shared_root.join(CURRENT);
    let binary_sha256 = sha256_bytes(binary);
    if try_path_is_occupied(&current_path)? {
        let current = read_current(shared_root)?;
        if current.current_version == version {
            if sha256_file(&current.binary())? != binary_sha256 {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!("a different pixi-eden {version} is already the shared release"),
                ));
            }
            return Ok(current);
        }
    }
    let manifest = ReleaseManifest {
        format: FORMAT.to_owned(),
        version: version.to_owned(),
        target_os: std::env::consts::OS.to_owned(),
        target_arch: std::env::consts::ARCH.to_owned(),
        binary_sha256,
    };
    let release_dir = releases.join(manifest.directory_name());
    if !try_path_is_occupied(&release_dir)? {
        let stage = ensure_owned_directory(
            &shared_root.join(format!("{STAGE_PREFIX}{}-{version}", std::process::id())),
        )?;
        atomic_write(AtomicWrite::new(&stage.join(BINARY), binary, 0o755))?;
        atomic_write(AtomicWrite::new(
            &stage.join(MANIFEST),
            &to_json(&manifest)?,
            0o600,
        ))?;
        fs::rename(&stage, &release_dir)
            .map_err(|error| io_error("create", &release_dir, error))?;
    }
    if read_release(&release_dir)? != manifest {
        return Err(invalid_release(&release_dir));
    }
    let selected = SharedRelease {
        current_version: version.to_owned(),
        current_manifest_sha256: sha256_file(&release_dir.join(MANIFEST))?,
        release_dir,
    };
    atomic_write(AtomicWrite::new(&current_path, &to_json(&selected)?, 0o600))?;
    Ok(selected)
}

pub fn read_current(shared_root: &Path) -> AppResult<SharedRelease> {
    let path = shared_root.join(CURRENT);
    let selected: SharedRelease = decode(&path)?;
    let releases = validate_canonical_path(&shared_root.join(RELEASES))?;
    validate_canonical_path(&selected.release_dir)?;
    if selected.release_dir.parent() != Some(releases.as_path())
        || read_release(&selected.release_dir)?.version != selected.current_version
        || sha256_file(&selected.release_dir.join(MANIFEST))? != selected.current_manifest_sha256
    {
        return Err(AppError::new(
            ErrorKind::User,
            format!("{} does not match its release", path.display()),
        ));
    }
    Ok(selected)
}

/// Whether some published release contains this exact binary.
pub fn has_released(shared_root: &Path, binary_sha256: &str) -> AppResult<bool> {
    Ok(release_directories(shared_root)?.iter().any(|directory| {
        read_release(directory).is_ok_and(|manifest| manifest.binary_sha256 == binary_sha256)
    }))
}

/// Load the state of every other machine that uses this account home.
pub fn peers(shared_root: &Path, account_home: &Path, except: &str) -> AppResult<Vec<State>> {
    registered_machines(shared_root)?
        .into_iter()
        .filter(|(machine_id, _)| machine_id != except)
        .map(|(machine_id, installation)| {
            if !try_path_is_occupied(&installation.state_file())? {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!(
                        "machine {machine_id} has an interrupted or unknown installation; finish `pixi-eden install` or `pixi-eden uninstall` on that machine first, or, if it no longer exists, remove {}",
                        installation.state_dir.display()
                    ),
                ));
            }
            Ok(load_peer(
                &installation.state_file(),
                &installation.state_dir,
                account_home,
                &machine_id,
            )?)
        })
        .collect()
}

pub fn prune_command(args: &PruneArgs) -> AppResult<String> {
    let state = discover()?.load()?;
    if state.home_mode != HomeMode::Nfs {
        return Err(AppError::usage("prune is available only in NFS mode"));
    }
    if !args.yes {
        confirm(
            crate::PROGRAM,
            &format!(
                "Remove shared releases that no machine uses, keeping the newest {}?",
                args.keep
            ),
            "--yes",
        )?;
    }
    let shared_root = shared_root(&state.account_home);
    let removed = exclusively(&shared_root, |lock| {
        prune(&shared_root, &state, args.keep, lock)
    })?;
    Ok(match removed.as_slice() {
        [] => "No shared release was removed".to_owned(),
        versions => format!("Removed shared releases: {}", versions.join(", ")),
    })
}

/// Remove releases that nothing needs, returning their versions.
fn prune(
    shared_root: &Path,
    state: &State,
    keep: usize,
    lock: &ShortLock,
) -> AppResult<Vec<String>> {
    remove_interrupted_directories(shared_root)?;
    let current = read_current(shared_root)?;
    let in_use: Vec<_> = peers(shared_root, &state.account_home, "")?
        .into_iter()
        .filter(|machine| has_leases(&Installation::new(&machine.state_dir)))
        .map(|machine| machine.release.local_payload_version)
        .collect();
    // A new host recognizes the shared launcher only through the release that it came from.
    let launcher_sha256 = sha256_file(&state.launcher.path).ok();
    let mut candidates = Vec::new();
    for directory in release_directories(shared_root)? {
        if directory != current.release_dir {
            let modified = fs::metadata(&directory)
                .and_then(|metadata| metadata.modified())
                .map_err(|error| io_error("inspect", &directory, error))?;
            candidates.push((modified, read_release(&directory)?, directory));
        }
    }
    candidates.sort_by_key(|(modified, ..)| std::cmp::Reverse(*modified));
    let mut removed = Vec::new();
    for (_, manifest, directory) in candidates.into_iter().skip(keep) {
        if in_use.contains(&manifest.version)
            || launcher_sha256.as_ref() == Some(&manifest.binary_sha256)
        {
            continue;
        }
        lock.verify()?;
        remove_release(shared_root, &directory)?;
        removed.push(manifest.version);
    }
    Ok(removed)
}

/// Remove everything that the last machine leaves behind except its own directory.
pub fn remove_releases(shared_root: &Path) -> AppResult {
    remove_interrupted_directories(shared_root)?;
    let releases = release_directories(shared_root)?;
    for directory in &releases {
        require_removable(directory)?;
    }
    let current = shared_root.join(CURRENT);
    if try_path_is_occupied(&current)? {
        fs::remove_file(&current).map_err(|error| io_error("remove", &current, error))?;
    }
    for directory in &releases {
        remove_release(shared_root, directory)?;
    }
    Ok(())
}

/// Accept a damaged release, which nothing needs any more, unless something else is in there.
fn require_removable(directory: &Path) -> AppResult {
    if read_release(directory).is_ok() {
        return Ok(());
    }
    let name = file_name(directory);
    let is_release = name.rsplit_once('-').is_some_and(|(version, sha256)| {
        Version::parse(version).is_ok() && sha256_is_well_formed(sha256)
    });
    let holds_only_its_files = entries(directory)?
        .iter()
        .all(|path| [BINARY, MANIFEST].contains(&file_name(path).as_str()));
    if is_release && holds_only_its_files {
        return Ok(());
    }
    Err(AppError::new(
        ErrorKind::User,
        format!(
            "PixiEden did not publish everything in {}; move it away and run the same command again",
            directory.display()
        ),
    ))
}

/// Remove one release, which leaves the store first so that a crash never exposes a partial one.
fn remove_release(shared_root: &Path, directory: &Path) -> AppResult {
    let doomed = shared_root.join(format!("{PRUNE_PREFIX}{}", file_name(directory)));
    fs::rename(directory, &doomed).map_err(|error| io_error("remove", directory, error))?;
    remove_tree(&doomed)
}

/// Remove releases that an unfinished first install published, if no machine is registered.
pub fn remove_abandoned_releases(shared_root: &Path) -> AppResult {
    if registered_machines(shared_root)?.is_empty() {
        remove_releases(shared_root)?;
    }
    Ok(())
}

/// Remove the registry directories that nothing uses any more.
pub fn remove_empty_directories(shared_root: &Path) {
    for machine in directories(&shared_root.join(MACHINES)).unwrap_or_default() {
        let _ = fs::remove_dir(machine.join("leases"));
        let _ = fs::remove_dir(machine);
    }
    for directory in [
        shared_root.join(MACHINES),
        shared_root.join(RELEASES),
        shared_root.to_path_buf(),
    ] {
        let _ = fs::remove_dir(directory);
    }
}

/// List the machines that recorded something, ignoring the remains of a failed first install.
fn registered_machines(shared_root: &Path) -> AppResult<Vec<(String, Installation)>> {
    let mut machines = Vec::new();
    for directory in directories(&shared_root.join(MACHINES))? {
        let installation = Installation::new(&directory);
        let is_remainder = |path: &Path| {
            path == installation.lock_file()
                || file_name(path).starts_with(TEMPORARY_PREFIX)
                || (path == installation.lease_dir()
                    && entries(path).is_ok_and(|leases| leases.is_empty()))
        };
        if !entries(&directory)?.iter().all(|path| is_remainder(path)) {
            machines.push((file_name(&directory), installation));
        }
    }
    Ok(machines)
}

fn has_leases(installation: &Installation) -> bool {
    match entries(&installation.lease_dir()) {
        Ok(entries) => entries.iter().any(|path| {
            let name = file_name(path);
            name.ends_with(".json")
        }),
        // An unreadable registry cannot prove that the machine is idle.
        Err(_) => true,
    }
}

/// Remove directories that an interrupted publish or prune left outside the release store.
fn remove_interrupted_directories(shared_root: &Path) -> AppResult {
    remove_temporary_files(shared_root);
    for directory in directories(shared_root)? {
        let name = file_name(&directory);
        if name.starts_with(STAGE_PREFIX) || name.starts_with(PRUNE_PREFIX) {
            remove_tree(&directory)?;
        }
    }
    Ok(())
}

fn release_directories(shared_root: &Path) -> AppResult<Vec<PathBuf>> {
    directories(&shared_root.join(RELEASES))
}

/// Validate a release directory against its manifest and name.
fn read_release(directory: &Path) -> AppResult<ReleaseManifest> {
    let manifest: ReleaseManifest = decode(&directory.join(MANIFEST))?;
    parse_version(&manifest.version)?;
    if manifest.format != FORMAT
        || manifest.target_os != std::env::consts::OS
        || manifest.target_arch != std::env::consts::ARCH
        || manifest.directory_name() != file_name(directory)
        || manifest.binary_sha256 != sha256_file(&directory.join(BINARY))?
    {
        return Err(invalid_release(directory));
    }
    Ok(manifest)
}

impl ReleaseManifest {
    fn directory_name(&self) -> String {
        format!("{}-{}", self.version, self.binary_sha256)
    }
}

fn invalid_release(directory: &Path) -> AppError {
    AppError::new(
        ErrorKind::User,
        format!("invalid shared release: {}", directory.display()),
    )
}

fn parse_version(version: &str) -> AppResult<Version> {
    Version::parse(version).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("invalid shared release version {version}: {error}"),
        )
    })
}

fn decode<T: for<'a> Deserialize<'a>>(path: &Path) -> AppResult<T> {
    serde_json::from_slice(&read_owned_file(path)?).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("could not decode {}: {error}", path.display()),
        )
    })
}

fn directories(parent: &Path) -> AppResult<Vec<PathBuf>> {
    let mut directories = Vec::new();
    for path in entries(parent)? {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => directories.push(path),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            // Skipping it would hide a machine, and the last machine removes the shared releases.
            Err(error) => return Err(io_error("inspect", &path, error)),
        }
    }
    Ok(directories)
}

/// List a directory, treating a missing one as empty.
fn entries(directory: &Path) -> AppResult<Vec<PathBuf>> {
    let read = || -> io::Result<Vec<PathBuf>> {
        fs::read_dir(directory)?
            .map(|entry| Ok(entry?.path()))
            .collect()
    };
    match read() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result.map_err(|error| io_error("list", directory, error)),
    }
}

fn remove_tree(directory: &Path) -> AppResult {
    validate_owned_directory(directory)?;
    fs::remove_dir_all(directory).map_err(|error| io_error("remove", directory, error))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn io_error(action: &str, path: &Path, error: io::Error) -> AppError {
    AppError::new(
        ErrorKind::System,
        format!("could not {action} {}: {error}", path.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Fixture;
    use std::time::{Duration, SystemTime};

    struct Shared {
        fixture: Fixture,
        root: PathBuf,
    }

    impl Shared {
        fn new() -> Self {
            let fixture = Fixture::nfs();
            let root = shared_root(fixture.context.home());
            Self { fixture, root }
        }

        /// Publish releases in order, giving older ones older timestamps.
        fn publish(&self, versions: &[&str]) -> Vec<SharedRelease> {
            versions
                .iter()
                .enumerate()
                .map(|(index, version)| {
                    let release = publish(&self.root, version, version.as_bytes()).unwrap();
                    let age = Duration::from_secs(60 * (versions.len() - index) as u64);
                    fs::File::open(&release.release_dir)
                        .unwrap()
                        .set_modified(SystemTime::now() - age)
                        .unwrap();
                    release
                })
                .collect()
        }

        fn prune(&self, keep: usize) -> AppResult<Vec<String>> {
            exclusively(&self.root, |lock| {
                prune(&self.root, &self.fixture.state, keep, lock)
            })
        }
    }

    #[test]
    fn publishing_the_same_binary_again_reuses_the_release() {
        let shared = Shared::new();
        let first = publish(&shared.root, "0.10.0", b"binary").unwrap();

        assert_eq!(publish(&shared.root, "0.10.0", b"binary").unwrap(), first);
        assert!(publish(&shared.root, "0.10.0", b"other").is_err());
        assert_eq!(read_current(&shared.root).unwrap(), first);
        assert_eq!(fs::read(first.binary()).unwrap(), b"binary");
        assert!(has_released(&shared.root, &sha256_bytes(b"binary")).unwrap());
        assert!(!has_released(&shared.root, &sha256_bytes(b"other")).unwrap());
    }

    #[test]
    fn only_a_newer_release_supersedes_this_version() {
        let shared = Shared::new();
        assert_eq!(newer_release(&shared.root, "0.9.0").unwrap(), None);
        shared.publish(&["0.10.0"]);

        assert!(newer_release(&shared.root, "0.9.0").unwrap().is_some());
        assert_eq!(newer_release(&shared.root, "0.10.0").unwrap(), None);
        assert_eq!(newer_release(&shared.root, "0.11.0").unwrap(), None);
        shared.publish(&["0.11.0-rc.2"]);
        for (version, is_superseded) in [
            ("0.10.0", true),
            ("0.11.0-rc.1", true),
            ("0.11.0-rc.10", false),
            ("0.11.0", false),
        ] {
            let newer = newer_release(&shared.root, version).unwrap();
            assert_eq!(newer.is_some(), is_superseded, "{version}");
        }
    }

    #[test]
    fn a_corrupt_current_release_is_neither_used_nor_replaced() {
        let shared = Shared::new();
        let release = publish(&shared.root, "0.10.0", b"binary").unwrap();
        let current = shared.root.join(CURRENT);
        let outside = SharedRelease {
            release_dir: shared.fixture.context.root().to_path_buf(),
            ..release.clone()
        };
        let mislabeled = SharedRelease {
            current_version: "0.12.0".to_owned(),
            ..release.clone()
        };
        for corrupt in [
            b"{}".to_vec(),
            to_json(&outside).unwrap(),
            to_json(&mislabeled).unwrap(),
        ] {
            fs::write(&current, &corrupt).unwrap();
            assert!(read_current(&shared.root).is_err());
            assert!(publish(&shared.root, "0.11.0", b"new").is_err());
            assert_eq!(fs::read(&current).unwrap(), corrupt);
        }
        fs::write(&current, to_json(&release).unwrap()).unwrap();
        fs::write(release.binary(), b"tampered").unwrap();
        assert!(read_current(&shared.root).is_err());
    }

    #[test]
    fn an_interrupted_publish_or_prune_does_not_block_later_ones() {
        let shared = Shared::new();
        for name in [".stage-1-0.10.0", ".prune-0.9.0-x"] {
            fs::create_dir(shared.root.join(name)).unwrap();
            fs::write(shared.root.join(name).join(BINARY), b"partial").unwrap();
        }
        shared.publish(&["0.10.0"]);
        assert_eq!(directories(&shared.root).unwrap().len(), 2);
    }

    #[test]
    fn prune_keeps_the_current_and_the_newest_releases() {
        let shared = Shared::new();
        shared.publish(&["0.7.0", "0.8.0", "0.9.0", "0.10.0"]);

        assert_eq!(shared.prune(1).unwrap(), ["0.8.0", "0.7.0"]);
        assert_eq!(shared.prune(0).unwrap(), ["0.9.0"]);
        assert_eq!(
            read_current(&shared.root).unwrap().current_version,
            "0.10.0"
        );
    }

    #[test]
    fn prune_keeps_the_release_of_the_launcher_and_of_machines_in_use() {
        let shared = Shared::new();
        shared.publish(&["0.7.0", "0.8.0", "0.9.0", "0.10.0"]);
        fs::write(&shared.fixture.state.launcher.path, b"0.7.0").unwrap();
        // The local paths of the peer do not exist on this host.
        let mut peer = shared.fixture.state.clone();
        peer.machine_id = "peer".to_owned();
        peer.state_dir = installation(&shared.root, "peer").state_dir;
        peer.managed_roots.push(peer.state_dir.clone());
        peer.release.local_payload_version = "0.8.0".to_owned();
        fs::create_dir_all(peer.state_dir.join("leases")).unwrap();
        fs::write(peer.state_dir.join("leases/lease-1.json"), b"{}").unwrap();
        fs::write(peer.state_dir.join("state.json"), to_json(&peer).unwrap()).unwrap();

        assert_eq!(shared.prune(0).unwrap(), ["0.9.0"]);
    }

    #[test]
    fn a_failed_install_elsewhere_blocks_nothing_but_an_interrupted_one_does() {
        let shared = Shared::new();
        shared.publish(&["0.10.0"]);
        let peer = installation(&shared.root, "peer");
        fs::create_dir_all(peer.lease_dir()).unwrap();
        fs::write(peer.lock_file(), b"").unwrap();
        shared.prune(0).unwrap();

        fs::write(peer.transaction_file(), b"{}").unwrap();
        let error = shared.prune(0).unwrap_err();
        assert!(error.message().contains("on that machine first"));
    }

    #[test]
    fn an_interrupted_removal_of_all_releases_can_be_repeated() {
        let shared = Shared::new();
        shared.publish(&["0.10.0", "0.11.0"]);
        let release = release_directories(&shared.root).unwrap().remove(0);
        fs::remove_file(shared.root.join(CURRENT)).unwrap();
        let doomed = shared
            .root
            .join(format!("{PRUNE_PREFIX}{}", file_name(&release)));
        fs::rename(&release, &doomed).unwrap();
        fs::remove_file(doomed.join(MANIFEST)).unwrap();

        remove_releases(&shared.root).unwrap();

        assert!(release_directories(&shared.root).unwrap().is_empty());
        assert!(!doomed.exists());
    }

    #[test]
    fn removing_all_releases_accepts_damaged_ones_but_keeps_foreign_files() {
        let shared = Shared::new();
        let releases = shared.publish(&["0.9.0", "0.10.0", "0.11.0"]);
        fs::write(releases[0].binary(), b"changed").unwrap();
        fs::remove_file(releases[1].release_dir.join(MANIFEST)).unwrap();
        let foreign = releases[1].release_dir.join("notes");
        fs::write(&foreign, b"keep").unwrap();

        let error = remove_releases(&shared.root).unwrap_err();
        assert!(error.message().contains("move it away"), "{error}");
        assert!(releases.iter().all(|release| release.release_dir.exists()));

        fs::remove_file(&foreign).unwrap();
        fs::write(shared.root.join(format!("{TEMPORARY_PREFIX}1")), b"").unwrap();
        remove_releases(&shared.root).unwrap();
        assert!(release_directories(&shared.root).unwrap().is_empty());
        assert_eq!(entries(&shared.root).unwrap().len(), 2);
    }

    #[test]
    fn reinstall_commands_are_complete() {
        let mut state = Fixture::nfs().state;
        state.local_home = PathBuf::from("/local/two words");
        assert_eq!(
            update_command(&state),
            "pixi-eden install --home-mode nfs --local-home '/local/two words' --reinstall-mode merge --machine-id test-machine"
        );
    }

    #[test]
    fn a_lost_lock_stops_prune_before_a_release_is_removed() {
        let shared = Shared::new();
        let releases = shared.publish(&["0.9.0", "0.10.0"]);
        let lock_file = shared
            .root
            .parent()
            .unwrap()
            .join(".pixi-eden-nfs-operation.lock");

        let result = exclusively(&shared.root, |lock| {
            eden_test_support::replace_file(&lock_file);
            prune(&shared.root, &shared.fixture.state, 0, lock)
        });

        assert!(result.is_err());
        assert!(releases[0].binary().exists());
    }
}
