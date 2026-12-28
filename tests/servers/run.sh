#!/bin/sh
# Runs the tests that need real servers in containers, then removes the containers.
set -eu
cd "$(dirname "$0")"
# Docker cannot always stop those that use the NFS server of the kernel. That says nothing about the tests.
trap 'docker compose down --timeout 1 --volumes || echo "Some containers could not be removed" >&2' EXIT
docker compose up --build --detach
(cd ../.. && cargo test -p starport-core -p starport-drive -p starport-sync -p starport-app --test servers --test app -- --ignored "$@")
