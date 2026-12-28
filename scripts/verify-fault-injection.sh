#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
WORK_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/pixi-eden-fault-injection.XXXXXX")
readonly WORK_ROOT

# @description Clean up temporary workspaces created by fault-injection verification.
# @exitcode 0 Always.
fault_cleanup() {
    rm -rf -- "$WORK_ROOT"
}
trap fault_cleanup EXIT

# @description Print a fault-injection failure message and exit non-zero.
# @arg $1 string The failure message.
# @stderr The failure message.
# @exitcode 1 Always.
fault_fail() {
    printf '[fault-injection] FAIL %s\n' "$1" >&2
    exit 1
}

# 1. Run workspace unit and fault-injection tests
cargo test --manifest-path "$ROOT/Cargo.toml" --workspace </dev/null >/dev/null
printf '[fault-injection] PASS 1: workspace unit & fault-injection tests\n'

bash "$ROOT/scripts/package-release.sh" >/dev/null
readonly DIST="$ROOT/dist"

# 2. Installer checksum mismatch stops before promoting either binary
bad_dist="$WORK_ROOT/bad-dist"
cp -r "$DIST" "$bad_dist"
printf 'corrupted-bytes' >>"$bad_dist/pixi-eden-x86_64-unknown-linux-gnu"
bad_home="$WORK_ROOT/bad-home"
mkdir -p "$bad_home"
if env -i \
    HOME="$bad_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    PIXI_EDEN_RELEASE_BASE="file://$bad_dist" \
    bash "$ROOT/install.sh" >/dev/null 2>&1; then
    fault_fail "install.sh accepted a corrupted checksum"
fi
if [ -e "$bad_home/.local/bin/pixi-eden" ] || [ -e "$bad_home/.local/bin/eden-home" ]; then
    fault_fail "checksum mismatch left promoted binary behind"
fi
printf '[fault-injection] PASS 2: installer checksum mismatch leaves destination clean\n'

# 3. Installer mid-promotion failure preserves existing file and leaves no partial first binary
mid_home="$WORK_ROOT/mid-home"
mkdir -p "$mid_home/.local/bin"
printf 'keep-existing-eden-home\n' >"$mid_home/.local/bin/eden-home"
if env -i \
    HOME="$mid_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    PIXI_EDEN_RELEASE_BASE="file://$DIST" \
    bash "$ROOT/install.sh" >/dev/null 2>&1; then
    fault_fail "install.sh overwrote existing eden-home destination"
fi
[ ! -e "$mid_home/.local/bin/pixi-eden" ] ||
    fault_fail "mid-promotion collision left pixi-eden behind"
[ "$(cat "$mid_home/.local/bin/eden-home")" = "keep-existing-eden-home" ] ||
    fault_fail "mid-promotion collision altered existing eden-home"
printf '[fault-injection] PASS 3: installer destination collision rolls back cleanly\n'

# 4. Corrupted state fails closed on hook/status/uninstall
corrupt_home="$WORK_ROOT/corrupt-home"
mkdir -p "$corrupt_home/.local/state/pixi-eden"
printf '{broken-state' >"$corrupt_home/.local/state/pixi-eden/state.json"
rust_bin="$ROOT/target/release/pixi-eden"
env -i HOME="$corrupt_home" PATH="/usr/bin:/bin" "$rust_bin" status | grep -q "state: invalid" ||
    fault_fail "status did not report invalid state"
if env -i HOME="$corrupt_home" PATH="/usr/bin:/bin" "$rust_bin" hook bash >"$WORK_ROOT/corrupt.hook" 2>/dev/null; then
    fault_fail "hook succeeded on corrupted state"
fi
[ ! -s "$WORK_ROOT/corrupt.hook" ] ||
    fault_fail "hook emitted partial stdout on corrupted state"
if env -i HOME="$corrupt_home" PATH="/usr/bin:/bin" "$rust_bin" uninstall --yes >/dev/null 2>&1; then
    fault_fail "uninstall succeeded on corrupted state"
