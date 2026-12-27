#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove the native client's program for Linux on a machine that has none of the
# tools it was built with, as root: it finds what it links, says its version,
# answers its interface's checks without a display, and with one puts its window
# up. The machine is a pristine container, Debian for all of that, or one at the
# program's floor, which has no X server to spare, for the first three.
#
# Usage: verify-client.sh <the tree build.sh packs, or an AppImage> [<picture of the window>]
set -eu

GIVEN="$(readlink -f "${1:?usage: verify-client.sh <tree or AppImage> [<picture>]}")"
PICTURE="${2:-}"
WORK="$(mktemp -d)"
display=""
client=""
trap 'kill ${client} ${display} 2> /dev/null || true; rm -rf "${WORK}"' EXIT

# What a bare container lacks of what every desktop has: ALSA's library to start at all, and the X
# libraries for the window, without which the program says so and ends
if command -v apt-get > /dev/null; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq > /dev/null
    apt-get install -y -qq --no-install-recommends libasound2t64 libx11-xcb1 libxcursor1 libxi6 \
        libxkbcommon-x11-0 xvfb x11-utils imagemagick > /dev/null
elif command -v dnf > /dev/null; then
    dnf install -y -q alsa-lib > /dev/null
else
    # shellcheck disable=SC2016  # the dollar is the file's own
    sed -i 's|^mirrorlist=|#&|; s|^#baseurl=http://mirror.centos.org/centos/$releasever|baseurl=https://vault.centos.org/centos/7.9.2009|' /etc/yum.repos.d/CentOS-Base.repo
    yum install -y -q alsa-lib > /dev/null
fi

if [ -d "${GIVEN}" ]; then
    PROGRAM="${GIVEN}/bin/selkies-client"
else
    (cd "${WORK}" && "${GIVEN}" --appimage-extract > /dev/null)
    PROGRAM="${WORK}/squashfs-root/AppRun"
    for file in selkies-client.desktop selkies-client.png .DirIcon; do
        test -e "${WORK}/squashfs-root/${file}"
    done
fi
if ldd "$(readlink -f "${PROGRAM}")" 2>&1 | grep 'not found'; then
    echo "::error::the program does not find the libraries above"
    exit 1
fi
"${PROGRAM}" --version | grep '^selkies-client [0-9]'
echo "what this machine decodes:"
"${PROGRAM}" --decoders | tee /dev/stderr | grep '^H.264  *[A-Za-z]' > /dev/null
echo '{"cmd":"hello"}' | "${PROGRAM}" --agent | head -c 200 | grep '^{'
echo "ok: the program starts and answers"

# Its place in the menu, and what it takes away again
export HOME="${WORK}/home" XDG_DATA_HOME="${WORK}/home/share"
mkdir -p "${HOME}/.config"
"${PROGRAM}" --register-handlers
grep -h '^Exec=' "${XDG_DATA_HOME}/applications/selkies-client.desktop" \
    "${XDG_DATA_HOME}/applications/selkies-client-handler.desktop"
"${PROGRAM}" --unregister-handlers
[ -z "$(find "${XDG_DATA_HOME}" -name 'selkies-client*')" ] || { echo "::error::the program left files in the menu"; exit 1; }
echo "ok: the program goes into the menu and out of it"
command -v Xvfb > /dev/null || exit 0

export DISPLAY=:99
Xvfb "${DISPLAY}" -screen 0 1280x800x24 > /dev/null 2>&1 &
display="$!"
until xwininfo -root > /dev/null 2>&1; do
    kill -0 "${display}"
    sleep 1
done
"${PROGRAM}" --data-dir "${WORK}/data" > "${WORK}/log" 2>&1 &
client="$!"
waited=0
until xwininfo -root -tree 2> /dev/null | grep '"selkies-client" "selkies-client"'; do
    if ! kill -0 "${client}" 2> /dev/null || [ "${waited}" -ge 30 ]; then
        echo "::error::the program put up no window; it said:"
        cat "${WORK}/log"
        exit 1
    fi
    sleep 1
    waited=$((waited + 1))
done
sleep 5
kill -0 "${client}" || { echo "::error::the program ended by itself; it said:"; cat "${WORK}/log"; exit 1; }
[ -z "${PICTURE}" ] || import -window root "${PICTURE}"
echo "ok: its window is up"
