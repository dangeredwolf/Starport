#!/bin/bash
# Runs the tests on this computer and on the device or emulator that is connected. For the latter it starts
# an OpenSSH server here, as the current user and only for this computer, which the device then gets to see.
#
# usage: test.sh [CLASS[#TEST]]
set -euo pipefail

cd "$(dirname "$0")/.."
sdk=${ANDROID_HOME:-$HOME/Library/Android/sdk}
if [ -f local.properties ]; then
    sdk=$(sed -n 's/^sdk.dir=//p' local.properties | sed 's/\\//g')
fi
adb=$sdk/platform-tools/adb
app=com.dangeredwolf.starport

[ $# -gt 0 ] && tasks="" || tasks=:app:testDebugUnitTest
./gradlew -q $tasks :app:assembleDebug :app:assembleDebugAndroidTest

export STARPORT_TEST_ROOT=${STARPORT_TEST_ROOT:-/tmp/starport-android-tests}
server=../ios/Scripts/test-server.sh
# Leave it alone if somebody else has started it, unless all that is left of it is its folder.
if ! "$server" status; then
    "$server" start
    trap '"$server" stop; "$adb" reverse --remove "tcp:$port" 2>/dev/null || true' EXIT
fi
port=$(cat "$STARPORT_TEST_ROOT/port")
[ -n "$("$adb" reverse --list | grep "tcp:$port ")" ] || "$adb" reverse "tcp:$port" "tcp:$port"

# The one in tests/servers, where there is sudo. Without it, tests that need that are skipped.
if nc -z 127.0.0.1 2125 2>/dev/null; then "$adb" reverse tcp:2125 tcp:2125; fi

"$adb" install -r -t app/build/outputs/apk/debug/app-debug.apk >/dev/null
"$adb" install -r -t app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk >/dev/null
# Gradle would remove the app afterwards, with everything that was saved in it.
result=$("$adb" shell am instrument -w -e port "$port" -e user "$(cat "$STARPORT_TEST_ROOT/user")" \
    -e key "$(base64 <"$STARPORT_TEST_ROOT/key" | tr -d '\n')" ${1:+-e class "$app.$1"} \
    "$app.test/androidx.test.runner.AndroidJUnitRunner")
echo "$result"
grep -q '^OK' <<<"$result"
