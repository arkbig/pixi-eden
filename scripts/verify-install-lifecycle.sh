#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
readonly TARGET="${CARGO_BUILD_TARGET:-x86_64-unknown-linux-gnu}"
readonly DIST="$ROOT/dist"
WORK_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/pixi-eden-lifecycle.XXXXXX")
readonly WORK_ROOT
readonly ACCOUNT_HOME="$WORK_ROOT/home"
readonly COMMAND_BIN="$ACCOUNT_HOME/.local/bin"
readonly DATA_DIR="$ACCOUNT_HOME/.local/share/pixi-eden"

# @description Remove the temporary workspace.
# @exitcode 0 Always.
lifecycle_cleanup() {
    rm -rf -- "$WORK_ROOT"
}
trap lifecycle_cleanup EXIT

# @description Print a failure message and exit non-zero.
# @arg $1 string The failure message.
# @stderr The failure message.
# @exitcode 1 Always.
lifecycle_fail() {
    printf '[lifecycle] FAIL %s\n' "$1" >&2
    exit 1
}

# @description Print the name of a verified step.
# @arg $1 string The step name.
# @stdout The step name.
# @exitcode 0 Always.
lifecycle_pass() {
    printf '[lifecycle] PASS %s\n' "$1"
}

# @description Run a command with only the isolated home in its environment.
# @arg $@ string The command, optionally preceded by variable assignments.
# @exitcode * The status of the command.
lifecycle_run() {
    env -i \
        HOME="$ACCOUNT_HOME" \
        PATH="$COMMAND_BIN:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
        "$@" </dev/null
}

# @description Assert that a command prints a fixed string.
# @arg $1 string The expected string.
# @arg $@ string The command.
# @exitcode 0 When the command succeeds and prints the string.
# @exitcode 1 Otherwise.
lifecycle_expect() {
    local expected=$1 output
    shift
    output=$(lifecycle_run "$@" 2>&1) || lifecycle_fail "'$*' failed: $output"
    [[ $output = *"$expected"* ]] ||
        lifecycle_fail "'$*' did not print '$expected': $output"
}

# @description Run the installer against a directory of release artifacts.
# @arg $1 string The directory.
# @exitcode 0 When the installer succeeds.
# @exitcode 1 When it fails.
lifecycle_install_binaries() {
    lifecycle_run PIXI_EDEN_RELEASE_BASE="file://$1" bash "$ROOT/install.sh" >/dev/null ||
        lifecycle_fail "install.sh failed with $1"
}

# @description Create a release whose binaries report another version.
# @arg $1 string The directory to create.
# @exitcode 0 When the release is complete.
lifecycle_make_update() {
    local name
    cp -r -- "$DIST" "$1"
    for name in pixi-eden eden-home; do
        # A replacement of the same length keeps the executable intact.
        LC_ALL=C sed -i "s/${VERSION//./\\.}/$UPDATE_VERSION/g" "$1/$name-$TARGET"
        (cd "$1" && sha256sum "$name-$TARGET" >"$name-$TARGET.sha256")
        [ "$("$1/$name-$TARGET" --version)" = "$name $UPDATE_VERSION" ] ||
            lifecycle_fail "could not prepare another version of $name"
    done
}

[ -x "$DIST/pixi-eden-$TARGET" ] ||
    lifecycle_fail 'dist is missing; run scripts/package-release.sh first'
VERSION=$("$DIST/pixi-eden-$TARGET" --version | cut -d ' ' -f 2)
readonly VERSION
readonly UPDATE_VERSION="$(((${VERSION:0:1} + 1) % 10))${VERSION:1}"
command -v zsh >/dev/null 2>&1 || lifecycle_fail 'zsh is required'
mkdir -p "$ACCOUNT_HOME"
printf '# my bashrc\n' >"$ACCOUNT_HOME/.bashrc"

lifecycle_install_binaries "$DIST"
lifecycle_expect 'local payload: not installed' pixi-eden version
lifecycle_run pixi-eden install >/dev/null
lifecycle_expect 'state: healthy' pixi-eden status
lifecycle_expect 'pixi 0.' pixi-eden run pixi --version
lifecycle_pass 'a fresh installation provides the runtime'

for shell in bash zsh; do
    # shellcheck disable=SC2016 # The inner shell expands these.
    lifecycle_expect "$DATA_DIR/pixi/bin/pixi" "$shell" -c \
        'eval "$(pixi-eden hook "$1")"; command -v pixi' "$shell" "$shell"
done
lifecycle_pass 'the hooks activate the runtime'

lifecycle_install_binaries "$DIST"
lifecycle_expect 'already up to date' pixi-eden install --reinstall-mode merge
lifecycle_pass 'installing the same release again changes nothing'

lifecycle_make_update "$WORK_ROOT/update"
lifecycle_install_binaries "$WORK_ROOT/update"
lifecycle_expect 'pixi 0.' pixi-eden run pixi --version
lifecycle_expect "pixi-eden $UPDATE_VERSION" pixi-eden --version
lifecycle_expect 'install --reinstall-mode merge' pixi-eden status
lifecycle_run pixi-eden install --reinstall-mode merge >/dev/null
cmp -s "$DATA_DIR/bin/pixi-eden" "$WORK_ROOT/update/pixi-eden-$TARGET" ||
    lifecycle_fail 'merge did not update the payload'
lifecycle_expect 'generation: 2' pixi-eden status
lifecycle_expect "local payload: $UPDATE_VERSION" pixi-eden version
lifecycle_pass 'an update keeps the runtime usable and is completed by merge'

printf 'changed' >>"$DATA_DIR/bin/direnv"
rm -- "$ACCOUNT_HOME/.config/pixi-eden/runtime.json"
if lifecycle_run pixi-eden install --reinstall-mode merge >/dev/null 2>&1; then
    lifecycle_fail 'merge accepted changed files'
fi
lifecycle_run pixi-eden install --reinstall-mode initialize --confirm-initialize >/dev/null
lifecycle_expect 'state: healthy' pixi-eden status
lifecycle_pass 'initialize repairs changed and missing files'

lifecycle_run pixi-eden uninstall --yes >/dev/null
remaining=$(cd "$ACCOUNT_HOME" && find . ! -type d | sort)
[ "$remaining" = $'./.bashrc\n./.local/bin/eden-home' ] ||
    lifecycle_fail "uninstall left unexpected files: $remaining"
[ "$(cat "$ACCOUNT_HOME/.bashrc")" = '# my bashrc' ] ||
    lifecycle_fail 'the shell startup file changed'
lifecycle_pass 'uninstall removes everything it installed and nothing else'

lifecycle_install_binaries "$DIST"
lifecycle_run pixi-eden install >/dev/null
lifecycle_expect 'state: healthy' pixi-eden status
lifecycle_pass 'the runtime can be installed again'

lifecycle_install_binaries "$WORK_ROOT/update"
lifecycle_run pixi-eden uninstall --yes >/dev/null ||
    lifecycle_fail 'uninstall failed after an update that merge had not completed'
remaining=$(cd "$ACCOUNT_HOME" && find . ! -type d | sort)
[ "$remaining" = $'./.bashrc\n./.local/bin/eden-home' ] ||
    lifecycle_fail "uninstall after an update left unexpected files: $remaining"
lifecycle_pass 'uninstall works between an update and merge'
printf '[lifecycle] ALL INSTALL LIFECYCLE CHECKS PASSED\n'
