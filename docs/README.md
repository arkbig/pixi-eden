# PixiEden Development Documentation

This is the developer entry point. Requirements and design decisions are organized into four layers:

```text
PRD (purpose and background)
  -> UC (system boundary and flows)
    -> US/AC (value slices and acceptance conditions)
      <-> ADR (decisions and rejected alternatives)
```

| Layer | Document | Responsibility |
| --- | --- | --- |
| PRD | [prd.ja.md](prd.ja.md) | Purpose, background, users, scope, and success definition |
| UC | [use-cases.ja.md](use-cases.ja.md) | Actors, system boundary, goals, and normal flows |
| US/AC | [user-stories.ja.md](user-stories.ja.md) | User value and acceptance conditions |
| ADR | [adr.ja.md](adr.ja.md) | Decision reasons, alternatives, and trade-offs |
| Operations | [operations.md](operations.md) | Install, update, repair, uninstall, and verification before a release |

## Source of Truth

CLI parsing, state schemas, safety checks, locking, leases, atomic operations, and failure contracts are defined by the Cargo workspace under `crates/` and verified by workspace tests plus `scripts/verify-*.sh`. CLI help text is generated directly from the `clap` parser definitions.

## Workspace Layout

| Path | Responsibility |
| --- | --- |
| `crates/eden-core` | Shared error kinds, safe filesystem checks (`safe_fs`), atomic single- and multi-file writes (`atomic`), versioned state (`state`), short locks (`lock`), process identity (`process`), and leases (`lease`) |
| `crates/pixi-eden` | `pixi-eden` CLI: install/reinstall, uninstall, runtime (`run`, `shell`, `hook`), project generators (`generate`), command/Docker plugin exposure (`expose`, `unexpose`), NFS release publish/prune/cleanup (`nfs`), and read-only diagnostics (`status`, `version`) |
| `crates/eden-home` | Standalone `eden-home` CLI: local home validation, 8-file shell seed `init`, `chezmoi` process boundary, `apply` with structured `--result-file`, and read-only `status` |
| `crates/eden-test-support` | Isolated temporary home, XDG, PATH, and fake command fixtures for tests |
| `install.sh` | Public release installer with SHA-256 verification that installs or updates both binaries, or neither |
| `scripts/` | Packaging (`package-release.sh`), tagging (`tag-release.sh`), dependency version checks (`check-dependency-versions.sh`), and verification gates (`verify-*.sh`) |

`eden-home` has zero dependency on `pixi-eden` or Pixi; `pixi-eden` interacts with `eden-home` strictly across a CLI subprocess boundary using `--result-file`.

## Development Checks

Run the fast verification gate while developing:

```bash
bash scripts/verify-release-gate.sh --mode fast
```

It runs:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace < /dev/null
bash -n install.sh scripts/*.sh
shellcheck -x install.sh scripts/*.sh
shfmt -d -i 4 install.sh scripts/*.sh
bash scripts/package-release.sh
```

CI runs the full verification gate, which adds the CLI contract, the install lifecycle, and fault injection. It requires zsh, python3, and network access:

```bash
bash scripts/verify-release-gate.sh --mode full
```

## Pinned External Dependencies

Check upstream stable versions (read-only) before cutting a release candidate:

```bash
bash scripts/check-dependency-versions.sh
```

- Pixi: `0.87.0`
- direnv: `2.38.2`
- chezmoi: `v2.75.0`

## Release Process

1. Update `[workspace.package].version` in `Cargo.toml` and commit it with the updated `Cargo.lock`.
2. Verify that commit on WSL2 as described in [operations.md](operations.md#verification-before-a-release). A merge that changes only the SHA and not the files needs no new verification. The release workflow verifies NFSv4.1 with two clients.
3. Optionally create the tag with `bash scripts/tag-release.sh --push`. Otherwise the release workflow creates it.
4. Run `.github/workflows/release.yml` with the full SHA of the commit verified on WSL2 and `publish_release` enabled. It publishes exactly the artifacts that passed its checks, and never replaces an existing release.
