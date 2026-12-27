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
#   - text typed at the client arrives,
#   - on Android, a word tapped on the system's keyboard, which composes it, arrives, and an
#     application of the desktop is given the file its user picks in the system's own picker, and
#     saves one where they say. What the desktop prints comes into the phone's downloads.
# Each is said by itself, and the script fails if any is missing that is not named as pending.
#
# Where the client runs:
#   android        the installed package, on the device or emulator adb reaches,
#                  whose 10.0.2.2 is this machine
#   x11 <program>  the program for Linux, on an X server of its own
#   ios            the installed bundle, on the simulator that runs
#   macos <image>  the program of the disk image, on this Mac
#
# The server does not run on a Mac. There a recording of one is played
# (crates/selkies-client-core/examples/replay.rs), which proves the picture alone.
#
# Usage: verify-client-session.sh <server program> <folder for logs and pictures> android|x11|ios|macos [<program>]
#   SELKIES_SESSION_REPLAY    a recording to play in place of a server: the server program is then
#                             the example `replay`
#   SELKIES_SESSION_RECORDER  the example `replay`, to record the session: the client connects
#                             through it, and the folder's `session` is the recording
#   SELKIES_SESSION_DISPLAYS  the numbers of the two X servers ("91 92")
#   SELKIES_SESSION_PORT      the server's port (18480)
#   SELKIES_SESSION_PENDING   what the client cannot do there yet, of "tap", "text", "away",
#                             "copies", "keyboard", "full", "link", "camera", "files", "over", and
#                             "downloads": tried all the same, and a warning where it fails
set -eu

SERVER="${1:?usage: verify-client-session.sh <server program> <folder> android|x11 [<program>]}"
OUT="${2:?names no folder}"
WHERE="${3:?android or x11}"
PROGRAM="${4:-}"
PORT="${SELKIES_SESSION_PORT:-18480}"
DISPLAYS="${SELKIES_SESSION_DISPLAYS:-91 92}"
DESK=":${DISPLAYS% *}"
SEEN=":${DISPLAYS#* }"
HERE="$(cd "$(dirname "$0")" && pwd)"
TOOLS="${HERE}/../../tests/tools"
REPLAY="${SELKIES_SESSION_REPLAY:-}"
RECORDER="${SELKIES_SESSION_RECORDER:-}"
CLIENTS_PORT="${PORT}"
[ -z "${RECORDER}" ] || CLIENTS_PORT=$((PORT + 1))
NAME=org.selkies.client
TEXT=hello42
mkdir -p "${OUT}"
OUT="$(cd "${OUT}" && pwd)"
started=
failed=
volume=
trap 'end' EXIT

end() {
    # shellcheck disable=SC2086  # the numbers of the processes, one word each
    [ -z "${started}" ] || kill ${started} 2> /dev/null || true
    [ -z "${volume}" ] || hdiutil detach -quiet -force "${volume}" || true
}

# Says that $1, one of "picture", "away", "tap", "text", "copies", "keyboard", "full", "link", "camera", "files", "over", and "downloads", failed, and with what: $2
fail() {
    case " ${SELKIES_SESSION_PENDING:-} " in
        *" $1 "*) echo "::warning::pending: $2" ;;
        *) echo "::error::$2"; failed=1 ;;
    esac
}

# --- the client's side: what it is started with, looked at with and touched with ---

# A link from elsewhere asks the user first, so the address is given in the ways that are the
# user's own: the program's options, and on Android the property that only adb's shell can set
HERE_ADDRESS="http://127.0.0.1:${CLIENTS_PORT}"

