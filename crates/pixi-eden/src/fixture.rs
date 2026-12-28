use crate::nfs;
use crate::paths::Installation;
use eden_core::safe_fs::current_uid;
use eden_core::state::{Artifact, HomeMode, ReleaseMetadata, STATE_VERSION, State, sha256_file};
use eden_test_support::{TestContext, write_executable};
use std::fs;
use std::path::Path;

/// An installed runtime whose tools are shell scripts.
pub struct Fixture {
    pub context: TestContext,
    pub state: State,
}

impl Fixture {
    pub fn new() -> Self {
        let context = TestContext::new();
        let installation = Installation::new(context.root().join("state/pixi-eden"));
        let home = context.home().to_path_buf();
        Self::install(context, installation, HomeMode::Local, &home)
    }

    pub fn nfs() -> Self {
        let context = TestContext::new();
        let installation = nfs::installation(&nfs::shared_root(context.home()), "test-machine");
        let local_home = context.root().join("local");
        Self::install(context, installation, HomeMode::Nfs, &local_home)
    }

    fn install(
        context: TestContext,
        installation: Installation,
        home_mode: HomeMode,
        local_home: &Path,
    ) -> Self {
        let data_dir = local_home.join(".local/share/pixi-eden");
        let config_dir = local_home.join(".config/pixi-eden");
        let pixi_home = data_dir.join("pixi");
        let command_bin = context.home().join(".local/bin");
        let artifact = |path: &Path, contents: &str| {
            write_executable(path, contents);
            Artifact {
                path: path.to_path_buf(),
                sha256: sha256_file(path).unwrap(),
                owner_uid: current_uid(),
            }
        };
        let global = context.root().join("global.json");
        fs::write(&global, "[]").unwrap();
        let state = State {
            state_version: STATE_VERSION,
            machine_id: "test-machine".to_owned(),
            home_mode,
            account_home: context.home().to_path_buf(),
            local_home: local_home.to_path_buf(),
            binary: artifact(&data_dir.join("bin/pixi-eden"), "#!/bin/sh\n# payload\n"),
            launcher: artifact(&command_bin.join("pixi-eden"), "#!/bin/sh\n# launcher\n"),
            runtime_artifact: artifact(&config_dir.join("runtime.json"), "{}"),
            pixi: artifact(
                &pixi_home.join("bin/pixi"),
                &format!(
                    "#!/bin/sh\n[ \"$1\" = global ] && exec cat '{}'\necho 'pixi 0.87.0'\n",
                    global.display()
                ),
            ),
            direnv: artifact(&pixi_home.join("bin/direnv"), "#!/bin/sh\necho 2.38.2\n"),
            generation: 1,
            release: ReleaseMetadata {
                shared_release_version: None,
                local_payload_version: env!("CARGO_PKG_VERSION").to_owned(),
            },
            managed_roots: vec![
                data_dir.clone(),
                config_dir.clone(),
                installation.state_dir.clone(),
                pixi_home.clone(),
                command_bin,
            ],
            data_dir,
            config_dir,
            state_dir: installation.state_dir.clone(),
            pixi_home,
        };
        fs::create_dir_all(&installation.state_dir).unwrap();
        fs::write(
            installation.state_file(),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();
        Self { context, state }
    }

    pub fn installation(&self) -> Installation {
        Installation::new(&self.state.state_dir)
    }

    /// Set what the fake `pixi global list --json` reports.
    pub fn set_global(&self, json: &str) {
        fs::create_dir_all(self.state.pixi_home.join("envs")).unwrap();
        fs::write(self.context.root().join("global.json"), json).unwrap();
    }
}
