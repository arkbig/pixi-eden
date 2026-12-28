use eden_core::{AppError, AppResult, ErrorKind};
use rustix::process::{Pid, Signal, kill_process};
use signal_hook::consts::{SIGCHLD, SIGHUP, SIGINT, SIGQUIT, SIGTERM};
use signal_hook::iterator::Signals;
use std::fs;
use std::process::{Command, ExitStatus};

/// Signal handling that lets this process outlive its child and clean up after it.
///
/// The terminal delivers SIGINT and SIGQUIT to the child as well, so they are only survived here.
/// SIGTERM and SIGHUP usually reach this process alone, so they are forwarded.
pub struct Supervisor {
    signals: Signals,
}

impl Supervisor {
    /// Take over signals. Do this before acquiring anything that must be released.
    pub fn new() -> AppResult<Self> {
        let ignored = ignored_signals();
        // A signal ignored by the caller, as under `nohup`, must stay ignored for the child too.
        let handled = [SIGINT, SIGQUIT, SIGTERM, SIGHUP]
            .into_iter()
            .filter(|signal| ignored & (1 << (signal - 1)) == 0)
            .chain([SIGCHLD]);
        let signals = Signals::new(handled).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not handle signals: {error}"),
            )
        })?;
        Ok(Self { signals })
    }

    /// Run a command to its end and return its status.
    pub fn run(&mut self, command: &mut Command) -> AppResult<ExitStatus> {
        let mut child = command.spawn().map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!(
                    "could not execute {}: {error}",
                    command.get_program().to_string_lossy()
                ),
            )
        })?;
        let pid = Pid::from_child(&child);
        // Only this loop reaps the child, so its PID stays valid while signals are forwarded.
        for signal in self.signals.forever() {
            match signal {
                SIGTERM => drop(kill_process(pid, Signal::TERM)),
                SIGHUP => drop(kill_process(pid, Signal::HUP)),
                SIGCHLD => {
                    if let Some(status) = child.try_wait().map_err(|error| {
                        AppError::new(
                            ErrorKind::System,
                            format!("could not wait for the command: {error}"),
                        )
                    })? {
                        return Ok(status);
                    }
                }
                _ => {}
            }
        }
        unreachable!("the signal iterator is never closed")
    }
}

/// The bit mask of ignored signals, where bit 0 stands for signal 1.
fn ignored_signals() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            let mask = status
                .lines()
                .find_map(|line| line.strip_prefix("SigIgn:"))?;
            u64::from_str_radix(mask.trim(), 16).ok()
        })
        .unwrap_or(0)
}
