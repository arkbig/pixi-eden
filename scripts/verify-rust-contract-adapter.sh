#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
readonly BASH_CLI="$ROOT/bin/pixied"
readonly RUST_CLI="${PIXI_EDEN_BIN:-$ROOT/target/release/pixi-eden}"
WORK_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/pixied-contract-adapter.XXXXXX")
readonly WORK_ROOT

# @description Clean up temporary workspaces created by the contract adapter.
# @exitcode 0 Always.
contract_cleanup() {
    rm -rf -- "$WORK_ROOT"
}
trap contract_cleanup EXIT

# @description Print a contract failure message and exit non-zero.
# @arg $1 string The failure message.
# @stderr The failure message.
# @exitcode 1 Always.
contract_fail() {
    printf '[contract-adapter] FAIL %s\n' "$1" >&2
    exit 1
}

# @description Run one CLI binary inside an isolated temporary home.
# @arg $1 string Path to the CLI executable.
# @arg $2 string Isolated root directory.
# @arg $3 string Working directory.
# @arg $4 string Path prefix for stdout/stderr/code outputs.
# @arg $@ string CLI arguments.
# @exitcode 0 Always; actual exit status is written to <prefix>.code.
contract_invoke() {
    local cli=$1 iso=$2 cwd=$3 prefix=$4
    shift 4
    mkdir -p "$iso/home" "$iso/data" "$iso/config" "$iso/state" "$cwd"
    local code=0
    (
        cd "$cwd"
        env -i \
            HOME="$iso/home" \
            XDG_DATA_HOME="$iso/data" \
            XDG_CONFIG_HOME="$iso/config" \
            XDG_STATE_HOME="$iso/state" \
            PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
            PIXIED_WSL=0 \
            "$cli" "$@" </dev/null >"${prefix}.out" 2>"${prefix}.err"
    ) || code=$?
    printf '%s\n' "$code" >"${prefix}.code"
}

# @description Assert that both Bash and Rust CLIs produced the expected exit status.
# @arg $1 string Case label.
# @arg $2 integer Expected exit status.
# @arg $3 string Output prefix for Bash CLI.
# @arg $4 string Output prefix for Rust CLI.
# @exitcode 0 When both statuses match the expected status.
# @exitcode 1 On mismatch.
contract_assert_status() {
    local label=$1 expected=$2 bash_prefix=$3 rust_prefix=$4
    local bash_code rust_code
    bash_code=$(cat "${bash_prefix}.code")
    rust_code=$(cat "${rust_prefix}.code")
    if [ "$bash_code" -ne "$expected" ] || [ "$rust_code" -ne "$expected" ]; then
        contract_fail "$label: expected exit=$expected, got bash=$bash_code rust=$rust_code"
    fi
    printf '[contract-adapter] PASS %s (bash=%s rust=%s)\n' "$label" "$bash_code" "$rust_code"
}

[ -x "$BASH_CLI" ] || contract_fail "missing Bash CLI: $BASH_CLI"
[ -x "$RUST_CLI" ] || contract_fail "missing Rust CLI: $RUST_CLI (run cargo build --release)"

# 1. help exits 0 with non-empty stdout and empty stderr
contract_invoke "$BASH_CLI" "$WORK_ROOT/help-b" "$WORK_ROOT/help-b/cwd" "$WORK_ROOT/help-b/res" --help
contract_invoke "$RUST_CLI" "$WORK_ROOT/help-r" "$WORK_ROOT/help-r/cwd" "$WORK_ROOT/help-r/res" --help
contract_assert_status "help" 0 "$WORK_ROOT/help-b/res" "$WORK_ROOT/help-r/res"
if [ ! -s "$WORK_ROOT/help-b/res.out" ] || [ ! -s "$WORK_ROOT/help-r/res.out" ]; then
    contract_fail "help stdout must be non-empty"
fi
if [ -s "$WORK_ROOT/help-b/res.err" ] || [ -s "$WORK_ROOT/help-r/res.err" ]; then
    contract_fail "help stderr must be empty"
fi

# 2. unknown option exits 2 with empty stdout and non-empty stderr
contract_invoke "$BASH_CLI" "$WORK_ROOT/opt-b" "$WORK_ROOT/opt-b/cwd" "$WORK_ROOT/opt-b/res" install --unknown
contract_invoke "$RUST_CLI" "$WORK_ROOT/opt-r" "$WORK_ROOT/opt-r/cwd" "$WORK_ROOT/opt-r/res" install --unknown
contract_assert_status "unknown-option" 2 "$WORK_ROOT/opt-b/res" "$WORK_ROOT/opt-r/res"
if [ -s "$WORK_ROOT/opt-b/res.out" ] || [ -s "$WORK_ROOT/opt-r/res.out" ]; then
    contract_fail "unknown option must not print to stdout"
