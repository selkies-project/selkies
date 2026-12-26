#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove a session of the native client from end to end: a server on this machine
# shows a desktop of four colored fields (tests/tools/x11_fields.c), the client
# connects to it, and then
#   - the four fields stand in the client's picture, each in its place,
#   - a tap in the middle of a field is a click at that place of the desktop,
#   - text typed at the client arrives.
# Each is said by itself, and the script fails if any is missing that is not named as pending.
#
# Where the client runs:
#   android        the installed package, on the device or emulator adb reaches,
#                  whose 10.0.2.2 is this machine
#   x11 <program>  the program for Linux, on an X server of its own
#
# Usage: verify-client-session.sh <server program> <folder for logs and pictures> android|x11 [<program>]
#   SELKIES_SESSION_DISPLAYS  the numbers of the two X servers ("91 92")
#   SELKIES_SESSION_PORT      the server's port (18480)
#   SELKIES_SESSION_PENDING   what the client cannot do there yet, of "tap" and "text": tried all
#                             the same, and a warning where it fails
set -eu

SERVER="${1:?usage: verify-client-session.sh <server program> <folder> android|x11 [<program>]}"
OUT="${2:?names no folder}"
WHERE="${3:?android or x11}"
PROGRAM="${4:-}"
PORT="${SELKIES_SESSION_PORT:-18480}"
DISPLAYS="${SELKIES_SESSION_DISPLAYS:-91 92}"
DESK=":${DISPLAYS% *}"
SEEN=":${DISPLAYS#* }"
TOOLS="$(dirname "$(readlink -f "$0")")/../../tests/tools"
NAME=org.selkies.client
TEXT=hello42
mkdir -p "${OUT}"
OUT="$(readlink -f "${OUT}")"
started=
failed=
trap 'end' EXIT

end() {
    # shellcheck disable=SC2086  # the numbers of the processes, one word each
    [ -z "${started}" ] || kill ${started} 2> /dev/null || true
}

# Says that $1, one of "picture", "tap" and "text", failed, and with what: $2
fail() {
    case " ${SELKIES_SESSION_PENDING:-} " in
        *" $1 "*) echo "::warning::pending: $2" ;;
        *) echo "::error::$2"; failed=1 ;;
    esac
}

# --- the client's side: what it is started with, looked at with and touched with ---

link() {
    echo "selkies://connect?url=http://$1:${PORT}&username=u&password=p"
}

case "${WHERE}" in
    android)
        launch() {
            adb shell am force-stop "${NAME}"
            adb logcat -c
            adb shell "setprop debug.selkies.open '$(link 10.0.2.2)'"
            adb shell am start -W -n "${NAME}/android.app.NativeActivity"
        }
        # A header of width, height, format and color space, four bytes each, then RGBA
        look() { adb exec-out screencap > "$1.raw"; adb exec-out screencap -p > "$1.png"; }
        tap() { adb shell input tap "$1" "$2"; }
        write() { adb shell input text "$1"; }
        said() { adb logcat -d | grep -iE 'selkies|DEBUG  *:|AndroidRuntime|RustStdoutStderr' | tail -n 80; }
        ;;
    x11)
        launch() {
            Xvfb "${SEEN}" -screen 0 540x1100x24 -nolisten tcp > /dev/null 2>&1 &
            started="${started} $!"
            sleep 2
            DISPLAY="${SEEN}" "${PROGRAM:?names no program}" --data-dir "${OUT}/data" \
                --open-url "$(link 127.0.0.1)" > "${OUT}/client.log" 2>&1 &
            started="${started} $!"
        }
        look() {
            printf '\034\002\000\000\114\004\000\000\000\000\000\000\000\000\000\000' > "$1.raw"
            ffmpeg -loglevel error -f x11grab -video_size 540x1100 -i "${SEEN}" -frames:v 1 \
                -f rawvideo -pix_fmt rgba - >> "$1.raw"
            ffmpeg -loglevel error -y -f x11grab -video_size 540x1100 -i "${SEEN}" -frames:v 1 "$1.png"
        }
        tap() { DISPLAY="${SEEN}" xdotool mousemove "$1" "$2" sleep 0.3 click 1; }
        # Without a window manager, nothing gives the window the focus
        write() {
            window="$(DISPLAY="${SEEN}" xdotool search --onlyvisible --name . | tail -n 1)"
            DISPLAY="${SEEN}" xdotool windowfocus --sync "${window}" sleep 0.3 type --delay 80 "$1"
        }
        said() { tail -n 80 "${OUT}/client.log"; }
        ;;
    *)
        echo "verify-client-session: no client runs on '${WHERE}'" >&2
        exit 2
        ;;
esac

# --- the picture ---

