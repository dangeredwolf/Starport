#!/bin/bash
# Runs Packaging/inside.sh in a container that has all it needs, with Docker or Podman. The other scripts here use it.
#
# usage: container.sh [--signing-key FILE | --new-key FOLDER] tools|amd64|arm64 STEP...
#
# With --signing-key, the container can read that one file, and nothing next to it. With --new-key, it can write to that
# folder, and not to build. Neither has a network. The paths have to be absolute.
#
# The first word after that is the part of Packaging/Containerfile to use: one for each architecture, and one without
# libraries.
set -euo pipefail

cd "$(dirname "$0")/.."

if command -v docker >/dev/null; then
    engine=docker
elif command -v podman >/dev/null; then
    engine=podman
else
    echo "error: this needs Docker or Podman" >&2
    exit 1
fi

mkdir -p build
# Fedora would not let the container get at the folders otherwise.
options=(--rm --security-opt label=disable -v "$PWD/../..:/source:ro" --tmpfs /source/apps/android:ro)
# Unlike -v, --mount fails if there is nothing at the path, instead of making a folder there.
case "${1:-}" in
    --signing-key | --new-key)
        case "$2" in
            *,*) echo "error: there may be no comma in $2" >&2 && exit 1 ;;
            /*) ;;
            *) echo "error: $2 is not an absolute path" >&2 && exit 1 ;;
        esac
        options+=(--network none)
        if [ "$1" = --signing-key ]; then
            [ -f "$2" ] || { echo "error: $2 is not a file" >&2 && exit 1; }
            options+=(-v "$PWD/build:/build" --mount "type=bind,source=$2,target=/signing.key,readonly")
        else
            options+=(--mount "type=bind,source=$2,target=/new-key")
        fi
        shift 2
        ;;
    *) options+=(-v "$PWD/build:/build") ;;
esac

stage=$1
shift
# Only takes long the first time.
$engine build --quiet --target "$stage" -t "starport-packaging:$stage" -f Packaging/Containerfile Packaging >/dev/null
exec $engine run "${options[@]}" "starport-packaging:$stage" /source/apps/linux/Packaging/inside.sh "$@"
