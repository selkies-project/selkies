#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove the native client's package on an Android device or emulator that adb
# reaches: it installs, starts, and is still there after a while, and again
# after it was put in the background, where the system takes its surface. Its hub
# fills the screen and keeps clear of the system's bars, upright and on its side
# (client-picture.sh). It draws again after the system has made its activity anew
# in the same process: for a theme's overlay, a change no manifest can name, and
# for a start that clears the task.
#
# Usage: verify-client-android.sh <package> [<picture of the screen>]
set -eu

PACKAGE="${1:?usage: verify-client-android.sh <package> [<picture>]}"
PICTURE="${2:-}"
NAME=org.selkies.client
# Says what the program and the system wrote, and where each of its threads is
tell() {
    adb logcat -d | grep -E " $(adb shell pidof "${NAME}" || echo none) |ActivityManager|ActivityTaskManager|ANR " | tail -n 150
    adb root > /dev/null 2>&1 && adb wait-for-device || true
    process="$(adb shell pidof "${NAME}" || true)"
    [ -z "${process}" ] || adb shell debuggerd -b "${process}" | grep -vE "^ *$|/apex/com.android.art" | head -n 400 || true
}

alive() {
    sleep "$1"
    process="$(adb shell pidof "${NAME}" || true)"
    if [ -z "${process}" ] || [ "${process}" != "${2:-${process}}" ]; then
        echo "::error::the program did not stay up; the system says:"
        adb logcat -d | grep -iE "selkies|DEBUG  *:|AndroidRuntime|RustStdoutStderr" | tail -n 80
        exit 1
    fi
}

# Checks what the screen shows, and keeps the picture as $1 where one is asked for
look() {
    adb exec-out screencap > "${WORK}/screen"
    adb logcat -d > "${WORK}/log"
    [ -z "${PICTURE}" ] || adb exec-out screencap -p > "$1"
    "${HERE}/client-picture.sh" hub "${WORK}/screen" "${WORK}/log" || failed=1
}

HERE="$(dirname "$(readlink -f "$0")")"
WORK="$(mktemp -d)"
failed=0
adb install "${PACKAGE}"
adb logcat -c
adb shell am start -W -n "${NAME}/android.app.NativeActivity"
alive 20
first="${process}"
look "${PICTURE}"
adb shell settings put system accelerometer_rotation 0
adb shell settings put system user_rotation 1
alive 5 "${first}"
look "${PICTURE%.png}-landscape.png"
# The three buttons of the emulator's system are beside a phone's window that lies on its side
if ! sed -n 's/.*insets in pixels: //p' "${WORK}/log" | tail -n 1 | awk '{ exit !($2 + $4 > 0) }'; then
    echo "::error::the program goes by the insets of the upright screen after it was turned"
    failed=1
fi
adb shell settings put system user_rotation 0
alive 5 "${first}"
adb shell input keyevent KEYCODE_HOME
alive 5 "${first}"
adb shell am start -W -n "${NAME}/android.app.NativeActivity"
alive 5 "${first}"

# How often the program was given an activity
starts() {
    adb logcat -d | grep -c 'the activity starts' || true
}

# Checks that the program was given another activity than the $1 it had, and draws it
anew() {
    alive 8 "${first}"
    if [ "$(starts)" -le "$1" ]; then
        echo "::error::the program was given no new activity by $2"
        failed=1
    fi
    look "${PICTURE%.png}-$2.png"
}

overlay="$(adb shell cmd overlay list --user 0 | tr -d '\r' \
    | sed -nE 's/^\[ \] (com\.android\.theme\.(icon|font|color)\.[a-z0-9_.]*)$/\1/p' | head -n 1)"
if [ -n "${overlay}" ]; then
    before="$(starts)"
    adb shell cmd overlay enable --user 0 "${overlay}"
    anew "${before}" overlay
    adb shell cmd overlay disable --user 0 "${overlay}"
    alive 5 "${first}"
else
    echo "::warning::this system has no theme's overlay to enable"
fi
before="$(starts)"
# FLAG_ACTIVITY_NEW_TASK and FLAG_ACTIVITY_CLEAR_TASK
adb shell am start -W -f 0x10008000 -n "${NAME}/android.app.NativeActivity"
anew "${before}" cleared
[ "${failed}" = 0 ] || { tell; exit 1; }
echo "ok: the program stays up, and comes back from the background"
