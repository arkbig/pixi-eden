//! Behavior of the real program that unit tests cannot observe: signals, exec, and shells.

use eden_core::safe_fs::current_uid;
use eden_core::state::{Artifact, HomeMode, ReleaseMetadata, STATE_VERSION, State, sha256_file};
use eden_test_support::{TestContext, write_executable};
use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Installed {
    context: TestContext,
    state: State,
}

impl Installed {
    /// Install the program under test with shell scripts as its tools.
    fn new() -> Self {
        let context = TestContext::new();
        let data_dir = context.root().join("xdg-data/pixi-eden");
        let config_dir = context.root().join("xdg-config/pixi-eden");
        let state_dir = context.root().join("xdg-state/pixi-eden");
        let pixi_home = data_dir.join("pixi");
        let command_bin = context.home().join(".local/bin");
        let artifact = |path: PathBuf, contents: &[u8]| {
            write_executable(&path, contents);
            Artifact {
                sha256: sha256_file(&path).unwrap(),
                path,
                owner_uid: current_uid(),
            }
        };
        let program = fs::read(env!("CARGO_BIN_EXE_pixi-eden")).unwrap();
        // Trailing bytes make the launcher a different file that behaves the same.
        let launcher = [program.as_slice(), b"launcher"].concat();
        let state = State {
            state_version: STATE_VERSION,
            machine_id: "test-machine".to_owned(),
            home_mode: HomeMode::Local,
            account_home: context.home().to_path_buf(),
            local_home: context.home().to_path_buf(),
            binary: artifact(data_dir.join("bin/pixi-eden"), &program),
            launcher: artifact(command_bin.join("pixi-eden"), &launcher),
            runtime_artifact: artifact(config_dir.join("runtime.json"), b"{}"),
            pixi: artifact(
                pixi_home.join("bin/pixi"),
                b"#!/bin/sh\ncat \"$PIXI_HOME/envs/global.json\"\n",
            ),
            direnv: artifact(pixi_home.join("bin/direnv"), b"#!/bin/sh\necho true\n"),
            generation: 1,
            release: ReleaseMetadata {
                shared_release_version: None,
                local_payload_version: env!("CARGO_PKG_VERSION").to_owned(),
            },
            managed_roots: vec![
                data_dir.clone(),
                config_dir.clone(),
                state_dir.clone(),
                command_bin,
            ],
            data_dir,
            config_dir,
            state_dir,
            pixi_home,
        };
        fs::create_dir_all(state.state_dir.join("leases")).unwrap();
        fs::write(
            state.state_dir.join("state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        Self { context, state }
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = self.context.isolated_command(&self.state.launcher.path);
        command.args(arguments);
        command
    }

    fn leases(&self) -> usize {
        fs::read_dir(self.state.state_dir.join("leases"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("lease-"))
            .count()
    }

    /// Start a script through `run`, signal it once it is ready, and wait for the result.
    fn signal(&self, mut command: Command, signal: &str) -> Output {
        let ready = self.context.root().join("ready");
        let child = command
            .env("READY", &ready)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_until(|| ready.exists());
        assert_eq!(self.leases(), 1);
        send(signal, child.id());
        child.wait_with_output().unwrap()
    }
}

fn wait_until(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn send(signal: &str, pid: u32) {
    let status = Command::new("kill")
        .args([format!("-{signal}"), pid.to_string()])
        .status();
    assert!(status.unwrap().success());
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn concurrent_runs_all_succeed_and_leave_no_lease() {
    let installed = Installed::new();
    let children: Vec<_> = (0..16)
        .map(|_| {
            installed
                .command(&["run", "true"])
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", text(&output.stderr));
    }
    assert_eq!(installed.leases(), 0);
}

#[test]
fn termination_reaches_the_command_and_its_status_is_returned() {
    for (signal, trap) in [("TERM", "TERM"), ("HUP", "HUP")] {
        let installed = Installed::new();
        let script = format!(
            "trap 'echo cleaned; exit 7' {trap}; : >\"$READY\"; while :; do sleep 0.01; done"
        );
        let output = installed.signal(installed.command(&["run", "sh", "-c", &script]), signal);
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(text(&output.stdout), "cleaned\n");
        assert_eq!(installed.leases(), 0);
    }
}

#[test]
fn an_interrupt_is_left_to_the_command() {
    let installed = Installed::new();
    let script = ": >\"$READY\"; sleep 0.3; exit 5";
    let output = installed.signal(installed.command(&["run", "sh", "-c", script]), "INT");
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(installed.leases(), 0);
}

#[test]
fn an_ignored_hangup_stays_ignored() {
    let installed = Installed::new();
    let mut command = installed.context.isolated_command("sh");
    command
        .args(["-c", "trap '' HUP; exec \"$@\"", "sh"])
        .arg(&installed.state.launcher.path)
        .args([
            "run",
            "sh",
            "-c",
            ": >\"$READY\"; sleep 0.3; kill -HUP $$; exit 5",
        ]);
    let output = installed.signal(command, "HUP");
    assert_eq!(output.status.code(), Some(5));
}

#[test]
fn the_command_sees_no_internal_variable() {
    let installed = Installed::new();
    let output = installed.command(&["run", "env"]).output().unwrap();
    let mut names: Vec<_> = text(&output.stdout)
        .lines()
        .filter_map(|line| line.split('=').next().map(str::to_owned))
        .filter(|name| name.starts_with("PIXI_EDEN_"))
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "PIXI_EDEN_ACTIVE_RUNTIME",
            "PIXI_EDEN_MACHINE_ID",
            "PIXI_EDEN_STATE_FILE"
        ]
    );
}

#[test]
fn a_hooked_shell_blocks_removal_until_it_exits() {
    let installed = Installed::new();
    let script = r#"
eval "$("$1" hook bash)"
first=$PIXI_EDEN_HOOK_LEASE_ID
eval "$(pixi-eden hook bash)"
[ "$first" = "$PIXI_EDEN_HOOK_LEASE_ID" ] || exit 90
pixi-eden uninstall --yes && exit 91
env -u PIXI_EDEN_ACTIVE_RUNTIME pixi-eden uninstall --yes && exit 92
exit 0
"#;
    let output = installed
        .context
        .isolated_command("bash")
        .args(["-c", script, "bash"])
        .arg(&installed.state.launcher.path)
        .output()
        .unwrap();
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("from an active PixiEden runtime"));
    assert!(stderr.contains("still in use"));

    let output = installed.command(&["uninstall", "--yes"]).output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(!installed.state.data_dir.exists());
    assert!(!installed.state.launcher.path.exists());
    assert!(!installed.state.state_dir.exists());
}

#[test]
fn a_docker_plugin_answers_versions_and_delegates_everything_else() {
    let installed = Installed::new();
    write_executable(
        &installed.state.pixi_home.join("bin/docker-compose"),
        br#"#!/bin/sh
if [ "$1" = docker-cli-plugin-metadata ]; then
    echo '{"SchemaVersion":"0.1.0","Version":"dev"}'
elif [ "$2" = up ]; then
    kill -TERM $$
else
    printf '<%s>' "$@"
fi
"#,
    );
    let environments = installed.state.pixi_home.join("envs");
    fs::create_dir(&environments).unwrap();
    fs::write(
        environments.join("global.json"),
        r#"[{"name":"docker-compose","exposed":[{"exposed_name":"docker-compose"}],"dependencies":[{"name":"docker-compose","version":"2.30.0"}]}]"#,
    )
    .unwrap();
    let output = installed
        .command(&["expose", "--docker", "docker-compose"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let plugins = installed.context.home().join(".docker/cli-plugins");
    let plugin = |program: &str, arguments: &[&str]| {
        let mut command = installed.context.isolated_command(program);
        command.env("PATH", format!("{}:/usr/bin:/bin", plugins.display()));
        command.args(arguments).output().unwrap()
    };
    let absolute = plugins.join("docker-compose");
    let absolute = absolute.to_str().unwrap();
    for (program, arguments, expected) in [
        (
            absolute,
            &["--context", "remote", "compose", "version", "--short"][..],
            "2.30.0\n",
        ),
        ("docker-compose", &["version", "--short"], "2.30.0\n"),
        (
            absolute,
            &["compose", "run", "two words"],
            "<compose><run><two words>",
        ),
    ] {
        let output = plugin(program, arguments);
        assert_eq!(text(&output.stdout), expected, "{}", text(&output.stderr));
    }
    let metadata = plugin(absolute, &["docker-cli-plugin-metadata"]);
    assert!(text(&metadata.stdout).contains("\"Version\":\"v2.30.0\""));
    // The plugin replaced pixi-eden, so its own end is what Docker observes.
    assert_eq!(
        plugin(absolute, &["compose", "up"]).status.signal(),
        Some(15)
    );

    let unrelated = installed.context.root().join("docker-other");
    symlink(&installed.state.binary.path, &unrelated).unwrap();
    let output = plugin(unrelated.to_str().unwrap(), &["version"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("not exposed by PixiEden"));
}
