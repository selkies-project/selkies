#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove the native client's disk image on a Mac: the bundle in it is whole and
# signed, holds a program for both architectures that says its version, names no
# address scheme or file type, and stays up once it is opened as a user opens it.
#
# Usage: verify-client-macos.sh <disk image> [<picture of the screen>]
set -eu

IMAGE="${1:?usage: verify-client-macos.sh <disk image> [<picture>]}"
PICTURE="${2:-}"
WORK="$(mktemp -d)"
hdiutil attach -quiet -nobrowse -readonly -mountpoint "${WORK}/volume" "${IMAGE}"
cp -R "${WORK}/volume/Selkies Client.app" "${WORK}/"
hdiutil detach -quiet "${WORK}/volume"
APP="${WORK}/Selkies Client.app"
PROGRAM="${APP}/Contents/MacOS/selkies-client"

codesign --verify --strict "${APP}"
lipo "${PROGRAM}" -verify_arch arm64 x86_64
"${PROGRAM}" --version | grep '^selkies-client [0-9]'
echo "what this machine decodes:"
"${PROGRAM}" --decoders | tee /dev/stderr | grep '^H.264  *[A-Za-z]' > /dev/null
SELKIES_DECODERS=hardware "${PROGRAM}" --decoders | tee /dev/stderr | grep '^H.264  *VideoToolbox' > /dev/null
echo '{"cmd":"hello"}' | "${PROGRAM}" --agent | head -c 200 | grep '^{'
if plutil -p "${APP}/Contents/Info.plist" | grep -E 'CFBundleURLTypes|CFBundleDocumentTypes'; then
    echo "::error::the bundle takes the above from other programs without asking"
    exit 1
fi
echo "ok: the program starts and answers"

open -n "${APP}" --stdout "${WORK}/log" --stderr "${WORK}/log" --args --data-dir "${WORK}/data"
sleep 15
running="$(pgrep -f "${PROGRAM}" || true)"
[ -n "${running}" ] || { echo "::error::the program did not stay up; it said:"; cat "${WORK}/log"; exit 1; }
[ -z "${PICTURE}" ] || screencapture -x "${PICTURE}" || echo "the screen gives no picture here"
kill "${running}"
echo "ok: the program stays up"
