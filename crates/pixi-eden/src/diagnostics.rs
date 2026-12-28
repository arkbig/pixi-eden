use eden_core::AppResult;
use eden_core::lease::LeaseRegistry;
use eden_core::state::{State, load};
use std::env;
use std::path::Path;
use std::process::Command;

const PROGRAM: &str = "pixi-eden";

pub fn version() -> AppResult<String> {
    let (state_file, state_dir, exists) = crate::runtime::state_location_from_environment()?;
    if !exists {
        return Ok(format!(
            "{PROGRAM} {}\nlocal payload: not installed",
            env!("CARGO_PKG_VERSION")
        ));
    }
    version_from_state_file(&state_file, &state_dir)
}

fn version_from_state_file(state_file: &Path, state_dir: &Path) -> AppResult<String> {
    let cli = format!("{PROGRAM} {}", env!("CARGO_PKG_VERSION"));
    if !state_file.exists() {
        return Ok(format!("{cli}\nlocal payload: not installed"));
    }
    match load(state_file, state_dir) {
        Ok(state) => {
            let payload = state
                .release
                .as_ref()
                .map(|release| release.local_payload_version.as_str())
                .unwrap_or("legacy");
            if state.home_mode == eden_core::state::HomeMode::Nfs {
                let shared_root = state.account_home.join(".local/state/pixi-eden-nfs");
                let shared = match crate::nfs::read_current(&shared_root) {
                    Ok(shared) => shared.current_version,
                    Err(error) => format!("unavailable ({error})"),
                };
                Ok(format!(
                    "{cli}\nshared release: {shared}\nlocal payload: {payload}"
                ))
            } else {
                Ok(format!("{cli}\nlocal payload: {payload}"))
            }
        }
        Err(error) => Ok(format!("{cli}\nlocal payload: invalid ({error})")),
    }
}

pub fn status() -> AppResult<String> {
    let (state_file, state_dir, exists) = crate::runtime::state_location_from_environment()?;
    if !exists {
        return Ok(format!(
            "cli: {}\nplatform: {}-{}\nstate: not installed\nstate file: {}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            state_file.display()
        ));
    }
    status_from_state_file(&state_file, &state_dir)
}

