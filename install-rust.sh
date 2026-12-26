#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

readonly PIXIED_RUST_VERSION="${PIXIED_RUST_VERSION:-0.10.0}"
readonly PIXIED_RUST_RELEASE_BASE="${PIXIED_RUST_RELEASE_BASE:-https://github.com/arkbig/pixied/releases/download/v${PIXIED_RUST_VERSION}}"
readonly PIXIED_RUST_TEMP_ROOT="${TMPDIR:-/tmp}/pixied-rust-install.$$"
PIXIED_RUST_ARCH="$(uname -m)"
readonly PIXIED_RUST_ARCH
RUST_INSTALL_COMPLETE=0
RUST_INSTALL_STAGE=()
RUST_INSTALL_PROMOTED=()
RUST_INSTALL_PROMOTED_INODES=()

# @description Print an installer error and terminate.
# @arg $1 string The error message.
# @stderr The formatted installer error.
# @exitcode 1 Always.
rust_install_die() {
    printf '[pixied-rust-install] ERROR %s\n' "$1" >&2
    exit 1
}

# @description Download a release artifact with curl.
# @arg $1 string The artifact name.
# @stdout The downloaded file path.
# @exitcode 0 When the download succeeds.
# @exitcode 1 When curl fails.
rust_install_download() {
    local name=$1 destination="$PIXIED_RUST_TEMP_ROOT/$1"
    curl -fsSL \
        "${PIXIED_RUST_RELEASE_BASE}/${name}" \
        -o "$destination"
    printf '%s\n' "$destination"
}

# @description Verify an artifact against its release checksum file.
# @arg $1 string The artifact path.
# @arg $2 string The checksum file path.
# @exitcode 0 When the checksum matches.
# @exitcode 1 When verification fails.
rust_install_verify_checksum() {
    local artifact=$1 checksum=$2
    (
        cd "$(dirname "$artifact")"
        sha256sum -c "$checksum"
    )
}

# @description Stage a verified binary in the managed bin directory.
# @arg $1 string The verified source path.
# @set RUST_INSTALL_STAGE Adds the staged path.
# @exitcode 0 When staging succeeds.
# @exitcode 1 When the destination cannot be safely staged.
rust_install_stage() {
    local source=$1 destination=$2 temporary
    if [ -e "$destination" ] || [ -L "$destination" ]; then
        rust_install_die "destination already exists: $destination"
    fi
    temporary="${destination}.tmp.$$"
    cp "$source" "$temporary"
    chmod 0755 "$temporary"
    RUST_INSTALL_STAGE+=("$temporary")
}

# @description Atomically publish one staged binary and track its inode for rollback.
# @arg $1 string The staged source path.
# @arg $2 string The destination path.
# @exitcode 0 When publication succeeds.
# @exitcode 1 When the destination cannot be safely published.
rust_install_promote() {
    local source=$1 destination=$2 inode
    inode=$(stat -c '%d:%i' "$source")
    ln -- "$source" "$destination"
    RUST_INSTALL_PROMOTED+=("$destination")
    RUST_INSTALL_PROMOTED_INODES+=("$inode")
    [ "$(stat -c '%d:%i' "$destination")" = "$inode" ] ||
        rust_install_die "destination inode changed during promotion: $destination"
}

# @description Determine the release target tuple for the current host.
# @stdout The target tuple.
# @exitcode 0 On supported x86_64 Linux.
# @exitcode 1 On an unsupported OS or CPU.
rust_install_target() {
    [ "$(uname -s)" = Linux ] ||
        rust_install_die "only x86_64 Linux is supported"
    case "$PIXIED_RUST_ARCH" in
    x86_64 | amd64) printf 'x86_64-unknown-linux-gnu\n' ;;
    *) rust_install_die "unsupported CPU: $PIXIED_RUST_ARCH" ;;
    esac
}

# @description Clean up the installer temporary directory.
# @exitcode 0 Always after cleanup is attempted.
rust_install_cleanup() {
    local index destination inode
    if [ "$RUST_INSTALL_COMPLETE" -ne 1 ]; then
        for ((index = 0; index < ${#RUST_INSTALL_PROMOTED[@]}; index++)); do
            destination=${RUST_INSTALL_PROMOTED[$index]}
            inode=${RUST_INSTALL_PROMOTED_INODES[$index]}
            if [ "$(stat -c '%d:%i' "$destination" 2>/dev/null || true)" = "$inode" ]; then
                rm -f -- "$destination"
            fi
        done
    fi
    for destination in "${RUST_INSTALL_STAGE[@]}"; do
        rm -f -- "$destination"
    done
    rm -rf -- "$PIXIED_RUST_TEMP_ROOT"
}

trap rust_install_cleanup EXIT

account_home=${HOME:-}
[ -n "$account_home" ] ||
    rust_install_die 'HOME is not set'
command_bin=${XDG_BIN_HOME:-$account_home/.local/bin}
target=$(rust_install_target)
mkdir -p -- "$PIXIED_RUST_TEMP_ROOT" "$command_bin"

downloads=()
staged=()
destinations=()
for binary in pixi-eden home-out; do
    artifact="${binary}-${target}"
    downloaded=$(rust_install_download "$artifact")
    checksum=$(rust_install_download "${artifact}.sha256")
    rust_install_verify_checksum "$downloaded" "$checksum"
    downloads+=("$downloaded")
    destinations+=("$command_bin/$binary")
done

for index in "${!downloads[@]}"; do
    rust_install_stage "${downloads[$index]}" "${destinations[$index]}"
    staged+=("${RUST_INSTALL_STAGE[-1]}")
done

for index in "${!staged[@]}"; do
    rust_install_promote "${staged[$index]}" "${destinations[$index]}"
done

RUST_INSTALL_COMPLETE=1
printf 'Installed pixi-eden and home-out %s into %s\n' \
    "$PIXIED_RUST_VERSION" "$command_bin"