fi
if [ ! -s "$WORK_ROOT/opt-b/res.err" ] || [ ! -s "$WORK_ROOT/opt-r/res.err" ]; then
    contract_fail "unknown option must print diagnostic to stderr"
fi

# 3. run without command exits 2 with empty stdout
contract_invoke "$BASH_CLI" "$WORK_ROOT/run-b" "$WORK_ROOT/run-b/cwd" "$WORK_ROOT/run-b/res" run
contract_invoke "$RUST_CLI" "$WORK_ROOT/run-r" "$WORK_ROOT/run-r/cwd" "$WORK_ROOT/run-r/res" run
contract_assert_status "run-no-command" 2 "$WORK_ROOT/run-b/res" "$WORK_ROOT/run-r/res"
if [ -s "$WORK_ROOT/run-b/res.out" ] || [ -s "$WORK_ROOT/run-r/res.out" ]; then
    contract_fail "run without command must not print to stdout"
fi

# 4. classified change (PRE-03): generate direnv --force exits 2 in Rust without creating .envrc
mkdir -p "$WORK_ROOT/dirf-b/proj" "$WORK_ROOT/dirf-r/proj"
printf '[workspace]\nname = "demo"\nchannels = ["conda-forge"]\nplatforms = ["linux-64"]\n' >"$WORK_ROOT/dirf-b/proj/pixi.toml"
cp "$WORK_ROOT/dirf-b/proj/pixi.toml" "$WORK_ROOT/dirf-r/proj/pixi.toml"
contract_invoke "$BASH_CLI" "$WORK_ROOT/dirf-b" "$WORK_ROOT/dirf-b/proj" "$WORK_ROOT/dirf-b/res" generate direnv --force
contract_invoke "$RUST_CLI" "$WORK_ROOT/dirf-r" "$WORK_ROOT/dirf-r/proj" "$WORK_ROOT/dirf-r/res" generate direnv --force
if [ "$(cat "$WORK_ROOT/dirf-r/res.code")" -ne 2 ] || [ -e "$WORK_ROOT/dirf-r/proj/.envrc" ]; then
    contract_fail "generate direnv --force must exit 2 without creating .envrc in Rust"
fi
printf '[contract-adapter] PASS generate-direnv-force-classified-change (bash=%s rust=%s)\n' \
    "$(cat "$WORK_ROOT/dirf-b/res.code")" "$(cat "$WORK_ROOT/dirf-r/res.code")"

# 5. shell without TTY exits 1 with empty stdout
contract_invoke "$BASH_CLI" "$WORK_ROOT/sh-b" "$WORK_ROOT/sh-b/cwd" "$WORK_ROOT/sh-b/res" shell
contract_invoke "$RUST_CLI" "$WORK_ROOT/sh-r" "$WORK_ROOT/sh-r/cwd" "$WORK_ROOT/sh-r/res" shell
contract_assert_status "shell-non-tty" 1 "$WORK_ROOT/sh-b/res" "$WORK_ROOT/sh-r/res"
if [ -s "$WORK_ROOT/sh-b/res.out" ] || [ -s "$WORK_ROOT/sh-r/res.out" ]; then
    contract_fail "shell without TTY must not print to stdout"
fi

# 6. hook bash without installation exits 1 with empty stdout
contract_invoke "$BASH_CLI" "$WORK_ROOT/hk-b" "$WORK_ROOT/hk-b/cwd" "$WORK_ROOT/hk-b/res" hook bash
contract_invoke "$RUST_CLI" "$WORK_ROOT/hk-r" "$WORK_ROOT/hk-r/cwd" "$WORK_ROOT/hk-r/res" hook bash
contract_assert_status "hook-uninstalled" 1 "$WORK_ROOT/hk-b/res" "$WORK_ROOT/hk-r/res"
if [ -s "$WORK_ROOT/hk-b/res.out" ] || [ -s "$WORK_ROOT/hk-r/res.out" ]; then
    contract_fail "hook failure must not emit partial stdout"
fi