fn status_from_state_file(state_file: &Path, state_dir: &Path) -> AppResult<String> {
    let mut lines = vec![
        format!("cli: {}", env!("CARGO_PKG_VERSION")),
        format!(
            "platform: {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    ];
    if !state_file.exists() {
        lines.push("state: not installed".to_owned());
        lines.push(format!("state file: {}", state_file.display()));
        return Ok(lines.join("\n"));
    }
    match load(state_file, state_dir) {
        Ok(state) => {
            lines.push("state: healthy".to_owned());
            append_healthy_status(&mut lines, &state);
        }
        Err(error) => {
            lines.push(format!("state: invalid ({error})"));
            lines.push(format!("state file: {}", state_file.display()));
        }
    }
    Ok(lines.join("\n"))
}

fn append_healthy_status(lines: &mut Vec<String>, state: &State) {
    lines.push(format!(
        "state file: {}",
        state.state_dir.join("state.json").display()
    ));
    lines.push(format!("machine ID: {}", state.machine_id));
    lines.push(format!("home mode: {:?}", state.home_mode));
    lines.push(format!("generation: {}", state.generation));
    lines.push(format!(
        "binary: {} ({})",
        state.binary.path.display(),
        &state.binary.sha256[..12]
    ));
    lines.push(format!(
        "launcher: {} ({})",
        state.launcher.path.display(),
        &state.launcher.sha256[..12]
    ));
    lines.push(format!(
        "runtime artifact: {} ({})",
        state.runtime_artifact.path.display(),
        &state.runtime_artifact.sha256[..12]
    ));
    lines.push(format!(
        "Pixi: {} ({})",
        state.pixi.path.display(),
        &state.pixi.sha256[..12]
    ));
    lines.push(format!(
        "direnv: {} ({})",
        state.direnv.path.display(),
        &state.direnv.sha256[..12]
    ));
    lines.push(format!(
        "Pixi version: {}",
        external_version(&state.pixi.path, &["--version"])
    ));
    lines.push(format!(
        "direnv version: {}",
        external_version(&state.direnv.path, &["version"])
    ));
    if let Some(release) = &state.release {
        lines.push(format!("local payload: {}", release.local_payload_version));
        if state.home_mode == eden_core::state::HomeMode::Nfs {
            let shared_root = state.account_home.join(".local/state/pixi-eden-nfs");
            match crate::nfs::read_current(&shared_root) {
                Ok(shared) => {
                    lines.push(format!("shared release: {}", shared.current_version));
                    lines.push(format!(
                        "release drift: {}",
                        if release.shared_release_version.as_deref()
                            == Some(shared.current_version.as_str())
                        {
                            "none"
                        } else {
                            "local payload differs; run `pixi-eden install`"
                        }
                    ));
                }
                Err(error) => lines.push(format!("shared release: unavailable ({error})")),
            }
        }
        if state.home_mode == eden_core::state::HomeMode::Nfs {
            append_eden_home_status(lines, state);
        }
    }
    append_lease_status(lines, state);
}

fn append_eden_home_status(lines: &mut Vec<String>, state: &State) {
    let Some(parent) = state.launcher.path.parent() else {
        lines.push("eden-home: unavailable (launcher has no parent)".to_owned());
        return;
    };
    let eden_home = parent.join("eden-home");
    if !eden_home.exists() {
        lines.push(format!("eden-home: missing at {}", eden_home.display()));
        return;
    }
    match Command::new(&eden_home).arg("version").output() {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout);
            if !version.trim().starts_with("eden-home 0.") {
                lines.push(format!("eden-home: incompatible ({})", version.trim()));
                return;
            }
            lines.push(format!("eden-home: {}", version.trim()));
            let status = Command::new(&eden_home)
                .args(["status", "--local-home"])
                .arg(&state.local_home)
                .output();
            match status {
                Ok(output) if output.status.success() => {
                    let output = String::from_utf8_lossy(&output.stdout);
                    lines.push(format!(
                        "eden-home state: {}",
                        if output.contains("state: initialized") {
                            "initialized"
                        } else {
                            "uninitialized"
                        }
                    ));
                }
                Ok(output) => lines.push(format!(
                    "eden-home state: unavailable (exit {})",
                    output.status.code().unwrap_or(1)
                )),
                Err(error) => lines.push(format!("eden-home state: unavailable ({error})")),
            }
        }
        Ok(output) => lines.push(format!(
            "eden-home: incompatible (exit {})",
            output.status.code().unwrap_or(1)
        )),
        Err(error) => lines.push(format!("eden-home: unavailable ({error})")),
    }
}

fn append_lease_status(lines: &mut Vec<String>, state: &State) {
    let lease_dir = state.state_dir.join("leases");
    if !lease_dir.exists() {
        lines.push("leases: 0".to_owned());
        return;
    }
    match LeaseRegistry::new(lease_dir, state.machine_id.clone(), state.generation)
        .and_then(|registry| registry.list())
    {
        Ok(leases) => {
            lines.push(format!("leases: {}", leases.len()));
            for lease in leases {
                lines.push(format!(
                    "  {} {} generation={} ({:?})",
                    lease.kind.as_str(),
                    lease.lease_id,
                    lease.generation,
                    lease.status
                ));
            }
        }
        Err(error) => lines.push(format!("leases: unavailable ({error})")),
    }
}