case "${WHERE}" in
    android)
        EMULATED="selkies://connect?url=http://10.0.2.2:${CLIENTS_PORT}&username=u&password=p"
        launch() {
            adb shell am force-stop "${NAME}"
            adb logcat -c
            adb shell "setprop debug.selkies.open '${EMULATED}'"
            adb shell am start -W -n "${NAME}/android.app.NativeActivity"
        }
        look() { adb exec-out screencap > "$1.raw"; adb exec-out screencap -p > "$1.png"; }
        leave() { adb shell input keyevent KEYCODE_HOME; }
        back() { adb shell am start -W -n "${NAME}/android.app.NativeActivity"; }
        tap() { adb shell input tap "$1" "$2"; }
        write() { adb shell input text "$1"; }
        # What the program wrote, what the system said of it, and where each of its threads is
        said() {
            process="$(adb shell pidof "${NAME}" || true)"
            adb logcat -d | grep -E " ${process:-none} |DEBUG  *:|AndroidRuntime|RustStdoutStderr|ANR " | tail -n 120
            [ -n "${process}" ] || { echo "the program is gone"; return 0; }
            adb root > /dev/null 2>&1 && adb wait-for-device || true
            adb shell debuggerd -b "${process}" | grep -vE '^ *$|/apex/com.android.art' | head -n 400 || true
        }
        ;;
    x11)
        launch() {
            Xvfb "${SEEN}" -screen 0 540x1100x24 -nolisten tcp > /dev/null 2>&1 &
            started="${started} $!"
            sleep 2
            DISPLAY="${SEEN}" "${PROGRAM:?names no program}" --data-dir "${OUT}/data" \
                --connect "${HERE_ADDRESS}" --username u --password p > "${OUT}/client.log" 2>&1 &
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
    ios)
        launch() {
            xcrun simctl launch --terminate-running-process --stdout="${OUT}/client.log" --stderr="${OUT}/client.log" \
                booted "${NAME}" --connect "${HERE_ADDRESS}" --username u --password p
        }
        look() {
            xcrun simctl io booted screenshot --type=bmp "$1.raw"
            xcrun simctl io booted screenshot "$1.png"
        }
        leave() { xcrun simctl launch booted com.apple.Preferences; }
        back() { xcrun simctl launch booted "${NAME}"; }
        said() { tail -n 80 "${OUT}/client.log"; }
        ;;
    macos)
        launch() {
            volume="$(mktemp -d)"
            hdiutil attach -quiet -nobrowse -readonly -mountpoint "${volume}" "${PROGRAM:?names no disk image}"
            "${volume}/Selkies Client.app/Contents/MacOS/selkies-client" --data-dir "${OUT}/data" \
                --connect "${HERE_ADDRESS}" --username u --password p > "${OUT}/client.log" 2>&1 &
            started="${started} $!"
        }
        look() {
            # A Mac that is busy may have no picture of its display to give for a while
            for _ in 1 2 3 4 5; do
                screencapture -x "$1.png" && break
                sleep 3
            done
            sips -s format bmp "$1.png" --out "$1.raw" > /dev/null
        }
        said() { tail -n 80 "${OUT}/client.log"; }
        ;;
    *)
        echo "verify-client-session: no client runs on '${WHERE}'" >&2
        exit 2
        ;;
esac

# --- the picture ---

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

if [ -n "${REPLAY}" ]; then
    "${SERVER}" play "${PORT}" "${REPLAY}" > "${OUT}/server.log" 2>&1 &
    started="$!"
else
    make -s -C "${TOOLS}" x11_fields
    Xvfb "${DESK}" -screen 0 4096x4096x24 -nolisten tcp > /dev/null 2>&1 &
    started="$!"
    sleep 2
    "${TOOLS}/x11_fields" "${DESK}" > "${OUT}/desktop.log" &
    started="${started} $!"
    # A bus of its own, which starts no portal that is installed: the applications ask the server's
    mkdir -p "${OUT}/files"
    if [ "${WHERE}" = android ]; then
        cat > "${OUT}/bus.conf" << EOF
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <policy context="default"><allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/></policy>
</busconfig>
EOF
        dbus-daemon --config-file="${OUT}/bus.conf" --nofork --print-address=1 > "${OUT}/bus" &
        started="${started} $!"
        sleep 1
        DBUS_SESSION_BUS_ADDRESS="$(cat "${OUT}/bus")"
        export DBUS_SESSION_BUS_ADDRESS
    fi
    DISPLAY="${DESK}" "${SERVER}" --addr=127.0.0.1 --port="${PORT}" --mode=websockets --wayland=false \
        --encoder=h264enc --use-cpu=true --basic-auth-user=u --basic-auth-password=p \
        --webcam-enabled=true --webcam-on-start=demand --webcam-socket-path="${OUT}" \
        --file-dialogs=true --file-manager-path="${OUT}/files" > "${OUT}/server.log" 2>&1 &
    started="${started} $!"
