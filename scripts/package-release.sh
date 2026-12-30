#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
VERSION=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$ROOT/Cargo.toml" | head -n 1)
readonly VERSION
readonly TARGET="${CARGO_BUILD_TARGET:-x86_64-unknown-linux-gnu}"
readonly DIST="$ROOT/dist"

# @description Print a packaging error and terminate.
# @arg $1 string The error message.
# @stderr The formatted packaging error.
# @exitcode 1 Always.
package_die() {
    printf '[package-release] ERROR %s\n' "$1" >&2
    exit 1
}

# @description Build and package one Rust release binary with its SHA-256 checksum.
# @arg $1 string The Cargo package name.
# @stdout The generated artifact path.
# @exitcode 0 When packaging succeeds.
# @exitcode 1 When build or validation fails.
package_binary() {
    local package=$1 source="$ROOT/target/$TARGET/release/$1" artifact="$DIST/$1-$TARGET"
    cargo build --manifest-path "$ROOT/Cargo.toml" \
        --target "$TARGET" --release --locked -p "$package"
    [ -x "$source" ] ||
        package_die "release binary is missing: $source"
    cp "$source" "$artifact"
    chmod 0755 "$artifact"
    (
        cd "$DIST"
        sha256sum "$(basename "$artifact")" >"$(basename "$artifact").sha256"
    )
    printf '%s\n' "$artifact"
}

# @description Write the license texts of every third-party crate linked into the binaries.
# @noargs
# @stdout The generated file path.
# @exitcode 0 When every crate has a license file.
# @exitcode 1 When a crate has none or Cargo cannot describe the dependencies.
package_licenses() {
    local notices="$DIST/THIRD-PARTY-LICENSES.txt"
    local tree metadata crates name version license directory declared files file
    tree=$(cargo tree --manifest-path "$ROOT/Cargo.toml" --locked -e normal \
        --target "$TARGET" -p pixi-eden -p eden-home --prefix none --format '{p}') ||
        package_die 'cargo tree failed'
    metadata=$(cargo metadata --manifest-path "$ROOT/Cargo.toml" --locked \
        --filter-platform "$TARGET" --format-version 1) ||
        package_die 'cargo metadata failed'
    # The unit separator keeps empty fields apart, unlike a tab.
    crates=$(jq -r --arg tree "$tree" '
        ($tree | split("\n") | map(split(" ") | select(length >= 2)
            | {key: "\(.[0]) \(.[1] | ltrimstr("v"))", value: true}) | from_entries) as $linked
        | .workspace_members as $members
        | .packages[]
        | select($linked["\(.name) \(.version)"] and (.id | IN($members[]) | not))
        | [.name, .version, .license // "see the license file",
            (.manifest_path | rtrimstr("/Cargo.toml")), .license_file // ""]
        | join("\u001f")' <<<"$metadata" | LC_ALL=C sort) ||
        package_die 'could not list the third-party crates'
    [ -n "$crates" ] ||
        package_die 'no third-party crate was found'

    {
        printf 'Third-party software linked into the PixiEden binaries.\n'
        while IFS=$'\x1f' read -r name version license directory declared; do
            files=$(
                cd "$directory"
                {
                    find . -maxdepth 1 -type f \( -iname 'license*' -o -iname 'licence*' \
                        -o -iname 'copying*' -o -iname 'copyright*' -o -iname 'notice*' \
                        -o -iname 'unlicense*' \) -printf '%P\n'
                    [ -z "$declared" ] || printf '%s\n' "${declared#./}"
                } | LC_ALL=C sort -u
            ) || package_die "could not read the source of $name $version"
            [ -n "$files" ] ||
                package_die "no license file in $name $version"
            printf '\n================================================================================\n'
            printf '%s %s (%s)\n' "$name" "$version" "$license"
            while IFS= read -r file; do
                printf '\n-------- %s --------\n\n' "$file"
                cat -- "$directory/$file" || package_die "could not read $file of $name $version"
            done <<<"$files"
        done <<<"$crates"
        printf '\n================================================================================\n'
        printf 'Rust standard library (MIT OR Apache-2.0): https://github.com/rust-lang/rust\n'
    } >"$notices"
    printf '%s\n' "$notices"
}

[ -n "$VERSION" ] ||
    package_die 'workspace version is missing in Cargo.toml'
# The license texts come last, so a missing tool would otherwise show only after a long build.
command -v jq >/dev/null 2>&1 ||
    package_die 'jq is required'
rm -rf -- "$DIST"
mkdir -p "$DIST"
package_binary pixi-eden
package_binary eden-home
cp "$ROOT/LICENSE" "$DIST/LICENSE"
package_licenses
printf 'Packaged PixiEden %s for %s in %s\n' \
    "$VERSION" "$TARGET" "$DIST"
