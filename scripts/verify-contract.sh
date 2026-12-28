#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
readonly PIXI_EDEN_CLI="${PIXI_EDEN_BIN:-$ROOT/target/release/pixi-eden}"
readonly EDEN_HOME_CLI="${EDEN_HOME_BIN:-$ROOT/target/release/eden-home}"
WORK_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/pixi-eden-contract.XXXXXX")
readonly WORK_ROOT

# @description Clean up temporary workspaces created by contract verification.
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
    printf '[contract] FAIL %s\n' "$1" >&2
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
            "$cli" "$@" </dev/null >"${prefix}.out" 2>"${prefix}.err"
    ) || code=$?
    printf '%s\n' "$code" >"${prefix}.code"
}

# @description Assert that a CLI invocation returned the expected exit code.
# @arg $1 string Case label.
# @arg $2 integer Expected exit status.
# @arg $3 string Output prefix.
# @exitcode 0 When status matches.
# @exitcode 1 On mismatch.
contract_assert_status() {
    local label=$1 expected=$2 prefix=$3 actual
    actual=$(cat "${prefix}.code")
    if [ "$actual" -ne "$expected" ]; then
        contract_fail "$label: expected exit=$expected, got $actual"
    fi
    printf '[contract] PASS %s (exit=%s)\n' "$label" "$actual"
}

[ -x "$PIXI_EDEN_CLI" ] || contract_fail "missing pixi-eden binary: $PIXI_EDEN_CLI"
[ -x "$EDEN_HOME_CLI" ] || contract_fail "missing eden-home binary: $EDEN_HOME_CLI"

# 1. help exits 0 with stdout only
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/help" "$WORK_ROOT/help/cwd" "$WORK_ROOT/help/res" --help
contract_assert_status "pixi-eden-help" 0 "$WORK_ROOT/help/res"
if [ ! -s "$WORK_ROOT/help/res.out" ] || [ -s "$WORK_ROOT/help/res.err" ]; then
    contract_fail "pixi-eden --help must write only to stdout"
fi

contract_invoke "$EDEN_HOME_CLI" "$WORK_ROOT/ho-help" "$WORK_ROOT/ho-help/cwd" "$WORK_ROOT/ho-help/res" --help
contract_assert_status "eden-home-help" 0 "$WORK_ROOT/ho-help/res"
if [ ! -s "$WORK_ROOT/ho-help/res.out" ] || [ -s "$WORK_ROOT/ho-help/res.err" ]; then
    contract_fail "eden-home --help must write only to stdout"
fi

# 2. unknown options exit 2 with stderr only
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/opt" "$WORK_ROOT/opt/cwd" "$WORK_ROOT/opt/res" install --unknown
contract_assert_status "pixi-eden-unknown-option" 2 "$WORK_ROOT/opt/res"
if [ -s "$WORK_ROOT/opt/res.out" ] || [ ! -s "$WORK_ROOT/opt/res.err" ]; then
    contract_fail "pixi-eden unknown option must write only to stderr"
fi

contract_invoke "$EDEN_HOME_CLI" "$WORK_ROOT/ho-opt" "$WORK_ROOT/ho-opt/cwd" "$WORK_ROOT/ho-opt/res" status --unknown
contract_assert_status "eden-home-unknown-option" 2 "$WORK_ROOT/ho-opt/res"
if [ -s "$WORK_ROOT/ho-opt/res.out" ] || [ ! -s "$WORK_ROOT/ho-opt/res.err" ]; then
    contract_fail "eden-home unknown option must write only to stderr"
fi

# 3. run without command exits 2 with empty stdout
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/run" "$WORK_ROOT/run/cwd" "$WORK_ROOT/run/res" run
contract_assert_status "run-no-command" 2 "$WORK_ROOT/run/res"
if [ -s "$WORK_ROOT/run/res.out" ]; then
    contract_fail "run without command must not print to stdout"
fi

