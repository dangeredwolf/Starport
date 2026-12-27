#!/bin/sh
# Has the library that Cryptomator itself uses make, show or change a vault, see Vault.java. It is built and
# runs in a container:
#
#   tests/cryptomator/run.sh make FOLDER PASSWORD SIV_GCM
#   tests/cryptomator/run.sh show FOLDER PASSWORD
#   tests/cryptomator/run.sh change FOLDER PASSWORD
#
# `cargo test -p starport-core --test vaults -- --ignored` uses it to check that either of us can work with
# what the other one did.
set -eu
cd "$(dirname "$0")"
engine=$(command -v podman || command -v docker)
command=$1
folder=$(cd "$2" && pwd)
shift 2
exec "$engine" run --rm --interactive \
    --volume "$PWD:/source:ro" \
    --volume starport-cryptomator:/root/.m2 \
    --volume "$folder:/vault" \
    docker.io/library/maven:3-eclipse-temurin-25 sh -c '
        set -eu
        cp -r /source /build && cd /build
        # Once is enough, as long as nothing changes.
        cached=/root/.m2/built-$(cat pom.xml src/main/java/*.java | sha1sum | cut -c1-40)
        if [ ! -e "$cached/classpath" ]; then
            mvn --quiet compile dependency:build-classpath -Dmdep.outputFile=/build/classpath >&2
            mkdir -p "$cached" && cp -r target/classes classpath "$cached"
        fi
        exec java -cp "$cached/classes:$(cat "$cached/classpath")" Vault "$@"
    ' sh "$command" /vault "$@"
