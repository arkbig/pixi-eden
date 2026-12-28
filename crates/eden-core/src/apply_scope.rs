//! Recognizing a command that runs inside a dotfiles apply, typically from a chezmoi script.
//!
//! The apply holds a lock that a nested apply would wait for, while the script waits for the
//! nested one.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

/// Set for chezmoi and its scripts while an apply runs.
pub const APPLY_VARIABLE: &str = "EDEN_HOME_APPLY";

/// The value that names this process as the one applying to a local home.
pub fn value(local_home: &Path) -> OsString {
    let mut value = format!("{}:", std::process::id()).into_bytes();
    value.extend_from_slice(local_home.as_os_str().as_bytes());
    OsString::from_vec(value)
}

/// Whether an apply to this local home is waiting for this process.
pub fn is_inside(local_home: &Path) -> bool {
    std::env::var_os(APPLY_VARIABLE).is_some_and(|value| names_ancestor(&value, local_home))
}

/// The variable stays in shells and daemons that a script started, so it counts only while the
/// process that it names is still an ancestor of this one.
fn names_ancestor(value: &OsStr, local_home: &Path) -> bool {
    let bytes = value.as_bytes();
    let Some(colon) = bytes.iter().position(|byte| *byte == b':') else {
        return false;
    };
    let pid = std::str::from_utf8(&bytes[..colon])
        .ok()
        .and_then(|pid| pid.parse::<u32>().ok());
    &bytes[colon + 1..] == local_home.as_os_str().as_bytes()
        && pid.is_some_and(|pid| {
            std::iter::successors(parent(std::process::id()), |child| parent(*child))
                .any(|ancestor| ancestor == pid)
        })
}

fn parent(pid: u32) -> Option<u32> {
    let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
    // The command name may itself contain spaces and parentheses.
    let after_command = stat.iter().rposition(|byte| *byte == b')')?;
    std::str::from_utf8(&stat[after_command + 1..])
        .ok()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
        .filter(|parent| *parent != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_running_ancestor_applying_to_the_same_home_counts() {
        let home = Path::new("/local/home");
        let named = |pid: u32| OsString::from(format!("{pid}:/local/home"));
        let parent = std::os::unix::process::parent_id();

        assert!(names_ancestor(&named(parent), home));
        assert!(!names_ancestor(&named(parent), Path::new("/other/home")));
        // The named process ended, or was never above this one.
        assert!(!names_ancestor(&named(999_999_999), home));
        assert!(!names_ancestor(&named(std::process::id()), home));
        assert!(!names_ancestor(OsStr::new("/local/home"), home));
    }
}