# 4. generate direnv --force exits 2 without creating .envrc
mkdir -p "$WORK_ROOT/dirf/proj"
printf '[workspace]\nname = "demo"\nchannels = ["conda-forge"]\nplatforms = ["linux-64"]\n' >"$WORK_ROOT/dirf/proj/pixi.toml"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/dirf" "$WORK_ROOT/dirf/proj" "$WORK_ROOT/dirf/res" generate direnv --force
contract_assert_status "generate-direnv-force" 2 "$WORK_ROOT/dirf/res"
if [ -e "$WORK_ROOT/dirf/proj/.envrc" ]; then
    contract_fail "generate direnv --force must not create .envrc"
fi

# 5. shell without TTY exits 1 with empty stdout
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/sh" "$WORK_ROOT/sh/cwd" "$WORK_ROOT/sh/res" shell
contract_assert_status "shell-non-tty" 1 "$WORK_ROOT/sh/res"
if [ -s "$WORK_ROOT/sh/res.out" ]; then
    contract_fail "shell without TTY must not print to stdout"
fi

# 6. hook bash without installation exits 1 with empty stdout
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/hk" "$WORK_ROOT/hk/cwd" "$WORK_ROOT/hk/res" hook bash
contract_assert_status "hook-uninstalled" 1 "$WORK_ROOT/hk/res"
if [ -s "$WORK_ROOT/hk/res.out" ]; then
    contract_fail "hook failure must not emit partial stdout"
fi

# 7. generate direnv creates .envrc, preserves user lines, is idempotent, and protects unmanaged .envrc
mkdir -p "$WORK_ROOT/dir/proj"
printf '[workspace]\nname = "demo"\nchannels = ["conda-forge"]\nplatforms = ["linux-64"]\n' >"$WORK_ROOT/dir/proj/pixi.toml"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/dir" "$WORK_ROOT/dir/proj" "$WORK_ROOT/dir/res1" generate direnv
contract_assert_status "generate-direnv-initial" 0 "$WORK_ROOT/dir/res1"
printf '\n# custom user line\nexport CUSTOM_FLAG=1\n' >>"$WORK_ROOT/dir/proj/.envrc"
cp "$WORK_ROOT/dir/proj/.envrc" "$WORK_ROOT/dir/envrc.before"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/dir" "$WORK_ROOT/dir/proj" "$WORK_ROOT/dir/res2" generate direnv
contract_assert_status "generate-direnv-idempotent" 0 "$WORK_ROOT/dir/res2"
if ! cmp -s "$WORK_ROOT/dir/proj/.envrc" "$WORK_ROOT/dir/envrc.before"; then
    contract_fail "generate direnv must preserve user lines and be idempotent"
fi

mkdir -p "$WORK_ROOT/diru/proj"
printf '[workspace]\nname = "demo"\nchannels = ["conda-forge"]\nplatforms = ["linux-64"]\n' >"$WORK_ROOT/diru/proj/pixi.toml"
printf '# unmanaged\nexport KEEP=1\n' >"$WORK_ROOT/diru/proj/.envrc"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/diru" "$WORK_ROOT/diru/proj" "$WORK_ROOT/diru/res" generate direnv
contract_assert_status "generate-direnv-protect-unmanaged" 1 "$WORK_ROOT/diru/res"
if [ "$(cat "$WORK_ROOT/diru/proj/.envrc")" != $'# unmanaged\nexport KEEP=1' ]; then
    contract_fail "generate direnv modified unmanaged .envrc"
fi

# 8. generate dockerfile overwrite protection, --force one-generation backup, and .bak collision
mkdir -p "$WORK_ROOT/df/proj"
printf '[workspace]\nname = "demo"\nchannels = ["conda-forge"]\nplatforms = ["linux-64"]\n' >"$WORK_ROOT/df/proj/pixi.toml"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/df" "$WORK_ROOT/df/proj" "$WORK_ROOT/df/res1" generate dockerfile
contract_assert_status "generate-dockerfile-create" 0 "$WORK_ROOT/df/res1"
if [ ! -f "$WORK_ROOT/df/proj/Dockerfile" ] || [ ! -f "$WORK_ROOT/df/proj/.dockerignore" ]; then
    contract_fail "generate dockerfile must create Dockerfile and .dockerignore"
