#!/bin/bash
# Starts and stops the OpenSSH server that the tests use. It runs on the Mac, as the current user and
# only for this Mac, because it does not work from within a simulator.
#
# usage: test-server.sh start    starts it, in place of one that was started earlier
#        test-server.sh stop     stops it, and removes its folder
#        test-server.sh status   whether it can be used
set -euo pipefail

# Android's tests have their own.
root=${STARPORT_TEST_ROOT:-/tmp/starport-ios-tests}
# A link with a slash at the end would look like the folder that it leads to.
root=${root%/}
# Says which folder was made here, so that no other is ever removed. A copy of it is another folder.
mark=$root/.starport-test-server

is_ours() {
    [ ! -L "$root" ] && [ -d "$root" ] && [ -O "$root" ] && [ -f "$mark" ] &&
        [ "$(cat "$mark")" = "$(ls -di "$root")" ]
}

# Something else may have got the number of the process since.
is_running() {
    [ -f "$root/pid" ] && pid=$(cat "$root/pid") &&
        ps -ww -o command= -p "$pid" 2>/dev/null | grep -qF -- "-f $root/sshd_config"
}

stop() {
    [ -e "$root" ] || [ -L "$root" ] || return 0
    if ! is_ours; then
        echo "error: $root is not from this script, so it is left alone. Move it away, or set" \
            "STARPORT_TEST_ROOT to a folder that does not exist yet" >&2
        exit 1
    fi
    if is_running; then
        pkill -P "$pid" || true
        kill "$pid" || true
    fi
    rm -rf "$root"
}

case "${1:-}" in
    start) stop ;;
    stop)
        stop
        exit
        ;;
    status)
        is_ours && is_running && [ -f "$root/port" ] && nc -z 127.0.0.1 "$(cat "$root/port")" 2>/dev/null
        exit
        ;;
    *)
        echo "usage: $0 start | stop | status" >&2
        exit 1
        ;;
esac

# Fails if somebody else was faster.
mkdir -m 700 "$root"
ls -di "$root" >"$mark"
mkdir "$root/home"
for key in host key other-key; do
    ssh-keygen -q -t ed25519 -N "" -C "" -f "$root/$key"
done
cp "$root/key.pub" "$root/authorized_keys"
id -un >"$root/user"
port=$((20000 + RANDOM))
cat >"$root/sshd_config" <<END
ListenAddress 127.0.0.1
Port $port
HostKey $root/host
PidFile none
AuthorizedKeysFile $root/authorized_keys
StrictModes no
UsePAM no
PerSourcePenalties no
MaxStartups 100
PasswordAuthentication no
KbdInteractiveAuthentication no
# Not in the real home folder, where tests could do harm.
Subsystem sftp internal-sftp -d $root/home
END
/usr/sbin/sshd -D -f "$root/sshd_config" -E "$root/log" </dev/null >/dev/null 2>&1 &
echo $! >"$root/pid"
for _ in $(seq 50); do
    if nc -z 127.0.0.1 "$port"; then
        # Last, as the tests look for this.
        echo "$port" >"$root/port"
        exit 0
    fi
    sleep 0.1
done
cat "$root/log"
exit 1
