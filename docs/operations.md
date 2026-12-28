# Operations

How to install, update, repair, and remove PixiEden, and how to verify it on the environments that
CI cannot provide.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/arkbig/pixi-eden/main/install.sh | bash
pixi-eden install
pixi-eden status
```

`install.sh` places `pixi-eden` and `eden-home` in `${XDG_BIN_HOME:-$HOME/.local/bin}`. Either both
are installed or nothing changes. It reads these variables:

| Variable | Meaning |
| --- | --- |
| `PIXI_EDEN_VERSION` | Install this version instead of the latest release |
| `PIXI_EDEN_RELEASE_BASE` | Download from this URL, for example `file://$PWD/dist` |
| `XDG_BIN_HOME` | Destination directory |

`pixi-eden install` provisions the dedicated runtime. It never edits your shell startup files.

## Update

A runtime cannot be replaced while it is in use, and a shell that evaluated `pixi-eden hook` uses it
until the shell exits.

1. Remove or comment out the `pixi-eden hook` line in your shell startup file, then close the shells
   that use the runtime and open a new one. Skip this step when you do not use the hook.
2. Run `install.sh` again. The runtime keeps working with its previous payload.
3. Run `pixi-eden install --reinstall-mode merge`. In NFS mode, add the same `--home-mode nfs` and
   `--local-home` as before.
4. Restore the hook line.

`pixi-eden status` lists what still uses the runtime.

## Repair

| Situation | Command |
| --- | --- |
| An install was interrupted | Run the same `pixi-eden install` again |
| An uninstall was interrupted | Run `pixi-eden uninstall` again |
| A managed file was changed or removed | `pixi-eden install --reinstall-mode initialize` |
| A lease of another host or container remains although its process ended | Add `--force-stale-lease LEASE_ID` to `install` or `uninstall` |

`initialize` replaces every managed file, including changed ones. Pixi Global
packages, exposures, and the cache stay as they are.

Leases of processes that ended on this machine, including those from before a reboot, are recovered
automatically. A lease whose process is still running is never recovered.

## Uninstall

1. Remove the `pixi-eden hook` line from your shell startup file and open a new shell.
2. Remove exposures with `pixi-eden unexpose PATH`, and their Pixi Global names with
   `pixi-eden run pixi global expose remove NAME`.
3. Run `pixi-eden uninstall`.

Only verified files that PixiEden installed are removed. Files that Pixi created, such as the cache
and Global environments, remain in the directories that the command reports; delete those directories
yourself when you no longer need them. In NFS mode the shared releases and the launcher remain until
the last machine is uninstalled.

`eden-home` is a separate program without an uninstall command. Delete these paths to remove it:

- `${XDG_BIN_HOME:-$HOME/.local/bin}/eden-home`
- `${XDG_DATA_HOME:-$HOME/.local/share}/eden-home` in the account home, which holds your dotfile sources
- `.local/state/eden-home` and `.cache/eden-home` in each local home

## NFS Shared Home

Run these on every machine, with a directory on a machine-local filesystem that you own:

```bash
mkdir -p -m 0700 "/scratch/$USER"
pixi-eden install --home-mode nfs --local-home "/scratch/$USER"
eden-home init --local-home "/scratch/$USER"
pixi-eden run pixi --version
```

`eden-home` requires `chezmoi` 2.75.0 in `PATH`. A machine is identified by `/etc/machine-id`. On
machines without a stable or unique one, pass `--machine-id` to `install` and export
`PIXI_EDEN_MACHINE_ID` with the same value before every later command.

When an update is published from one machine, the others keep running their own payload and print the
command that updates them. `pixi-eden prune` removes releases that no machine uses.

`eden-home apply` never replaces a file it does not manage. Resolve a reported conflict by editing the
source below `eden-home/source`, or accept the source with
`eden-home apply --local-home "/scratch/$USER" --force`. If the source itself was lost, restore it or run
`eden-home init` again to seed it from the account home. Inside the runtime, `--local-home` can be
omitted.

## Verification Before a Release

CI runs `scripts/verify-release-gate.sh --mode full`; the release workflow also runs
`scripts/verify-real-tools.sh`. The release workflow additionally asks for the commit SHA that was
verified on each of the following environments.

### WSL2 Ubuntu 24.04

```bash
bash scripts/verify-release-gate.sh --mode full
bash scripts/verify-real-tools.sh
```

Then install into your own home, enable the hook, open a new terminal, run `wsl --shutdown` from
Windows while a hooked shell is open, and confirm afterwards that an update succeeds without
`--force-stale-lease`.

### NFSv4.1 with Two Clients

Use one server and two clients, A and B, that mount the same account home and have different local
homes.

1. Install on A and then on B. B must not download PixiEden again.
2. Run `eden-home init` and `pixi-eden run pixi --version` on both. No payload, cache, or chezmoi state
   may appear in the account home.
3. Keep `pixi-eden run sleep 600` running on B and publish an update from A. B must warn about the
   difference and keep working, and `pixi-eden prune --keep 0 --yes` on A must keep B's release.
4. Run `pixi-eden install` for an update on both at the same time. Both must succeed, or one must report
   that another host is working.
5. Kill `pixi-eden` on B during an install, and run the same command again. It must recover.
6. Disconnect B from the network during `pixi-eden prune` on A, and reconnect it. No release in use may
   be lost.
7. Uninstall on B. A must keep working. Uninstall on A. Nothing below
   `~/.local/state/pixi-eden-nfs` may remain.
