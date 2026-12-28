#!/bin/bash
# Build and publish a macOS release. See docs/releases.md for setup.
#
# usage: release.sh key       makes the key that updates are signed with. Only once, as apps only trust that one
#        release.sh build     makes everything there is to publish
#        release.sh publish   puts it on GitHub, and then tells the apps about it
set -euo pipefail

cd "$(dirname "$0")/.."
. ../Scripts/publish.sh

repo=dangeredwolf/starport
bucket=starport-releases
feed=updates/mac/appcast.xml
feed_url=https://starport.dangeredwolf.com/$feed
team=V4MZKCA3P6
bundle=com.dangeredwolf.starport
# What our keys are called in the Keychain.
notary=starport-notary
account=starport
# The provisioning profile that lets the app use iCloud, if there is one.
profile=${STARPORT_MAC_PROFILE:-}
# From how many earlier versions one can update without downloading the whole app.
deltas=5

sparkle=build/DerivedData/SourcePackages/artifacts/sparkle/Sparkle/bin
out=build/release

get_sparkle() {
    xcodebuild -project Starport.xcodeproj -scheme Starport -derivedDataPath build/DerivedData \
        -resolvePackageDependencies >/dev/null
}

read_version() {
    version=$(sed -n 's/^MARKETING_VERSION = //p' Config/Project.xcconfig)
    [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "“$version” is not a version"
    notes=../../release-notes/$version.md
    image=$out/files/Starport-$version.dmg
}

# Has Apple look at a file, and attaches the answer, so that Macs do not have to ask for it.
notarize() {
    local answer
    answer=$(xcrun notarytool submit "$1" --keychain-profile "$notary" --wait --output-format json)
    if [ "$(plutil -extract status raw - <<<"$answer")" != Accepted ]; then
        xcrun notarytool log "$(plutil -extract id raw - <<<"$answer")" --keychain-profile "$notary" >&2 || true
        fail "Apple does not accept $1"
    fi
    xcrun stapler staple -q "$2"
}

# The disk images of the latest versions, to compare the new one with.
get_earlier() {
    local tags
    tags=$(gh api "repos/$repo/releases?per_page=100" --jq \
        '.[] | select(.draft | not) | select(any(.assets[]; .name | test("^Starport-.*[.]dmg$"))) | .tag_name')
    for tag in $(grep -vxF "v$version" <<<"$tags" | head -n "$deltas"); do
        gh release download "$tag" -R "$repo" -p 'Starport-*.dmg' -D "$1"
    done
}

# What the feed says about the only version in it.
from_feed() { xmllint --xpath "$1" "$out/appcast.xml"; }

downloads() { from_feed '//enclosure/@url' | grep -o 'https://[^"]*'; }

make_key() {
    local key
    get_sparkle
    "$sparkle/generate_keys" --account "$account" >/dev/null
    # Other tools would sort the whole file.
    key=$("$sparkle/generate_keys" --account "$account" -p)
    sed -i '' "/<key>SUPublicEDKey</{n;s|<string>.*</string>|<string>$key</string>|;}" Config/Info.plist
    cat <<END
The public half of the key is in Config/Info.plist now, to be committed.
The other half is in your Keychain. If you lose it, nobody gets updates any more. So make a copy, put what is in
it into your password manager, and delete it:
    $PWD/$sparkle/generate_keys --account $account -x ~/Desktop/starport-updates.key
END
}

build() {
    local certificate key cloud
    [ -z "$(git status --porcelain)" ] || fail "commit your changes first"
    [ -f "$notes" ] || fail "write what is new into release-notes/$version.md"
    certificate=$(security find-identity -v -p codesigning |
        awk -v team="($team)" '/"Developer ID Application: / && index($0, team) { print $2; exit }')
    [ -n "$certificate" ] || fail "your Keychain has no certificate called “Developer ID Application” for $team"
    xcrun notarytool history --keychain-profile "$notary" >/dev/null ||
        fail "run: xcrun notarytool store-credentials $notary --team-id $team --apple-id YOURS"
    gh repo view "$repo" >/dev/null || fail "there is no $repo on GitHub, or gh is not logged in"
    get_sparkle
    key=$(/usr/libexec/PlistBuddy -c "Print :SUPublicEDKey" Config/Info.plist)
    [ -n "$key" ] || fail "run: $0 key"
    [ "$key" = "$("$sparkle/generate_keys" --account "$account" -p)" ] ||
        fail "the key in Config/Info.plist is not the one in your Keychain"

    rm -rf "$out"
    mkdir -p "$out/disk" "$out/files"

    if [ -n "$profile" ]; then
        cloud=(STARPORT_ICLOUD=YES STARPORT_APS_ENVIRONMENT=production STARPORT_PROFILE="$profile")
        step "Building Starport $version"
    else
        # Whatever is in Local.xcconfig is not for this.
        cloud=(STARPORT_ICLOUD=NO STARPORT_PROFILE=)
        step "Building Starport $version without iCloud, as STARPORT_MAC_PROFILE is not set"
    fi
    xcodebuild archive -quiet -project Starport.xcodeproj -scheme Starport -destination generic/platform=macOS \
        -derivedDataPath build/DerivedData -archivePath "$out/Starport.xcarchive" \
        CODE_SIGN_IDENTITY="$certificate" DEVELOPMENT_TEAM="$team" STARPORT_FEED_URL="$feed_url" \
        "${cloud[@]}"
    # Also signs what is inside of Sparkle, which building does not.
    plutil -create xml1 "$out/export.plist"
    plutil -insert method -string developer-id "$out/export.plist"
    plutil -insert signingStyle -string manual "$out/export.plist"
    plutil -insert signingCertificate -string "$certificate" "$out/export.plist"
    plutil -insert teamID -string "$team" "$out/export.plist"
    if [ -n "$profile" ]; then
        plutil -insert iCloudContainerEnvironment -string Production "$out/export.plist"
        /usr/libexec/PlistBuddy -c "Add :provisioningProfiles:$bundle string $profile" "$out/export.plist"
    fi
    xcodebuild -exportArchive -quiet -archivePath "$out/Starport.xcarchive" -exportPath "$out/export" \
        -exportOptionsPlist "$out/export.plist"

    step "Having Apple check the app"
    ditto -c -k --keepParent "$out/export/Starport.app" "$out/Starport.zip"
    notarize "$out/Starport.zip" "$out/export/Starport.app"

    step "Having Apple check the disk image"
    ditto "$out/export/Starport.app" "$out/disk/Starport.app"
    ln -s /Applications "$out/disk/Applications"
    hdiutil create -quiet -volname Starport -srcfolder "$out/disk" -format ULMO "$image"
    codesign --sign "$certificate" --timestamp "$image"
    notarize "$image" "$image"

    step "Comparing it with earlier versions"
    get_earlier "$out/files"
    cp "$notes" "$out/files/Starport-$version.md"
    # Each version has its own folder on GitHub, but this puts all of them into the same one. So there may only
    # be the new version in the feed.
    "$sparkle/generate_appcast" --account "$account" --maximum-versions 1 --maximum-deltas "$deltas" \
        --download-url-prefix "https://github.com/$repo/releases/download/v$version/" --embed-release-notes \
        -o "$out/appcast.xml" "$out/files"
    [ "$(from_feed 'string(//*[local-name()="version"])')" = "$version" ] ||
        fail "there is a later version than $version already"
    [ "$(from_feed 'count(//enclosure[not(@*[local-name()="edSignature"])])')" = 0 ] || fail "not all is signed"

    git rev-parse HEAD >"$out/commit"
    step "Done. Try $PWD/$image, and then run: $0 publish"
}

publish() {
    local commit name existing=""
    commit=$(cat "$out/commit" 2>/dev/null) && [ -f "$image" ] || fail "run: $0 build"
    check_access "$commit"

    step "Uploading to GitHub"
    open_release "$commit"
    for name in $(downloads | sed 's|.*/||'); do
        grep -qxF "$name" <<<"$existing" || gh release upload "v$version" "$out/files/$name" -R "$repo"
    done

    step "Checking that everybody can download it"
    for url in $(downloads); do
        # Without a login, as the apps have none.
        curl -fsSL --retry 5 --retry-all-errors "$url" | cmp - "$out/files/${url##*/}" ||
            fail "$url is not what it should be. Nobody has been told about this version yet"
    done

    step "Telling the apps"
    wrangler r2 object put "$bucket/$feed" --remote --file "$out/appcast.xml" \
        --content-type "application/xml; charset=utf-8" --cache-control no-cache
    curl -fsSL --retry 5 --retry-all-errors "$feed_url" | cmp - "$out/appcast.xml" ||
        fail "$feed_url is not what it should be"
    step "Starport $version is out"
}

read_version
case "${1:-}" in
    key) make_key ;;
    build) build ;;
    publish) publish ;;
    -h | --help) echo "usage: $0 key | build | publish" ;;
    *) fail "usage: $0 key | build | publish" ;;
esac
