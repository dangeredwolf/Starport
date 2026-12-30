#!/bin/bash
# Builds the Rust core for one kind of processor, and optionally the Kotlin declarations for it.
# Gradle runs this, see app/build.gradle.kts.
#
# usage: build-core.sh ABI PROFILE NDK MIN_SDK LIBRARIES [DECLARATIONS]
set -euo pipefail

abi=$1 profile=$2 ndk=$3 min_sdk=$4 libraries=$5 declarations=${6:-}
root="$(cd "$(dirname "$0")/../../.." && pwd)"
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

# Prefer rustup, as it can install the parts needed to build for something else than this computer.
if command -v rustup >/dev/null && toolchain=$(rustup show active-toolchain 2>/dev/null); then
    toolchain=${toolchain%% *}
    RUSTC=$(rustup which --toolchain "$toolchain" rustc)
    export RUSTC
    cargo=$(rustup which --toolchain "$toolchain" cargo)
elif ! cargo=$(command -v cargo); then
    echo "error: Starport's core needs Rust. See https://rustup.rs" >&2
    exit 1
fi

case "$abi" in
    arm64-v8a) target=aarch64-linux-android ;;
    x86_64) target=x86_64-linux-android ;;
    *)
        echo "error: Starport does not run on $abi" >&2
        exit 1
        ;;
esac
if [ ! -d "$("${RUSTC:-rustc}" --print sysroot)/lib/rustlib/$target" ]; then
    echo "error: Rust cannot build for $abi yet. Run: rustup target add $target" >&2
    exit 1
fi

tools=$(echo "$ndk"/toolchains/llvm/prebuilt/*/bin)
variable=${target//-/_}
export "CC_$variable=$tools/$target$min_sdk-clang"
export "CXX_$variable=$tools/$target$min_sdk-clang++"
export "AR_$variable=$tools/llvm-ar"
export "CARGO_TARGET_$(tr '[:lower:]' '[:upper:]' <<<"$variable")_LINKER=$tools/$target$min_sdk-clang"
export ANDROID_NDK_HOME="$ndk"

# Gradle strips the library when it packages it. UniFFI needs what is stripped.
export CARGO_PROFILE_DEV_STRIP=none CARGO_PROFILE_RELEASE_STRIP=none
# This would take a gigabyte.
export CARGO_PROFILE_DEV_DEBUG=0
folder=debug
flags=()
if [ "$profile" = release ]; then
    folder=release
    flags=(--release)
fi
cd "$root"
"$cargo" rustc --locked --quiet --package starport-ffi --lib --crate-type cdylib --target "$target" \
    ${flags[@]+"${flags[@]}"}
library="$root/target/$target/$folder/libstarport_ffi.so"
mkdir -p "$libraries/$abi"
# Untouched when nothing changed, so that nothing is packaged again.
cmp -s "$library" "$libraries/$abi/libstarport_ffi.so" || cp "$library" "$libraries/$abi/"

if [ -n "$declarations" ]; then
    # The generator runs on this computer, so it is built as usual.
    env -u CARGO_PROFILE_DEV_STRIP -u CARGO_PROFILE_DEV_DEBUG \
        "$cargo" run --locked --quiet --package starport-bindgen -- kotlin "$library" "$declarations"
fi
