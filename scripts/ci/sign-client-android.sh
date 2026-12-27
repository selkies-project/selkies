#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Sign the native client's package for Android with its permanent key, in place
# of the key its run made for itself (infra/client/android.sh). Android takes an
# update only from the key of the version before, so no other key's package may
# reach anybody.
#
# Without the key nothing is signed and nothing is written, which is no failure.
# With it, the certificate has to be the one on record in
# infra/client/android-certificate.sha256, its SHA-256 as `apksigner verify
# --print-certs` prints it: another key, or none on record, is a failure.
#
# Usage: sign-client-android.sh <package> <out-dir>
#   ANDROID_KEYSTORE_BASE64    the keystore, which holds one key, as base64
#   ANDROID_KEYSTORE_PASSWORD  its password
#   APKSIGNER                  the program that signs, else the newest of ANDROID_HOME
set -eu
PACKAGE="${1:?usage: sign-client-android.sh <package> <out-dir>}"
OUT="${2:?names no folder}"
RECORD="$(dirname "$(readlink -f "$0")")/../../infra/client/android-certificate.sha256"

if [ -z "${ANDROID_KEYSTORE_BASE64:-}" ] || [ -z "${ANDROID_KEYSTORE_PASSWORD:-}" ]; then
    echo "::notice::there is no permanent key for Android, so its package is left out"
    exit 0
fi
[ -s "${RECORD}" ] || { echo "::error::infra/client/android-certificate.sha256 names no certificate for the key"; exit 1; }
wanted="$(tr -d ' \n' < "${RECORD}")"
APKSIGNER="${APKSIGNER:-$(find "${ANDROID_HOME:?names no Android SDK}/build-tools" -name apksigner | sort -V | tail -n 1)}"

umask 077
work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT
printf %s "${ANDROID_KEYSTORE_BASE64}" | base64 -d > "${work}/keystore"
unset ANDROID_KEYSTORE_BASE64
signed="${work}/$(basename "${PACKAGE}")"
"${APKSIGNER}" sign --ks "${work}/keystore" --ks-pass env:ANDROID_KEYSTORE_PASSWORD --out "${signed}" "${PACKAGE}"
"${APKSIGNER}" verify --print-certs "${signed}" > "${work}/certificates"
got="$(sed -n 's/.*certificate SHA-256 digest: *//p' "${work}/certificates" | sort -u)"
if [ "${got}" != "${wanted}" ]; then
    echo "::error::the package is signed by ${got:-nobody}, and ${wanted} is on record"
    exit 1
fi
mkdir -p "${OUT}"
install -m 644 "${signed}" "${OUT}/"
echo "ok: $(basename "${PACKAGE}") is signed by ${got}"
