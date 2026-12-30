#!/usr/bin/env bash

set -Eeuo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT

# @description Print a version constant from the sources.
# @arg $1 string The source path relative to the repository.
# @arg $2 string The constant name.
# @stdout The pinned version.
# @stderr The missing constant.
# @exitcode 0 When the constant exists.
# @exitcode 1 When it does not.
dep_version_pinned() {
    local version
    version=$(sed -n "s/^.*const $2: &str = \"\(.*\)\";\$/\1/p" "$ROOT/$1")
    [ -n "$version" ] || {
        printf '[dependency-versions] ERROR %s is missing in %s\n' "$2" "$1" >&2
        return 1
    }
    printf '%s\n' "$version"
}

# @description Print the latest stable release tag for a GitHub repository.
# @arg $1 string The GitHub owner/repository pair.
# @stdout The latest release tag.
# @exitcode 0 When GitHub reports a release.
# @exitcode 1 When the query fails.
dep_version_latest() {
    gh release view --repo "$1" --json tagName --jq .tagName
}

# @description Print one pinned and latest version pair.
# @arg $1 string The tool name.
# @arg $2 string The pinned version.
# @arg $3 string The GitHub owner/repository pair.
# @stdout The comparison record.
# @exitcode 0 When the latest release is available.
# @exitcode 1 When the query fails.
dep_version_report() {
    local tool=$1 pinned=$2 repository=$3 latest
    latest=$(dep_version_latest "$repository")
    printf '%-8s pinned=%-10s latest=%s\n' "$tool" "$pinned" "$latest"
}

pinned=$(dep_version_pinned crates/pixi-eden/src/dependencies.rs PIXI_VERSION)
dep_version_report Pixi "$pinned" prefix-dev/pixi
pinned=$(dep_version_pinned crates/pixi-eden/src/dependencies.rs DIRENV_VERSION)
dep_version_report direnv "$pinned" direnv/direnv
pinned=$(dep_version_pinned crates/eden-home/src/chezmoi.rs EXPECTED_VERSION)
dep_version_report chezmoi "$pinned" twpayne/chezmoi