# Prints "<field> <left> <top> <right> <bottom>" for each field of the raw picture $1, from
# every eighth pixel of every eighth row. A row or column belongs to a field where it holds at
# least half as much of its color as the fullest one, so a stray color in the interface is none.
fields() {
    # shellcheck disable=SC2046  # width and height, one word each
    set -- "$1" $(od -An -N8 -tu4 "$1")
    row=0
    while [ "${row}" -lt "$3" ]; do
        echo "row ${row}"
        od -An -v -tu1 -w32 -j "$((16 + row * $2 * 4))" -N "$(($2 * 4))" "$1"
        row=$((row + 8))
    done | awk '
        function near(r, g, b) { return ($1-r)^2 < 2500 && ($2-g)^2 < 2500 && ($3-b)^2 < 2500 }
        $1 == "row" { y = $2; x = 0; next }
        {
            f = near(200, 40, 40) ? "red" : near(40, 160, 60) ? "green" : near(40, 60, 200) ? "blue" : \
                near(220, 200, 40) ? "yellow" : ""
            if (f != "") { rows[f, y]++; columns[f, x]++; if (x > right) right = x }
            x += 8
        }
        function span(count, f, last,    i, most, from, to) {
            for (i = 0; i <= last; i += 8) if (count[f, i] > most) most = count[f, i]
            from = -1
            for (i = 0; i <= last; i += 8) if (most > 4 && count[f, i] * 2 >= most) { if (from < 0) from = i; to = i }
            first = from; end = to
        }
        END {
            split("red green blue yellow", names, " ")
            for (n = 1; n <= 4; n++) {
                span(columns, names[n], right); left = first; far = end
                span(rows, names[n], y)
                if (left >= 0 && first >= 0) print names[n], left, first, far + 8, end + 8
            }
        }'
}

# The edge $3 (2 left, 3 top, 4 right, 5 bottom) of the field $2 in the list $1
edge() {
    awk -v f="$2" -v n="$3" '$1 == f { print $n }' "$1"
}

# Whether the list $1 has each field in its place
in_place() {
    [ "$(wc -l < "$1")" -eq 4 ] &&
        [ "$(edge "$1" red 4)" -le "$(($(edge "$1" green 2) + 16))" ] &&
        [ "$(edge "$1" blue 4)" -le "$(($(edge "$1" yellow 2) + 16))" ] &&
        [ "$(edge "$1" red 5)" -le "$(($(edge "$1" blue 3) + 16))" ] &&
        [ "$(edge "$1" green 5)" -le "$(($(edge "$1" yellow 3) + 16))" ]
}

# --- the session ---

make -s -C "${TOOLS}" x11_fields
Xvfb "${DESK}" -screen 0 4096x4096x24 -nolisten tcp > /dev/null 2>&1 &
started="$!"
sleep 2
"${TOOLS}/x11_fields" "${DESK}" > "${OUT}/desktop.log" &
started="${started} $!"
DISPLAY="${DESK}" "${SERVER}" --addr=127.0.0.1 --port="${PORT}" --mode=websockets --wayland=false --encoder=h264enc \
    --use-cpu=true --basic-auth-user=u --basic-auth-password=p > "${OUT}/server.log" 2>&1 &
started="${started} $!"
waited=0
until curl -s -o /dev/null "http://127.0.0.1:${PORT}/"; do
    waited=$((waited + 1))
    [ "${waited}" -lt 60 ] || { echo "::error::the server did not start; it wrote:"; tail -n 40 "${OUT}/server.log"; exit 1; }
    sleep 1
done

launch
waited=0
while sleep 5; do
    look "${OUT}/session"
    fields "${OUT}/session.raw" > "${OUT}/fields"
    ! in_place "${OUT}/fields" || break
    waited=$((waited + 1))
    if [ "${waited}" -ge 12 ]; then
        fail picture "the desktop is not in the client's picture; found: $(tr '\n' ';' < "${OUT}/fields")"
        echo "the client says:"
        said
        echo "the server says:"
        tail -n 30 "${OUT}/server.log"
        exit 1
    fi
done
size="$(sed -n 's/^size //p' "${OUT}/desktop.log" | tail -n 1)"
echo "ok: the desktop of ${size% *}x${size#* } is in the picture: $(tr '\n' ';' < "${OUT}/fields")"

# Taps in the middle of two fields that lie across from each other, so that neither a swapped
# axis nor a wrong scale passes
for field in green blue; do
    x=$((($(edge "${OUT}/fields" "${field}" 2) + $(edge "${OUT}/fields" "${field}" 4)) / 2))
    y=$((($(edge "${OUT}/fields" "${field}" 3) + $(edge "${OUT}/fields" "${field}" 5)) / 2))
    before="$(grep -c '^press' "${OUT}/desktop.log" || true)"
    tap "${x}" "${y}"
    sleep 3
    got="$(grep '^press' "${OUT}/desktop.log" | tail -n "+$((before + 1))" | tr '\n' ';')"
    if echo "${got}" | awk -v f="${field}" -v size="${size}" '
        { split(size, s, " "); sub(/;$/, "")
          wx = s[1] * (f == "green" ? 3 : 1) / 4; wy = s[2] * (f == "green" ? 1 : 3) / 4
          near = NF == 4 && $2 == 1 && ($3 - wx)^2 < (s[1] / 40)^2 && ($4 - wy)^2 < (s[2] / 40)^2
          exit !near }'; then
        echo "ok: a tap at ${x} ${y}, in the middle of ${field}, is one click there: ${got}"
    else
        fail tap "a tap at ${x} ${y}, in the middle of ${field}, came as: ${got:-nothing}"
    fi
done

write "${TEXT}"
sleep 3
got="$(sed -n 's/^text //p' "${OUT}/desktop.log" | tr -d '\n')"
if [ "${got}" = "${TEXT}" ]; then
    echo "ok: the text typed arrives: ${got}"
else
    fail text "the text typed, ${TEXT}, came as: ${got:-nothing}"
fi
look "${OUT}/after"
if [ -n "${failed}" ]; then
    echo "the client says:"
    said
    exit 1
fi
