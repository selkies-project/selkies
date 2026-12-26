#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove the native client's package on an Android device or emulator that adb
# reaches: it installs, starts, and is still there after a while, and again
# after it was put in the background, where the system takes its surface.
#
# Usage: verify-client-android.sh <package> [<picture of the screen>]
set -eu

PACKAGE="${1:?usage: verify-client-android.sh <package> [<picture>]}"
PICTURE="${2:-}"
NAME=org.selkies.client
alive() {
    sleep "$1"
    process="$(adb shell pidof "${NAME}" || true)"
    if [ -z "${process}" ] || [ "${process}" != "${2:-${process}}" ]; then
        echo "::error::the program did not stay up; the system says:"
        adb logcat -d | grep -iE "selkies|DEBUG  *:|AndroidRuntime|RustStdoutStderr" | tail -n 80
        exit 1
    fi
}

adb install "${PACKAGE}"
adb logcat -c
adb shell am start -W -n "${NAME}/android.app.NativeActivity"
alive 20
first="${process}"
[ -z "${PICTURE}" ] || adb exec-out screencap -p > "${PICTURE}"
adb shell input keyevent KEYCODE_HOME
alive 5 "${first}"
adb shell am start -W -n "${NAME}/android.app.NativeActivity"
alive 5 "${first}"
echo "ok: the program stays up, and comes back from the background"
