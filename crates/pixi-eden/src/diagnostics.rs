use crate::paths::{Installation, discover};
use crate::runtime::{eden_home_path, require_nfs_home};
use crate::{PROGRAM, nfs};
use eden_core::AppResult;
use eden_core::lease::LeaseRegistry;
use eden_core::safe_fs::path_is_occupied;
use eden_core::state::{Artifact, HomeMode, State};
use std::path::Path;
use std::process::Command;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn version() -> AppResult<String> {
    Ok(version_of(&discover()?))
}

fn version_of(installation: &Installation) -> String {
    let mut lines = vec![format!("{PROGRAM} {VERSION}")];
    if !path_is_occupied(&installation.state_file()) {
        lines.push("local payload: not installed".to_owned());
        return lines.join("\n");
    }
    match installation.load() {
        Ok(state) => {
            if state.home_mode == HomeMode::Nfs {
                lines.push(format!("shared release: {}", shared_version(&state)));
            }
            lines.push(format!(
                "local payload: {}",
                state.release.local_payload_version
            ));
        }
        Err(error) => lines.push(format!("local payload: invalid ({error})")),
    }
    lines.join("\n")
}

pub fn status() -> AppResult<String> {
    Ok(status_of(&discover()?))
}

fn status_of(installation: &Installation) -> String {
    let mut lines = vec![
        format!("cli: {VERSION}"),
        format!(
            "platform: {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
        format!("state file: {}", installation.state_file().display()),
    ];
    let interruption = installation.interruption();
    if let Ok(Some(interruption)) = interruption {
        lines.push(format!("state: {interruption}"));
    } else if let Err(error) = interruption {
        lines.push(format!("state: unknown ({error})"));
    } else if !path_is_occupied(&installation.state_file()) {
        lines.push("state: not installed".to_owned());
    } else {
        match installation.load() {
            Ok(state) => {
                lines.push("state: healthy".to_owned());
                append_healthy_status(&mut lines, &state);
            }
            Err(error) => lines.push(format!("state: invalid ({error})")),
        }
    }
    lines.join("\n")
}

fn append_healthy_status(lines: &mut Vec<String>, state: &State) {
    let home_mode = match state.home_mode {
        HomeMode::Local => "local",
        HomeMode::Nfs => "nfs",
    };
    lines.push(format!("machine ID: {}", state.machine_id));
    lines.push(format!("home mode: {home_mode}"));
    lines.push(format!("local home: {}", state.local_home.display()));
    lines.push(format!("generation: {}", state.generation));
    for (label, artifact) in [
        ("binary", &state.binary),
        ("runtime artifact", &state.runtime_artifact),
        ("Pixi", &state.pixi),
        ("direnv", &state.direnv),
    ] {
        lines.push(describe(label, artifact));
    }
    lines.push(match state.launcher.verify() {
        Ok(()) => describe("launcher", &state.launcher),
        Err(_) => format!(
            "launcher: {} (differs from the installed one; `{}` brings both up to date)",
            state.launcher.path.display(),
            nfs::update_command(state)
        ),
    });
    lines.push(format!(
        "Pixi version: {}",
        external_version(&state.pixi.path, "--version")
    ));
    lines.push(format!(
        "direnv version: {}",
        external_version(&state.direnv.path, "version")
    ));
    lines.push(format!(
        "local payload: {}",
        state.release.local_payload_version
    ));
    if state.home_mode == HomeMode::Nfs {
        lines.push(format!("shared release: {}", shared_version(state)));
        if nfs::drift(state).is_some() {
            lines.push(format!(
                "release drift: run `{}`",
                nfs::update_command(state)
            ));
        }
        lines.push(format!("eden-home: {}", eden_home_status(state)));
    }
    append_lease_status(lines, state);
}

fn describe(label: &str, artifact: &Artifact) -> String {
    format!(
        "{label}: {} ({})",
        artifact.path.display(),
        &artifact.sha256[..12]
    )
}

fn shared_version(state: &State) -> String {
    match nfs::read_current(&nfs::shared_root(&state.account_home)) {
        Ok(shared) => shared.current_version,
        Err(error) => format!("unavailable ({error})"),
    }
}

fn eden_home_status(state: &State) -> String {
    match require_nfs_home(state) {
        Ok(eden_home) => external_version(&eden_home, "version"),
        Err(error) => format!("{}: {error}", eden_home_path(state).display()),
    }
}

fn append_lease_status(lines: &mut Vec<String>, state: &State) {
    let lease_dir = Installation::new(&state.state_dir).lease_dir();
    if !path_is_occupied(&lease_dir) {
        lines.push("leases: 0".to_owned());
        return;
    }
    match LeaseRegistry::new(lease_dir, &state.machine_id, state.generation)
        .and_then(|registry| registry.list())
    {
        Ok(leases) => {
            lines.push(format!("leases: {}", leases.len()));
            lines.extend(leases.iter().map(|lease| format!("  {lease}")));
        }
        Err(error) => lines.push(format!("leases: unavailable ({error})")),
    }
}

fn external_version(program: &Path, argument: &str) -> String {
    match Command::new(program).arg(argument).output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        Ok(output) => format!("unavailable ({})", output.status),
        Err(error) => format!("unavailable ({error})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Fixture;
    use eden_test_support::write_executable;
    use std::fs;

    #[test]
    fn a_healthy_installation_reports_versions_and_leases() {
        let fixture = Fixture::new();
        let installation = fixture.installation();
        fs::create_dir(installation.lease_dir()).unwrap();
        let registry = LeaseRegistry::new(installation.lease_dir(), "test-machine", 1).unwrap();
        let lease = registry.acquire(eden_core::lease::LeaseKind::Run).unwrap();

        let status = status_of(&installation);

        for expected in [
            "state: healthy",
            "home mode: local",
            "Pixi version: pixi 0.87.0",
            "direnv version: 2.38.2",
            "generation: 1",
            &fixture.state.pixi.sha256[..12],
            "leases: 1",
            &lease.record().lease_id,
        ] {
            assert!(status.contains(expected), "missing {expected} in {status}");
        }
        assert!(version_of(&installation).ends_with(&format!("local payload: {VERSION}")));
        fs::write(&fixture.state.launcher.path, b"updated").unwrap();
        assert!(status_of(&installation).contains("launcher: "));
        assert!(status_of(&installation).contains("--reinstall-mode merge"));
    }

    #[test]
    fn missing_damaged_and_interrupted_installations_are_reported() {
        let fixture = Fixture::new();
        let installation = fixture.installation();
        fs::write(&fixture.state.pixi.path, b"changed").unwrap();
        assert!(status_of(&installation).contains("--reinstall-mode initialize"));
        assert!(version_of(&installation).contains("local payload: invalid"));

        fs::write(installation.uninstall_file(), b"{}").unwrap();
        assert!(status_of(&installation).contains("uninstall was interrupted"));

        let missing = Installation::new(fixture.context.root().join("missing"));
        assert!(status_of(&missing).contains("state: not installed"));
        assert!(version_of(&missing).contains("local payload: not installed"));
    }

    #[test]
    fn nfs_status_reports_drift_and_eden_home() {
        let fixture = Fixture::nfs();
        let installation = fixture.installation();
        let shared_root = nfs::shared_root(fixture.context.home());
        nfs::publish(&shared_root, "99.0.0", b"newer").unwrap();
        let status = status_of(&installation);
        assert!(status.contains("shared release: 99.0.0"));
        assert!(status.contains("run `pixi-eden install --home-mode nfs"));
        assert!(status.contains("eden-home is required"));

        write_executable(
            &eden_home_path(&fixture.state),
            "#!/bin/sh\necho eden-home 0\n",
        );
        assert!(status_of(&installation).contains("not initialized"));
    }
}
