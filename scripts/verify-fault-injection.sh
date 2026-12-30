#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
readonly TARGET="${CARGO_BUILD_TARGET:-x86_64-unknown-linux-gnu}"
readonly DIST="$ROOT/dist"
WORK_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/pixi-eden-fault-injection.XXXXXX")
readonly WORK_ROOT

# @description Remove the temporary workspace.
# @exitcode 0 Always.
fault_cleanup() {
    rm -rf -- "$WORK_ROOT"
}
trap fault_cleanup EXIT

# @description Print a failure message and exit non-zero.
# @arg $1 string The failure message.
# @stderr The failure message.
# @exitcode 1 Always.
fault_fail() {
    printf '[fault-injection] FAIL %s\n' "$1" >&2
    exit 1
}

# @description Print the name of a verified step.
# @arg $1 string The step name.
# @stdout The step name.
# @exitcode 0 Always.
fault_pass() {
    printf '[fault-injection] PASS %s\n' "$1"
}

# @description Run a command with only an isolated home in its environment.
# @arg $1 string The home directory.
# @arg $@ string The command, optionally preceded by variable assignments.
# @exitcode * The status of the command.
fault_run() {
    local home=$1
    shift
    env -i \
        HOME="$home" \
        PATH="$home/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
        "$@" </dev/null
}

# @description Assert that a command fails with an expected reason.
# @arg $1 string A fixed string expected in the error output.
# @arg $2 string The home directory.
# @arg $@ string The command.
# @exitcode 0 When the command fails for that reason without printing to stdout.
# @exitcode 1 Otherwise.
fault_refused() {
    local reason=$1
    shift
    if fault_run "$@" >"$WORK_ROOT/out" 2>"$WORK_ROOT/err"; then
        fault_fail "'${*:2}' succeeded instead of reporting '$reason'"
    fi
    grep -qF -- "$reason" "$WORK_ROOT/err" ||
        fault_fail "'${*:2}' did not report '$reason': $(cat "$WORK_ROOT/err")"
    [ ! -s "$WORK_ROOT/out" ] || fault_fail "'${*:2}' printed to stdout despite failing"
}

# @description Print a digest of every file below a directory.
# @arg $1 string The directory.
# @stdout The digest.
# @exitcode 0 Always.
fault_snapshot() {
    (cd "$1" && find . ! -type d -exec sha256sum {} + | sort | sha256sum)
}

# @description Write a lease of a process that does not run here.
# @arg $1 string The installation's state directory.
# @arg $2 string The lease ID.
# @arg $3 string The process field to override.
# @arg $4 string The value of that field.
# @exitcode 0 When the lease is written.
fault_write_lease() {
    python3 - "$@" <<'PY'
import json, os, sys
state_dir, lease_id, field, value = sys.argv[1:]
state = json.load(open(f"{state_dir}/state.json"))
process = {
    "host": open("/etc/machine-id").read().strip(),
    "boot_id": open("/proc/sys/kernel/random/boot_id").read().strip(),
    "pid_namespace": os.readlink("/proc/self/ns/pid"),
    "pid": 999999999,
    "start_ticks": 1,
}
process[field] = int(value) if value.isdigit() else value
lease = {
    "lease_id": lease_id,
    "kind": "run",
    "machine_id": state["machine_id"],
    "process": process,
    "generation": state["generation"],
    "owner_uid": os.getuid(),
    "acquired_unix_ms": 1,
}
with open(f"{state_dir}/leases/{lease_id}.json", "w") as output:
    json.dump(lease, output)
PY
}

# @description Verify that the installer changes nothing when a release or destination is bad.
# @exitcode 0 When every fault is refused.
# @exitcode 1 Otherwise.
fault_check_installer() {
    local home="$WORK_ROOT/installer" bin="$WORK_ROOT/installer/.local/bin" before attempt next
    local eden_home="eden-home-$TARGET"
    mkdir -p "$home"

    cp -r -- "$DIST" "$WORK_ROOT/corrupt"
    printf 'corrupt' >>"$WORK_ROOT/corrupt/$eden_home"
    fault_refused 'checksum mismatch' "$home" \
        PIXI_EDEN_RELEASE_BASE="file://$WORK_ROOT/corrupt" bash "$ROOT/install.sh"

    cp -r -- "$DIST" "$WORK_ROOT/mismatch"
    printf '#!/bin/sh\necho eden-home 0.0.0\n' >"$WORK_ROOT/mismatch/$eden_home"
    (cd "$WORK_ROOT/mismatch" && sha256sum "$eden_home" >"$eden_home.sha256")
    fault_refused 'does not provide eden-home' "$home" \
        PIXI_EDEN_RELEASE_BASE="file://$WORK_ROOT/mismatch" bash "$ROOT/install.sh"
    if [ -e "$bin/pixi-eden" ] || [ -e "$bin/eden-home" ]; then
        fault_fail 'a rejected release left a binary behind'
    fi
    fault_pass 'the installer rejects corrupt and inconsistent releases'

    mkdir -p "$bin"
    printf 'not eden-home\n' >"$bin/eden-home"
    before=$(fault_snapshot "$home")
    fault_refused 'is not eden-home' "$home" \
        PIXI_EDEN_RELEASE_BASE="file://$DIST" bash "$ROOT/install.sh"
    [ "$(fault_snapshot "$home")" = "$before" ] ||
        fault_fail 'the installer changed files despite a foreign destination'
    rm -- "$bin/eden-home"
    fault_pass 'the installer refuses to replace a foreign file'

    for attempt in first repeated; do
        next=$(fault_run "$home" PIXI_EDEN_RELEASE_BASE="file://$DIST" bash "$ROOT/install.sh" |
            grep '^Next: ')
        [[ $next = */pixi-eden\ install ]] ||
            fault_fail "the $attempt run of the installer recommends a wrong command: $next"
    done
    before=$(fault_snapshot "$home")
    mkdir "$WORK_ROOT/fake-bin"
    cat >"$WORK_ROOT/fake-bin/mv" <<'MV'
#!/bin/sh
case "$*" in
*.previous*) ;;
*/eden-home) exit 1 ;;
esac
exec /usr/bin/mv "$@"
MV
    chmod 0755 "$WORK_ROOT/fake-bin/mv"
    cp -r -- "$DIST" "$WORK_ROOT/update"
    printf 'update' >>"$WORK_ROOT/update/pixi-eden-$TARGET"
    (cd "$WORK_ROOT/update" && sha256sum "pixi-eden-$TARGET" >"pixi-eden-$TARGET.sha256")
    if fault_run "$home" PATH="$WORK_ROOT/fake-bin:/usr/bin:/bin" \
        PIXI_EDEN_RELEASE_BASE="file://$WORK_ROOT/update" bash "$ROOT/install.sh" >/dev/null 2>&1; then
        fault_fail 'the installer ignored a failed publication'
    fi
    [ "$(fault_snapshot "$home")" = "$before" ] ||
        fault_fail 'a failed update did not restore the previous binaries'
    fault_pass 'a failed update restores the previous binaries'
}

