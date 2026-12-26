#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Build the native client for the iOS simulator of an Apple silicon Mac:
# selkies-client-<version>-ios-simulator.zip with "Selkies Client.app".
#
# A device takes the target aarch64-apple-ios, `iPhoneOS` for the platform in
# Info-ios.plist, and a signature with a provisioning profile, which only a
# member of Apple's developer program has (infra/client/README.md).
#
# Needs Xcode with its iOS SDK, rustup, and jq (infra/windows/notices.sh).
#
# Usage: ios.sh <out-dir>   (SELKIES_VERSION stamps the version)
set -eux
OUT="$(mkdir -p "${1:?usage: ios.sh <out-dir>}" && cd "$1" && pwd)"
cd "$(dirname "$0")/../.."
VERSION="${SELKIES_VERSION:-0.0.0.dev0}"
NUMBERS="$(printf '%s' "${VERSION}" | sed -nE 's/^([0-9]+\.[0-9]+\.[0-9]+).*$/\1/p')"
[ -n "${NUMBERS}" ] || { echo "ios.sh: ${VERSION} does not begin with three numbers" >&2; exit 1; }
WORK="${SELKIES_BUILD_DIR:-${PWD}/build}/client-ios"
PROFILE="${SELKIES_CARGO_PROFILE:-release}"
TARGET=aarch64-apple-ios-sim
# The oldest system the program starts on, which Info-ios.plist names too
export IPHONEOS_DEPLOYMENT_TARGET=15.0

rm -rf "${WORK}/src" "${WORK}/bundle"
mkdir -p "${WORK}/src"
cp -a Cargo.toml Cargo.lock crates "${WORK}/src/"
sh infra/packaging/stamp-version.sh "${WORK}/src" "${VERSION}"
CARGO_TARGET_DIR="${WORK}/target" cargo build --profile "${PROFILE}" --locked -p selkies-client --bin selkies-client \
    --target "${TARGET}" --manifest-path "${WORK}/src/Cargo.toml"

APP="${WORK}/bundle/Selkies Client.app"
mkdir -p "${APP}"
cp "${WORK}/target/${TARGET}/${PROFILE}/selkies-client" "${APP}/"
sed "s/@NUMBERS@/${NUMBERS}/" infra/client/Info-ios.plist > "${APP}/Info.plist"
plutil -lint "${APP}/Info.plist"
for side in 120 152 180; do
    sips -z "${side}" "${side}" docs/assets/logo/icon-512x512.png --out "${APP}/icon-${side}.png" > /dev/null
done
cp LICENSE "${APP}/LICENSE.txt"
sh infra/windows/notices.sh client "${TARGET}" > "${APP}/THIRD-PARTY-NOTICES.txt"
codesign --force --sign - "${APP}"
ditto -c -k --keepParent "${APP}" "${OUT}/selkies-client-${VERSION}-ios-simulator.zip"
