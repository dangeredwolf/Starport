#!/bin/bash
# Builds the Rust core for the platform and architectures Xcode asks for, and the Swift declarations
# for it.
set -euo pipefail

root="$SRCROOT/../.."
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

# Prefer rustup, as it can install the parts needed to build for something else than this Mac.
if command -v rustup >/dev/null && toolchain=$(rustup show active-toolchain 2>/dev/null); then
    toolchain=${toolchain%% *}
    RUSTC=$(rustup which --toolchain "$toolchain" rustc)
    export RUSTC
    cargo=$(rustup which --toolchain "$toolchain" cargo)
elif ! cargo=$(command -v cargo); then
    echo "error: Starport's core needs Rust. See https://rustup.rs"
    exit 1
fi

profile=debug
flags=()
if [[ "$CONFIGURATION" = Release || "$CONFIGURATION" = AppStore ]]; then
    profile=release
    flags=(--release)
fi

if [[ "$CONFIGURATION" = AppStore || "$CONFIGURATION" = StoreDebug ]]; then
    flags+=(--features mac-app-store)
fi

libraries=()
for arch in $ARCHS; do
    target=${arch/arm64/aarch64}
    case "$PLATFORM_NAME-$arch" in
        macosx-*) target+=-apple-darwin ;;
        iphoneos-*) target+=-apple-ios ;;
        iphonesimulator-arm64) target+=-apple-ios-sim ;;
        iphonesimulator-*) target+=-apple-ios ;;
        *)
            echo "error: Starport does not run on $PLATFORM_NAME"
            exit 1
            ;;
    esac
    if [ ! -d "$("${RUSTC:-rustc}" --print sysroot)/lib/rustlib/$target" ]; then
        echo "error: Rust cannot build for $arch yet. Run: rustup target add $target"
        exit 1
    fi
    "$cargo" build --locked --manifest-path "$root/Cargo.toml" --package starport-ffi --target "$target" \
        ${flags[@]+"${flags[@]}"}
    libraries+=("$root/target/$target/$profile/libstarport_ffi.a")
done

library="$BUILT_PRODUCTS_DIR/libstarport_ffi.a"
newest=$(ls -t "${libraries[@]}" | head -1)
generated="$SRCROOT/Generated"
if [ "$newest" -nt "$library" ]; then
    lipo -create "${libraries[@]}" -output "$library"
elif [ -f "$generated/StarportCore.swift" ]; then
    exit 0
fi

# The generator runs on this Mac, so it must not see settings meant for the app.
fresh=$(mktemp -d)
trap 'rm -r "$fresh"' EXIT
(
    cd "$root"
    env -u SDKROOT -u MACOSX_DEPLOYMENT_TARGET -u IPHONEOS_DEPLOYMENT_TARGET \
        "$cargo" run --locked --quiet --package starport-bindgen -- \
        --swift-sources --headers --modulemap --module-name StarportCoreFFI \
        --modulemap-filename module.modulemap "${libraries[0]}" "$fresh"
)
mkdir -p "$generated"
for file in "$fresh"/*; do
    # Untouched when nothing changed, so that Swift is not compiled again.
    cmp -s "$file" "$generated/$(basename "$file")" || cp "$file" "$generated/"
done
