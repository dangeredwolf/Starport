#!/bin/bash
# Checks what containers get to see of the signing key, and what happens to it. Everything is a copy in a temporary
# folder, with made up keys, and with stand-ins for Docker, gpg and so on. So it needs none of them.
#
# usage: test-signing.sh
set -euo pipefail

linux=$(cd "$(dirname "$0")/.." && pwd -P)
temp=$(cd "$(mktemp -d)" && pwd -P)
trap 'rm -rf "$temp"' EXIT

fail() {
    echo "FAILED: $*" >&2
    [ ! -s "$temp/output" ] || sed 's/^/    /' "$temp/output" >&2
    exit 1
}
same() { [ "$2" = "$3" ] || fail "$1: expected “$2”, got “$3”"; }
mode() { ls -ld "$1" | cut -c1-10; }
succeeds() { "$@" >"$temp/output" 2>&1 || fail "$* should have worked"; }
fails() { ! "$@" >"$temp/output" 2>&1 || fail "$* should have failed"; }
says() { grep -qF -- "$1" "$temp/output" || fail "it should have said “$1”"; }

# Stand-ins, which come before the real ones. Nothing that could reach a real key or the network is left.
bin=$temp/bin
mkdir "$bin" "$temp/home"
export HOME=$temp/home LOG=$temp/log PATH=$bin:$PATH
unset STARPORT_LINUX_KEY GNUPGHOME
stand_in() {
    { echo '#!/bin/bash' && cat; } >"$bin/$1"
    chmod +x "$bin/$1"
}
for name in podman gh wrangler curl; do stand_in "$name" <<<'echo "$0 should not run" >&2; exit 1'; done
stand_in git <<<'[ "$1" != rev-parse ] || echo 0123456789'
# Writes down what it was asked to run, one argument on each line, and acts like inside.sh does.
stand_in docker <<'END'
[ "$1" = run ] || exit 0
{ printf '%s\n' "$@" && echo; } >>"$LOG"
[ "${FAIL_RUN:-}" != 1 ] || exit 1
for argument; do
    case "$argument" in
        type=bind,source=*,target=/new-key)
            folder=${argument#type=bind,source=}
            folder=${folder%,target=/new-key}
            [ -z "$(ls -A "$folder")" ] || exit 1
            ls -ld "$folder" | cut -c1-10 >"$LOG.folder"
            echo "made up private half" >"$folder/private.key"
            echo "made up public half" >"$folder/starport.asc"
            [ -z "${RACE:-}" ] || echo "somebody else's" >"$RACE"
            ;;
        packages) mkdir -p build/packages && touch build/packages/starport.deb build/packages/starport.rpm ;;
    esac
done
END

repository=$temp/repository
mkdir -p "$repository/apps/Scripts" "$repository/release-notes"
cp "$linux/../Scripts/publish.sh" "$repository/apps/Scripts"
mkdir "$repository/apps/linux"
cp -R "$linux/Scripts" "$linux/Packaging" "$repository/apps/linux"
printf '[workspace.package]\nversion = "1.2.3"\n\n' >"$repository/Cargo.toml"
touch "$repository/release-notes/1.2.3.md"
app=$repository/apps/linux
release=$app/Scripts/release.sh
public=$app/Packaging/starport.asc
rm -f "$public"
keys="$temp/some keys"
# With other keys next to it, like those of the other platforms.
mkdir "$keys"
chmod 755 "$keys"
echo "not for Linux" >"$keys/other.key"
chmod 640 "$keys/other.key"
export STARPORT_LINUX_KEY="$keys/linux.key"

echo "==> release.sh key"
FAIL_RUN=1 fails "$release" key
[ ! -e "$STARPORT_LINUX_KEY" ] && [ ! -e "$public" ] || fail "there is half a key"
: >"$LOG"
succeeds "$release" key
same "private half" "made up private half" "$(cat "$STARPORT_LINUX_KEY")"
same "public half" "made up public half" "$(cat "$public")"
same "mode of the key" -rw------- "$(mode "$STARPORT_LINUX_KEY")"
same "mode of the new folder" drwx------ "$(cat "$LOG.folder")"
same "mode of the folder that was there" drwxr-xr-x "$(mode "$keys")"
same "mode of the other key" -rw-r----- "$(mode "$keys/other.key")"
same "files next to the key" "linux.key other.key" "$(ls -A "$keys" | xargs)"
grep -qx "type=bind,source=$keys/\.new-key\.[^/,]*,target=/new-key" "$LOG" || fail "the new folder is not mounted"
same "mounts" 2 "$(grep -cE '^(-v|--mount)$' "$LOG")"
! grep -q ':/build$' "$LOG" || fail "making a key does not need build"
grep -qx none "$LOG" || fail "making a key does not need a network"