# 7a. generate direnv creates .envrc, preserves user lines around managed block, and is idempotent
mkdir -p "$WORK_ROOT/dir-b/proj" "$WORK_ROOT/dir-r/proj"
printf '[workspace]\nname = "demo"\nchannels = ["conda-forge"]\nplatforms = ["linux-64"]\n' >"$WORK_ROOT/dir-b/proj/pixi.toml"
cp "$WORK_ROOT/dir-b/proj/pixi.toml" "$WORK_ROOT/dir-r/proj/pixi.toml"
contract_invoke "$BASH_CLI" "$WORK_ROOT/dir-b" "$WORK_ROOT/dir-b/proj" "$WORK_ROOT/dir-b/res1" generate direnv
contract_invoke "$RUST_CLI" "$WORK_ROOT/dir-r" "$WORK_ROOT/dir-r/proj" "$WORK_ROOT/dir-r/res1" generate direnv
contract_assert_status "generate-direnv-initial" 0 "$WORK_ROOT/dir-b/res1" "$WORK_ROOT/dir-r/res1"
printf '\n# custom user line\nexport CUSTOM_FLAG=1\n' >>"$WORK_ROOT/dir-b/proj/.envrc"
printf '\n# custom user line\nexport CUSTOM_FLAG=1\n' >>"$WORK_ROOT/dir-r/proj/.envrc"
cp "$WORK_ROOT/dir-r/proj/.envrc" "$WORK_ROOT/dir-r/envrc.before-second"
contract_invoke "$BASH_CLI" "$WORK_ROOT/dir-b" "$WORK_ROOT/dir-b/proj" "$WORK_ROOT/dir-b/res2" generate direnv
contract_invoke "$RUST_CLI" "$WORK_ROOT/dir-r" "$WORK_ROOT/dir-r/proj" "$WORK_ROOT/dir-r/res2" generate direnv
contract_assert_status "generate-direnv-update" 0 "$WORK_ROOT/dir-b/res2" "$WORK_ROOT/dir-r/res2"
if ! cmp -s "$WORK_ROOT/dir-r/proj/.envrc" "$WORK_ROOT/dir-r/envrc.before-second"; then
    contract_fail "Rust generate direnv must update managed block in-place idempotently"
fi
cp "$WORK_ROOT/dir-b/proj/.envrc" "$WORK_ROOT/dir-b/envrc.second"
cp "$WORK_ROOT/dir-r/proj/.envrc" "$WORK_ROOT/dir-r/envrc.second"
contract_invoke "$BASH_CLI" "$WORK_ROOT/dir-b" "$WORK_ROOT/dir-b/proj" "$WORK_ROOT/dir-b/res3" generate direnv
contract_invoke "$RUST_CLI" "$WORK_ROOT/dir-r" "$WORK_ROOT/dir-r/proj" "$WORK_ROOT/dir-r/res3" generate direnv
contract_assert_status "generate-direnv-idempotent" 0 "$WORK_ROOT/dir-b/res3" "$WORK_ROOT/dir-r/res3"
if ! grep -q '^export CUSTOM_FLAG=1$' "$WORK_ROOT/dir-b/proj/.envrc" ||
    ! grep -q '^export CUSTOM_FLAG=1$' "$WORK_ROOT/dir-r/proj/.envrc"; then
    contract_fail "generate direnv must preserve user lines outside managed block"
fi
if ! cmp -s "$WORK_ROOT/dir-b/proj/.envrc" "$WORK_ROOT/dir-b/envrc.second" ||
    ! cmp -s "$WORK_ROOT/dir-r/proj/.envrc" "$WORK_ROOT/dir-r/envrc.second"; then
    contract_fail "generate direnv must be idempotent"
fi

# 7b. unmanaged existing .envrc is preserved without modification in Rust
mkdir -p "$WORK_ROOT/diru-r/proj"
printf '[workspace]\nname = "demo"\nchannels = ["conda-forge"]\nplatforms = ["linux-64"]\n' >"$WORK_ROOT/diru-r/proj/pixi.toml"
printf '# unmanaged user envrc\nexport KEEP=1\n' >"$WORK_ROOT/diru-r/proj/.envrc"
contract_invoke "$RUST_CLI" "$WORK_ROOT/diru-r" "$WORK_ROOT/diru-r/proj" "$WORK_ROOT/diru-r/res" generate direnv
if [ "$(cat "$WORK_ROOT/diru-r/res.code")" -ne 1 ]; then
    contract_fail "Rust generate direnv must refuse unmanaged existing .envrc"
fi
if [ "$(cat "$WORK_ROOT/diru-r/proj/.envrc")" != $'# unmanaged user envrc\nexport KEEP=1' ]; then
    contract_fail "Rust generate direnv modified unmanaged .envrc"