fi
printf '\n# user customization\n' >>"$WORK_ROOT/df/proj/Dockerfile"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/df" "$WORK_ROOT/df/proj" "$WORK_ROOT/df/res2" generate dockerfile
contract_assert_status "generate-dockerfile-protect-existing" 1 "$WORK_ROOT/df/res2"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/df" "$WORK_ROOT/df/proj" "$WORK_ROOT/df/res3" generate dockerfile --force
contract_assert_status "generate-dockerfile-force-backup" 0 "$WORK_ROOT/df/res3"
if [ ! -f "$WORK_ROOT/df/proj/Dockerfile.bak" ]; then
    contract_fail "generate dockerfile --force must create Dockerfile.bak"
fi
cp "$WORK_ROOT/df/proj/Dockerfile.bak" "$WORK_ROOT/df/Dockerfile.bak.before"
printf '\n# second customization\n' >>"$WORK_ROOT/df/proj/Dockerfile"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/df" "$WORK_ROOT/df/proj" "$WORK_ROOT/df/res4" generate dockerfile --force
contract_assert_status "generate-dockerfile-backup-collision" 1 "$WORK_ROOT/df/res4"
if ! cmp -s "$WORK_ROOT/df/proj/Dockerfile.bak" "$WORK_ROOT/df/Dockerfile.bak.before"; then
    contract_fail "generate dockerfile --force overwrote existing Dockerfile.bak"
fi

# 9. generate devcontainer creates expected files and protects existing files
mkdir -p "$WORK_ROOT/dc/proj"
printf '[workspace]\nname = "demo"\nchannels = ["conda-forge"]\nplatforms = ["linux-64"]\n' >"$WORK_ROOT/dc/proj/pixi.toml"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/dc" "$WORK_ROOT/dc/proj" "$WORK_ROOT/dc/res1" generate devcontainer
contract_assert_status "generate-devcontainer-create" 0 "$WORK_ROOT/dc/res1"
for rel in .devcontainer/devcontainer.json .devcontainer/compose.yaml .devcontainer/Dockerfile .devcontainer/postCreateCommand.sh .dockerignore; do
    if [ ! -f "$WORK_ROOT/dc/proj/$rel" ]; then
        contract_fail "generate devcontainer missing $rel"
    fi
done
printf '\n# user edit\n' >>"$WORK_ROOT/dc/proj/.devcontainer/compose.yaml"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/dc" "$WORK_ROOT/dc/proj" "$WORK_ROOT/dc/res2" generate devcontainer
contract_assert_status "generate-devcontainer-protect-existing" 1 "$WORK_ROOT/dc/res2"

# 10. unexpose refuses unmanaged destination without removing it
mkdir -p "$WORK_ROOT/unex/home"
printf 'keep-me\n' >"$WORK_ROOT/unex/home/unmanaged"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/unex" "$WORK_ROOT/unex/home" "$WORK_ROOT/unex/res" unexpose "$WORK_ROOT/unex/home/unmanaged"
contract_assert_status "unexpose-unmanaged" 1 "$WORK_ROOT/unex/res"
if [ ! -f "$WORK_ROOT/unex/home/unmanaged" ]; then
    contract_fail "unexpose removed unmanaged file"
fi

# 11. version and status succeed when uninstalled
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/ver" "$WORK_ROOT/ver/cwd" "$WORK_ROOT/ver/res" version
contract_assert_status "version-uninstalled" 0 "$WORK_ROOT/ver/res"
contract_invoke "$PIXI_EDEN_CLI" "$WORK_ROOT/st" "$WORK_ROOT/st/cwd" "$WORK_ROOT/st/res" status
contract_assert_status "status-uninstalled" 0 "$WORK_ROOT/st/res"
contract_invoke "$EDEN_HOME_CLI" "$WORK_ROOT/host" "$WORK_ROOT/host/cwd" "$WORK_ROOT/host/res" status
contract_assert_status "eden-home-status-uninitialized" 0 "$WORK_ROOT/host/res"

printf '[contract] ALL CLI CONTRACT CHECKS PASSED\n'