echo "==> release.sh key, with a key"
fails "$release" key
says "there is a key already"
rm "$public"
fails "$release" key
says "there is a key already"
same "key" "made up private half" "$(cat "$STARPORT_LINUX_KEY")"
rm "$STARPORT_LINUX_KEY"
RACE=$STARPORT_LINUX_KEY fails "$release" key
same "key that turned up" "somebody else's" "$(cat "$STARPORT_LINUX_KEY")"
[ ! -e "$public" ] || fail "there is a public half that belongs to nothing"
rm "$STARPORT_LINUX_KEY"
succeeds env -u STARPORT_LINUX_KEY "$release" key
same "mode of the default folder" drwx------ "$(mode "$HOME/.starport")"
same "mode of the default key" -rw------- "$(mode "$HOME/.starport/updates-linux.key")"

echo "==> release.sh build"
# One from before, by another name, and that nobody may write to.
echo "from before" >"$keys/old.key"
chmod 400 "$keys/old.key"
ln -s old.key "$keys/link.key"
for name in old link; do
    : >"$LOG"
    STARPORT_LINUX_KEY=$keys/$name.key succeeds "$release" build
    same "key" "from before" "$(cat "$keys/old.key")"
    same "mode of the key" -r-------- "$(mode "$keys/old.key")"
    same "containers" 3 "$(grep -cx run "$LOG")"
    same "mentions of keys" "type=bind,source=$keys/old.key,target=/signing.key,readonly" "$(grep -F "$keys" "$LOG")"
    # The container with the key is the last one, and the only one without a network.
    same "containers without a network" 1 "$(grep -cx none "$LOG")"
    awk -v RS= 'END { exit !(/\nnone\n/ && /\nrepository$/) }' "$LOG" || fail "the last container should sign"
done

echo "==> Keys in the repository"
: >"$LOG"
mkdir "$app/build/mine"
echo "in the wrong place" >"$app/build/mine/linux.key"
STARPORT_LINUX_KEY=$app/build/mine/linux.key fails "$release" build
says "is in the repository"
ln -s "$app/build/mine/linux.key" "$keys/inside.key"
STARPORT_LINUX_KEY=$keys/inside.key fails "$release" build
says "is in the repository"
rm "$public"
STARPORT_LINUX_KEY=$app/build/mine/new.key fails "$release" key
says "is in the repository"
same "containers" "" "$(cat "$LOG")"

echo "==> container.sh"
fails "$app/Scripts/container.sh" --signing-key "$keys" tools repository
fails "$app/Scripts/container.sh" --signing-key "$keys/missing.key" tools repository
fails "$app/Scripts/container.sh" --signing-key old.key tools repository
fails "$app/Scripts/container.sh" --new-key "$keys,readonly" tools key
same "containers" "" "$(cat "$LOG")"

echo "==> inside.sh"
# The same script, but with the folders of the container in the temporary one.
root=$temp/root
mkdir -p "$root/source/apps/linux" "$root/new-key"
cp -R "$app/Packaging" "$root/source/apps/linux"
sed -E "s#(^|[ =\"'>])/(source|build|new-key|signing\.key)#\1$root/\2#g" "$linux/Packaging/inside.sh" >"$temp/inside.sh"
stand_in chown <<<'printf "%s\n" "$*" >>"$LOG"'
stand_in gpg <<'END'
case "$*" in
    *--export-secret-keys*) echo "made up private half" ;;
    *--export*) echo "made up public half" ;;
    *--import*) cat "${!#}" >/dev/null ;;
    *--with-colons*) echo "fpr:::::::::0123456789ABCDEF:" ;;
esac
END
for name in rpmsign rpmkeys; do stand_in "$name" <<<'exit 0'; done
stand_in createrepo_c <<<'mkdir "${!#}/repodata" && touch "${!#}/repodata/repomd.xml"'
stand_in apt-ftparchive <<<'echo "made up"'
stand_in sha256sum <<<'echo "0123 $1"'

: >"$LOG"
succeeds bash "$temp/inside.sh" key
same "private half" "made up private half" "$(cat "$root/new-key/private.key")"
same "mode of the private half" -rw------- "$(mode "$root/new-key/private.key")"
same "public half" "made up public half" "$(cat "$root/new-key/starport.asc")"
same "changes of owners" "--no-dereference --reference=$root/new-key $root/new-key/private.key
--no-dereference --reference=$root/new-key $root/new-key/starport.asc" "$(cat "$LOG")"

rm -r "$root/new-key"
mkdir -p "$root/build/packages"
touch "$root/build/packages/starport.deb" "$root/build/packages/starport.rpm"
cp "$keys/old.key" "$root/signing.key"
echo "made up public half" >"$root/source/apps/linux/Packaging/starport.asc"
: >"$LOG"
succeeds bash "$temp/inside.sh" repository
[ -f "$root/build/release/linux/starport.repo" ] || fail "there is no repository"
same "key" "from before" "$(cat "$root/signing.key")"
same "mode of the key" -r-------- "$(mode "$root/signing.key")"
same "changes of owners" "-R --reference=$root/build $root/build" "$(cat "$LOG")"

echo "All good"
