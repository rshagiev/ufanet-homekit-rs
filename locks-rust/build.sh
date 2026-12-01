#!/bin/sh
set -eu
mode=${1:-}
case "$mode" in
    lock|test) [ "$#" -eq 1 ] || exit 2 ;;
    native|arm64) [ "$#" -eq 2 ] || exit 2 ;;
    *) echo 'Usage: build.sh {test|native OUTPUT|arm64 OUTPUT}' >&2; exit 2 ;;
esac

source_dir=$(CDPATH='' cd "$(dirname "$0")" && pwd)
cargo_tool=${CARGO:-cargo}
hap_release=hap-0.1.0-pre.15
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
archive=${HAP_ARCHIVE:-$work/hap.crate}
if [ -z "${HAP_ARCHIVE:-}" ]; then
    curl -fsS "https://static.crates.io/crates/hap/$hap_release.crate" -o "$archive"
fi
expected=2865d0cb8355012dd87c3c3210d51371f9aaed7bffe119ffb53ad15651fc1c99
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$archive")
else
    actual=$(shasum -a 256 "$archive")
fi
if [ "${actual%% *}" != "$expected" ]; then
    echo 'Unexpected SHA-256 for the pinned HAP crate' >&2
    exit 1
fi
tar -xf "$archive" -C "$work"
patch -s -d "$work/$hap_release" -p1 < "$source_dir/hap-compat.patch"
binary=${HAP_BUILD_BINARY:-ufanet-locks}
if [ -n "${HAP_BUILD_PATCH:-}" ]; then
    patch -s -d "$work/$hap_release" -p1 < "$HAP_BUILD_PATCH"
elif [ "$binary" = ufanet-locks ]; then
    patch -s -d "$work/$hap_release" -p1 < "$source_dir/hap-timed-write.patch"
fi
patch_config="patch.crates-io.hap.path='$work/$hap_release'"
manifest=${HAP_BUILD_MANIFEST:-$source_dir/Cargo.toml}

case "$mode" in
    lock) "$cargo_tool" --config "$patch_config" generate-lockfile --manifest-path "$manifest" ;;
    test) "$cargo_tool" --config "$patch_config" test --locked --manifest-path "$manifest" ;;
    native|arm64)
        export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$source_dir/target}
        destination="$CARGO_TARGET_DIR/release/$binary"
        if [ "$mode" = arm64 ]; then
            export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER:-rust-lld}
            "$cargo_tool" --config "$patch_config" build --locked --release --target aarch64-unknown-linux-musl --manifest-path "$manifest"
            destination="$CARGO_TARGET_DIR/aarch64-unknown-linux-musl/release/$binary"
        else
            "$cargo_tool" --config "$patch_config" build --locked --release --manifest-path "$manifest"
        fi
        cp "$destination" "$2"
        ;;
esac
