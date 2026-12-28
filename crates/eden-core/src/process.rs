use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

/// Identity of a process that stays unambiguous across reboots, hosts sharing a home, and
/// containers sharing a kernel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessIdentity {
    /// Stable host identity, or an empty string when the host exposes none.
    pub host: String,
    pub boot_id: String,
    /// PIDs are only comparable inside the same PID namespace.
    pub pid_namespace: String,
    pub pid: u32,
    pub start_ticks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessStatus {
    Live,
    /// The process provably no longer exists.
    Exited,
    /// The process belongs to another host or PID namespace and cannot be judged from here.
    Unknown,
}

impl ProcessIdentity {
    pub fn current() -> io::Result<Self> {
        Self::of(std::process::id())
    }

    pub fn of(pid: u32) -> io::Result<Self> {
        if pid == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "process ID must be positive",
            ));
        }
        Ok(Self {
            host: crate::machine::machine_id().unwrap_or_default(),
            boot_id: read_boot_id()?,
            pid_namespace: read_pid_namespace()?,
            pid,
            start_ticks: read_start_ticks(pid)?,
        })
    }

    pub fn status(&self) -> ProcessStatus {
        let host = crate::machine::machine_id().unwrap_or_default();
        let (Ok(boot_id), Ok(pid_namespace)) = (read_boot_id(), read_pid_namespace()) else {
            return ProcessStatus::Unknown;
        };
        if self.host != host {
            return ProcessStatus::Unknown;
        }
        if self.boot_id != boot_id {
            // Without a host identity, another boot may just as well be another host.
            return if host.is_empty() {
                ProcessStatus::Unknown
            } else {
                ProcessStatus::Exited
            };
        }
        if self.pid_namespace != pid_namespace {
            return ProcessStatus::Unknown;
        }
        match read_start_ticks(self.pid) {
            Ok(start_ticks) if start_ticks == self.start_ticks => ProcessStatus::Live,
            Ok(_) => ProcessStatus::Exited,
            Err(error) if error.kind() == io::ErrorKind::NotFound => ProcessStatus::Exited,
            Err(_) => ProcessStatus::Unknown,
        }
    }
}

fn read_boot_id() -> io::Result<String> {
    let value = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    match value.trim() {
        "" => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel boot ID is empty",
        )),
        value => Ok(value.to_owned()),
    }
}

fn read_pid_namespace() -> io::Result<String> {
    Ok(fs::read_link("/proc/self/ns/pid")?
        .to_string_lossy()
        .into_owned())
}

fn read_start_ticks(pid: u32) -> io::Result<u64> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid process status");
    let stat = fs::read_to_string(Path::new("/proc").join(pid.to_string()).join("stat"))?;
    // The command name may itself contain spaces and parentheses.
    let (_, after_command) = stat.rsplit_once(") ").ok_or_else(invalid)?;
    // A zombie keeps its entry until its parent reaps it, which may never happen.
    if after_command.starts_with(['Z', 'X']) {
        return Err(io::ErrorKind::NotFound.into());
    }
    after_command
        .split_whitespace()
        .nth(19)
        .and_then(|value| value.parse().ok())
        .ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreaped_process_has_exited() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let identity = ProcessIdentity::of(child.id()).unwrap();
        assert_eq!(identity.status(), ProcessStatus::Live);
        child.kill().unwrap();
        for _ in 0..1000 {
            if identity.status() == ProcessStatus::Exited {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(identity.status(), ProcessStatus::Exited);
        child.wait().unwrap();
    }

    #[test]
    fn classifies_only_provable_exits_as_exited() {
        let current = ProcessIdentity::current().unwrap();
        assert_eq!(current.status(), ProcessStatus::Live);

        let mut missing = current.clone();
        missing.pid = 999_999_999;
        assert_eq!(missing.status(), ProcessStatus::Exited);

        let mut reused = current.clone();
        reused.start_ticks += 1;
        assert_eq!(reused.status(), ProcessStatus::Exited);

        let mut other_namespace = current.clone();
        other_namespace.pid = 999_999_999;
        other_namespace.pid_namespace = "pid:[1]".to_owned();
        assert_eq!(other_namespace.status(), ProcessStatus::Unknown);

        let mut other_host = current.clone();
        other_host.host = "other-host".to_owned();
        other_host.boot_id = "other-boot".to_owned();
        assert_eq!(other_host.status(), ProcessStatus::Unknown);

        if !current.host.is_empty() {
            let mut previous_boot = current;
            previous_boot.boot_id = "previous-boot".to_owned();
            assert_eq!(previous_boot.status(), ProcessStatus::Exited);
        }
    }
}
