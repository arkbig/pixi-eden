# Operations

How to install, update, repair, and remove PixiEden, and how to verify it before a release.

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

### Behind a Proxy with a Private CA

`pixi-eden install` honors `HTTPS_PROXY` and `NO_PROXY`, and trusts the certificates of the system. If
it reports `invalid peer certificate: UnknownIssuer`, add the CA of the proxy to the system
certificates:

```bash
sudo cp proxy-ca.crt /usr/local/share/ca-certificates/ && sudo update-ca-certificates
```

Without administrator rights, set `SSL_CERT_FILE` to a PEM bundle. The bundle replaces the system
certificates, so include them as well:

```bash
cat /etc/ssl/certs/ca-certificates.crt proxy-ca.crt >"$HOME/ca-bundle.pem"
```

```bash
export SSL_CERT_FILE="$HOME/ca-bundle.pem"
```

Pixi itself also reads `SSL_CERT_FILE`. Export it in your shell startup file, in either case, so that
Pixi trusts the proxy too; after `update-ca-certificates`, use
`/etc/ssl/certs/ca-certificates.crt`.

If the error is `No CA certificates were loaded from the system`, install the `ca-certificates`
package.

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
| A managed file was changed or removed | `pixi-eden install --reinstall-mode initialize`. In NFS mode, add the same `--home-mode nfs` and `--local-home` as before |
| Another host stopped during an install, uninstall, or prune, and its lock blocks this one | Run the same command on that host again, or retry here once the lock is 60 minutes old |
| A lease of another host or container remains although its process ended | Add `--force-stale-lease LEASE_ID` to `install` or `uninstall`, once for each lease |
| `unknown` leases remain after only a container or a WSL distro restarted, for example with `wsl --terminate` | The same. The error message contains the options to add |
| The ID of the machine changed, for example with a new `/etc/machine-id` | Add `--machine-id` with the ID that the error message names |
| A machine that no longer exists has an interrupted installation and blocks `prune` or `uninstall` in NFS mode | Make sure that the machine is gone, then remove the directory that the error message names |

`initialize` replaces every managed file, including changed ones. Pixi Global
packages, exposures, and the cache stay as they are.

Leases of processes that ended on this machine, including those from before a reboot, are recovered
automatically. A lease whose process is still running is never recovered.

The lock of another host is taken over after 60 minutes because its process cannot be checked from
here. The error message names that host. Never delete the lock while the host may still be working.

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

`eden-home apply --dry-run` prints the changes as a diff without making them. The diff contains the
contents of private files too. A `chezmoi` script can call `pixi-eden run`, which then does not apply
again.

## Generated Dockerfile

The image that `pixi-eden generate dockerfile` describes holds only the environment in `/opt/pixi`.
Mount the project at `/workspace` and run the command directly:

```bash
docker build -t my-ci -f Dockerfile .
docker run --rm -v "$PWD":/workspace --user "$(id -u):$(id -g)" my-ci run-tests-command
```

`generate` writes to the root of the Pixi workspace, also when you run it in a member package, and
prints that directory. Build from there.

The builder stage copies the manifest, `pixi.lock`, and the README and license files. When the
manifest refers to a local path, as a path dependency or in `find-links`, it copies the whole project
except what `.dockerignore` excludes. Paths outside the project are not part of the build context.

`.git/` is excluded too, so a project that takes its version from Git, for example with
`setuptools-scm`, fails with `unable to detect version`. Pass the version as a build argument:

```bash
docker build --build-arg SETUPTOOLS_SCM_PRETEND_VERSION=1.2.3 -t my-ci -f Dockerfile .
```

Direct execution uses the programs of the environment without activating it: `CONDA_PREFIX` and the
`[activation.env]` variables are not set, and Pixi tasks cannot be run by name. When you need those,
use `pixi run --as-is`, which is short for `--no-install --frozen`:

```bash
docker run --rm -v "$PWD":/workspace --user "$(id -u):$(id -g)" my-ci pixi run --as-is <task>
```

If you built the image with `--build-arg PIXI_ENVIRONMENT_NAME=<name>`, add `-e <name>`.

Without `--as-is`, `pixi run` can try to change the environment, which belongs to root. It then
fails with `failed to acquire install lock on prefix ... Permission denied`, for example when the
project is an editable dependency of itself, as after `pixi init --format pyproject`, or when the
manifest changed after the image was built. In the latter case it also rewrites `pixi.lock` on the
host. `--as-is` does neither, but it runs the environment of the image without saying that it is out
of date, so rebuild the image after you change dependencies.

### `pixi install` Fails on the Host Afterwards

If the project had no `.pixi/envs` on the host, `pixi run` in the container, with or without
`--as-is`, leaves a symlink `.pixi/envs` that points into `/opt/pixi`. The next `pixi install` on the
host then fails:

```text
failed to create directory `.../.pixi/envs/default/conda-meta`: File exists (os error 17)
```

Remove the link, and nothing else, then install again:

```bash
rm .pixi/envs
pixi install
```

Direct execution does not create the link. Neither does `pixi run` when the host environment already
exists; Pixi warns that it ignores `/workspace/.pixi/envs` and leaves it unchanged.

## Verification Before a Release

CI runs `scripts/verify-release-gate.sh --mode full`. The release workflow also runs
`scripts/verify-real-tools.sh` and `scripts/verify-nfs.sh`, which need Docker with Compose. The former
also needs Node.js 22.12 or later with `npx`. The restart of WSL2 cannot be automated
there, so check it by hand when a release changes how leases or locks are judged after a restart.

### WSL2 Ubuntu 24.04

```bash
bash scripts/verify-release-gate.sh --mode full
bash scripts/verify-real-tools.sh
```

Then install into your own home, enable the hook, open a new terminal, run `wsl --shutdown` from
Windows while a hooked shell is open, and confirm afterwards that an update succeeds without
`--force-stale-lease`.

### NFSv4.1 with Two Clients

```bash
bash scripts/verify-nfs.sh
```

The release workflow runs this script. It starts an NFS server and two clients with separate local
homes in Docker, and checks simultaneous updates, lost connections, killed installs, pruning, and
uninstalling one client after the other. It needs permission to add capabilities to containers and a
kernel with the `nfs` module.

On Linux 7.0, `stat` on a directory served by NFS-Ganesha 4.3 can fail with `Remote I/O error`,
whichever program calls it. The workflow therefore turns off directory delegations, which affects every
NFSv4 mount of the machine. To do the same before running the script by hand:

```bash
sudo modprobe nfsv4
echo N | sudo tee /sys/module/nfsv4/parameters/directory_delegations
```

Both clients share one kernel, so the script does not cover other NFS servers or client kernels. To try
those, install on two machines as described in [NFS Shared Home](#nfs-shared-home).