# @description Verify that no command acts on an unreadable state.
# @exitcode 0 When every command fails without changing it.
# @exitcode 1 Otherwise.
fault_check_corrupt_state() {
    local home="$WORK_ROOT/corrupt-state" program="$DIST/pixi-eden-$TARGET" output before
    mkdir -p "$home/.local/state/pixi-eden"
    printf '{broken' >"$home/.local/state/pixi-eden/state.json"
    before=$(fault_snapshot "$home")
    output=$(fault_run "$home" "$program" status)
    [[ $output = *'state: invalid'* ]] || fault_fail 'status did not report the invalid state'
    fault_refused 'state.json' "$home" "$program" hook bash
    fault_refused 'state.json' "$home" "$program" run true
    fault_refused 'state.json' "$home" "$program" uninstall --yes
    fault_refused 'state.json' "$home" "$program" install --reinstall-mode merge
    [ "$(fault_snapshot "$home")" = "$before" ] || fault_fail 'a command changed the invalid state'
    fault_pass 'an invalid state stops every command'
}

# @description Verify what blocks the removal of an installed runtime and how to recover.
# @exitcode 0 When only a safe removal succeeds.
# @exitcode 1 Otherwise.
fault_check_removal() {
    local home="$WORK_ROOT/removal" state_dir="$WORK_ROOT/removal/.local/state/pixi-eden"
    local artifact="$WORK_ROOT/removal/.config/pixi-eden/runtime.json" before lease field
    mkdir -p "$home"
    fault_run "$home" PIXI_EDEN_RELEASE_BASE="file://$DIST" bash "$ROOT/install.sh" >/dev/null
    fault_run "$home" pixi-eden install >/dev/null

    fault_refused 'from an active PixiEden runtime' "$home" \
        PIXI_EDEN_ACTIVE_RUNTIME=1 pixi-eden uninstall --yes
    fault_refused 'from an active PixiEden runtime' "$home" \
        PIXI_EDEN_ACTIVE_RUNTIME=1 pixi-eden install --reinstall-mode initialize --confirm-initialize
    fault_refused 'still in use' "$home" \
        pixi-eden run env -u PIXI_EDEN_ACTIVE_RUNTIME pixi-eden uninstall --yes
    fault_pass 'a running command blocks removal'

    cp -- "$artifact" "$WORK_ROOT/runtime.json"
    printf 'changed' >>"$artifact"
    before=$(fault_snapshot "$home/.local/share")
    fault_refused 'runtime.json' "$home" pixi-eden uninstall --yes
    [ "$(fault_snapshot "$home/.local/share")" = "$before" ] ||
        fault_fail 'uninstall removed files before finding a changed one'
    cp -- "$WORK_ROOT/runtime.json" "$artifact"
    fault_pass 'a changed file stops uninstall before anything is removed'

    for field in host pid_namespace; do
        lease="lease-other-$field"
        fault_write_lease "$state_dir" "$lease" "$field" other
        fault_refused "--force-stale-lease $lease" "$home" pixi-eden uninstall --yes
    done
    fault_run "$home" pixi-eden install --reinstall-mode merge --yes \
        --force-stale-lease lease-other-host --force-stale-lease lease-other-pid_namespace >/dev/null
    for field in host pid_namespace; do
        [ ! -e "$state_dir/leases/lease-other-$field.json" ] ||
            fault_fail "the lease with another $field was not recovered"
    done
    fault_pass 'a lease of another host or container needs explicit recovery'

    fault_write_lease "$state_dir" lease-exited pid 999999999
    fault_write_lease "$state_dir" lease-previous-boot boot_id previous
    fault_run "$home" pixi-eden uninstall --yes >/dev/null
    [ ! -e "$state_dir" ] || fault_fail 'uninstall left its state behind'
    fault_pass 'leases of exited processes and earlier boots do not block removal'
}

[ -x "$DIST/pixi-eden-$TARGET" ] ||
    fault_fail 'dist is missing; run scripts/package-release.sh first'
fault_check_installer
fault_check_corrupt_state
fault_check_removal
printf '[fault-injection] ALL FAULT-INJECTION CHECKS PASSED\n'
