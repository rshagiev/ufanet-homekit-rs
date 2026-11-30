#!/bin/sh
set -eu
if [ "$#" -ne 1 ]; then
    echo 'Usage: build-arm64.sh OUTPUT (requires Cargo, the Rust ARM64 musl target, and Zig)' >&2
    exit 2
fi
case "$1" in /*) output=$1 ;; *) output=$PWD/$1 ;; esac
source_dir=$(CDPATH='' cd "$(dirname "$0")" && pwd)
zig=$(command -v "${ZIG:-zig}")
export UFANET_ZIG="$zig"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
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
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
export CRATE_CC_NO_DEFAULTS=1
export CFLAGS_aarch64_unknown_linux_musl='-O2 -fPIC -ffunction-sections -fdata-sections -fno-sanitize=all'
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$source_dir/target}"
"${CARGO:-cargo}" build --locked --release --target aarch64-unknown-linux-musl \
    --manifest-path "$source_dir/Cargo.toml"
cp "$CARGO_TARGET_DIR/aarch64-unknown-linux-musl/release/ufanet-media" "$output"
