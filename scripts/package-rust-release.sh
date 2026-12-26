#!/usr/bin/env bash

set -Eeuo pipefail
umask 022

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT
VERSION=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$ROOT/Cargo.toml" | head -n 1)
readonly VERSION
readonly TARGET="${CARGO_BUILD_TARGET:-x86_64-unknown-linux-gnu}"
readonly DIST="$ROOT/dist/rust"

# @description Print a packaging error and terminate.
# @arg $1 string The error message.
# @stderr The formatted packaging error.
# @exitcode 1 Always.
rust_package_die() {
    printf '[pixied-rust-package] ERROR %s\n' "$1" >&2
    exit 1
}

# @description Build and package one Rust release binary.
# @arg $1 string The Cargo package name.
# @stdout The generated artifact path.
# @exitcode 0 When packaging succeeds.
# @exitcode 1 When build or validation fails.
rust_package_binary() {
    local package=$1 source="$ROOT/target/$TARGET/release/$1" artifact="$DIST/$1-$TARGET"
    cargo build --manifest-path "$ROOT/Cargo.toml" \
        --target "$TARGET" --release -p "$package"
    [ -x "$source" ] ||
        rust_package_die "release binary is missing: $source"
    cp "$source" "$artifact"
    chmod 0755 "$artifact"
    (
        cd "$DIST"
        sha256sum "$(basename "$artifact")" >"$(basename "$artifact").sha256"
    )
    printf '%s\n' "$artifact"
}

[ -n "$VERSION" ] ||
    rust_package_die 'workspace version is missing'
rm -rf -- "$DIST"
mkdir -p "$DIST"
rust_package_binary pixi-eden
rust_package_binary home-out
printf 'Packaged PixiEden Rust %s for %s in %s\n' \
    "$VERSION" "$TARGET" "$DIST"
