#!/bin/bash
# Run from a logged-in desktop. Launch Services gives the test app access to a single file or folder.
set -euo pipefail
cd "$(dirname "$0")/../.."
work=$(mktemp -d /private/tmp/starport-access.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
app="$work/AccessTest.app"
bin="$app/Contents/MacOS/AccessTest"
info="$app/Contents/Info.plist"
mkdir -p "$(dirname "$bin")" "$work/source"
echo test > "$work/source/upload.txt"
mkdir "$work/ssh"
printf 'Host example\n    HostName example.invalid\n' > "$work/ssh/config"
plutil -create xml1 "$info"
plutil -insert CFBundleIdentifier -string com.dangeredwolf.starport.access-test "$info"
plutil -insert CFBundleExecutable -string AccessTest "$info"
plutil -insert CFBundlePackageType -string APPL "$info"
plutil -insert LSUIElement -bool YES "$info"
plutil -insert CFBundleDocumentTypes -json '[{"LSItemContentTypes":["public.item"],"CFBundleTypeRole":"Viewer","LSHandlerRank":"None"}]' "$info"
swiftc -swift-version 6 -default-isolation MainActor -D MAC_APP_STORE \
    Starport/App/SandboxAccess.swift ../apple/Shared/Model/StoredFile.swift \
    ../apple/Shared/Transfers/Staging.swift Scripts/SandboxTests/main.swift -o "$bin"
codesign -f -s - --entitlements Config/Store.entitlements "$app"

open -W -n -g -a "$app" "$work/source/upload.txt"
"$bin" --check "$work/source" upload
open -W -n -g -a "$app" "$work/source"
"$bin" --check "$work/source" download
open -W -n -g -a "$app" "$work/ssh"
"$bin" --check "$work/ssh" ssh