fi
[ -f "$corrupt_home/.local/state/pixi-eden/state.json" ] ||
    fault_fail "uninstall removed corrupted state file"
printf '[fault-injection] PASS 4: corrupted state fails closed across hook/status/uninstall\n'

# 5. Live install fault checks: active runtime, lease classification, modified artifact protection
live_home="$WORK_ROOT/live-home"
mkdir -p "$live_home"
env -i \
    HOME="$live_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    PIXI_EDEN_RELEASE_BASE="file://$DIST" \
    bash "$ROOT/install.sh" >/dev/null
env -i \
    HOME="$live_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$live_home/.local/bin/pixi-eden" install >/dev/null

if env -i \
    HOME="$live_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    PIXI_EDEN_ACTIVE_RUNTIME=1 \
    "$live_home/.local/bin/pixi-eden" uninstall --yes >/dev/null 2>&1; then
    fault_fail "uninstall succeeded inside active runtime"
fi
if env -i \
    HOME="$live_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    PIXI_EDEN_ACTIVE_RUNTIME=1 \
    "$live_home/.local/bin/pixi-eden" install --reinstall-mode initialize --confirm-initialize >/dev/null 2>&1; then
    fault_fail "initialize succeeded inside active runtime"
fi

lease_dir="$live_home/.local/state/pixi-eden/leases"
mkdir -p "$lease_dir"
boot_id=$(cat /proc/sys/kernel/random/boot_id)
machine_id=$(python3 -c "import json; print(json.load(open('$live_home/.local/state/pixi-eden/state.json'))['machine_id'])")
uid=$(id -u)
cat >"$lease_dir/lease-unknown-1.json" <<EOF
{"lease_id":"lease-unknown-1","kind":"run","machine_id":"$machine_id","pid":999999,"boot_id":"different-boot","process_start_ticks":1,"generation":1,"owner_uid":$uid,"acquired_unix_ms":1}
EOF
if env -i HOME="$live_home" PATH="/usr/bin:/bin" \
    "$live_home/.local/bin/pixi-eden" uninstall --yes --force-stale-lease lease-unknown-1 >/dev/null 2>&1; then
    fault_fail "unknown lease was removed by --force-stale-lease"
fi
rm -f "$lease_dir/lease-unknown-1.json"

cat >"$lease_dir/lease-stale-1.json" <<EOF
{"lease_id":"lease-stale-1","kind":"shell","machine_id":"$machine_id","pid":999999999,"boot_id":"$boot_id","process_start_ticks":1,"generation":1,"owner_uid":$uid,"acquired_unix_ms":1}
EOF
if env -i HOME="$live_home" PATH="/usr/bin:/bin" \
    "$live_home/.local/bin/pixi-eden" uninstall --yes >/dev/null 2>&1; then
    fault_fail "uninstall ignored stale lease without explicit recovery"
fi

runtime_json="$live_home/.config/pixi-eden/runtime.json"
cp "$runtime_json" "$WORK_ROOT/runtime.json.orig"
printf '\n# modified\n' >>"$runtime_json"
if env -i HOME="$live_home" PATH="/usr/bin:/bin" \
    "$live_home/.local/bin/pixi-eden" uninstall --yes --force-stale-lease lease-stale-1 >/dev/null 2>&1; then
    fault_fail "uninstall deleted modified managed artifact"
fi
grep -q '# modified' "$runtime_json" ||
    fault_fail "modified runtime.json was lost during rejected uninstall"
mv "$WORK_ROOT/runtime.json.orig" "$runtime_json"

env -i HOME="$live_home" PATH="/usr/bin:/bin" \
    "$live_home/.local/bin/pixi-eden" uninstall --yes --force-stale-lease lease-stale-1 >/dev/null
[ ! -e "$live_home/.local/state/pixi-eden/state.json" ] ||
    fault_fail "uninstall after explicit stale lease recovery left state.json behind"
printf '[fault-injection] PASS 5: active runtime, lease classification, and modified artifact protections\n'
printf '[fault-injection] ALL FAULT-INJECTION CHECKS PASSED\n'
