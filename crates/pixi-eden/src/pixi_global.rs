use eden_core::safe_fs::path_is_occupied;
use eden_core::state::State;
use eden_core::{AppError, AppResult, ErrorKind};
use serde::Deserialize;
use std::process::Command;

/// One environment reported by `pixi global list --json`.
#[derive(Debug, Deserialize)]
pub struct GlobalEnvironment {
    pub name: String,
    #[serde(default)]
    pub exposed: Vec<GlobalExposure>,
    #[serde(default)]
    pub dependencies: Vec<GlobalDependency>,
}

#[derive(Debug, Deserialize)]
pub struct GlobalExposure {
    pub exposed_name: String,
}

#[derive(Debug, Deserialize)]
pub struct GlobalDependency {
    pub name: String,
    pub version: String,
}

/// List the global environments of the dedicated Pixi home.
pub fn list(state: &State) -> AppResult<Vec<GlobalEnvironment>> {
    // Pixi would create an empty manifest, which nobody asked for and nothing would remove.
    if !["manifests/pixi-global.toml", "envs"]
        .iter()
        .any(|path| path_is_occupied(&state.pixi_home.join(path)))
    {
        return Ok(Vec::new());
    }
    let failure = |error: String| {
        AppError::new(
            ErrorKind::External,
            format!("could not list Pixi Global environments: {error}"),
        )
    };
    let output = Command::new(&state.pixi.path)
        .args(["global", "list", "--json"])
        .env("PIXI_HOME", &state.pixi_home)
        .output()
        .map_err(|error| failure(error.to_string()))?;
    if !output.status.success() {
        return Err(failure(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(|error| failure(error.to_string()))
}

/// Require that no command still depends on the runtime that is about to be removed.
pub fn require_no_exposures(state: &State) -> AppResult {
    let exposed: Vec<_> = list(state)?
        .into_iter()
        .flat_map(|environment| environment.exposed)
        .map(|exposure| exposure.exposed_name)
        .collect();
    if exposed.is_empty() {
        return Ok(());
    }
    Err(AppError::new(
        ErrorKind::User,
        format!(
            "Pixi Global still exposes {}; remove links made by `pixi-eden expose` with `pixi-eden unexpose PATH`, then remove each name with `pixi-eden run pixi global expose remove NAME`",
            exposed.join(", ")
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Fixture;

    #[test]
    fn exposures_block_removal() {
        let fixture = Fixture::new();
        require_no_exposures(&fixture.state).unwrap();
        fixture
            .set_global(r#"[{"name":"env","exposed":[{"exposed_name":"jj","executable":"jq"}]}]"#);

        let error = require_no_exposures(&fixture.state).unwrap_err();

        assert!(error.message().contains("still exposes jj"));
    }
}
