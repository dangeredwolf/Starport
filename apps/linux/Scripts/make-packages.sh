#!/bin/bash
# Builds packages for Debian, Ubuntu, Fedora and the like, in build/packages. Needs Docker or Podman.
#
# usage: make-packages.sh [--with-repository] [amd64] [arm64]
#
# Without an architecture, it is the one of this computer. With --with-repository, installing the package also makes
# the system look for updates. Only release.sh asks for that.
set -euo pipefail

cd "$(dirname "$0")/.."

with_repository=0
if [ "${1:-}" = --with-repository ]; then
    with_repository=1
    shift
fi
if [ $# = 0 ]; then
    case "$(uname -m)" in
        arm64 | aarch64) set -- arm64 ;;
        *) set -- amd64 ;;
    esac
fi
version=$(sed -n '/^\[workspace.package\]/,/^$/s/^version = "\(.*\)"$/\1/p' ../../Cargo.toml)

# Nothing from the last time may get into a release.
rm -rf build/packages
for architecture; do
    case "$architecture" in
        amd64 | arm64) ;;
        *) echo "error: there are only packages for amd64 and arm64" >&2 && exit 1 ;;
    esac
    Scripts/container.sh "$architecture" packages "$version" "$with_repository" "$architecture"
done
ls build/packages/*
