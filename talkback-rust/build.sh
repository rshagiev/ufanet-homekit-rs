#!/bin/sh
set -eu
mode=${1:-}
case "$mode" in
    lock|test) [ "$#" -eq 1 ] || exit 2 ;;
    native|arm64|arm64-test) [ "$#" -eq 2 ] || exit 2 ;;
    *) echo 'Usage: build.sh {test|native OUTPUT|arm64 OUTPUT|arm64-test OUTPUT}' >&2; exit 2 ;;
esac

source_dir=$(CDPATH='' cd "$(dirname "$0")" && pwd)
cargo_tool=${CARGO:-cargo}
wavekat_release=wavekat-sip-0.4.0
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
archive=${SIP_ARCHIVE:-$work/wavekat.crate}
if [ -z "${SIP_ARCHIVE:-}" ]; then
    curl -fsS "https://static.crates.io/crates/wavekat-sip/$wavekat_release.crate" -o "$archive"
fi
expected=576dc5140ce5e190fc29ec1f0d4e9990d01483f3b2ee66f3ebf667e18b2a5017
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$archive")
else
    actual=$(shasum -a 256 "$archive")
fi
if [ "${actual%% *}" != "$expected" ]; then
    echo 'Unexpected SHA-256 for the pinned SIP crate' >&2
    exit 1
fi
tar -xf "$archive" -C "$work"
patch -s -d "$work/$wavekat_release" -p1 < "$source_dir/wavekat-compat.patch"
patch_config="patch.crates-io.wavekat-sip.path='$work/$wavekat_release'"
manifest="$source_dir/Cargo.toml"

case "$mode" in
    lock) "$cargo_tool" --config "$patch_config" generate-lockfile --manifest-path "$manifest" ;;
    test) "$cargo_tool" --config "$patch_config" test --locked --manifest-path "$manifest" ;;
    native|arm64|arm64-test)
        export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$source_dir/target}
        destination="$CARGO_TARGET_DIR/release/ufanet-talkback"
        if [ "$mode" != native ]; then
            UFANET_ZIG=$(command -v "${ZIG:-zig}")
            export UFANET_ZIG
            cat > "$work/cc" <<'WRAPPER'
#!/bin/sh
exec "$UFANET_ZIG" cc -target aarch64-linux-musl "$@"
WRAPPER
            cat > "$work/ar" <<'WRAPPER'
#!/bin/sh
exec "$UFANET_ZIG" ar "$@"
WRAPPER
            chmod 755 "$work/cc" "$work/ar"
            export CC_aarch64_unknown_linux_musl="$work/cc"
            export AR_aarch64_unknown_linux_musl="$work/ar"
            export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER:-rust-lld}
            export CRATE_CC_NO_DEFAULTS=1
            export CFLAGS_aarch64_unknown_linux_musl='-O2 -fPIC -ffunction-sections -fdata-sections -fno-sanitize=all'
            if [ "$mode" = arm64-test ]; then
                "$cargo_tool" --config "$patch_config" test --locked --release --no-run \
                    --target aarch64-unknown-linux-musl --manifest-path "$manifest" \
                    --message-format=json > "$work/test-build.jsonl"
                destination=$(jq -r 'select(.reason=="compiler-artifact" and .target.name=="ufanet-talkback" and .profile.test==true) | .executable // empty' "$work/test-build.jsonl")
            else
                "$cargo_tool" --config "$patch_config" build --locked --release \
                    --target aarch64-unknown-linux-musl --manifest-path "$manifest"
                destination="$CARGO_TARGET_DIR/aarch64-unknown-linux-musl/release/ufanet-talkback"
            fi
        else
            "$cargo_tool" --config "$patch_config" build --locked --release --manifest-path "$manifest"
        fi
        cp "$destination" "$2"
        ;;
esac
