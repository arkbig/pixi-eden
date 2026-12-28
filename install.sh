#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

readonly PIXI_EDEN_VERSION="${PIXI_EDEN_VERSION:-${PIXIED_RUST_VERSION:-0.10.0}}"
readonly PIXI_EDEN_RELEASE_BASE="${PIXI_EDEN_RELEASE_BASE:-${PIXIED_RUST_RELEASE_BASE:-https://github.com/arkbig/pixied/releases/download/v${PIXI_EDEN_VERSION}}}"
readonly PIXI_EDEN_TEMP_ROOT="${TMPDIR:-/tmp}/pixi-eden-install.$$"
PIXI_EDEN_ARCH="$(uname -m)"
readonly PIXI_EDEN_ARCH
INSTALL_COMPLETE=0
INSTALL_STAGE=()
INSTALL_PROMOTED=()
INSTALL_PROMOTED_INODES=()

# @description Print an installer error and terminate.
# @arg $1 string The error message.
# @stderr The formatted installer error.
# @exitcode 1 Always.
install_die() {
    printf '[pixi-eden-install] ERROR %s\n' "$1" >&2
    exit 1
}

# @description Download a release artifact with curl.
# @arg $1 string The artifact name.
# @stdout The downloaded file path.
# @exitcode 0 When the download succeeds.
# @exitcode 1 When curl fails.
install_download() {
    local name=$1 destination="$PIXI_EDEN_TEMP_ROOT/$1"
    curl -fsSL \
        "${PIXI_EDEN_RELEASE_BASE}/${name}" \
        -o "$destination"
    printf '%s\n' "$destination"
}

# @description Verify an artifact against its release checksum file.
# @arg $1 string The artifact path.
# @arg $2 string The checksum file path.
# @exitcode 0 When the checksum matches.
# @exitcode 1 When verification fails.
install_verify_checksum() {
    local artifact=$1 checksum=$2
    (
        cd "$(dirname "$artifact")"
        sha256sum -c "$checksum"
    )
}

# @description Stage a verified binary in the managed bin directory.
# @arg $1 string The verified source path.
# @arg $2 string The final destination path.
# @set INSTALL_STAGE Adds the staged path.
# @exitcode 0 When staging succeeds.
# @exitcode 1 When the destination cannot be safely staged.
install_stage() {
    local source=$1 destination=$2 temporary
    if [ -e "$destination" ] || [ -L "$destination" ]; then
        install_die "destination already exists: $destination"
    fi
    temporary="${destination}.tmp.$$"
    cp "$source" "$temporary"
    chmod 0755 "$temporary"
    INSTALL_STAGE+=("$temporary")
}

# @description Atomically publish one staged binary and track its inode for rollback.
# @arg $1 string The staged source path.
# @arg $2 string The destination path.
# @set INSTALL_PROMOTED Adds the promoted destination path.
# @set INSTALL_PROMOTED_INODES Adds the promoted inode identifier.
# @exitcode 0 When publication succeeds.
# @exitcode 1 When the destination cannot be safely published.
install_promote() {
    local source=$1 destination=$2 inode
    inode=$(stat -c '%d:%i' "$source")
    ln -- "$source" "$destination"
    INSTALL_PROMOTED+=("$destination")
    INSTALL_PROMOTED_INODES+=("$inode")
    [ "$(stat -c '%d:%i' "$destination")" = "$inode" ] ||
        install_die "destination inode changed during promotion: $destination"
}

# @description Determine the release target tuple for the current host.
# @stdout The target tuple.
# @exitcode 0 On supported x86_64 Linux.
# @exitcode 1 On an unsupported OS or CPU.
install_target() {
    [ "$(uname -s)" = Linux ] ||
        install_die "only x86_64 Linux is supported"
    case "$PIXI_EDEN_ARCH" in
    x86_64 | amd64) printf 'x86_64-unknown-linux-gnu\n' ;;
    *) install_die "unsupported CPU: $PIXI_EDEN_ARCH" ;;
    esac
}

# @description Roll back promoted files on failure and remove temporary staging files.
# @exitcode 0 Always after cleanup is attempted.
install_cleanup() {
    local index destination inode
    if [ "$INSTALL_COMPLETE" -ne 1 ]; then
        for ((index = 0; index < ${#INSTALL_PROMOTED[@]}; index++)); do
            destination=${INSTALL_PROMOTED[$index]}
            inode=${INSTALL_PROMOTED_INODES[$index]}
            if [ "$(stat -c '%d:%i' "$destination" 2>/dev/null || true)" = "$inode" ]; then
                rm -f -- "$destination"
            fi
        done
    fi
    for destination in "${INSTALL_STAGE[@]}"; do
        rm -f -- "$destination"
    done
    rm -rf -- "$PIXI_EDEN_TEMP_ROOT"
}

trap install_cleanup EXIT

account_home=${HOME:-}
[ -n "$account_home" ] ||
    install_die 'HOME is not set'
command_bin=${XDG_BIN_HOME:-$account_home/.local/bin}
target=$(install_target)
mkdir -p -- "$PIXI_EDEN_TEMP_ROOT" "$command_bin"

downloads=()
staged=()
destinations=()
for binary in pixi-eden eden-home; do
    artifact="${binary}-${target}"
    downloaded=$(install_download "$artifact")
    checksum=$(install_download "${artifact}.sha256")
    install_verify_checksum "$downloaded" "$checksum"
    downloads+=("$downloaded")
    destinations+=("$command_bin/$binary")
done

for index in "${!downloads[@]}"; do
    install_stage "${downloads[$index]}" "${destinations[$index]}"
    staged+=("${INSTALL_STAGE[-1]}")
done

for index in "${!staged[@]}"; do
    install_promote "${staged[$index]}" "${destinations[$index]}"
done

INSTALL_COMPLETE=1
printf 'Installed pixi-eden and eden-home %s into %s\n' \
    "$PIXI_EDEN_VERSION" "$command_bin"