fi
printf '[contract-adapter] PASS generate-direnv-protect-unmanaged (rust=1)\n'

# 8. generate dockerfile overwrite protection, --force one-generation backup, and .bak collision
mkdir -p "$WORK_ROOT/df-b/proj" "$WORK_ROOT/df-r/proj"
printf '[workspace]\nname = "demo"\nchannels = ["conda-forge"]\nplatforms = ["linux-64"]\n' >"$WORK_ROOT/df-b/proj/pixi.toml"
cp "$WORK_ROOT/df-b/proj/pixi.toml" "$WORK_ROOT/df-r/proj/pixi.toml"
contract_invoke "$BASH_CLI" "$WORK_ROOT/df-b" "$WORK_ROOT/df-b/proj" "$WORK_ROOT/df-b/res1" generate dockerfile
contract_invoke "$RUST_CLI" "$WORK_ROOT/df-r" "$WORK_ROOT/df-r/proj" "$WORK_ROOT/df-r/res1" generate dockerfile
contract_assert_status "generate-dockerfile-create" 0 "$WORK_ROOT/df-b/res1" "$WORK_ROOT/df-r/res1"
if [ ! -f "$WORK_ROOT/df-b/proj/Dockerfile" ] || [ ! -f "$WORK_ROOT/df-r/proj/Dockerfile" ]; then
    contract_fail "generate dockerfile must create Dockerfile"
fi
if [ ! -f "$WORK_ROOT/df-b/proj/.dockerignore" ] || [ ! -f "$WORK_ROOT/df-r/proj/.dockerignore" ]; then
    contract_fail "generate dockerfile must create .dockerignore"
fi
printf '\n# user customization\n' >>"$WORK_ROOT/df-b/proj/Dockerfile"
printf '\n# user customization\n' >>"$WORK_ROOT/df-r/proj/Dockerfile"
contract_invoke "$BASH_CLI" "$WORK_ROOT/df-b" "$WORK_ROOT/df-b/proj" "$WORK_ROOT/df-b/res2" generate dockerfile
contract_invoke "$RUST_CLI" "$WORK_ROOT/df-r" "$WORK_ROOT/df-r/proj" "$WORK_ROOT/df-r/res2" generate dockerfile
contract_assert_status "generate-dockerfile-protect-existing" 1 "$WORK_ROOT/df-b/res2" "$WORK_ROOT/df-r/res2"
contract_invoke "$BASH_CLI" "$WORK_ROOT/df-b" "$WORK_ROOT/df-b/proj" "$WORK_ROOT/df-b/res3" generate dockerfile --force
contract_invoke "$RUST_CLI" "$WORK_ROOT/df-r" "$WORK_ROOT/df-r/proj" "$WORK_ROOT/df-r/res3" generate dockerfile --force
contract_assert_status "generate-dockerfile-force-backup" 0 "$WORK_ROOT/df-b/res3" "$WORK_ROOT/df-r/res3"
if [ ! -f "$WORK_ROOT/df-b/proj/Dockerfile.bak" ] || [ ! -f "$WORK_ROOT/df-r/proj/Dockerfile.bak" ]; then
    contract_fail "generate dockerfile --force must create Dockerfile.bak"
fi
cp "$WORK_ROOT/df-r/proj/Dockerfile.bak" "$WORK_ROOT/df-r/Dockerfile.bak.before"
printf '\n# second customization\n' >>"$WORK_ROOT/df-b/proj/Dockerfile"
printf '\n# second customization\n' >>"$WORK_ROOT/df-r/proj/Dockerfile"
contract_invoke "$BASH_CLI" "$WORK_ROOT/df-b" "$WORK_ROOT/df-b/proj" "$WORK_ROOT/df-b/res4" generate dockerfile --force
contract_invoke "$RUST_CLI" "$WORK_ROOT/df-r" "$WORK_ROOT/df-r/proj" "$WORK_ROOT/df-r/res4" generate dockerfile --force
if [ "$(cat "$WORK_ROOT/df-r/res4.code")" -ne 1 ] ||
    ! cmp -s "$WORK_ROOT/df-r/proj/Dockerfile.bak" "$WORK_ROOT/df-r/Dockerfile.bak.before"; then
    contract_fail "Rust generate dockerfile --force must stop on existing .bak without overwriting it"