fi
waited=0
until curl -s -o /dev/null "http://127.0.0.1:${PORT}/"; do
    waited=$((waited + 1))
    [ "${waited}" -lt 60 ] || { echo "::error::the server did not start; it wrote:"; tail -n 40 "${OUT}/server.log"; exit 1; }
    sleep 1
done
if [ -n "${RECORDER}" ]; then
    "${RECORDER}" record "${CLIENTS_PORT}" "127.0.0.1:${PORT}" "${OUT}/session" > "${OUT}/recorder.log" 2>&1 &
    started="${started} $!"
    sleep 1
fi

# The desktop takes the window's size a moment after its first picture, which is not to be reckoned
# with: the fields are looked at until they stand still
launch
waited=0
: > "${OUT}/fields"
while sleep 5; do
    look "${OUT}/session"
    mv "${OUT}/fields" "${OUT}/before"
    "${HERE}/client-picture.sh" fields "${OUT}/session.raw" > "${OUT}/fields"
    ! in_place "${OUT}/fields" || ! cmp -s "${OUT}/fields" "${OUT}/before" || break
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

# A phone puts the program away and brings it back: the server is to stop its picture, and to send it again
if [ "${WHERE}" = android ] || [ "${WHERE}" = ios ]; then
    # How often the server was told $1
    told() { grep -c "Received $1" "${OUT}/server.log" || true; }
    stops="$(told STOP_VIDEO)"
    leave
    sleep 5
    look "${OUT}/away"
    # The system tells the program once its own change of the screen is done, for which a busy
    # simulator takes its time
    for waited in 0 5 10 15 20; do
        [ "$(told STOP_VIDEO)" -le "${stops}" ] || break
        sleep 5
    done
    starts="$(told START_VIDEO)"
    if [ "$(told STOP_VIDEO)" -le "${stops}" ]; then
        fail away "the server goes on sending the picture to a program that was put away ${waited} s ago and more"
    fi
    back
    sleep 10
    look "${OUT}/back"
    "${HERE}/client-picture.sh" fields "${OUT}/back.raw" > "${OUT}/fields"
    if [ "$(told START_VIDEO)" -le "${starts}" ]; then
        fail away "the picture was not asked for again when the program came back"
    elif ! in_place "${OUT}/fields"; then
        fail away "the desktop is not in the picture when the program comes back; found: $(tr '\n' ';' < "${OUT}/fields")"
    else
        echo "ok: the picture stops while the program is away, and is there again when it is back"
    fi
fi
if [ -n "${REPLAY}" ]; then
    [ -z "${failed}" ] || { echo "the client says:"; said; echo "the server says:"; tail -n 30 "${OUT}/server.log"; exit 1; }
    echo "ok: the recorded desktop is in the picture: $(tr '\n' ';' < "${OUT}/fields")"
    exit 0
fi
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

# Copies, both ways
copy() { printf %s "$2" | DISPLAY="$1" xclip -selection clipboard -in > /dev/null 2>&1; }
held() { DISPLAY="$1" timeout 5 xclip -selection clipboard -out 2> /dev/null || true; }
came="came über"
copy "${DESK}" "${came}"
sleep 4
if [ "${WHERE}" = x11 ]; then
    got="$(held "${SEEN}")"
    want="went über"
    copy "${SEEN}" "${want}"
