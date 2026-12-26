#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT

MODE=fast

# @description Print usage for the Rust release gate runner.
# @stdout Usage instructions.
# @exitcode 0 Always.
gate_usage() {
    cat <<'USAGE'
Usage: scripts/verify-rust-release-gate.sh [--mode fast|full]

Run the Rust release verification gate. Any skipped or failed check causes a
non-zero exit so releases cannot proceed on partial evidence.

Modes:
    fast  Run fmt, clippy, workspace tests, shell lint, and release packaging.
    full  Run fast checks plus contract adapter, cutover/rollback, and fault injection.
USAGE
}

# @description Print a gate failure message and exit non-zero.
# @arg $1 string The failure message.
# @stderr The failure message.
# @exitcode 1 Always.
gate_fail() {
    printf '[release-gate] FAIL %s\n' "$1" >&2
    exit 1
}

# @description Verify shell script syntax, static analysis, and formatting.
# @exitcode 0 When all tracked shell scripts pass bash -n, shellcheck, and shfmt.
# @exitcode 1 When any tool is missing or any script fails.
gate_shell_lint() {
    local scripts=()
    command -v shellcheck >/dev/null 2>&1 || gate_fail "shellcheck is required"
    command -v shfmt >/dev/null 2>&1 || gate_fail "shfmt is required"
    mapfile -d '' scripts < <(git -C "$ROOT" ls-files -z '*.sh' bin/pixied)
    [ "${#scripts[@]}" -gt 0 ] || gate_fail "no shell scripts discovered"
    (
        cd "$ROOT"
        bash -n "${scripts[@]}"
        shellcheck -x "${scripts[@]}"
        shfmt -d -i 4 "${scripts[@]}"
    )
}

# @description Verify packaged Rust release binaries and SHA-256 checksums.
# @exitcode 0 When both binaries match their checksums and respond to version.
# @exitcode 1 When packaging or verification fails.
gate_artifact_smoke() {
    local target="${CARGO_BUILD_TARGET:-x86_64-unknown-linux-gnu}"
    bash "$ROOT/scripts/package-rust-release.sh"
    (
        cd "$ROOT/dist/rust"
        sha256sum -c "pixi-eden-${target}.sha256"
        sha256sum -c "home-out-${target}.sha256"
        "./pixi-eden-${target}" version >/dev/null
        "./home-out-${target}" version >/dev/null
    )
}

while [ "$#" -gt 0 ]; do
    case "$1" in
    --mode)
        shift
        [ "$#" -gt 0 ] || gate_fail "--mode requires fast or full"
        MODE=$1
        ;;
    --help | -h)
        gate_usage
        exit 0
        ;;
    *)
        gate_fail "unknown argument: $1"
        ;;
    esac
    shift
done

case "$MODE" in
fast | full) ;;
*) gate_fail "unsupported mode: $MODE" ;;
esac

cargo fmt --manifest-path "$ROOT/Cargo.toml" --all -- --check
cargo clippy --manifest-path "$ROOT/Cargo.toml" --workspace --all-targets --all-features -- -D warnings
cargo test --manifest-path "$ROOT/Cargo.toml" --workspace </dev/null
cargo build --manifest-path "$ROOT/Cargo.toml" --workspace --release
gate_shell_lint
gate_artifact_smoke
printf '[release-gate] PASS fast gate\n'

if [ "$MODE" = full ]; then
    bash "$ROOT/scripts/verify-rust-contract-adapter.sh"
    bash "$ROOT/scripts/verify-rust-cutover-rollback.sh"
    bash "$ROOT/scripts/verify-rust-fault-injection.sh"
    printf '[release-gate] PASS full gate\n'
fi
