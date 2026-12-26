#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Build the native client's release media for macOS, on a Mac:
# selkies-client-<version>-macos.dmg, a disk image with "Selkies Client.app",
# one program for both architectures, and a link to the folder it is dragged to.
#
# It is signed for the machine alone (an ad-hoc signature), which Apple silicon
# asks of every program; whoever downloads it has to allow it in the system's
# settings. The signature of a developer Apple knows, and Apple's notarization
# after it, go where the comments below say.
#
# Needs Xcode's command line tools, rustup, and jq (infra/windows/notices.sh).
#
# Usage: macos.sh <out-dir>   (SELKIES_VERSION stamps the version)
set -eux
OUT="$(mkdir -p "${1:?usage: macos.sh <out-dir>}" && cd "$1" && pwd)"
cd "$(dirname "$0")/../.."
VERSION="${SELKIES_VERSION:-0.0.0.dev0}"
NUMBERS="$(printf '%s' "${VERSION}" | sed -nE 's/^([0-9]+\.[0-9]+\.[0-9]+).*$/\1/p')"
[ -n "${NUMBERS}" ] || { echo "macos.sh: ${VERSION} does not begin with three numbers" >&2; exit 1; }
WORK="${SELKIES_BUILD_DIR:-${PWD}/build}/client"
PROFILE="${SELKIES_CARGO_PROFILE:-release}"
# The oldest system the program starts on, which Info.plist names too
export MACOSX_DEPLOYMENT_TARGET=11.0

SRC="${WORK}/src"
rm -rf "${SRC}" "${WORK}/image"
mkdir -p "${SRC}" "${WORK}/image"
cp -a Cargo.toml Cargo.lock crates "${SRC}/"
sh infra/packaging/stamp-version.sh "${SRC}" "${VERSION}"
# In one call, so that the two links, which take one processor each, run side by side
CARGO_TARGET_DIR="${WORK}/target" cargo build --profile "${PROFILE}" --locked -p selkies-client \
    --target aarch64-apple-darwin --target x86_64-apple-darwin --manifest-path "${SRC}/Cargo.toml"

APP="${WORK}/image/Selkies Client.app"
mkdir -p "${APP}/Contents/MacOS" "${APP}/Contents/Resources"
lipo -create -output "${APP}/Contents/MacOS/selkies-client" \
    "${WORK}/target/aarch64-apple-darwin/${PROFILE}/selkies-client" \
    "${WORK}/target/x86_64-apple-darwin/${PROFILE}/selkies-client"
sed "s/@NUMBERS@/${NUMBERS}/" infra/client/Info.plist > "${APP}/Contents/Info.plist"
plutil -lint "${APP}/Contents/Info.plist"
cp LICENSE "${APP}/Contents/Resources/LICENSE.txt"
sh infra/windows/notices.sh client aarch64-apple-darwin > "${APP}/Contents/Resources/THIRD-PARTY-NOTICES.txt"
ICONS="${WORK}/selkies-client.iconset"
rm -rf "${ICONS}"
mkdir -p "${ICONS}"
for side in 16 32 128 256 512; do
    sips -z "${side}" "${side}" docs/assets/logo/icon-512x512.png --out "${ICONS}/icon_${side}x${side}.png" > /dev/null
    [ "${side}" = 512 ] || sips -z "$((side * 2))" "$((side * 2))" docs/assets/logo/icon-512x512.png \
        --out "${ICONS}/icon_${side}x${side}@2x.png" > /dev/null
done
iconutil -c icns -o "${APP}/Contents/Resources/selkies-client.icns" "${ICONS}"

# Everything it links has to be the system's
if otool -L "${APP}/Contents/MacOS/selkies-client" | grep -E '^[[:space:]]' | grep -vE '^[[:space:]]+(/usr/lib/|/System/Library/)'; then
    echo "macos.sh: the program links the libraries above, which are not the system's" >&2
    exit 1
fi

# A developer's signature goes here in place of this one: that identity for `-`, with
# --options runtime --timestamp and the entitlements com.apple.security.device.audio-input and com.apple.security.device.camera
codesign --force --sign - "${APP}"
codesign --verify --strict --verbose=2 "${APP}"

ln -s /Applications "${WORK}/image/Applications"
DMG="${OUT}/selkies-client-${VERSION}-macos.dmg"
# The system's indexer may hold the new volume for a moment
scripts/ci/retry.sh 5 10 hdiutil create -volname "Selkies Client" -srcfolder "${WORK}/image" -ov -format UDZO "${DMG}"
# Notarization goes here: `notarytool submit --wait` with the image, then `stapler staple`
ls -la "${DMG}"
