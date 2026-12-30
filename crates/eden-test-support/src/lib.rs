use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub struct TestContext {
    root: PathBuf,
    home: PathBuf,
    fake_bin: PathBuf,
    data_home: PathBuf,
    config_home: PathBuf,
    state_home: PathBuf,
}

impl TestContext {
    pub fn new() -> Self {
        let sequence = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("pixi-eden-test-{}-{sequence}", std::process::id()));
        let home = root.join("home");
        let fake_bin = root.join("fake-bin");
        let data_home = root.join("xdg-data");
        let config_home = root.join("xdg-config");
        let state_home = root.join("xdg-state");

        for path in [&home, &fake_bin, &data_home, &config_home, &state_home] {
            fs::create_dir_all(path).expect("create isolated test directory");
        }

        Self {
            root,
            home,
            fake_bin,
            data_home,
            config_home,
            state_home,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn isolated_command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command.env_clear();
        command.env("HOME", &self.home);
        command.env("XDG_DATA_HOME", &self.data_home);
        command.env("XDG_CONFIG_HOME", &self.config_home);
        command.env("XDG_STATE_HOME", &self.state_home);
        command.env("PATH", format!("{}:/usr/bin:/bin", self.fake_bin.display()));
        command
    }

    pub fn fake_command(&self, name: &str, body: &str) -> PathBuf {
        assert_safe_relative_path(Path::new(name));
        let path = self.fake_bin.join(name);
        write_executable(&path, format!("#!/usr/bin/env bash\nset -eu\n{body}\n"));
        path
    }

    pub fn write_fixture(&self, relative: impl AsRef<Path>, contents: &str) -> PathBuf {
        let relative = relative.as_ref();
        assert_safe_relative_path(relative);
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture parent");
        }
        fs::write(&path, contents).expect("write fixture");
        path
    }
}

impl Default for TestContext {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TestContext {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).expect("remove isolated test directory");
    }
}

/// Write a program that can be executed right away, creating its parent directories.
///
/// A child process does the writing: a descriptor open for writing in this process could leak
/// into a child forked by a concurrent test, and executing the file would then fail as busy.
pub fn write_executable(path: &Path, contents: impl AsRef<[u8]>) {
    let mut writer = Command::new("sh")
        .args([
            "-ec",
            "mkdir -p -- \"${1%/*}\"; cat >\"$1\"; chmod 755 -- \"$1\"",
            "sh",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("start executable writer");
    writer
        .stdin
        .take()
        .expect("executable writer input")
        .write_all(contents.as_ref())
        .expect("write executable");
    assert!(writer.wait().expect("wait for executable writer").success());
}

/// Put a new file where one is, as another process that takes over a lock does.
///
/// Renaming over the old file guarantees a new inode, unlike removing and creating it.
pub fn replace_file(path: &Path) {
    let mut replacement = path.as_os_str().to_owned();
    replacement.push(".replacement");
    fs::write(&replacement, "replaced").expect("write replacement");
    fs::rename(&replacement, path).expect("replace file");
}

fn assert_safe_relative_path(path: &Path) {
    assert!(!path.as_os_str().is_empty());
    assert!(
        path.components()
            .all(|component| { matches!(component, Component::Normal(_) | Component::CurDir) })
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolates_home_xdg_and_path() {
        let context = TestContext::new();
        let output = context
            .isolated_command("env")
            .output()
            .expect("run isolated command");
        let environment = String::from_utf8_lossy(&output.stdout);

        assert!(environment.contains(&format!("HOME={}", context.home.display())));
        assert!(environment.contains("XDG_DATA_HOME="));
        assert!(environment.contains("XDG_CONFIG_HOME="));
        assert!(environment.contains("XDG_STATE_HOME="));
    }

    #[test]
    fn creates_executable_fake_commands() {
        let context = TestContext::new();
        context.fake_command("sample-tool", "printf 'fixture output'");

        let output = context
            .isolated_command("sample-tool")
            .output()
            .expect("run fake command");

        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "fixture output");
    }
}
