#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Build the native client's release media for Linux on this machine's
# architecture: selkies-client-<version>-<arch>-linux-gnu.tar.gz, a tree with
# the program under bin/ and its desktop entry, icons, and licenses under
# share/, which runs where it is unpacked and installs under any prefix; and
# the AppImage infra/appimage/build.sh repackages from it.
#
# The program is compiled in the builder image the server's glibc bundle is
# (infra/bundle/toolchain.sh `base`), so it runs wherever the server does.
# infra/windows/build.sh and infra/client/macos.sh make the other systems'.
# Needs docker, cargo and jq (infra/windows/notices.sh), and what the AppImage
# takes.
#
# Usage: build.sh <out-dir>   (SELKIES_VERSION stamps the version)
set -eux
OUT="$(mkdir -p "${1:?usage: build.sh <out-dir>}" && readlink -f "$1")"
cd "$(readlink -f "$(dirname "$0")")/../.."
VERSION="${SELKIES_VERSION:-0.0.0.dev0}"
ARCH="$(uname -m)"
WORK="${SELKIES_BUILD_DIR:-${PWD}/build}/client"
mkdir -p "${WORK}/build" "${WORK}/program"
docker run --rm -v "${PWD}:/repo:ro" -v "${WORK}/build:/build" -v "${WORK}/program:/out" \
    -e SELKIES_VERSION="${VERSION}" -e SELKIES_CARGO_PROFILE "$(sh infra/bundle/toolchain.sh base glibc)" sh -c \
    'sh /repo/infra/client/build-in-image.sh /out; status=$?; chown -R "$1" /out /build; exit "${status}"' \
    _ "$(id -u):$(id -g)"

NAME="selkies-client-${VERSION}-${ARCH}-linux-gnu"
TREE="${WORK}/${NAME}"
rm -rf "${TREE}"
install -Dm755 "${WORK}/program/selkies-client" "${TREE}/bin/selkies-client"
install -Dm644 infra/client/selkies-client.desktop "${TREE}/share/applications/selkies-client.desktop"
install -Dm644 docs/assets/logo/icon-192x192.png "${TREE}/share/icons/hicolor/192x192/apps/selkies-client.png"
install -Dm644 docs/assets/logo/icon-512x512.png "${TREE}/share/icons/hicolor/512x512/apps/selkies-client.png"
install -Dm644 docs/assets/logo/selkies.svg "${TREE}/share/icons/hicolor/scalable/apps/selkies-client.svg"
install -Dm644 LICENSE "${TREE}/share/doc/selkies-client/LICENSE.txt"
sh infra/windows/notices.sh client "${ARCH}-unknown-linux-gnu" > "${TREE}/share/doc/selkies-client/THIRD-PARTY-NOTICES.txt"
tar -C "${WORK}" --owner=0 --group=0 -czf "${OUT}/${NAME}.tar.gz" "${NAME}"
infra/appimage/build.sh "${OUT}/${NAME}.tar.gz" "${OUT}"
