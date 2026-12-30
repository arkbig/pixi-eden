use crate::{AppError, AppResult, ErrorKind};
use std::env;
use std::path::{Component, Path, PathBuf};

/// Read `HOME`, which every command needs.
pub fn account_home() -> AppResult<PathBuf> {
    let home = env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or_else(|| AppError::new(ErrorKind::User, "HOME is not set"))?;
    normalize_directory("HOME", Path::new(&home))
}

/// Read an XDG directory variable, for which empty means unset.
pub fn environment_directory(name: &str, default: PathBuf) -> AppResult<PathBuf> {
    let path = env::var_os(name)
        .filter(|value| !value.is_empty())
        .map_or(default, PathBuf::from);
    normalize_directory(name, &path)
}

/// Drop trailing and repeated slashes, which shell completion adds, from a directory given as `name`.
pub fn normalize_directory(name: &str, path: &Path) -> AppResult<PathBuf> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(AppError::usage(format!(
            "{name} must be an absolute path without `..`: {}",
            path.display()
        )));
    }
    Ok(path.components().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_are_normalized_or_refused_by_name() {
        for path in ["/data/bin", "/data/bin/", "//data//./bin//"] {
            let normalized = normalize_directory("XDG_BIN_HOME", Path::new(path)).unwrap();
            assert_eq!(normalized.as_os_str(), "/data/bin");
        }
        for path in ["", "bin", "/data/../bin"] {
            let error = normalize_directory("XDG_BIN_HOME", Path::new(path)).unwrap_err();
            assert!(error.message().starts_with("XDG_BIN_HOME must be"));
        }
    }
}