else
    # A phone's clipboard is within reach of the program on the screen alone, so the copy is pasted into the
    # search field of the system's settings, written on there, and copied from there
    adb shell am start -W -a android.settings.APP_SEARCH_SETTINGS
    # Whether the field has the keys, and what is in it, by the system's own word. Where it has not, which
    # a slow emulator is late with, it is tapped as a user would
    field() {
        adb shell uiautomator dump /sdcard/fields.xml > /dev/null || true
        adb shell cat /sdcard/fields.xml | tr '>' '\n' | grep -E 'class="android\.widget\.(EditText|AutoCompleteTextView)"' | head -n 1
    }
    for _ in $(seq 3); do
        for _ in $(seq 10); do
            node="$(field)"
            case "${node}" in *'focused="true"'*) break ;; esac
            middle="$(echo "${node}" | sed -nE 's/.*bounds="\[([0-9]+),([0-9]+)\]\[([0-9]+),([0-9]+)\]".*/\1 \2 \3 \4/p' \
                | awk '{ print int(($1 + $3) / 2), int(($2 + $4) / 2) }')"
            # shellcheck disable=SC2086  # two numbers
            [ -z "${middle}" ] || tap ${middle}
            sleep 1
        done
        sleep 1
        adb shell input keycombination KEYCODE_CTRL_LEFT KEYCODE_A
        adb shell input keycombination KEYCODE_CTRL_LEFT KEYCODE_V
        adb shell input text "${TEXT}"
        sleep 2
        node="$(field)"
        case "${node}" in *"${TEXT}"*) break ;; esac
        echo "the search field of the phone's settings did not take the keys: ${node:-there is none}"
    done
    want="${came}${TEXT}"
    got="$(echo "${node}" | grep -o "[^\"]*${TEXT}" | head -n 1 | sed "s/${TEXT}\$//")"
    look "${OUT}/copies"
    adb shell input keycombination KEYCODE_CTRL_LEFT KEYCODE_A
    adb shell input keycombination KEYCODE_CTRL_LEFT KEYCODE_C
    back
fi
sleep 5
if [ "${got}" = "${came}" ]; then
    echo "ok: a copy comes: ${got}"
elif [ "${WHERE}" != x11 ] && [ "${node#*"${TEXT}"}" = "${node}" ]; then
    fail copies "the phone's search field took no keys, so this says nothing of the copies"
else
    fail copies "the desktop's copy, '${came}', came as: '${got}'"
fi
got="$(held "${DESK}")"
if [ "${got}" = "${want}" ]; then
    echo "ok: a copy goes: ${got}"
else
    fail copies "the device's copy, '${want}', went as: '${got}'"
fi

