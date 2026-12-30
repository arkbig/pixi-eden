//! Behavior of the real program that unit tests cannot observe: signals, exec, and shells.

use eden_core::safe_fs::current_uid;
use eden_core::state::{Artifact, HomeMode, ReleaseMetadata, STATE_VERSION, State, sha256_file};
use eden_test_support::{TestContext, write_executable};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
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
        let local_home = context.home().to_path_buf();
        let data_dir = context.root().join("xdg-data/pixi-eden");
        let config_dir = context.root().join("xdg-config/pixi-eden");
        let state_dir = context.root().join("xdg-state/pixi-eden");
        Self::install(
            context,
            HomeMode::Local,
            local_home,
            data_dir,
            config_dir,
            state_dir,
        )
    }

    /// Install as one machine of an account home that is in NFS mode.
    fn nfs() -> Self {
        let context = TestContext::new();
        let local_home = context.root().join("local");
        let data_dir = local_home.join(".local/share/pixi-eden");
        let config_dir = local_home.join(".config/pixi-eden");
        let state_dir = context
            .home()
            .join(".local/state/pixi-eden-nfs/machines/test-machine");
        Self::install(
            context,
            HomeMode::Nfs,
            local_home,
            data_dir,
            config_dir,
            state_dir,
        )
    }

    fn install(
        context: TestContext,
        home_mode: HomeMode,
        local_home: PathBuf,
        data_dir: PathBuf,
        config_dir: PathBuf,
        state_dir: PathBuf,
    ) -> Self {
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
            home_mode,
            account_home: context.home().to_path_buf(),
            local_home,
            binary: artifact(data_dir.join("bin/pixi-eden"), &program),
            launcher: artifact(command_bin.join("pixi-eden"), &launcher),
            runtime_artifact: artifact(config_dir.join("runtime.json"), b"{}"),
            pixi: artifact(
                pixi_home.join("bin/pixi"),
                b"#!/bin/sh\ncat \"$PIXI_HOME/envs/global.json\"\n",
            ),
            direnv: artifact(data_dir.join("bin/direnv"), b"#!/bin/sh\necho true\n"),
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

    /// Stand in for eden-home, which NFS mode runs before every runtime.
    fn fake_eden_home(&self, body: &str) {
        let init_state = self
            .state
            .local_home
            .join(".local/state/eden-home/init.json");
        fs::create_dir_all(init_state.parent().unwrap()).unwrap();
        fs::write(init_state, "{}").unwrap();
        // The fifth argument names the result file.
        write_executable(
            &self.state.launcher.path.with_file_name("eden-home"),
            format!(
                "#!/bin/sh\n{body}\nprintf '{{\"result_version\":1,\"outcome\":\"applied\",\"exit_code\":0}}' >\"$5\"\n"
            ),
        );
    }

    fn write_state(&self) {
        fs::write(
            self.state.state_dir.join("state.json"),
            serde_json::to_vec(&self.state).unwrap(),
        )
        .unwrap();
    }

    /// Every path below the test root with the contents of each file.
    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut entries = BTreeMap::new();
        let mut pending = vec![self.context.root().to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                let contents = if path.is_dir() {
                    pending.push(path.clone());
                    Vec::new()
                } else {
                    fs::read(&path).unwrap()
                };
                entries.insert(path, contents);
            }
        }
        entries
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
fn a_failed_command_does_not_reveal_its_arguments() {
    let installed = Installed::new();
    let output = installed
        .command(&["run", "sh", "-c", "exit 7", "Bearer secret"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7));
    let message = text(&output.stderr);
    assert!(message.contains("sh exited with status 7"), "{message}");
    assert!(!message.contains("secret"), "{message}");
}

#[test]
fn files_of_an_unfinished_install_are_not_used() {
    let installed = Installed::new();
    let journal = installed.state.state_dir.join("install-transaction.json");
    let write = |phase: &str| {
        let contents = serde_json::json!({
            "version": 1, "phase": phase, "managed_roots": [], "entries": [],
        });
        fs::write(&journal, contents.to_string()).unwrap();
    };
    write("commit");
    let output = installed.command(&["run", "true"]).output().unwrap();
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("install has not completed"));
    assert_eq!(installed.leases(), 0);

    write("cleanup");
    let output = installed.command(&["run", "true"]).output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
}

