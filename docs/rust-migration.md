# Rust migration

The Rust branch provides separate `pixi-eden` and `home-out` executables.
The Bash implementation uses the `pixied` namespace and is not read, migrated,
or removed by the Rust implementation.

## Fresh install

Build from source for development:

```bash
scripts/package-rust-release.sh
HOME="$isolated_home" PIXIED_RUST_RELEASE_BASE="file://$PWD/dist/rust" ./install-rust.sh
```

For a published release, omit `PIXIED_RUST_RELEASE_BASE`. The installer verifies
the SHA-256 checksum before atomically placing each binary. A checksum is damage
detection, not a signature.

Run the dedicated environment with `pixi-eden install`, then verify:

```bash
pixi-eden status
pixi-eden run pixi --version
pixi-eden hook bash
```

## Cutover from Bash

The Rust installer uses `pixi-eden`; it does not replace the Bash launcher
`pixied`. A home may contain both installations. Remove the old `pixied` hook
manually after the Rust runtime is verified, then replace it with:

```bash
eval "$(pixi-eden hook bash)"
```

For zsh, use `hook zsh`. The Rust installer reports detected old Bash roots but
does not modify them.

## NFS home

Create a host-local home before running a non-interactive NFS install:

```bash
mkdir -p /scratch/"$USER"
pixi-eden install --home-mode nfs --local-home /scratch/"$USER"
```

Install and initialize `home-out` separately. `shell` and `run` fail in NFS mode
until `home-out` and its state are valid. `hook` and `install` do not run
`home-out apply`.

## Recovery

- Re-run interrupted installs; the install transaction restores verified
  originals or removes fresh partial files.
- Remove active or unknown leases only after inspection. Stale leases are
  recoverable with `--force-stale-lease LEASE_ID` and confirmation.
- `uninstall` quarantines only verified managed artifacts and preserves the
  account home, unrelated Pixi installations, and unknown files.
- If a checksum fails, the installer stops before promoting the destination.
- Remove PixiEden exposures with `unexpose` and then remove the corresponding
  Pixi Global exposed name before initialize or uninstall.

## Rollback

The Rust branch has a separate state and NFS namespace. To roll back, restore the
old Bash hook and continue using `pixied`; do not remove its state. Rust
resources remain under the `pixi-eden` and `pixi-eden-nfs` roots until explicitly
uninstalled.
