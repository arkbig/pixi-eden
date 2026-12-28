use crate::safe_fs::validate_absolute_path;
use crate::{AppError, AppResult, ErrorKind};
use std::env;
use std::path::PathBuf;

/// Read `HOME`, which every command needs.
pub fn account_home() -> AppResult<PathBuf> {
    let home = env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or_else(|| AppError::new(ErrorKind::User, "HOME is not set"))?;
    let home = PathBuf::from(home);
    validate_absolute_path(&home)?;
    Ok(home)
}

/// Read an XDG directory variable, for which empty means unset.
pub fn environment_directory(name: &str, default: PathBuf) -> AppResult<PathBuf> {
    let path = env::var_os(name)
        .filter(|value| !value.is_empty())
        .map_or(default, PathBuf::from);
    if !path.is_absolute() {
        return Err(AppError::usage(format!(
            "{name} must be an absolute path: {}",
            path.display()
        )));
    }
    Ok(path)
}
