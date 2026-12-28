#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
WORK_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/pixi-eden-cutover-rollback.XXXXXX")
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

bash "$ROOT/scripts/package-release.sh" >/dev/null
readonly DIST="$ROOT/dist"

# Part A: Clean fresh install via install.sh
clean_home="$WORK_ROOT/clean-home"
mkdir -p "$clean_home"
env -i \
    HOME="$clean_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    PIXI_EDEN_RELEASE_BASE="file://$DIST" \
    bash "$ROOT/install.sh"
if [ ! -x "$clean_home/.local/bin/pixi-eden" ] || [ ! -x "$clean_home/.local/bin/eden-home" ]; then
    cutover_fail "install.sh did not promote both binaries into clean home"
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

# Part B: Legacy Bash installation fixture cutover without modifying legacy resources
cut_home="$WORK_ROOT/cutover-home"
mkdir -p \
    "$cut_home/.local/bin" \
    "$cut_home/.local/share/pixied" \
    "$cut_home/.config/pixied" \
    "$cut_home/.local/state/pixied/release-store"
cat >"$cut_home/.local/bin/pixied" <<'EOF'
#!/usr/bin/env bash
printf 'pixied 0.9.0-legacy\n'
EOF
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
    PIXI_EDEN_RELEASE_BASE="file://$DIST" \
    bash "$ROOT/install.sh"

env -i \
    HOME="$cut_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$cut_home/.local/bin/pixi-eden" install 2>"$WORK_ROOT/cutover-install.err"
grep -q "old Bash installation detected" "$WORK_ROOT/cutover-install.err" ||
    cutover_fail "expected old Bash installation warning on stderr"
grep -q "old Bash launcher remains" "$WORK_ROOT/cutover-install.err" ||
    cutover_fail "expected old Bash launcher warning on stderr"

sha256sum -c "$WORK_ROOT/old-bash.sha256" >/dev/null ||
    cutover_fail "Rust install modified a legacy Bash resource or .bashrc"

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
printf '[cutover-rollback] PASS Part B: legacy Bash cutover preserves all legacy resources\n'

# Part C: Rollback to legacy Bash installation
cp "$WORK_ROOT/bashrc.before-cutover" "$cut_home/.bashrc"
env -i \
    HOME="$cut_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$cut_home/.local/bin/pixi-eden" uninstall --yes
[ ! -e "$cut_home/.local/bin/pixi-eden" ] ||
    cutover_fail "Rust uninstall did not remove pixi-eden launcher"
[ ! -e "$cut_home/.local/state/pixi-eden" ] ||
    cutover_fail "Rust uninstall did not clean pixi-eden state root"

sha256sum -c "$WORK_ROOT/old-bash.sha256" >/dev/null ||
    cutover_fail "rollback verification failed: legacy Bash resources changed"

env -i \
    HOME="$cut_home" \
    PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$cut_home/.local/bin/pixied" version | grep -q "pixied"
printf '[cutover-rollback] PASS Part C: rollback restores legacy hook and preserves legacy state\n'
