#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Start an Android emulator without a window on a GitHub runner for Linux, and
# wait until its system is up. It goes on running after the script; where it ends
# or takes too long, what it wrote is shown. It is installed without an answer to
# any license: one the runner's image has not accepted ends the script.
#
# Usage: android-emulator.sh   (ANDROID_HOME names the SDK)
set -eu

SDK="${ANDROID_HOME:?names no Android SDK}"
IMAGE='system-images;android-34;default;x86_64'
LOG="${RUNNER_TEMP:-/tmp}/emulator.log"
HERE="$(dirname "$(readlink -f "$0")")"
# avdmanager goes by XDG_CONFIG_HOME, which a runner sets, and the emulator does not
export ANDROID_AVD_HOME="${HOME}/.android/avd"
mkdir -p "${ANDROID_AVD_HOME}"

echo 'KERNEL=="kvm", GROUP="kvm", MODE="0666", OPTIONS+="static_node=kvm"' | sudo tee /etc/udev/rules.d/99-kvm.rules > /dev/null
sudo udevadm control --reload-rules
sudo udevadm trigger --name-match=kvm

"${HERE}/retry.sh" 3 60 "${SDK}/cmdline-tools/latest/bin/sdkmanager" --install emulator platform-tools "${IMAGE}" \
    < /dev/null > "${LOG}" 2>&1 || { tail -n 40 "${LOG}"; exit 1; }
echo no | "${SDK}/cmdline-tools/latest/bin/avdmanager" create avd --name client --package "${IMAGE}" --device pixel_6
nohup "${SDK}/emulator/emulator" -avd client -no-window -no-audio -no-boot-anim -no-snapshot \
    -camera-back emulated -camera-front emulated -gpu swiftshader_indirect > "${LOG}" 2>&1 &
emulator="$!"
waited=0
until [ "$(timeout 10 "${SDK}/platform-tools/adb" shell getprop sys.boot_completed 2> /dev/null | tr -d '\r')" = 1 ]; do
    if ! kill -0 "${emulator}" 2> /dev/null || [ "${waited}" -ge 60 ]; then
        echo "::error::the emulator did not come up; it wrote:"
        tail -n 60 "${LOG}"
        exit 1
    fi
    sleep 5
    waited=$((waited + 1))
done
echo "ok: the emulator is up"
