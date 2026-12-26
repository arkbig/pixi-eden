use crate::{HomeMode, InstallArgs};
use eden_core::atomic::{AtomicWrite, atomic_write_many};
use eden_core::safe_fs::{
    ensure_owned_directory, validate_absolute_path, validate_owned_directory,
};
use eden_core::state::{
    Artifact, HomeMode as StateHomeMode, ReleaseMetadata, STATE_VERSION, State, machine_id_is_safe,
};
use eden_core::{AppError, AppResult, ErrorKind, safe_fs::current_uid};
use flate2::read::GzDecoder;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use tar::EntryType;

const PIXI_VERSION: &str = "0.87.0";
const PIXI_URL: &str = "https://github.com/prefix-dev/pixi/releases/download/v0.87.0/pixi-x86_64-unknown-linux-musl.tar.gz";
const PIXI_SHA256: &str = "8b101f60fcd7a3792e5788f92477f9e5d77ab7aa57f30ab25e244fbf7bac6aa7";
const DIRENV_VERSION: &str = "2.38.2";
const DIRENV_URL: &str =
    "https://github.com/direnv/direnv/releases/download/v2.38.2/direnv.linux-amd64";
const DIRENV_SHA256: &str = "148820a187930d36ca6a204504e5cdb30d8396cd1a97e64c3b3f10d793c11247";
const DOWNLOAD_LIMIT: u64 = 50 * 1024 * 1024;

trait Downloader {
    fn fetch(&self, url: &str) -> AppResult<Vec<u8>>;
}

struct HttpDownloader;

impl Downloader for HttpDownloader {
    fn fetch(&self, url: &str) -> AppResult<Vec<u8>> {
        let mut response = ureq::get(url).call().map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not download {url}: {error}"),
            )
        })?;
        response
            .body_mut()
            .with_config()
            .limit(DOWNLOAD_LIMIT)
            .read_to_vec()
            .map_err(|error| {
                AppError::new(
                    ErrorKind::External,
                    format!("could not read download from {url}: {error}"),
                )
            })
    }
}

#[derive(Debug, Clone)]
struct DependencySpec {
    pixi_url: &'static str,
    pixi_sha256: String,
    direnv_url: &'static str,
    direnv_sha256: String,
}

impl Default for DependencySpec {
    fn default() -> Self {
        Self {
            pixi_url: PIXI_URL,
            pixi_sha256: PIXI_SHA256.to_owned(),
            direnv_url: DIRENV_URL,
            direnv_sha256: DIRENV_SHA256.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct RuntimeEnvironment {
    home: PathBuf,
    pixi_home: PathBuf,
    data_dir: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
    cache_dir: PathBuf,
}

#[derive(Debug, Clone)]
struct InstallRequest {
    account_home: PathBuf,
    data_home: PathBuf,
    config_home: PathBuf,
    state_home: PathBuf,
    machine_id: String,
    pixi_home: Option<PathBuf>,
}

#[derive(Debug)]
struct InstallPaths {
    account_home: PathBuf,
    data_dir: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
    pixi_home: PathBuf,
    cache_dir: PathBuf,
    binary_path: PathBuf,
    runtime_path: PathBuf,
    pixi_path: PathBuf,
    direnv_path: PathBuf,
    state_file: PathBuf,
}

pub fn install(args: &InstallArgs) -> AppResult<String> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(AppError::new(
            ErrorKind::System,
            "initial Rust installer supports only x86_64 Linux",
        ));
    }
    let home_mode = args.home_mode.unwrap_or(HomeMode::Local);
    if home_mode != HomeMode::Local {
        return Err(AppError::not_implemented("NFS mode installation"));
    }
    if args.local_home.is_some() {
        return Err(AppError::usage(
            "--local-home is available only with --home-mode nfs",
        ));
    }
    let account_home = environment_path("HOME", None)?;
    warn_old_bash_installation(
        &account_home,
        &[
            ("XDG_DATA_HOME", account_home.join(".local/share")),
            ("XDG_CONFIG_HOME", account_home.join(".config")),
            ("XDG_STATE_HOME", account_home.join(".local/state")),
        ],
    );
    let request = InstallRequest {
        account_home: account_home.clone(),
        data_home: environment_path("XDG_DATA_HOME", Some(&account_home.join(".local/share")))?,
        config_home: environment_path("XDG_CONFIG_HOME", Some(&account_home.join(".config")))?,
        state_home: environment_path("XDG_STATE_HOME", Some(&account_home.join(".local/state")))?,
        machine_id: resolve_machine_id(args.machine_id.as_deref())?,
        pixi_home: args.pixi_home.clone(),
    };
    let cli = fs::read(env::current_exe().map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not resolve current executable: {error}"),
        )
    })?)
    .map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not read current executable: {error}"),
        )
    })?;
    install_with(&request, &HttpDownloader, DependencySpec::default(), &cli)
}