fi
printf '[contract-adapter] PASS generate-dockerfile-backup-collision-classified-change (bash=%s rust=%s)\n' \
    "$(cat "$WORK_ROOT/df-b/res4.code")" "$(cat "$WORK_ROOT/df-r/res4.code")"

# 9. generate devcontainer creates expected files and protects existing files
mkdir -p "$WORK_ROOT/dc-b/proj" "$WORK_ROOT/dc-r/proj"
printf '[workspace]\nname = "demo"\nchannels = ["conda-forge"]\nplatforms = ["linux-64"]\n' >"$WORK_ROOT/dc-b/proj/pixi.toml"
cp "$WORK_ROOT/dc-b/proj/pixi.toml" "$WORK_ROOT/dc-r/proj/pixi.toml"
contract_invoke "$BASH_CLI" "$WORK_ROOT/dc-b" "$WORK_ROOT/dc-b/proj" "$WORK_ROOT/dc-b/res1" generate devcontainer
contract_invoke "$RUST_CLI" "$WORK_ROOT/dc-r" "$WORK_ROOT/dc-r/proj" "$WORK_ROOT/dc-r/res1" generate devcontainer
contract_assert_status "generate-devcontainer-create" 0 "$WORK_ROOT/dc-b/res1" "$WORK_ROOT/dc-r/res1"
for rel in .devcontainer/devcontainer.json .devcontainer/compose.yaml .devcontainer/Dockerfile .devcontainer/postCreateCommand.sh .dockerignore; do
    if [ ! -f "$WORK_ROOT/dc-b/proj/$rel" ] || [ ! -f "$WORK_ROOT/dc-r/proj/$rel" ]; then
        contract_fail "generate devcontainer missing $rel"
    fi
done
printf '\n# user edit\n' >>"$WORK_ROOT/dc-b/proj/.devcontainer/compose.yaml"
printf '\n# user edit\n' >>"$WORK_ROOT/dc-r/proj/.devcontainer/compose.yaml"
contract_invoke "$BASH_CLI" "$WORK_ROOT/dc-b" "$WORK_ROOT/dc-b/proj" "$WORK_ROOT/dc-b/res2" generate devcontainer
contract_invoke "$RUST_CLI" "$WORK_ROOT/dc-r" "$WORK_ROOT/dc-r/proj" "$WORK_ROOT/dc-r/res2" generate devcontainer
contract_assert_status "generate-devcontainer-protect-existing" 1 "$WORK_ROOT/dc-b/res2" "$WORK_ROOT/dc-r/res2"

# 10. unexpose refuses unmanaged destination without removing it
mkdir -p "$WORK_ROOT/unex-b/home" "$WORK_ROOT/unex-r/home"
printf 'keep-me\n' >"$WORK_ROOT/unex-b/home/unmanaged"
printf 'keep-me\n' >"$WORK_ROOT/unex-r/home/unmanaged"
contract_invoke "$BASH_CLI" "$WORK_ROOT/unex-b" "$WORK_ROOT/unex-b/home" "$WORK_ROOT/unex-b/res" unexpose "$WORK_ROOT/unex-b/home/unmanaged"
contract_invoke "$RUST_CLI" "$WORK_ROOT/unex-r" "$WORK_ROOT/unex-r/home" "$WORK_ROOT/unex-r/res" unexpose "$WORK_ROOT/unex-r/home/unmanaged"
contract_assert_status "unexpose-unmanaged" 1 "$WORK_ROOT/unex-b/res" "$WORK_ROOT/unex-r/res"
if [ ! -f "$WORK_ROOT/unex-b/home/unmanaged" ] || [ ! -f "$WORK_ROOT/unex-r/home/unmanaged" ]; then
    contract_fail "unexpose must preserve unmanaged files"
fi

# 11. version succeeds when uninstalled
contract_invoke "$BASH_CLI" "$WORK_ROOT/ver-b" "$WORK_ROOT/ver-b/cwd" "$WORK_ROOT/ver-b/res" version
contract_invoke "$RUST_CLI" "$WORK_ROOT/ver-r" "$WORK_ROOT/ver-r/cwd" "$WORK_ROOT/ver-r/res" version
contract_assert_status "version-uninstalled" 0 "$WORK_ROOT/ver-b/res" "$WORK_ROOT/ver-r/res"
if [ ! -s "$WORK_ROOT/ver-b/res.out" ] || [ ! -s "$WORK_ROOT/ver-r/res.out" ]; then
    contract_fail "version stdout must be non-empty"
fi

printf '[contract-adapter] ALL 11 RETAIN CONTRACT COMPARISONS PASSED\n'
