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
  + Host-local payload, `PIXI_HOME`, and cache separated from the shared account registry; machine-scoped leases remain shared to protect peer operations
  + Immutable shared releases with atomic `current` selection and host-local drift detection
  + Dotfiles management delegated to `eden-home` and `chezmoi`
- Project integration generators (templates embedded in the binary)
  + Native `direnv` `layout pixi` integration (`pixi-eden generate direnv`)
  + Multi-stage `Dockerfile` and `.dockerignore` (`pixi-eden generate dockerfile`)
  + DevContainer (`compose.yaml`, `Dockerfile`, `devcontainer.json`, `postCreateCommand.sh`) (`pixi-eden generate devcontainer`)
- Safe command exposure
  + Generic symlink exposure and Docker CLI plugin exposure (`pixi-eden expose` / `pixi-eden unexpose`)
- Ownership-verified `uninstall` with quarantine, lease protection, and crash recovery

## Quick Start

### Install from a GitHub Release

```bash
curl -fsSL https://raw.githubusercontent.com/arkbig/pixied/main/install.sh | bash
```

`install.sh` downloads `pixi-eden` and `eden-home` for `x86_64-unknown-linux-gnu`, verifies their SHA-256 checksums, and atomically promotes them into `${XDG_BIN_HOME:-$HOME/.local/bin}`. A checksum detects transfer corruption and is not a cryptographic signature.

### Build and Install from Source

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

### Enable Shell Activation (Optional)

PixiEden never edits your shell startup files automatically. Add the hook manually to `~/.bashrc` (or `~/.zshrc` with `hook zsh`):

```bash
if [ -x "${XDG_BIN_HOME:-$HOME/.local/bin}/pixi-eden" ]; then
    eval "$("${XDG_BIN_HOME:-$HOME/.local/bin}/pixi-eden" hook bash)"
fi
```

The runtime places its managed bin directories before account and local `~/.local/bin` directories. If your shell startup files prepend `$HOME/.local/bin` after the hook, guard that modification with `PIXI_EDEN_ACTIVE_RUNTIME`:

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
- `pixi-eden shell` and `pixi-eden run` run `eden-home apply` before starting the runtime. Dotfile conflicts degrade with a warning and keep the last applied state; safety failures or `chezmoi` crashes stop startup.
- `pixi-eden hook` and `pixi-eden install` never run `eden-home apply`.

### Multi-Host NFS Releases

1. Install on host A: publishes an immutable verified release under `~/.local/state/pixi-eden-nfs`, updates `current.json`, installs the stable shared dispatcher at `~/.local/bin/pixi-eden`, and provisions host A's local payload.
2. On host B: create host B's own local home and run `pixi-eden install --home-mode nfs --local-home /local-b/$USER`. Host B reuses the verified shared release without re-downloading PixiEden.
3. When a newer shared release is published, `pixi-eden version` and `pixi-eden status` report drift. `pixi-eden shell` and `pixi-eden run` warn once on stderr and continue using the verified local payload without auto-updating.
4. Run `pixi-eden install --home-mode nfs --local-home <path> --reinstall-mode initialize --confirm-initialize` on a host when you are ready to update its local payload.
5. Clean unused immutable releases with `pixi-eden prune --keep 1 --yes` (always protects `current`, retained count, and live peer leases).

## Commands

Run `pixi-eden help` or `pixi-eden <command> --help` (and `eden-home help`) for authoritative CLI usage.

| Command | Purpose |
| --- | --- |
| `pixi-eden install` | Install or reinstall the dedicated Pixi (`0.87.0`) and direnv (`2.38.2`) runtime |
| `pixi-eden uninstall` | Quarantine and remove verified managed resources |
| `pixi-eden shell` | Start an interactive Bash shell in the dedicated runtime (default when no subcommand is given) |
| `pixi-eden run <cmd...>` | Run a command directly in the dedicated runtime without shell reinterpretation |
| `pixi-eden hook bash\|zsh` | Print shell activation code after verifying state and artifacts |
| `pixi-eden generate direnv\|devcontainer\|dockerfile` | Generate project integration files |
| `pixi-eden expose` / `unexpose` | Expose or safely remove a verified Pixi Global command or Docker CLI plugin |
| `pixi-eden status` / `version` | Read-only diagnostics and CLI / shared / local release versions |
| `pixi-eden prune` | Remove unused shared NFS releases (NFS mode only) |
| `eden-home init\|apply\|status\|version\|help` | Manage machine-local home dotfiles via `chezmoi` |

## Migration and Recovery

If you previously used the legacy Bash prototype (`pixied`), see [docs/rust-migration.md](docs/rust-migration.md) for non-destructive cutover, recovery, and rollback procedures.

## Development

Developer documentation and architecture decisions live in [docs/README.md](docs/README.md) ([日本語](docs/README.ja.md)).

```bash
bash scripts/verify-release-gate.sh --mode fast
```