fn external_version(program: &Path, arguments: &[&str]) -> String {
    match Command::new(program).args(arguments).output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        Ok(output) => format!("unavailable (exit {})", output.status.code().unwrap_or(1)),
        Err(error) => format!("unavailable ({error})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_core::safe_fs::current_uid;
    use eden_core::state::{Artifact, HomeMode, ReleaseMetadata, STATE_VERSION, sha256_file};
    use eden_test_support::TestContext;
    use std::os::unix::fs::PermissionsExt;

    fn state(context: &TestContext) -> State {
        let data = context.root().join("data/pixi-eden");
        let config = context.root().join("config/pixi-eden");
        let state_dir = context.root().join("state/pixi-eden");
        let pixi_home = data.join("pixi");
        for directory in [
            data.join("bin"),
            config.clone(),
            state_dir.clone(),
            pixi_home.join("bin"),
            context.home().join(".local/bin"),
        ] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let paths = [
            data.join("bin/pixi-eden"),
            context.home().join(".local/bin/pixi-eden"),
            config.join("runtime.json"),
            pixi_home.join("bin/pixi"),
            pixi_home.join("bin/direnv"),
        ];
        for path in &paths {
            if path.ends_with("pixi") {
                std::fs::write(path, "#!/bin/sh\nprintf 'pixi 0.87.0\\\\n'\n").unwrap();
            } else if path.ends_with("direnv") {
                std::fs::write(path, "#!/bin/sh\nprintf '2.38.2\\\\n'\n").unwrap();
            } else {
                std::fs::write(path, b"artifact").unwrap();
            }
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(path, permissions).unwrap();
        }
        let artifact = |path: &Path| Artifact {
            path: path.to_path_buf(),
            sha256: sha256_file(path).unwrap(),
            owner_uid: current_uid(),
        };
        let state = State {
            state_version: STATE_VERSION,
            machine_id: "test-machine".to_owned(),
            home_mode: HomeMode::Local,
            account_home: context.home().to_path_buf(),
            local_home: context.home().to_path_buf(),
            data_dir: data.clone(),
            config_dir: config.clone(),
            state_dir: state_dir.clone(),
            pixi_home: pixi_home.clone(),
            binary: artifact(&paths[0]),
            launcher: artifact(&paths[1]),
            runtime_artifact: artifact(&paths[2]),
            pixi: artifact(&paths[3]),
            direnv: artifact(&paths[4]),
            generation: 1,
            release: Some(ReleaseMetadata {
                shared_release_version: None,
                local_payload_version: "0.10.0".to_owned(),
            }),
            managed_roots: vec![
                data,
                config,
                state_dir.clone(),
                pixi_home,
                context.home().join(".local/bin"),
            ],
        };
        eden_core::state::write(&state_dir.join("state.json"), &state_dir, &state).unwrap();
        state
    }

    #[test]
    fn reports_healthy_state_versions_hashes_and_generation() {
        let context = TestContext::new();
        let state = state(&context);

        let state_file = state.state_dir.join("state.json");
        let report = status_from_state_file(&state_file, &state.state_dir).unwrap();
        let version = version_from_state_file(&state_file, &state.state_dir).unwrap();

        assert!(report.contains("state: healthy"));
        assert!(report.contains("Pixi version: pixi 0.87.0"));
        assert!(report.contains("direnv version: 2.38.2"));
        assert!(report.contains("generation: 1"));
        assert!(report.contains(&state.pixi.sha256[..12]));
        assert!(version.contains("local payload: 0.10.0"));
    }

    #[test]
    fn reports_invalid_state_without_failing() {
        let context = TestContext::new();
        let state_dir = context.root().join("invalid-state");
        std::fs::create_dir(&state_dir).unwrap();
        std::fs::write(state_dir.join("state.json"), b"{invalid").unwrap();

        let state_file = state_dir.join("state.json");
        let report = status_from_state_file(&state_file, &state_dir).unwrap();
        let version = version_from_state_file(&state_file, &state_dir).unwrap();

        assert!(report.contains("state: invalid"));
        assert!(version.contains("local payload: invalid"));
    }

    #[test]
    fn nfs_status_reports_missing_eden_home() {
        let context = TestContext::new();
        let mut state = state(&context);
        state.home_mode = HomeMode::Nfs;
        let mut lines = Vec::new();

        append_eden_home_status(&mut lines, &state);

        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("eden-home: missing"))
        );
    }
}
