# PixiEden

| Language | **English** ｜ [日本語](./README.ja.md) |
| --- | --- |

PixiEden is a Rust-based [Pixi](https://github.com/prefix-dev/pixi/) development runtime manager for x86_64 Linux, WSL2, and unprivileged NFS-shared home servers.

It distributes two focused executables:

- `pixi-eden` (also callable as `pixi eden`): provisions and manages a dedicated Pixi runtime without touching your existing Pixi installation, generates project integrations (`direnv`, `devcontainer`, `dockerfile`), exposes verified Pixi Global commands, and manages NFS shared releases.
- `eden-home`: manages a machine-local home directory on NFS hosts by delegating dotfiles to `chezmoi` while keeping persistent state and cache off NFS.

Initial supported platforms: x86_64 Ubuntu 24.04 LTS, WSL2 Ubuntu 24.04, and NFSv4.1.

## Key Features

- Dedicated global Pixi runtime isolated from any existing `PIXI_HOME` or Pixi Global setup
  + Interactive Bash shell (`pixi-eden shell`) and one-shot command execution (`pixi-eden run <command...>`)
  + Bash and zsh activation hooks (`pixi-eden hook bash|zsh`)
  + Read-only diagnostics (`pixi-eden status`, `pixi-eden version`)
- NFS-shared home support for unprivileged users
  + Host-local payload, `PIXI_HOME`, and cache, with only releases, machine states, and leases in the shared account home
  + Immutable shared releases with atomic `current` selection and host-local drift detection
  + Dotfiles management delegated to `eden-home` and `chezmoi`
- Project integration generators (templates embedded in the binary)
  + Native `direnv` `layout pixi` integration (`pixi-eden generate direnv`)
    The generated `.envrc` requires a direnv that supports `layout pixi`, such as the 2.38.2 that PixiEden provides through the hook or `pixi-eden shell` (the direnv 2.32.1 of Ubuntu 24.04 does not). On first use, `direnv allow` is needed twice: once for `.envrc` and once for `pixi.toml` / `pixi.lock`.
  + Multi-stage `Dockerfile` and `.dockerignore` (`pixi-eden generate dockerfile`)
  + DevContainer (`compose.yaml`, `Dockerfile`, `devcontainer.json`, `postCreateCommand.sh`) (`pixi-eden generate devcontainer`)
- Safe command exposure
  + Generic symlink exposure and Docker CLI plugin exposure (`pixi-eden expose` / `pixi-eden unexpose`)
- `uninstall` that removes only verified files, refuses while the runtime is in use, and resumes after an interruption

## Quick Start

### Install from a GitHub Release

```bash
curl -fsSL https://raw.githubusercontent.com/arkbig/pixi-eden/main/install.sh | bash
```

`install.sh` downloads `pixi-eden` and `eden-home` for `x86_64-unknown-linux-gnu`, verifies their SHA-256 checksums, and places both in `${XDG_BIN_HOME:-$HOME/.local/bin}`, or changes nothing on failure. It installs the latest release unless `PIXI_EDEN_VERSION` is set, and running it again updates both programs. A checksum detects transfer corruption and is not a cryptographic signature.

### Build and Install from Source

Building requires Rust 1.85 or later, a C linker, and `jq` (on Ubuntu: `sudo apt-get install build-essential jq`).

```bash
bash scripts/package-release.sh
PIXI_EDEN_RELEASE_BASE="file://$PWD/dist" bash ./install.sh
```

### Provision the Dedicated Runtime (Local / WSL2)

```bash
pixi-eden install
pixi-eden status
pixi-eden run pixi --version
```

`eden-home` is not required in local mode.

`$HOME` and the directories that PixiEden uses (`XDG_BIN_HOME`, `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, and any `--pixi-home`) must not be symlinks. If one is, set `HOME` or the matching variable to its real path.

Downloads trust the system certificates. If a proxy with a private CA makes them fail, see [Behind a Proxy with a Private CA](docs/operations.md#behind-a-proxy-with-a-private-ca).

### Enable Shell Activation (Optional)

PixiEden never edits your shell startup files automatically. Add the hook manually to `~/.bashrc` (or `~/.zshrc` with `hook zsh`):

```bash
if ! command -v pixi-eden >/dev/null; then
    PATH="${XDG_BIN_HOME:-$HOME/.local/bin}:$PATH"
fi
if command -v pixi-eden >/dev/null; then
    eval "$(pixi-eden hook bash)"
fi
```

The runtime places its managed bin directories, which include Pixi Global tools, before account and local `~/.local/bin` directories. The environment of an active Pixi project stays before them, also in `pixi-eden run` and nested shells. If your shell startup files prepend `$HOME/.local/bin` after the hook, guard that modification with `PIXI_EDEN_ACTIVE_RUNTIME`:

```bash
if [ -z "${PIXI_EDEN_ACTIVE_RUNTIME:-}" ] && [ -d "$HOME/.local/bin" ]; then
    PATH="$HOME/.local/bin:$PATH"
fi
```

## NFS Shared Home Mode

On hosts with an NFS-shared `$HOME`, create an owned directory on a machine-local filesystem before non-interactive installation:

```bash
mkdir -p "/scratch/$USER"
pixi-eden install --home-mode nfs --local-home "/scratch/$USER"
```

Then initialize `eden-home` (requires `chezmoi` v2.75.0 in `PATH`):

```bash
eden-home init --local-home "/scratch/$USER"
eden-home status --local-home "/scratch/$USER"
```

- `eden-home init` seeds only existing shell startup files (`.bashrc`, `.bash_profile`, `.profile`, `.bash_logout`, `.zshrc`, `.zprofile`, `.zlogin`, `.zlogout`) into `$XDG_DATA_HOME/eden-home/source` and stores `init.json`, `chezmoi` persistent state, and cache exclusively under the machine-local home.
- `pixi-eden shell` and `pixi-eden run` run `eden-home apply` before starting the runtime. Conflicting dotfiles, including files that `eden-home` does not manage yet, are kept with a warning; safety failures or `chezmoi` crashes stop startup.
- `eden-home` accepts only `chezmoi` 2.75.0 exactly. Any other version is an external failure: `pixi-eden shell` and `pixi-eden run` stop at startup, and `eden-home status` reports `chezmoi` as unavailable.
- `pixi-eden hook` and `pixi-eden install` never run `eden-home apply`.

### Multi-Host NFS Releases

1. Install on host A: publishes an immutable verified release under `~/.local/state/pixi-eden-nfs`, updates `current.json`, installs the shared launcher at `~/.local/bin/pixi-eden`, and provisions host A's local payload.
2. On host B: create host B's own local home and run `pixi-eden install --home-mode nfs --local-home /local-b/$USER`. Host B reuses the verified shared release without re-downloading PixiEden.
3. When a newer shared release is published, `pixi-eden version` and `pixi-eden status` report drift. `pixi-eden shell` and `pixi-eden run` warn once on stderr and continue using the verified local payload without auto-updating.
4. Run `pixi-eden install --home-mode nfs --local-home <path> --reinstall-mode merge` on a host when you are ready to update its local payload.
5. Clean unused immutable releases with `pixi-eden prune --keep 1 --yes` (always protects `current`, retained count, and live peer leases).

## Commands

Run `pixi-eden help` or `pixi-eden <command> --help` (and `eden-home help`) for authoritative CLI usage.

| Command | Purpose |
| --- | --- |
| `pixi-eden install` | Install, update, or repair the dedicated Pixi (`0.87.0`) and direnv (`2.38.2`) runtime |
| `pixi-eden uninstall` | Remove verified managed resources |
| `pixi-eden shell` | Start an interactive Bash shell in the dedicated runtime (default when no subcommand is given) |
| `pixi-eden run <cmd...>` | Run a command directly in the dedicated runtime without shell reinterpretation |
| `pixi-eden hook bash\|zsh` | Print shell activation code after verifying state and artifacts |
| `pixi-eden generate direnv\|devcontainer\|dockerfile` | Generate project integration files |
| `pixi-eden expose` / `unexpose` | Expose or safely remove a verified Pixi Global command or Docker CLI plugin |
| `pixi-eden status` / `version` | Read-only diagnostics and CLI / shared / local release versions |
| `pixi-eden prune` | Remove unused shared NFS releases (NFS mode only) |
| `eden-home init\|apply\|status\|version\|help` | Manage machine-local home dotfiles via `chezmoi` |

## Update, Repair, and Uninstall

- Update: run `install.sh` again, then `pixi-eden install --reinstall-mode merge`.
- Repair changed or missing files: `pixi-eden install --reinstall-mode initialize`.
- In NFS mode, add the same `--home-mode nfs --local-home <path>` as at the first install to both commands.
- Uninstall: `pixi-eden uninstall`.

A shell that evaluated the hook uses the runtime until it exits. Remove the hook line and open a new shell before any of these. See [docs/operations.md](docs/operations.md) for details, recovery, and the removal of `eden-home`.

## Development

Developer documentation and architecture decisions live in [docs/README.md](docs/README.md) ([日本語](docs/README.ja.md)).

```bash
bash scripts/verify-release-gate.sh --mode fast
```

## License

PixiEden is distributed under the BSD 3-Clause License; see [LICENSE](LICENSE).

Releases include `THIRD-PARTY-LICENSES.txt`, which contains the licenses of the bundled libraries.