# The system's own keyboard: four rows of keys, 63 dp each, under a row of suggestions of 40 dp, the
# first with ten keys, the second with nine and half a key's room on each side. The space ends the word.
# Its top is where it cuts off the desktop's lower left field.
if [ "${WHERE}" = android ]; then
    adb shell settings put secure show_ime_with_hard_keyboard 1
    adb shell setprop debug.selkies.keyboard 1
    before="$(grep -c '^text' "${OUT}/desktop.log" || true)"
    launch
    sleep 15
    look "${OUT}/keyboard"
    "${HERE}/client-picture.sh" fields "${OUT}/keyboard.raw" > "${OUT}/fields"
    top="$(edge "${OUT}/fields" blue 5)"
    dots="$(adb shell wm density | tr -d '\r' | sed -n 's/.*: //p' | tail -n 1)"
    wide="$(od -An -N4 -tu4 "${OUT}/keyboard.raw" | tr -d ' ')"
    if adb shell dumpsys input_method | grep -q 'mInputShown=true' && [ -n "${top}" ]; then
        # A key by its row, and its middle in twentieths of the width
        key() { tap "$((wide * $2 / 20))" "$((top + (8 + 63 * $1) * dots / 160))"; sleep 1; }
        key 2 12  # h
        key 1 15  # i
        look "${OUT}/composing"
        key 4 10  # space
        sleep 3
        got="$(sed -n 's/^text //p' "${OUT}/desktop.log" | tail -n "+$((before + 1))" | tr -d '\n')"
        if [ "${got}" = "hi " ]; then
            echo "ok: a word written on the system's keyboard arrives: ${got}"
        else
            fail keyboard "the word written on the system's keyboard, 'hi ', came as: '${got}'"
        fi
    else
        fail keyboard "the system's keyboard is not up (its top: ${top:-unknown})"
    fi
    adb shell "setprop debug.selkies.keyboard ''"

    # Full screen: the system's clock and bars go, and the program keeps clear of the camera's cutout
    # alone. The system would lay a hint of its own over it the first time.
    adb shell settings put secure immersive_mode_confirmations confirmed
    EMULATED="${EMULATED}&fullscreen=1"
    launch
    sleep 15
    look "${OUT}/full"
    left="$(adb logcat -d | sed -n 's/.*insets in pixels: \([0-9 ]*[0-9]\).*/\1/p' | tail -n 1)"
    adb shell dumpsys window displays > "${OUT}/displays.log"
    # Named as left, top, right, bottom; the program's are top, right, bottom, left
    cutout="$(sed -nE 's/.*DisplayCutout\{insets=Rect\(([0-9]+), ([0-9]+) - ([0-9]+), ([0-9]+)\).*/\2 \3 \4 \1/p' \
        "${OUT}/displays.log" | head -n 1)"
    if [ "${left:-0 0 0 0}" != "${cutout:-0 0 0 0}" ]; then
        fail full "full screen leaves ${left:-0 0 0 0} pixels to the system, whose cutout has ${cutout:-0 0 0 0}"
    elif grep -q 'type=statusBars.*visible=true' "${OUT}/displays.log"; then
        fail full "the system's clock shows in full screen"
    else
        echo "ok: full screen leaves nothing to the system but the cutout: ${cutout:-0 0 0 0}"
    fi

    # A link that another program opens reaches the program while it runs, and as it starts, and then
    # leads to no server before its user says so
    link() {
        adb logcat -c
        adb shell "am start -W -a android.intent.action.VIEW $2"
        sleep 10
        look "${OUT}/link-${1%% *}"
        if adb logcat -d | grep -q 'another program opened a link'; then
            echo "ok: a link reaches the program as it $1"
        else
            fail link "a link did not reach the program as it $1"
        fi
    }
    address="-c android.intent.category.BROWSABLE -d 'selkies://connect?url=http://10.0.2.2:${CLIENTS_PORT}'"
    link runs "${address}"
    adb shell am force-stop "${NAME}"
    adb shell "setprop debug.selkies.open ''"
    link starts "${address}"
    ! adb logcat -d | grep -q 'the session runs over' || fail link "a link was followed without a question"
    # A file that nobody hands over is one that says nothing, and stops nothing
    link "asks for a file" "-t application/x-selkies-session -d content://org.selkies.nowhere/a.selkies"

    # The camera: a program on the desktop opens the session's, the client asks its user, the system
    # asks once more, and the program sees the phone's
    EMULATED="${EMULATED%&fullscreen=1}"
    launch
    sleep 15
    LD_PRELOAD="$(dirname "${SERVER}")/../lib/selkies/preload/selkies_v4l2_interposer.so" \
        SELKIES_WEBCAM_SOCKET_PATH="${OUT}" ffmpeg -loglevel error -y -t 90 -f v4l2 -i /dev/video0 \
        -vf fps=1 -update 1 -atomic_writing 1 "${OUT}/camera.png" > "${OUT}/camera.log" 2>&1 &
    started="${started} $!"
    sleep 10
    look "${OUT}/camera-asked"
    button="$("${HERE}/client-picture.sh" button "${OUT}/camera-asked.raw")"
    # shellcheck disable=SC2086  # the two numbers, one word each
    [ -z "${button}" ] || tap ${button}
    sleep 4
    look "${OUT}/camera-allowed"
    adb shell uiautomator dump /sdcard/asked.xml > /dev/null || true
    allow="$(adb shell cat /sdcard/asked.xml | tr '>' '\n' | grep 'permission_allow_foreground_only_button' |
        sed -n 's/.*bounds="\[\([0-9]*\),\([0-9]*\)\]\[\([0-9]*\),\([0-9]*\)\]".*/\1 \2 \3 \4/p')"
    # shellcheck disable=SC2086  # the four numbers, one word each
    set -- ${allow:-0 0 0 0}
    [ -z "${allow}" ] || tap "$((($1 + $3) / 2))" "$((($2 + $4) / 2))"
    sleep 15
    look "${OUT}/camera-seen"
    # The darkest and the brightest of what the program saw: a camera that sends nothing is all one
    range="$(ffmpeg -loglevel error -i "${OUT}/camera.png" -vf scale=32:18 -f rawvideo -pix_fmt gray - 2>> "${OUT}/camera.log" |
        od -An -v -tu1 -w1 | sort -n | sed -n '1p;$p' | tr '\n' ' ')"
    # shellcheck disable=SC2086  # the two numbers, one word each
    set -- ${range:-0 0}
    if [ -z "${button}" ]; then
        fail camera "nobody asked the user for the camera"
    elif [ -z "${allow}" ]; then
        fail camera "the system did not ask the user for the camera"
    elif [ "$(($2 - $1))" -lt 40 ]; then
        fail camera "the program on the desktop sees no picture of the camera, only ${range:-none}"
    else
        echo "ok: the camera is asked for twice, and seen on the desktop: ${range}"
    fi
    adb logcat -d | grep -E 'camera (open|closed)|CameraService' | tail -n 20 || true

    # Files: an application of the desktop asks for one, the client asks its user, and the system's
    # picker gives it. The application prints the file's path, and ends with 1 where it got none.
    asks() {
        asked="${OUT}/asked-$1"
        shift
        rm -f "${asked}" "${asked}.end"
        (
            code=0
            DISPLAY="${DESK}" GTK_USE_PORTAL=1 GDK_DEBUG=portals GTK_DEBUG=portals GTK_A11Y=none \
                GSK_RENDERER=cairo timeout 180 zenity --file-selection "$@" > "${asked}" 2> "${asked}.log" || code=$?
            echo "${code}" > "${asked}.end"
        ) &
        started="${started} $!"
        # The question's own button leads to the picker
        for _ in $(seq 10); do
            sleep 2
            look "${asked}-prompt"
            button="$("${HERE}/client-picture.sh" answer "${asked}-prompt.raw")"
            [ -z "${button}" ] || break
        done
        # shellcheck disable=SC2086  # the two numbers, one word each
        [ -z "${button}" ] || tap ${button}
        in_picker || fail files "the system's picker did not open for ${asked##*-}"
    }
    # What the system shows, an element a line
    shown() {
        adb shell uiautomator dump /sdcard/shown.xml > /dev/null 2>&1 || true
        adb shell cat /sdcard/shown.xml | tr '>' '\n'
    }
    in_picker() {
        for _ in $(seq 10); do
            ! shown | grep -q 'package="com[^"]*documentsui"' || return 0
            sleep 1
        done
        return 1
    }
    # Taps the first element that has $1, a pattern, and says whether there was one
    tap_shown() {
        at="$(shown | grep -iE "$1" | head -n 1 |
            sed -n 's/.*bounds="\[\([0-9]*\),\([0-9]*\)\]\[\([0-9]*\),\([0-9]*\)\]".*/\1 \2 \3 \4/p')"
        [ -n "${at}" ] || return 1
        # shellcheck disable=SC2086  # the four numbers, one word each
        set -- ${at}
        tap "$((($1 + $3) / 2))" "$((($2 + $4) / 2))"
    }
    # Waits for the application's end, and prints what it ended with, or nothing
    ended() {
        for _ in $(seq "$1"); do
            [ ! -s "${asked}.end" ] || { cat "${asked}.end"; return; }
            sleep 1
        done
    }

    head -c 3000000 /dev/urandom > "${OUT}/picked.bin"
    adb push "${OUT}/picked.bin" /sdcard/Download/picked.bin > /dev/null
    adb shell content call --uri content://media --method scan_volume --arg external_primary > /dev/null 2>&1 || true
    # Picks the file for an application that asks as $1, with zenity's options after it
    opens() {
        asks "$@"
        tapped=
        for step in 1 2 3 4 5 6; do
            if tap_shown 'text="picked.bin"'; then
                tapped=1
                break
            fi
            # It may open on the files of late, where one that adb brought is not
            [ "${step}" != 2 ] || { tap_shown 'content-desc="Show roots"' && sleep 2 && tap_shown 'text="Downloads"'; } || true
            sleep 2
        done
        look "${OUT}/picker-$1"
        code="$(ended 60)"
        got="$(tail -n 1 "${asked}")"
        if [ -z "${tapped}" ]; then
            fail files "the file is not in the system's picker, for $1"
        elif [ "${code}" = 0 ] && cmp "${OUT}/picked.bin" "${got}"; then
            echo "ok: the file picked on the phone is the application's, whole, for $1: ${got##*/}"
        else
            fail files "the file picked for $1 did not reach the application: it ended with ${code:-nothing} and '${got}'"
        fi
    }
    opens one
    # As the interface's own panel asks for them
    opens several --multiple

    asks back
    adb shell input keyevent KEYCODE_BACK
    code="$(ended 20)"
    if [ "${code}" = 1 ]; then
        echo "ok: going back in the picker cancels the application's question"
    else
        fail files "after going back in the picker the application has: ${code:-no answer}"
    fi

    # The program's icon, pressed while the picker is open, leads back to the session
    asks home
    leave
    sleep 3
    back
    code="$(ended 20)"
    look "${OUT}/picker-home"
    if [ "${code}" = 1 ]; then
        echo "ok: leaving the picker for the program cancels the application's question"
    else
        fail files "after the picker was left for the program the application has: ${code:-no answer}"
        adb shell input keyevent KEYCODE_BACK
    fi

    # The application writes where it was told to, and the phone's file $1 has to be just that
    writes() {
        code="$(ended 30)"
        to="$(tail -n 1 "${asked}")"
        if [ "${code}" = 0 ] && [ -n "${to}" ]; then
            printf 'written by the application' > "${to}.part"
            mv "${to}.part" "${to}"
        fi
        for _ in $(seq 15); do
            got="$(adb shell "head -c 100 /sdcard/Download/$1" 2> /dev/null | tr -d '\r\0')"
            [ "${got}" != 'written by the application' ] || return 0
            # As another program of the phone reads it: the path may show an older state of a file
            # that was opened by its address
            got="$(adb shell content read --uri "$(address "$1")" 2> /dev/null | head -c 100 | tr -d '\r\0')"
            [ "${got}" != 'written by the application' ] || return 0
            sleep 2
        done
        echo "$1 on the phone, by its path, by its address, and on the disk:"
        adb shell ls -l "/sdcard/Download/$1" || true
        adb shell content query --uri "$(address "$1")" --projection _size:date_modified:is_pending:owner_package_name || true
        adb root > /dev/null 2>&1 || true
        adb wait-for-device
        adb shell ls -l "/data/media/0/Download/$1" || true
        look "${OUT}/saved-$1"
        return 1
    }
    # The address of the phone's file $1
    address() {
        id="$(adb shell "content query --uri content://media/external/file --projection _id --where \"_display_name='$1'\"" |
            sed -n 's/.*_id=\([0-9]*\).*/\1/p' | head -n 1)"
        echo "content://media/external/file/${id}"
    }
    asks save --save --filename=report.txt
    look "${OUT}/picker-save"
    tap_shown 'resource-id="android:id/button1"' || true
    if writes report.txt; then
        echo "ok: what the application saves is where the user said on the phone"
    else
        fail files "what the application saved, to '${to}' (${code:-no answer}), came to the phone as: '${got}'"
    fi

    # Over a file that is there and longer, of which nothing may be left
    asks over --save --filename=other.txt
    tap_shown 'text="picked.bin"' || true
    sleep 2
    tap_shown 'resource-id="android:id/button1"' || true
    sleep 2
    look "${OUT}/picker-over"
    # The picker asks once more
    ! shown | grep -q 'package="com[^"]*documentsui"' || tap_shown 'resource-id="android:id/button1"' || true
    if writes picked.bin; then
        echo "ok: a file saved over a longer one leaves nothing of it"
    else
        fail over "saved over a longer file, '${to}' (${code:-no answer}) came to the phone as: '$(echo "${got}" | cat -v)'"
    fi

    # Downloads: a document printed on the desktop is offered, and kept in the phone's own folder
    queue="$(sed -n 's/.*Print queue Selkies listening on \([^,]*\),.*/\1/p' "${OUT}/server.log" | tail -n 1)"
    spool="$(sed -n 's/.*Print queue Selkies .* spooling to \([^,]*\),.*/\1/p' "${OUT}/server.log" | tail -n 1)"
    # Prints $1, a text, as "Bericht", takes it, and waits until the phone's file $2 is it
    prints() {
        printf '%%PDF-1.4\n%% %s\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]>>endobj\ntrailer<</Root 1 0 R>>\n%%%%EOF\n' \
            "$1" > "${OUT}/printed.pdf"
        CUPS_SERVER="${queue}" lp -d Selkies -t Bericht "${OUT}/printed.pdf" > /dev/null || return 1
        button=
        for _ in $(seq 10); do
            sleep 2
            look "${OUT}/printed-prompt"
            button="$("${HERE}/client-picture.sh" button "${OUT}/printed-prompt.raw")"
            [ -z "${button}" ] || break
        done
        # The queue writes the document anew, and the spool has it until it is taken
        cp "${spool}/Bericht.pdf" "${OUT}/printed.pdf" || return 1
        # shellcheck disable=SC2086  # the two numbers, one word each
        [ -z "${button}" ] || tap ${button}
        for _ in $(seq 10); do
            sleep 2
            adb pull "/sdcard/Download/$2" "${OUT}/printed.got" > /dev/null 2>&1 || continue
            ! cmp -s "${OUT}/printed.pdf" "${OUT}/printed.got" || return 0
        done
        return 1
    }
    if [ -n "${queue}" ] && prints one Bericht.pdf; then
        echo "ok: what the desktop prints is in the phone's downloads, whole"
        look "${OUT}/printed"
        front="$(adb shell dumpsys activity activities | sed -n 's/.*topResumedActivity=.* \([^ ]*\/[^ ]*\) .*/\1/p' | head -n 1)"
        case "${front}" in
            '' | org.selkies.client/*) fail downloads "no other program shows the document; in front is: ${front:-nobody}" ;;
            *) echo "ok: another program shows it: ${front}" ;;
        esac
        back
        cp "${OUT}/printed.pdf" "${OUT}/printed.first"
        if prints two 'Bericht (1).pdf' && adb pull /sdcard/Download/Bericht.pdf "${OUT}/printed.got" > /dev/null &&
            cmp "${OUT}/printed.first" "${OUT}/printed.got"; then
            echo "ok: a second one of the same name lies beside the first"
        else
            fail downloads "a second document of the same name did not come beside the first"
        fi
    else
        fail downloads "what the desktop printed did not come into the phone's downloads"
    fi
    here="$(adb shell ls /sdcard/Download | tr -d '\r')"
    echo "the phone's downloads:" "${here}"
    ! echo "${here}" | grep -q 'selkies-part' || fail downloads "a part of a download was left behind"
    adb logcat -d | grep -iE 'Picked|picker|no file can be picked|documentsui.*(Exception|Error)' | tail -n 20 || true
fi
if [ -n "${failed}" ]; then
    echo "the client says:"
    said
    exit 1
fi