fn install_with(
    request: &InstallRequest,
    downloader: &impl Downloader,
    spec: DependencySpec,
    cli: &[u8],
) -> AppResult<String> {
    let paths = resolve_paths(request)?;
    if paths.state_file.exists() {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "Rust PixiEden state already exists; reinstall is not implemented: {}",
                paths.state_file.display()
            ),
        ));
    }
    for path in [
        &paths.binary_path,
        &paths.runtime_path,
        &paths.pixi_path,
        &paths.direnv_path,
    ] {
        if path.exists() || fs::symlink_metadata(path).is_ok() {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "refusing to overwrite existing artifact: {}",
                    path.display()
                ),
            ));
        }
    }

    let pixi_archive = downloader.fetch(spec.pixi_url)?;
    verify_sha256("Pixi archive", &pixi_archive, &spec.pixi_sha256)?;
    let pixi = extract_pixi(&pixi_archive)?;
    let direnv = downloader.fetch(spec.direnv_url)?;
    verify_sha256("direnv binary", &direnv, &spec.direnv_sha256)?;

    ensure_owned_directory(&paths.data_dir).map_err(AppError::from)?;
    ensure_owned_directory(&paths.config_dir).map_err(AppError::from)?;
    ensure_owned_directory(&paths.state_dir).map_err(AppError::from)?;
    ensure_owned_directory(&paths.pixi_home).map_err(AppError::from)?;
    ensure_owned_directory(&paths.cache_dir).map_err(AppError::from)?;
    ensure_owned_directory(paths.binary_path.parent().unwrap()).map_err(AppError::from)?;
    ensure_owned_directory(paths.pixi_path.parent().unwrap()).map_err(AppError::from)?;

    let runtime = RuntimeEnvironment {
        home: paths.account_home.clone(),
        pixi_home: paths.pixi_home.clone(),
        data_dir: paths.data_dir.clone(),
        config_dir: paths.config_dir.clone(),
        state_dir: paths.state_dir.clone(),
        cache_dir: paths.cache_dir.clone(),
    };
    let runtime_bytes = serde_json::to_vec_pretty(&runtime).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode runtime environment: {error}"),
        )
    })?;
    let state = State {
        state_version: STATE_VERSION,
        machine_id: request.machine_id.clone(),
        home_mode: StateHomeMode::Local,
        account_home: paths.account_home.clone(),
        local_home: paths.account_home.clone(),
        data_dir: paths.data_dir.clone(),
        config_dir: paths.config_dir.clone(),
        state_dir: paths.state_dir.clone(),
        pixi_home: paths.pixi_home.clone(),
        binary: artifact(&paths.binary_path, cli),
        runtime_artifact: artifact(&paths.runtime_path, &runtime_bytes),
        pixi: artifact(&paths.pixi_path, &pixi),
        direnv: artifact(&paths.direnv_path, &direnv),
        generation: 1,
        release: Some(ReleaseMetadata {
            shared_release_version: None,
            local_payload_version: env!("CARGO_PKG_VERSION").to_owned(),
        }),
        managed_roots: vec![
            paths.data_dir.clone(),
            paths.config_dir.clone(),
            paths.state_dir.clone(),
            paths.pixi_home.clone(),
        ],
    };
    let state_bytes = serde_json::to_vec_pretty(&state).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode installation state: {error}"),
        )
    })?;
    let writes = [
        AtomicWrite::new(&paths.binary_path, cli, 0o755),
        AtomicWrite::new(&paths.runtime_path, &runtime_bytes, 0o600),
        AtomicWrite::new(&paths.pixi_path, &pixi, 0o755),
        AtomicWrite::new(&paths.direnv_path, &direnv, 0o755),
        AtomicWrite::new(&paths.state_file, &state_bytes, 0o600),
    ];
    atomic_write_many(&writes).map_err(AppError::from)?;
    eden_core::state::load(&paths.state_file, &paths.state_dir).map_err(AppError::from)?;
    Ok(format!(
        "Installed Pixi {PIXI_VERSION} and direnv {DIRENV_VERSION} at {}",
        paths.data_dir.display()
    ))
}

