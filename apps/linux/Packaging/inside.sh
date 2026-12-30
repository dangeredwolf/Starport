#!/bin/bash
# What happens in the container. Scripts/container.sh starts it, with the repository in /source and apps/linux/build in
# /build. Only if there is something to sign, the signing key is in /signing.key, and cannot be changed. To make a key,
# there is an empty folder for it in /new-key instead of /build.
#
# usage: inside.sh key                                 makes both halves of the signing key
#        inside.sh packages VERSION WITH_REPOSITORY ARCHITECTURE
#        inside.sh repository                          signs the packages, and makes repositories of them
set -euo pipefail

id=com.dangeredwolf.starport
base_url=https://starport.dangeredwolf.com/updates/linux
packaging=/source/apps/linux/Packaging
public_key=$packaging/starport.asc

fail() {
    echo "error: $*" >&2
    exit 1
}

# Files made here should belong to whoever owns the folder. Without this, they are root's with Docker on Linux.
# Of a new key, that is just the two files that make_key makes.
give_back() {
    local file
    [ ! -d /build ] || chown -R --reference=/build /build
    for file in /new-key/private.key /new-key/starport.asc; do
        [ ! -f "$file" ] || chown --no-dereference --reference=/new-key "$file"
    done
}
trap give_back EXIT

use_keyring() {
    GNUPGHOME=$(mktemp -d)
    export GNUPGHOME
}

fingerprint() { gpg --batch --with-colons "$@" | awk -F: '$1 == "fpr" { print $10; exit }'; }

make_key() {
    use_keyring
    # RSA, as not every rpm knows anything newer. It never expires, as then nobody would get updates any more.
    gpg --batch --quiet --passphrase '' --quick-generate-key "Starport for Linux" rsa4096 sign never
    (umask 077 && gpg --batch --armor --export-secret-keys >/new-key/private.key)
    gpg --batch --armor --export >/new-key/starport.asc
}

# How apt finds us. The key is part of it, so that there is just one file to add.
apt_source() {
    cat <<END
# Starport comes with this file. To get no updates, add a line that says "Enabled: no".
Types: deb
URIs: $base_url/deb
Suites: stable
Components: main
Architectures: amd64 arm64
Signed-By:
$(sed 's/^$/./; s/^/ /' "$public_key")
END
}

# And dnf and zypper.
rpm_source() {
    cat <<END
# Starport comes with this file. To get no updates, set enabled to 0.
[starport]
name=Starport
baseurl=$base_url/rpm
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=$base_url/starport.asc
END
}

