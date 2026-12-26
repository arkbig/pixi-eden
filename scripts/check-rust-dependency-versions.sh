#!/usr/bin/env bash

set -Eeuo pipefail

# @description Print the latest stable release tag for a GitHub repository.
# @arg $1 string The GitHub owner/repository pair.
# @stdout The latest release tag.
# @exitcode 0 When GitHub reports a release.
# @exitcode 1 When the query fails.
rust_version_latest() {
    gh release view --repo "$1" --json tagName --jq .tagName
}

# @description Print one pinned and latest version pair.
# @arg $1 string The tool name.
# @arg $2 string The pinned version.
# @arg $3 string The GitHub owner/repository pair.
# @stdout The comparison record.
# @exitcode 0 When the latest release is available.
# @exitcode 1 When the query fails.
rust_version_report() {
    local tool=$1 pinned=$2 repository=$3 latest
    latest=$(rust_version_latest "$repository")
    printf '%-8s pinned=%-10s latest=%s\n' "$tool" "$pinned" "$latest"
}

rust_version_report Pixi 0.87.0 prefix-dev/pixi
rust_version_report direnv 2.38.2 direnv/direnv
rust_version_report chezmoi 2.75.0 twpayne/chezmoi
