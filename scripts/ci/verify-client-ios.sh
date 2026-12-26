#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove the native client's build for the iOS simulator on a Mac: it installs on
# the first iPhone Xcode has, starts, and is still there after a while.
#
# Usage: verify-client-ios.sh <zip of the bundle> [<picture of the screen>]
set -eu

BUNDLE="${1:?usage: verify-client-ios.sh <zip of the bundle> [<picture>]}"
PICTURE="${2:-}"
WORK="$(mktemp -d)"
ditto -x -k "${BUNDLE}" "${WORK}"
PHONE="$(xcrun simctl list devices available -j \
    | jq -r '[.devices | to_entries[] | select(.key | contains("iOS")) | .value[] | select(.name | startswith("iPhone"))][0].udid')"
xcrun simctl bootstatus "${PHONE}" -b
xcrun simctl install "${PHONE}" "${WORK}/Selkies Client.app"
process="$(xcrun simctl launch --stdout="${WORK}/log" --stderr="${WORK}/log" "${PHONE}" org.selkies.client | sed 's/.*: //')"
sleep 20
[ -z "${PICTURE}" ] || xcrun simctl io "${PHONE}" screenshot "${PICTURE}"
# The simulator's programs are the Mac's own processes
kill -0 "${process}" || { echo "::error::the program did not stay up; it said:"; cat "${WORK}/log"; exit 1; }
xcrun simctl shutdown "${PHONE}"
echo "ok: the program stays up"
