#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
WORK_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/pixied-cutover-rollback.XXXXXX")
readonly WORK_ROOT

# @description Clean up temporary workspaces created by cutover and rollback verification.
# @exitcode 0 Always.
cutover_cleanup() {
    rm -rf -- "$WORK_ROOT"
}
trap cutover_cleanup EXIT

# @description Print an error and exit non-zero.
# @arg $1 string The error message.
# @stderr The error message.
# @exitcode 1 Always.
cutover_fail() {
    printf '[cutover-rollback] FAIL %s\n' "$1" >&2
    exit 1
}

# Build fresh release artifacts if not already built for this run.
bash "$ROOT/scripts/package-rust-release.sh" >/dev/null
readonly DIST="$ROOT/dist/rust"

# --- Part A: Clean fresh install via install-rust.sh ---
clean_home="$WORK_ROOT/clean-home"
mkdir -p "$clean_home"
env -i \
    HOME="$clean_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    PIXIED_RUST_RELEASE_BASE="file://$DIST" \
    bash "$ROOT/install-rust.sh"
if [ ! -x "$clean_home/.local/bin/pixi-eden" ] || [ ! -x "$clean_home/.local/bin/home-out" ]; then
    cutover_fail "install-rust.sh did not promote both binaries into clean home"
fi

env -i \
    HOME="$clean_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$clean_home/.local/bin/pixi-eden" install
env -i \
    HOME="$clean_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$clean_home/.local/bin/pixi-eden" status | grep -q "state: healthy"
env -i \
    HOME="$clean_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$clean_home/.local/bin/pixi-eden" run pixi --version | grep -q "pixi 0.87.0"
env -i \
    HOME="$clean_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$clean_home/.local/bin/pixi-eden" uninstall --yes
[ ! -e "$clean_home/.local/state/pixi-eden/state.json" ] ||
    cutover_fail "clean home uninstall left state.json behind"
printf '[cutover-rollback] PASS Part A: clean home fresh install & uninstall\n'

# --- Part B: Old Bash installation cutover without modifying Bash resources ---
cut_home="$WORK_ROOT/cutover-home"
mkdir -p \
    "$cut_home/.local/bin" \
    "$cut_home/.local/share/pixied" \
    "$cut_home/.config/pixied" \
    "$cut_home/.local/state/pixied/release-store"
cp "$ROOT/bin/pixied" "$cut_home/.local/bin/pixied"
cp -r "$ROOT/lib" "$cut_home/.local/lib"
chmod 0755 "$cut_home/.local/bin/pixied"
printf 'legacy-data\n' >"$cut_home/.local/share/pixied/marker"
printf 'legacy-config\n' >"$cut_home/.config/pixied/runtime-hook.bash"
printf 'legacy-state\n' >"$cut_home/.local/state/pixied/state.env"
printf 'legacy-release\n' >"$cut_home/.local/state/pixied/release-store/v0.9.0"
printf 'legacy-exposure\n' >"$cut_home/.local/bin/.tool.pixied-exposure"
cat >"$cut_home/.bashrc" <<'EOF'
# existing user bashrc
if [ -x "$HOME/.local/bin/pixied" ]; then
    eval "$("$HOME/.local/bin/pixied" hook bash)"
fi
EOF
cp "$cut_home/.bashrc" "$WORK_ROOT/bashrc.before-cutover"

sha256sum \
    "$cut_home/.local/bin/pixied" \
    "$cut_home/.local/share/pixied/marker" \
    "$cut_home/.config/pixied/runtime-hook.bash" \
    "$cut_home/.local/state/pixied/state.env" \
    "$cut_home/.local/state/pixied/release-store/v0.9.0" \
    "$cut_home/.local/bin/.tool.pixied-exposure" \
    "$cut_home/.bashrc" >"$WORK_ROOT/old-bash.sha256"

env -i \
    HOME="$cut_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    PIXIED_RUST_RELEASE_BASE="file://$DIST" \
    bash "$ROOT/install-rust.sh"

env -i \
    HOME="$cut_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$cut_home/.local/bin/pixi-eden" install 2>"$WORK_ROOT/cutover-install.err"
grep -q "old Bash installation detected" "$WORK_ROOT/cutover-install.err" ||
    cutover_fail "expected old Bash installation warning on stderr"
grep -q "old Bash launcher remains" "$WORK_ROOT/cutover-install.err" ||
    cutover_fail "expected old Bash launcher warning on stderr"

# Verify installer did not modify ANY old Bash resource or .bashrc
sha256sum -c "$WORK_ROOT/old-bash.sha256" >/dev/null ||
    cutover_fail "Rust install modified an old Bash resource or .bashrc"

# User performs documented cutover in .bashrc and verifies Rust runtime
cat >"$cut_home/.bashrc" <<'EOF'
# cutover to Rust PixiEden
if [ -x "$HOME/.local/bin/pixi-eden" ]; then
    eval "$("$HOME/.local/bin/pixi-eden" hook bash)"
fi
EOF
bash_hook=$(env -i \
    HOME="$cut_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$cut_home/.local/bin/pixi-eden" hook bash)
env -i \
    HOME="$cut_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    bash -c "$bash_hook; pixi --version" | grep -q "pixi 0.87.0"
printf '[cutover-rollback] PASS Part B: old Bash cutover preserves all legacy resources\n'

# --- Part C: Rollback to old Bash installation ---
cp "$WORK_ROOT/bashrc.before-cutover" "$cut_home/.bashrc"
env -i \
    HOME="$cut_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$cut_home/.local/bin/pixi-eden" uninstall --yes
[ ! -e "$cut_home/.local/bin/pixi-eden" ] ||
    cutover_fail "Rust uninstall did not remove pixi-eden launcher"
[ ! -e "$cut_home/.local/state/pixi-eden" ] ||
    cutover_fail "Rust uninstall did not clean pixi-eden state root"

# All old Bash resources and restored .bashrc must match original hashes identically
sha256sum -c "$WORK_ROOT/old-bash.sha256" >/dev/null ||
    cutover_fail "rollback verification failed: old Bash resources changed"

# Old Bash CLI remains executable and functional
env -i \
    HOME="$cut_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    PIXIED_WSL=0 \
    "$cut_home/.local/bin/pixied" version | grep -q "pixied"
printf '[cutover-rollback] PASS Part C: rollback restores Bash hook and preserves Bash state\n'
