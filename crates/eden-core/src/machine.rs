use crate::safe_fs::current_uid;
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::sync::OnceLock;

pub const MACHINE_ID_VARIABLE: &str = "PIXI_EDEN_MACHINE_ID";
static DECLARED: OnceLock<String> = OnceLock::new();

/// Declare the identity of this host for the rest of the process.
///
/// Cloned machines can share `/etc/machine-id`. Locks and leases must tell them apart just like
/// the registry does, or one machine would judge the processes of the other as exited.
pub fn declare_machine_id(machine_id: &str) {
    let _ = DECLARED.set(machine_id.to_owned());
}

/// Return the declared identity of this host, or else the detected one.
pub fn machine_id() -> Option<String> {
    DECLARED
        .get()
        .cloned()
        .or_else(|| {
            env::var(MACHINE_ID_VARIABLE)
                .ok()
                .filter(|value| !value.is_empty())
        })
        .or_else(detect_machine_id)
}

/// Detect the stable identity of this host, or return `None` when the host exposes none.
pub fn detect_machine_id() -> Option<String> {
    detect_from(
        fs::read_to_string("/etc/machine-id").ok().as_deref(),
        fs::read_to_string("/etc/hostname").ok().as_deref(),
    )
}

pub fn machine_id_is_safe(machine_id: &str) -> bool {
    let mut characters = machine_id.bytes();
    matches!(characters.next(), Some(first) if first.is_ascii_alphanumeric())
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, b'.' | b'_' | b'-')
        })
}

fn detect_from(machine_id: Option<&str>, hostname: Option<&str>) -> Option<String> {
    if let Some(machine_id) = machine_id.map(str::trim) {
        if machine_id_is_safe(machine_id) {
            return Some(machine_id.to_owned());
        }
    }
    let hostname = hostname.map(str::trim).filter(|value| !value.is_empty())?;
    let digest = format!("{:x}", Sha256::digest(hostname.as_bytes()));
    Some(format!("fallback-{}-{}", current_uid(), &digest[..16]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_the_machine_id_and_treats_an_empty_one_as_missing() {
        assert_eq!(
            detect_from(Some("abc123\n"), Some("host")).as_deref(),
            Some("abc123")
        );
        for missing in [None, Some(""), Some("\n")] {
            let fallback = detect_from(missing, Some("host\n")).unwrap();
            assert!(fallback.starts_with("fallback-"));
            assert_eq!(fallback, detect_from(None, Some("host")).unwrap());
        }
        assert_eq!(detect_from(Some(""), Some("")), None);
    }

    #[test]
    fn rejects_machine_ids_that_could_escape_the_registry() {
        for unsafe_id in ["", "..", ".hidden", "a/b", "a b"] {
            assert!(!machine_id_is_safe(unsafe_id), "{unsafe_id}");
        }
        assert!(machine_id_is_safe("host-1.example_a"));
    }
}