# Puts all translations into the files that software centers and menus show texts from.
translate_files() {
    mkdir "$work/po"
    cp /source/crates/starport-text/po/*.po "$work/po" 2>/dev/null || true
    (cd "$work/po" && find . -name '*.po' -printf '%P\n' | sed 's/\.po$//' | sort >LINGUAS)
    msgfmt --desktop --template="$packaging/$id.desktop" -d "$work/po" -o "$work/$id.desktop"
    msgfmt --xml --template="$packaging/$id.metainfo.xml" -d "$work/po" -o "$work/$id.metainfo.xml"
    desktop-file-validate "$work/$id.desktop"
    appstreamcli validate --no-net "$work/$id.metainfo.xml"
}

# Everything that both kinds of packages have in common.
install_files() {
    install -D "$program" "$1/usr/bin/starport-gtk"
    install -Dm644 -t "$1/usr/share/applications" "$work/$id.desktop"
    install -Dm644 -t "$1/usr/share/metainfo" "$work/$id.metainfo.xml"
    install -Dm644 -t "$1/usr/share/polkit-1/actions" "$packaging/$id.policy"
    install -Dm644 -t "$1/usr/share/icons/hicolor/scalable/apps" "$packaging/$id.svg"
}

make_deb() {
    local root=$work/deb depends
    install_files "$root"
    install -Dm644 /source/LICENSE "$root/usr/share/doc/starport/copyright"
    mkdir "$root/DEBIAN" "$work/debian"
    # It insists on a source package.
    printf 'Source: starport\n\nPackage: starport\nArchitecture: %s\n' "$architecture" >"$work/debian/control"
    depends=$(cd "$work" && dpkg-architecture -a"$architecture" -c dpkg-shlibdeps -O "$program" |
        sed -n 's/^shlibs:Depends=//p')
    [ -n "$depends" ] || fail "nobody knows which libraries $program needs"
    if [ "$with_repository" = 1 ]; then
        mkdir -p "$root/etc/apt/sources.list.d"
        apt_source >"$root/etc/apt/sources.list.d/starport.sources"
        echo /etc/apt/sources.list.d/starport.sources >"$root/DEBIAN/conffiles"
    fi
    cat >"$root/DEBIAN/control" <<END
Package: starport
Version: $version
Architecture: $architecture
Maintainer: dangeredwolf
Installed-Size: $(du -sk --exclude=DEBIAN "$root" | cut -f1)
Depends: $depends
Recommends: fuse3, openssh-client, polkitd
Section: net
Priority: optional
Homepage: https://starport.dangeredwolf.com
Description: Files on other computers
 Browse and transfer files on servers, over SFTP, FTP, FTPS, WebDAV, NFS, S3 and
 SMB. Servers are also network drives in the file manager.
END
    # Debian couldn't read what Ubuntu uses by default until version 12.
    dpkg-deb --root-owner-group -Zxz --build "$root" /build/packages/ >/dev/null
}

make_rpm() {
    local root=$work/rpm
    install_files "$root"
    install -Dm644 -t "$root/usr/share/licenses/starport" /source/LICENSE
    if [ "$with_repository" = 1 ]; then
        mkdir -p "$root/etc/yum.repos.d"
        rpm_source >"$root/etc/yum.repos.d/starport.repo"
    fi
    rpmbuild -bb --quiet --target "$machine-linux" --define "_topdir $work/rpmbuild" --define "_rpmdir /build/packages" \
        --define "_rpmfilename %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm" --define "version $version" \
        --define "contents $root" --define "with_repository $with_repository" "$packaging/starport.spec"
}

make_packages() {
    version=$1 with_repository=$2 architecture=$3
    # What everybody but Debian calls it.
    case "$architecture" in
        amd64) machine=x86_64 ;;
        arm64) machine=aarch64 ;;
    esac
    work=$(mktemp -d)
    translate_files

    echo "==> Building Starport $version for $architecture"
    # The same for the architecture that we are on, so that it does not matter which one that is.
    local target=$machine-unknown-linux-gnu tools=$machine-linux-gnu
    env "CARGO_TARGET_$(tr a-z- A-Z_ <<<"$target")_LINKER=$tools-gcc" \
        "CC_${target//-/_}=$tools-gcc" "CXX_${target//-/_}=$tools-g++" PKG_CONFIG_ALLOW_CROSS=1 \
        "PKG_CONFIG_LIBDIR_${target//-/_}=/usr/lib/$tools/pkgconfig:/usr/share/pkgconfig" \
        CARGO_HOME=/build/cargo CARGO_TARGET_DIR="/build/target/$architecture" \
        cargo build --manifest-path /source/Cargo.toml --locked --release -p starport-gtk --target "$target"
    program=/build/target/$architecture/$target/release/starport-gtk

    mkdir -p /build/packages
    make_deb
    make_rpm
}

# A Debian repository with just this version in it.
make_deb_repository() {
    local folder=$1 suite=$1/dists/stable index hash
    mkdir -p "$folder/pool"
    cp /build/packages/*.deb "$folder/pool"
    for architecture in amd64 arm64; do
        index=$suite/main/binary-$architecture
        mkdir -p "$index/by-hash/SHA256"
        (cd "$folder" && apt-ftparchive --arch "$architecture" packages pool) >"$index/Packages"
        gzip -9nk "$index/Packages"
        # So that whoever asks in the middle of a release gets what belongs together.
        for file in "$index/Packages" "$index/Packages.gz"; do
            hash=$(sha256sum "$file" | cut -d' ' -f1)
            cp "$file" "$index/by-hash/SHA256/$hash"
        done
    done
    # apt looks for the strongest hash that is mentioned, and we only have files for one.
    apt-ftparchive -o APT::FTPArchive::Release::Origin=Starport -o APT::FTPArchive::Release::Label=Starport \
        -o APT::FTPArchive::Release::Suite=stable -o APT::FTPArchive::Release::Codename=stable \
        -o APT::FTPArchive::Release::Architectures="amd64 arm64" -o APT::FTPArchive::Release::Components=main \
        -o APT::FTPArchive::Release::Acquire-By-Hash=yes -o APT::FTPArchive::Release::MD5=false \
        -o APT::FTPArchive::Release::SHA1=false -o APT::FTPArchive::Release::SHA512=false \
        release "$suite" >/tmp/Release
    mv /tmp/Release "$suite/Release"
    "${sign[@]}" --clearsign -o "$suite/InRelease" "$suite/Release"
    "${sign[@]}" --armor --detach-sign -o "$suite/Release.gpg" "$suite/Release"
}

make_rpm_repository() {
    local folder=$1
    mkdir -p "$folder"
    cp /build/packages/*.rpm "$folder"
    createrepo_c --quiet --no-database "$folder"
    "${sign[@]}" --armor --detach-sign -o "$folder/repodata/repomd.xml.asc" "$folder/repodata/repomd.xml"
}

make_repository() {
    local mine out=/build/release/linux
    use_keyring
    gpg --batch --quiet --import /signing.key
    mine=$(fingerprint --list-secret-keys)
    [ "$mine" = "$(fingerprint --show-keys "$public_key")" ] ||
        fail "Packaging/starport.asc is not the other half of your key"
    sign=(gpg --batch --yes --quiet --local-user "$mine" --digest-algo SHA512)

    rpmsign --define "_gpg_name $mine" --define "__gpg $(command -v gpg)" --addsign /build/packages/*.rpm >/dev/null
    rpmkeys --import "$public_key"
    rpmkeys --checksig /build/packages/*.rpm

    rm -rf "$out"
    mkdir -p "$out"
    make_deb_repository "$out/deb"
    make_rpm_repository "$out/rpm"
    cp "$public_key" "$out/starport.asc"
    apt_source >"$out/starport.sources"
    rpm_source >"$out/starport.repo"
}

step=$1
shift
case "$step" in
    key) make_key "$@" ;;
    packages) make_packages "$@" ;;
    repository) make_repository "$@" ;;
    *) fail "there is no $step" ;;
esac
