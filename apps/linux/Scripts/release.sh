#!/bin/bash
# Build and publish a Linux release. See docs/releases.md for setup.
#
# usage: release.sh key       makes the key that packages are signed with. Only once, as systems only trust that one
#        release.sh build     makes everything there is to publish
#        release.sh publish   puts it on GitHub, and then into the repositories that systems get updates from
set -euo pipefail

cd "$(dirname "$0")/.."
. ../Scripts/publish.sh

repo=dangeredwolf/starport
bucket=starport-releases
folder=updates/linux
folder_url=https://starport.dangeredwolf.com/$folder
# Not in the repository, where it could be committed. It can be another one to try things out.
key=${STARPORT_LINUX_KEY:-$HOME/.starport/updates-linux.key}

out=build/release

read_version() {
    version=$(sed -n '/^\[workspace.package\]/,/^$/s/^version = "\(.*\)"$/\1/p' ../../Cargo.toml)
    [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "“$version” is not a version"
    notes=../../release-notes/$version.md
}

# All containers can read the repository, also those that build, so a key in it would not be only for signing. Takes the
# real path of the folder that the key is in.
check_key_folder() {
    case "$1/" in "$(cd ../.. && pwd -P)"/*) fail "$key is in the repository. Keep the key somewhere else" ;; esac
}

make_key() {
    local key_folder
    [ ! -e "$key" ] && [ ! -L "$key" ] ||
        fail "there is a key already, in $key. Systems that have Starport only trust that one"
    [ ! -e Packaging/starport.asc ] || fail "there is a Packaging/starport.asc already. Copy the other half to $key"
    (umask 077 && mkdir -p "$(dirname "$key")")
    key_folder=$(cd "$(dirname "$key")" && pwd -P)
    check_key_folder "$key_folder"

    # The container only gets a new folder, and not the one with the keys. It is in there as that makes it possible to
    # put the key into place in one go. mktemp makes it so that nobody else can look into it.
    new_key=$(mktemp -d "$key_folder/.new-key.XXXXXX")
    trap 'rm -rf "$new_key"' EXIT
    Scripts/container.sh --new-key "$new_key" tools key
    [ -s "$new_key/private.key" ] && [ -s "$new_key/starport.asc" ] || fail "no key was made"
    chmod 600 "$new_key/private.key"
    cp "$new_key/starport.asc" Packaging/starport.asc
    # Unlike mv, this never replaces a key that has turned up in the meantime.
    ln "$new_key/private.key" "$key" || {
        rm Packaging/starport.asc
        fail "could not put the key into $key"
    }
    cat <<END
The public half of the key is in apps/linux/Packaging/starport.asc now, to be committed.
The other half is in $key. If you lose it, nobody gets updates any more. So put what is in it into your
password manager.
END
}

build() {
    local key_file
    [ -z "$(git status --porcelain)" ] || fail "commit your changes first"
    [ -f "$notes" ] || fail "write what is new into release-notes/$version.md"
    [ -f "$key" ] && [ -f Packaging/starport.asc ] || fail "there is no $key. Run: $0 key"
    # Containers cannot follow links to what they do not have.
    key_file=$(realpath "$key")
    check_key_folder "$(dirname "$key_file")"

    rm -rf "$out"
    mkdir -p "$out"
    Scripts/make-packages.sh --with-repository amd64 arm64
    step "Signing it"
    Scripts/container.sh --signing-key "$key_file" tools repository

    git rev-parse HEAD >"$out/commit"
    step "Done. Try what is in $PWD/build/packages, and then run: $0 publish"
}

# Whether what is there is what we have. Without a login, as systems have none.
check() {
    curl -fsSL --retry 5 --retry-all-errors "$1" | cmp - "$2" || fail "$1 is not what it should be${3:-}"
}

# Uploads files, given from inside of $out/linux, in that order. Some get replaced with each release, and may not be
# kept by anybody. The others never change.
upload() {
    local cache=$1 name type
    shift
    for name; do
        case "$name" in
            */by-hash/*) type=application/octet-stream ;;
            *.deb) type=application/vnd.debian.binary-package ;;
            *.rpm) type=application/x-rpm ;;
            *.gz) type=application/gzip ;;
            *.xml) type=application/xml ;;
            *) type="text/plain; charset=utf-8" ;;
        esac
        wrangler r2 object put "$bucket/$folder/$name" --remote --file "$out/linux/$name" --content-type "$type" \
            --cache-control "$cache"
    done
}

publish() {
    local commit file name existing=""
    # What apt, dnf and zypper look at first, which leads them to everything else.
    local final=(deb/dists/stable/Release.gpg deb/dists/stable/Release deb/dists/stable/InRelease
        rpm/repodata/repomd.xml.asc rpm/repodata/repomd.xml)
    commit=$(cat "$out/commit" 2>/dev/null) && [ -d "$out/linux" ] || fail "run: $0 build"
    # There may be a later version by now, or packages that were only for trying things out.
    [ -f "$out/linux/deb/pool/starport_${version}_amd64.deb" ] || fail "this is not $version. Run: $0 build"
    check_access "$commit"

    step "Uploading to GitHub"
    open_release "$commit"
    for file in "$out"/linux/deb/pool/*.deb "$out"/linux/rpm/*.rpm; do
        grep -qxF "$(basename "$file")" <<<"$existing" || gh release upload "v$version" "$file" -R "$repo"
    done
    for file in "$out"/linux/deb/pool/*.deb "$out"/linux/rpm/*.rpm; do
        check "https://github.com/$repo/releases/download/v$version/$(basename "$file")" "$file" \
            ". Nobody has been told about this version yet"
    done

    step "Uploading to the repositories"
    # Names that nothing leads to yet. Those of earlier versions stay, for whoever has just asked what there is.
    upload "public, max-age=31536000, immutable" $(cd "$out/linux" &&
        ls deb/pool/*.deb deb/dists/stable/main/*/by-hash/SHA256/* rpm/*.rpm rpm/repodata/*-*)
    upload no-cache $(cd "$out/linux" && ls starport.* deb/dists/stable/main/*/Packages*)
    for name in $(cd "$out/linux" && find . -type f | sed 's|^\./||'); do
        case " ${final[*]} " in *" $name "*) continue ;; esac
        check "$folder_url/$name" "$out/linux/$name" ". Nobody has been told about this version yet"
    done

    step "Telling everybody"
    upload no-cache "${final[@]}"
    for name in "${final[@]}"; do check "$folder_url/$name" "$out/linux/$name"; done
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
