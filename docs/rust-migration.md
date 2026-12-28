# Migration and Recovery

PixiEden is implemented in Rust as two separate executables: `pixi-eden` and `eden-home`.
Legacy Bash prototype installations used the `pixied` namespace and are never read,
migrated automatically, modified, or removed by `pixi-eden`.

## Fresh Install

Install from a published GitHub Release:

```bash
curl -fsSL https://raw.githubusercontent.com/arkbig/pixied/main/install.sh | bash
```

Build and install from a local checkout:

```bash
bash scripts/package-release.sh
HOME="$isolated_home" PIXI_EDEN_RELEASE_BASE="file://$PWD/dist" bash ./install.sh
```

`install.sh` downloads `pixi-eden` and `eden-home`, verifies each SHA-256 checksum,
stages both binaries in the target directory, and promotes them via hard links with
inode-tracked rollback on failure. A checksum detects corruption and is not a signature.

Provision the dedicated runtime with `pixi-eden install`, then verify:

```bash
pixi-eden status
pixi-eden run pixi --version
pixi-eden hook bash
```

## Cutover from the Legacy Bash Prototype (`pixied`)

`install.sh` places `pixi-eden` and `eden-home`; it does not overwrite an existing
`pixied` launcher or touch `~/.local/{share,config,state}/pixied`. Both installations
can coexist safely during cutover.

1. Run `install.sh` and `pixi-eden install`. `pixi-eden install` warns about detected
   legacy `pixied` roots without changing them.
2. Verify the new runtime with `pixi-eden status` and `pixi-eden run pixi --version`.
3. Manually replace the old `pixied hook` line in `~/.bashrc` (or `~/.zshrc`) with:

```bash
if [ -x "${XDG_BIN_HOME:-$HOME/.local/bin}/pixi-eden" ]; then
    eval "$("${XDG_BIN_HOME:-$HOME/.local/bin}/pixi-eden" hook bash)"
fi
```

For zsh, use `hook zsh`.

## NFS Shared Home

Create an owned directory on a machine-local filesystem before non-interactive NFS install:

```bash
mkdir -p "/scratch/$USER"
pixi-eden install --home-mode nfs --local-home "/scratch/$USER"
```

Initialize `eden-home` separately (requires `chezmoi` v2.75.0 in `PATH`):

```bash
eden-home init --local-home "/scratch/$USER"
```

`pixi-eden shell` and `pixi-eden run` fail in NFS mode until `eden-home` is installed
and initialized. `pixi-eden hook` and `pixi-eden install` never run `eden-home apply`.

## Recovery

- Re-run interrupted installs; the install transaction restores verified originals or
  removes partial fresh files before proceeding.
- Inspect active or unknown leases with `pixi-eden status`. Verified stale leases can
  be recovered one at a time with `--force-stale-lease LEASE_ID` (requires confirmation,
  or `--yes` when non-interactive). Active runtime shells block destructive operations
  even when `--force-stale-lease` is supplied.
- `pixi-eden uninstall` quarantines and deletes only verified managed artifacts,
  preserving the account home, unrelated Pixi installations, legacy `pixied` state,
  and unmanaged files.
- If a checksum fails during `install.sh`, neither binary is promoted.
- Before `initialize` or `uninstall`, remove PixiEden exposures with `pixi-eden unexpose`
  and remove their Pixi Global exposed names with `pixi global expose remove NAME`.

## Rollback

Because `pixi-eden` uses separate namespaces (`pixi-eden` and `pixi-eden-nfs`),
rolling back to a legacy `pixied` installation is non-destructive:

1. Restore the previous `pixied hook` entry in `~/.bashrc` or `~/.zshrc`.
2. Optionally remove the Rust installation with `pixi-eden uninstall --yes`.
3. Existing legacy `pixied` binaries, state, hooks, exposures, and NFS releases remain
   untouched and immediately reusable.