fn resolve_paths(request: &InstallRequest) -> AppResult<InstallPaths> {
    let account_home = validate_owned_directory(&request.account_home).map_err(AppError::from)?;
    for path in [
        &request.data_home,
        &request.config_home,
        &request.state_home,
    ] {
        validate_absolute_path(path).map_err(AppError::from)?;
    }
    let pixi_home = request
        .pixi_home
        .clone()
        .unwrap_or_else(|| request.data_home.join("pixi-eden/pixi"));
    validate_absolute_path(&pixi_home).map_err(AppError::from)?;
    let data_dir = request.data_home.join("pixi-eden");
    let config_dir = request.config_home.join("pixi-eden");
    let state_dir = request.state_home.join("pixi-eden");
    Ok(InstallPaths {
        binary_path: data_dir.join("bin/pixi-eden"),
        runtime_path: config_dir.join("runtime.json"),
        pixi_path: pixi_home.join("bin/pixi"),
        direnv_path: pixi_home.join("bin/direnv"),
        state_file: state_dir.join("state.json"),
        cache_dir: data_dir.join("cache"),
        account_home,
        data_dir,
        config_dir,
        state_dir,
        pixi_home,
    })
}

fn extract_pixi(archive: &[u8]) -> AppResult<Vec<u8>> {
    let decoder = GzDecoder::new(archive);
    let mut archive = tar::Archive::new(decoder);
    let entries = archive.entries().map_err(|error| {
        AppError::new(
            ErrorKind::External,
            format!("could not read Pixi archive: {error}"),
        )
    })?;
    let mut pixi = None;
    for entry in entries {
        let mut entry = entry.map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not read Pixi archive entry: {error}"),
            )
        })?;
        let path = entry.path().map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not read Pixi archive path: {error}"),
            )
        })?;
        if path.is_absolute()
            || path
                .components()
                .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
        {
            return Err(AppError::new(
                ErrorKind::External,
                format!("unsafe Pixi archive member: {}", path.display()),
            ));
        }
        if entry.header().entry_type() != EntryType::Regular {
            return Err(AppError::new(
                ErrorKind::External,
                format!(
                    "Pixi archive contains a non-regular member: {}",
                    path.display()
                ),
            ));
        }
        if path != Path::new("pixi") || pixi.is_some() {
            return Err(AppError::new(
                ErrorKind::External,
                format!(
                    "Pixi archive contains an unexpected member: {}",
                    path.display()
                ),
            ));
        }
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not read Pixi binary: {error}"),
            )
        })?;
        pixi = Some(contents);
    }
    pixi.ok_or_else(|| {
        AppError::new(
            ErrorKind::External,
            "Pixi archive does not contain the pixi binary",
        )
    })
}

fn artifact(path: &Path, contents: &[u8]) -> Artifact {
    Artifact {
        path: path.to_path_buf(),
        sha256: sha256_bytes(contents),
        owner_uid: current_uid(),
    }
}

fn verify_sha256(label: &str, contents: &[u8], expected: &str) -> AppResult {
    let actual = sha256_bytes(contents);
    if actual != expected {
        return Err(AppError::new(
            ErrorKind::External,
            format!("{label} checksum mismatch: expected {expected}, found {actual}"),
        ));
    }
    Ok(())
}

fn sha256_bytes(contents: &[u8]) -> String {
    format!("{:x}", Sha256::digest(contents))
}

fn environment_path(name: &str, default: Option<&Path>) -> AppResult<PathBuf> {
    let value = match env::var_os(name) {
        Some(value) => PathBuf::from(value),
        None => default
            .map(Path::to_path_buf)
            .ok_or_else(|| AppError::new(ErrorKind::User, format!("{name} is not set")))?,
    };
    validate_absolute_path(&value).map_err(AppError::from)?;
    Ok(value)
}

fn resolve_machine_id(requested: Option<&str>) -> AppResult<String> {
    let machine_id = if let Some(value) = requested {
        value.to_owned()
    } else if let Ok(value) = fs::read_to_string("/etc/machine-id") {
        value.trim().to_owned()
    } else {
        format!("fallback-{}", current_uid())
    };
    if !machine_id_is_safe(&machine_id) {
        return Err(AppError::usage(format!("unsafe machine ID: {machine_id}")));
    }
    Ok(machine_id)
}

