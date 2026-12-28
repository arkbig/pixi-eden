#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

INSTALL_COMPLETE=0
INSTALL_WORK=
INSTALL_STAGED=()
INSTALL_PUBLISHED=()
INSTALL_BACKUPS=()

# @description Print an installer error and terminate.
# @arg $1 string The error message.
# @stderr The formatted installer error.
# @exitcode 1 Always.
install_die() {
    printf '[pixi-eden-install] ERROR %s\n' "$1" >&2
    exit 1
}

# @description Print the release target tuple of the current host.
# @stdout The target tuple.
# @exitcode 0 On x86_64 Linux.
# @exitcode 1 On an unsupported OS or CPU.
install_target() {
    case "$(uname -s) $(uname -m)" in
    'Linux x86_64' | 'Linux amd64') printf 'x86_64-unknown-linux-gnu\n' ;;
    *) install_die "only x86_64 Linux is supported" ;;
    esac
}

# @description Print the URL that holds the release artifacts.
# @stdout PIXI_EDEN_RELEASE_BASE, the release of PIXI_EDEN_VERSION, or the latest release.
# @exitcode 0 Always.
install_release_base() {
    local releases=https://github.com/arkbig/pixi-eden/releases
    if [ -n "${PIXI_EDEN_RELEASE_BASE:-}" ]; then
        printf '%s\n' "$PIXI_EDEN_RELEASE_BASE"
    elif [ -n "${PIXI_EDEN_VERSION:-}" ]; then
        printf '%s/download/v%s\n' "$releases" "${PIXI_EDEN_VERSION#v}"
    else
        printf '%s/latest/download\n' "$releases"
    fi
}

# @description Download one binary into the work directory and verify its checksum.
# @arg $1 string The URL that holds the release artifacts.
# @arg $2 string The artifact name.
# @exitcode 0 When the verified artifact is executable in the work directory.
# @exitcode 1 When the download or the verification fails.
install_fetch() {
    local base=$1 artifact=$2 expected actual
    curl -fsSL "$base/$artifact" -o "$INSTALL_WORK/$artifact" ||
        install_die "could not download $base/$artifact"
    curl -fsSL "$base/$artifact.sha256" -o "$INSTALL_WORK/$artifact.sha256" ||
        install_die "could not download $base/$artifact.sha256"
    read -r expected _ <"$INSTALL_WORK/$artifact.sha256" || true
    actual=$(sha256sum <"$INSTALL_WORK/$artifact")
    [ "${actual%% *}" = "$expected" ] ||
        install_die "checksum mismatch: $artifact"
    chmod 0755 "$INSTALL_WORK/$artifact"
}

# @description Print the version a binary reports for itself.
# @arg $1 string The binary path.
# @arg $2 string The program name the binary must report.
# @stdout The version.
# @stderr The errors of the binary.
# @exitcode 0 When the binary identifies itself as the program.
# @exitcode 1 Otherwise.
install_version_of() {
    local output name version
    output=$("$1" --version </dev/null) || return 1
    read -r name version _ <<<"$output"
    [ "$name" = "$2" ] && [ -n "$version" ] || return 1
    printf '%s\n' "$version"
}

# @description Refuse a destination that is occupied by anything but an earlier installation.
# @arg $1 string The destination path.
# @arg $2 string The program name.
# @exitcode 0 When the destination is free or holds the user's own copy of the program.
# @exitcode 1 Otherwise.
install_check_destination() {
    local destination=$1 name=$2
    if [ ! -e "$destination" ] && [ ! -L "$destination" ]; then
        return 0
    fi
    if [ -L "$destination" ] || [ ! -f "$destination" ] || [ ! -O "$destination" ] ||
        ! install_version_of "$destination" "$name" >/dev/null 2>&1; then
        install_die "$destination exists and is not $name; move it away and run the installer again"
    fi
}