/// Two hosts that share a home in local mode read the same machine ID from the state.
#[test]
fn another_host_cannot_remove_a_local_runtime_in_use() {
    let installed = Installed::new();
    let ready = installed.context.root().join("ready");
    // The nested command checks the identity that the runtime hands down.
    let mut child = installed
        .command(&[
            "run",
            "pixi-eden",
            "run",
            "sh",
            "-c",
            "touch \"$READY\"; read -r line",
        ])
        .env("READY", &ready)
        .env("PIXI_EDEN_MACHINE_ID", "host-a")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until(|| ready.exists());
    let leases: Vec<_> = fs::read_dir(installed.state.state_dir.join("leases"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    assert_eq!(leases.len(), 2);
    for lease in &leases {
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(lease).unwrap()).unwrap();
        assert_eq!(record["process"]["host"], "host-a");
        record["process"]["boot_id"] = "boot-of-host-a".into();
        fs::write(lease, record.to_string()).unwrap();
    }

    let output = installed
        .command(&["uninstall", "--yes"])
        .env("PIXI_EDEN_MACHINE_ID", "host-b")
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(leases.iter().all(|lease| lease.exists()));
    assert!(installed.state.binary.path.exists());
    drop(child.stdin.take());
    child.wait().unwrap();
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

#[test]
fn a_changed_payload_is_not_executed_by_the_launcher() {
    let mut installed = Installed::new();
    let marker = installed.context.root().join("executed");
    let payload = format!("#!/bin/sh\n: >'{}'\n", marker.display());
    write_executable(&installed.state.binary.path, &payload);
    installed.state.binary.sha256 = sha256_file(&installed.state.binary.path).unwrap();
    installed.write_state();
    let run = || installed.command(&["run", "true"]).output().unwrap();

    // The verified payload is what the launcher executes.
    assert!(run().status.success());
    assert!(marker.exists());
    fs::remove_file(&marker).unwrap();

    write_executable(
        &installed.state.binary.path,
        format!("{payload}# changed\n"),
    );
    let output = run();

    assert!(!marker.exists());
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("hash mismatch"));
}

#[test]
fn uninstall_accepts_the_running_launcher_that_an_update_replaced() {
    let installed = Installed::new();
    let launcher = &installed.state.launcher.path;
    let updated = [fs::read(launcher).unwrap().as_slice(), b"updated"].concat();
    fs::remove_file(launcher).unwrap();
    write_executable(launcher, updated);

    let output = installed.command(&["uninstall", "--yes"]).output().unwrap();

    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(!launcher.exists());
    assert!(!installed.state.state_dir.exists());
}

#[test]
fn uninstall_without_yes_and_without_a_terminal_changes_nothing() {
    let installed = Installed::new();
    let before = installed.snapshot();

    let output = installed
        .command(&["uninstall"])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let message = text(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{message}");
    assert!(message.contains("--yes is required"), "{message}");
    assert_eq!(installed.snapshot(), before);
}

#[test]
fn prune_without_yes_and_without_a_terminal_changes_nothing() {
    let installed = Installed::nfs();
    let shared_root = installed.context.home().join(".local/state/pixi-eden-nfs");
    let publish = |version: &str| {
        let binary = installed.context.root().join("release-binary");
        fs::write(&binary, version).unwrap();
        let sha256 = sha256_file(&binary).unwrap();
        let release = shared_root
            .join("releases")
            .join(format!("{version}-{sha256}"));
        fs::create_dir_all(&release).unwrap();
        fs::rename(&binary, release.join("pixi-eden")).unwrap();
        let manifest = serde_json::json!({
            "format": "pixi-eden-release-v1",
            "version": version,
            "target_os": std::env::consts::OS,
            "target_arch": std::env::consts::ARCH,
            "binary_sha256": sha256,
        });
        fs::write(release.join("manifest.json"), manifest.to_string()).unwrap();
        release
    };
    let old = publish("0.1.0");
    let current = publish("0.2.0");
    let selected = serde_json::json!({
        "current_version": "0.2.0",
        "current_manifest_sha256": sha256_file(&current.join("manifest.json")).unwrap(),
        "release_dir": current,
    });
    fs::write(shared_root.join("current.json"), selected.to_string()).unwrap();
    let prune = |arguments: &[&str]| {
        installed
            .command(arguments)
            .env("PIXI_EDEN_MACHINE_ID", "test-machine")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let before = installed.snapshot();

    let output = prune(&["prune", "--keep", "0"]);

    let message = text(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{message}");
    assert!(message.contains("--yes is required"), "{message}");
    assert_eq!(installed.snapshot(), before);

    // The same command with the confirmation removes the release, so the refusal mattered.
    let output = prune(&["prune", "--keep", "0", "--yes"]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(!old.exists() && current.exists());
}

/// Run a command whose standard output is a pipe that nobody reads any more.
fn with_closed_output(command: &Command) -> Output {
    let mut shell = Command::new("bash");
    shell
        .args(["-c", "exec 3> >(true); wait $!; exec \"$@\" >&3", "bash"])
        .arg(command.get_program())
        .args(command.get_args())
        .env_clear()
        .envs(
            command
                .get_envs()
                .filter_map(|(name, value)| Some((name, value?))),
        );
    if let Some(directory) = command.get_current_dir() {
        shell.current_dir(directory);
    }
    shell.output().unwrap()
}

#[test]
fn a_reader_that_closes_early_ends_the_output_quietly() {
    let installed = Installed::new();
    let project = installed.context.root().join("project");
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("pixi.toml"),
        "[workspace]\nname = \"p\"\nchannels = []\nplatforms = [\"linux-64\"]\n",
    )
    .unwrap();
    for arguments in [
        &["status"][..],
        &["version"],
        &["hook", "bash"],
        &["generate", "dockerfile"],
        &["help"],
        &["--help"],
    ] {
        let mut command = installed.command(arguments);
        command.current_dir(&project);
        let output = with_closed_output(&command);
        let message = text(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{arguments:?}: {message}");
        assert!(!message.contains("panic"), "{message}");
        assert!(!message.contains("ERROR"), "{message}");
    }

    let full = fs::File::create("/dev/full").unwrap();
    let output = installed
        .command(&["status"])
        .stdout(full)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("could not write the output"));
}

#[test]
fn the_hook_keeps_path_entries_that_are_not_utf_8() {
    let installed = Installed::new();
    let directory = OsString::from_vec(b"/opt/x\xff'y \\z\n\xc3".to_vec());
    let mut path = directory.clone();
    path.push(":");
    path.push(installed.state.launcher.path.parent().unwrap());
    path.push(":/usr/bin:/bin");
    for shell in ["bash", "zsh"] {
        let script = format!("eval \"$(pixi-eden hook {shell})\"; printf %s \"$PATH\"");
        let mut command = installed.context.isolated_command(shell);
        command.args(["-c", &script]).env("PATH", &path);
        // zsh may be missing.
        let output = match command.output() {
            Ok(output) => output,
            Err(error) if shell == "zsh" => {
                eprintln!("skipped zsh: {error}");
                continue;
            }
            Err(error) => panic!("{error}"),
        };
        assert!(output.status.success(), "{}", text(&output.stderr));
        assert!(
            output
                .stdout
                .split(|byte| *byte == b':')
                .any(|entry| entry == directory.as_bytes()),
            "{shell}: {}",
            text(&output.stdout)
        );
    }
}

#[test]
fn a_run_inside_an_apply_does_not_apply_again() {
    let installed = Installed::nfs();
    let called = installed.context.root().join("applied");
    installed.fake_eden_home(&format!(": >'{}'", called.display()));
    let run = |applying: u32, local_home: &std::path::Path| {
        let output = installed
            .command(&["run", "true"])
            .env("PIXI_EDEN_MACHINE_ID", "test-machine")
            .env(
                "EDEN_HOME_APPLY",
                format!("{applying}:{}", local_home.display()),
            )
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output.stderr));
        let applied = called.exists();
        let _ = fs::remove_file(&called);
        applied
    };
    let local_home = &installed.state.local_home;

    // This test stands for the eden-home that runs the script.
    assert!(!run(std::process::id(), local_home));
    assert!(run(std::process::id(), installed.context.home()));
    // A shell that a script left behind keeps the variable after eden-home ended.
    assert!(run(999_999_999, local_home));
}

#[test]
fn a_run_does_not_wait_for_what_the_apply_left_running() {
    let installed = Installed::nfs();
    let pid_file = installed.context.root().join("background");
    installed.fake_eden_home(&format!(
        "sleep 60 &\necho $! >'{}'\necho from-apply\n\
[ ! -p /dev/stdout ] || [ ! -p /dev/stderr ] || echo piped >&2\necho \"state=$PIXI_EDEN_STATE_FILE\"\ncat",
        pid_file.display()
    ));
    let log = installed.context.root().join("log");
    let started = Instant::now();

    // The background process must not hold the output that the test reads to its end.
    let mut child = installed
        .command(&["run", "cat"])
        .env("PIXI_EDEN_MACHINE_ID", "test-machine")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), b"input\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let elapsed = started.elapsed();
    let background = fs::read_to_string(pid_file).unwrap();
    send("KILL", background.trim().parse().unwrap());

    let log = fs::read_to_string(log).unwrap();
    assert!(output.status.success(), "{log}");
    assert!(elapsed < Duration::from_secs(30), "{elapsed:?}");
    // Standard input and output belong to the command.
    assert_eq!(text(&output.stdout), "input\n");
    // chezmoi would query a terminal, and discard what the user typed meanwhile.
    assert!(log.contains("from-apply\npiped\n"), "{log}");
    let state_file = installed.state.state_dir.join("state.json");
    assert!(
        log.contains(&format!("state={}\n", state_file.display())),
        "{log}"
    );
}