fn warn_old_bash_installation(account_home: &Path, xdg_roots: &[(&str, PathBuf)]) {
    for (variable, fallback) in xdg_roots {
        let base = env::var_os(variable)
            .map(PathBuf::from)
            .unwrap_or_else(|| fallback.clone());
        let old = base.join("pixied");
        if old.exists() || fs::symlink_metadata(&old).is_ok() {
            eprintln!(
                "[pixi-eden] WARN old Bash installation detected at {}; it will not be changed",
                old.display()
            );
        }
    }
    let old_launcher = account_home.join(".local/bin/pixied");
    if old_launcher.exists() {
        eprintln!(
            "[pixi-eden] WARN old Bash launcher remains at {}; install pixi-eden under a separate name",
            old_launcher.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::collections::HashMap;
    use tar::{Builder, Header};

    struct FakeDownloader {
        responses: HashMap<&'static str, Vec<u8>>,
    }

    impl Downloader for FakeDownloader {
        fn fetch(&self, url: &str) -> AppResult<Vec<u8>> {
            self.responses.get(url).cloned().ok_or_else(|| {
                AppError::new(
                    ErrorKind::External,
                    format!("unexpected test download: {url}"),
                )
            })
        }
    }

    fn request(context: &TestContext) -> InstallRequest {
        InstallRequest {
            account_home: context.home().to_path_buf(),
            data_home: context.root().join("data"),
            config_home: context.root().join("config"),
            state_home: context.root().join("state"),
            machine_id: "test-machine".to_owned(),
            pixi_home: None,
        }
    }

    fn pixi_archive(contents: &[u8], name: &Path) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        {
            let mut archive = Builder::new(&mut encoder);
            let mut header = Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o755);
            header.set_entry_type(EntryType::Regular);
            if name
                .components()
                .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
            {
                header.set_path("pixi").unwrap();
                let unsafe_name = name.to_str().unwrap().as_bytes();
                header.as_mut_bytes()[..unsafe_name.len()].copy_from_slice(unsafe_name);
                header.as_mut_bytes()[unsafe_name.len()] = 0;
                header.set_cksum();
                archive.append(&header, contents).unwrap();
            } else {
                header.set_cksum();
                archive.append_data(&mut header, name, contents).unwrap();
            }
            archive.finish().unwrap();
        }
        encoder.finish().unwrap()
    }

    fn fake_spec(pixi: &[u8], direnv: &[u8]) -> DependencySpec {
        DependencySpec {
            pixi_url: "test://pixi",
            pixi_sha256: sha256_bytes(pixi),
            direnv_url: "test://direnv",
            direnv_sha256: sha256_bytes(direnv),
        }
    }

    #[test]
    fn installs_verified_dependencies_without_touching_host_pixi_home() {
        let context = TestContext::new();
        let host_pixi_home = context.root().join("host-pixi");
        std::fs::create_dir(&host_pixi_home).unwrap();
        std::fs::write(host_pixi_home.join("keep"), b"host").unwrap();
        let pixi_binary = b"fake-pixi";
        let direnv_binary = b"fake-direnv";
        let archive = pixi_archive(pixi_binary, Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", archive.clone()),
                ("test://direnv", direnv_binary.to_vec()),
            ]),
        };

        install_with(
            &request(&context),
            &downloader,
            fake_spec(&archive, direnv_binary),
            b"pixi-eden-cli",
        )
        .unwrap();

        let paths = resolve_paths(&request(&context)).unwrap();
        assert_eq!(fs::read(paths.pixi_path).unwrap(), pixi_binary);
        assert_eq!(fs::read(paths.direnv_path).unwrap(), direnv_binary);
        assert_eq!(fs::read(host_pixi_home.join("keep")).unwrap(), b"host");
        eden_core::state::load(&paths.state_file, &paths.state_dir).unwrap();
    }

    #[test]
    fn checksum_mismatch_has_no_managed_file_effect() {
        let context = TestContext::new();
        let archive = pixi_archive(b"fake-pixi", Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", archive),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };
        let mut spec = fake_spec(b"wrong-archive", b"fake-direnv");

        let error = install_with(
            &request(&context),
            &downloader,
            spec.clone(),
            b"pixi-eden-cli",
        )
        .unwrap_err();
        assert!(error.to_string().contains("checksum mismatch"));
        assert!(!request(&context).data_home.join("pixi-eden").exists());
        spec.pixi_sha256 = sha256_bytes(downloader.responses.get("test://pixi").unwrap());
        assert!(extract_pixi(downloader.responses.get("test://pixi").unwrap()).is_ok());
    }

    #[test]
    fn unsafe_archive_member_is_rejected_before_installation() {
        let context = TestContext::new();
        let archive = pixi_archive(b"fake-pixi", Path::new("../pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", archive.clone()),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };
        let error = install_with(
            &request(&context),
            &downloader,
            fake_spec(&archive, b"fake-direnv"),
            b"pixi-eden-cli",
        )
        .unwrap_err();

        assert!(error.to_string().contains("unsafe Pixi archive member"));
        assert!(!request(&context).data_home.join("pixi-eden").exists());
    }

    #[test]
    fn existing_managed_artifact_is_never_replaced() {
        let context = TestContext::new();
        let request = request(&context);
        let paths = resolve_paths(&request).unwrap();
        ensure_owned_directory(&paths.data_dir).unwrap();
        ensure_owned_directory(paths.binary_path.parent().unwrap()).unwrap();
        fs::write(&paths.binary_path, b"existing").unwrap();
        let archive = pixi_archive(b"fake-pixi", Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", archive.clone()),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };

        assert!(
            install_with(
                &request,
                &downloader,
                fake_spec(&archive, b"fake-direnv"),
                b"pixi-eden-cli",
            )
            .is_err()
        );
        assert_eq!(fs::read(paths.binary_path).unwrap(), b"existing");
    }
}