# @description Atomically publish one staged binary, keeping the file it replaces for rollback.
# @arg $1 string The staged path in the destination directory.
# @arg $2 string The destination path.
# @set INSTALL_PUBLISHED Adds the destination path.
# @set INSTALL_BACKUPS Adds the path of the replaced file, or an empty string.
# @exitcode 0 When the destination holds the staged binary.
# @exitcode 1 When publication fails.
install_publish() {
    local staged=$1 destination=$2 backup=
    if [ -e "$destination" ]; then
        backup="$staged.previous"
        cp -p -- "$destination" "$backup" || {
            rm -f -- "$backup"
            install_die "could not back up $destination"
        }
    fi
    INSTALL_PUBLISHED+=("$destination")
    INSTALL_BACKUPS+=("$backup")
    mv -fT -- "$staged" "$destination"
}

# @description Restore the previous binaries after a failure and remove temporary files.
# @exitcode 0 Always.
install_cleanup() {
    local index
    for index in "${!INSTALL_PUBLISHED[@]}"; do
        if [ "$INSTALL_COMPLETE" -eq 1 ]; then
            [ -z "${INSTALL_BACKUPS[$index]}" ] || rm -f -- "${INSTALL_BACKUPS[$index]}"
        elif [ -n "${INSTALL_BACKUPS[$index]}" ]; then
            mv -fT -- "${INSTALL_BACKUPS[$index]}" "${INSTALL_PUBLISHED[$index]}" ||
                printf '[pixi-eden-install] ERROR restore %s from %s\n' \
                    "${INSTALL_PUBLISHED[$index]}" "${INSTALL_BACKUPS[$index]}" >&2
        else
            rm -f -- "${INSTALL_PUBLISHED[$index]}"
        fi
    done
    [ "${#INSTALL_STAGED[@]}" -eq 0 ] || rm -f -- "${INSTALL_STAGED[@]}"
    [ -z "$INSTALL_WORK" ] || rm -rf -- "$INSTALL_WORK"
}

# @description Install or update both binaries of one release, or change nothing.
# @stdout The installed version and the next step.
# @exitcode 0 When both binaries are installed.
# @exitcode 1 When any step fails.
install_main() {
    local command_bin target base version name index staged next
    local binaries=(pixi-eden eden-home)

    [ -n "${HOME:-}" ] || install_die 'HOME is not set'
    command_bin=${XDG_BIN_HOME:-$HOME/.local/bin}
    [[ $command_bin = /* ]] || install_die "XDG_BIN_HOME must be an absolute path: $command_bin"
    target=$(install_target)
    base=$(install_release_base)
    for name in "${binaries[@]}"; do
        install_check_destination "$command_bin/$name" "$name"
    done

    trap install_cleanup EXIT
    INSTALL_WORK=$(mktemp -d "${TMPDIR:-/tmp}/pixi-eden-install.XXXXXX")
    for name in "${binaries[@]}"; do
        install_fetch "$base" "$name-$target"
    done
    version=$(install_version_of "$INSTALL_WORK/pixi-eden-$target" pixi-eden) ||
        install_die 'the downloaded pixi-eden does not run on this host'
    [ "$(install_version_of "$INSTALL_WORK/eden-home-$target" eden-home)" = "$version" ] ||
        install_die "the release does not provide eden-home $version"

    mkdir -p -- "$command_bin"
    for name in "${binaries[@]}"; do
        staged=$(mktemp "$command_bin/.$name.XXXXXX")
        INSTALL_STAGED+=("$staged")
        cat -- "$INSTALL_WORK/$name-$target" >"$staged"
        chmod 0755 "$staged"
    done
    for index in "${!binaries[@]}"; do
        install_publish "${INSTALL_STAGED[$index]}" "$command_bin/${binaries[$index]}"
    done
    INSTALL_COMPLETE=1

    printf 'Installed pixi-eden and eden-home %s into %s\n' "$version" "$command_bin"
    case ":${PATH:-}:" in
    *":$command_bin:"*) ;;
    *) printf 'Add %s to PATH to run them by name.\n' "$command_bin" ;;
    esac
    next="$command_bin/pixi-eden install"
    # Without these options, install refuses an account home that is in NFS mode.
    if [ -e "$HOME/.local/state/pixi-eden-nfs/current.json" ]; then
        next+=' --home-mode nfs --local-home PATH'
    fi
    # The binaries can be there without a runtime, which merge cannot update.
    case $("$command_bin/pixi-eden" version </dev/null) in
    *'local payload: not installed'*) ;;
    *) next+=' --reinstall-mode merge' ;;
    esac
    printf 'Next: %s\n' "$next"
}

install_main
