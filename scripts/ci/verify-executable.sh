#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove the single-file executable runs on its own: run as root on a pristine
# image at the bundle's C library floor, with curl the one tool it needs. Root
# makes an ordinary user, and the rest runs as them, as another user's
# processes cannot be looked into in a container.
#
# It has to link the C library alone and say its version without unpacking
# anything. Then two sessions of it start at the same moment, with nothing
# unpacked yet: both have to serve, with a print queue, on the X server, buses,
# and sound server the file carries, from one tree no one else can write to,
# with the server itself run from that tree, the interposers loaded in the
# program each session starts, and its screen and sound recorded, the sound
# through the libpulse in the tree, which the server opens once it needs it. Where the caller mounts a noexec filesystem
# at /noexec, a session whose state home is on it has to run from the temporary
# directory instead.
#
# Usage: verify-executable.sh <executable>
set -eu

GIVEN="$(readlink -f "${1:?usage: verify-executable.sh <executable>}")"
if [ "$(id -u)" = 0 ]; then
    adduser -D u 2> /dev/null || useradd -m u
    mkdir -p /tmp/.X11-unix
    chmod 1777 /tmp/.X11-unix
    SCRIPT="$(mktemp -d)"
    chmod 755 "${SCRIPT}"
    cp "$0" "${SCRIPT}/verify.sh"
    # Copied, as a user downloads it, so nothing can be found beside it
    cp "${GIVEN}" "${SCRIPT}/selkies"
    chmod 755 "${SCRIPT}/verify.sh" "${SCRIPT}/selkies"
    exec su u -c "sh ${SCRIPT}/verify.sh ${SCRIPT}/selkies"
fi

SELKIES="${GIVEN}"
HOME="$(sed -n "s/^$(id -un):.*:\([^:]*\):[^:]*\$/\1/p" /etc/passwd)"
export HOME
unset XDG_STATE_HOME TMPDIR
STORE="${HOME}/.local/state/selkies/bundle"
WORK="$(mktemp -d)"
SESSIONS=""
# What each session starts: it keeps its own memory map, then stays
cat > "${WORK}/application" << 'EOF'
#!/bin/sh
cat /proc/self/maps > "$1.new"
mv "$1.new" "$1"
exec sleep 600
EOF
chmod 755 "${WORK}/application"

stop() {
    for session in ${SESSIONS}; do
        kill -TERM "${session}" 2> /dev/null || true
    done
    for session in ${SESSIONS}; do
        wait "${session}" 2> /dev/null || true
    done
    SESSIONS=""
}
trap stop EXIT

fail() {
    echo "::error::$1"
    for log in "${WORK}"/*/log; do
        [ -f "${log}" ] && echo "--- ${log}" && tail -n 40 "${log}"
    done
    exit 1
}

other="$(ldd "${SELKIES}" | sed -n 's/^[[:space:]]*\([^[:space:]]*\).*/\1/p' \
    | grep -vE '(^|/)(linux-(vdso|gate)|lib(c|m|dl|pthread|rt)|ld-linux[-a-z0-9_]*|ld-musl-[a-z0-9_]+|libc\.musl-[a-z0-9_]+)\.so\.[0-9]+$' || true)"
[ -z "${other}" ] || fail "it links more than the C library: ${other}"

"${SELKIES}" --version | tee "${WORK}/version"
grep -qF "web client: embedded (" "${WORK}/version" || fail "it has no web client"
[ ! -e "${STORE}" ] || fail "saying its version unpacked it"

# start <name> <port> [VARIABLE=value]: a session in the background
start() {
    mkdir "${WORK}/$1"
    env XDG_RUNTIME_DIR=/tmp ${3:+"$3"} "${SELKIES}" session --runtime-dir "${WORK}/$1/xdg" \
        --session "${WORK}/application ${WORK}/$1/maps" \
        -- "--port=$2" --enable-basic-auth=false > "${WORK}/$1/log" 2>&1 &
    SESSIONS="${SESSIONS} $!"
}

# serves <name> <port> <store>: the session is healthy with its print queue,
# runs what is unpacked in the store, preloads the interposers from there, and
# records its screen and sound through the libpulse there
serves() {
    i=0
    until curl -fs "http://127.0.0.1:$2/api/health" > /dev/null && [ -f "${WORK}/$1/maps" ] \
            && grep -qF "Print queue Selkies listening" "${WORK}/$1/log"; do
        i=$((i + 1))
        [ "${i}" -lt 90 ] || fail "the session $1 does not serve with a print queue"
        sleep 1
    done
    for library in selkies_input_interposer.so selkies_v4l2_interposer.so libudev.so.1.0.0-fake; do
        grep -F "$3/" "${WORK}/$1/maps" | grep -qF "/${library}" \
            || fail "the session $1 does not preload ${library} from $3"
    done
    recording="http://127.0.0.1:$2/api/recording"
    curl -sS -X POST -w ' (%{http_code})\n' "${recording}" > "${WORK}/$1/recording" 2>&1 || true
    grep -qF "(200)" "${WORK}/$1/recording" \
        || fail "the session $1 does not record: $(cat "${WORK}/$1/recording")"
    sleep 4
    running=""
    pulse=""
    for process in /proc/[0-9]*; do
        exe="$(readlink "${process}/exe" 2> /dev/null || true)"
        case "${exe}" in
            "$3"/*/libexec/selkies/*) running="${running} ${exe##*/}" ;;
            "$3"/*/bin/selkies)
                tr '\0' '\n' < "${process}/cmdline" | grep -qxF -- "--port=$2" || continue
                pulse="${pulse}$(grep -F "/libpulse.so" "${process}/maps" || true)"
                ;;
        esac
    done
    for program in Xvfb pulseaudio dbus-daemon; do
        case " ${running} " in *" ${program} "*) ;; *) fail "no ${program} from $3 runs:${running}" ;; esac
    done
    echo "${pulse}" | grep -qF "$3/" || fail "no server of $1 runs from $3 with the libpulse there"
    if echo "${pulse}" | grep -vF "$3/" | grep -q .; then
        fail "the server of $1 opened another libpulse"
    fi
    curl -sS -X DELETE "${recording}" > "${WORK}/$1/recording" 2>&1 || true
    grep -qE '"frames": ?[1-9]' "${WORK}/$1/recording" \
        || fail "the recording of $1 has no picture: $(cat "${WORK}/$1/recording")"
    grep -qE '"audio_frames": ?[1-9]' "${WORK}/$1/recording" \
        || fail "the recording of $1 has no sound: $(cat "${WORK}/$1/recording")"
    echo "the session $1 serves from $3, with its interposers and libpulse, records, and runs:${running}"
}

start first 18081
start second 18082
serves first 18081 "${STORE}"
serves second 18082 "${STORE}"
[ "$(find "${STORE}" -mindepth 1 -maxdepth 1 | wc -l)" = 1 ] \
    || fail "two first starts left more than one tree: $(ls -A "${STORE}")"
[ -z "$(find "${STORE}" ! -type l \( ! -user "$(id -un)" -o -perm -0020 -o -perm -0002 \) | head -n 1)" ] \
    || fail "someone else can write to what it unpacked"
echo "two first starts share one tree, $(du -sk "${STORE}" | cut -f1) KB"
stop

if [ -d /noexec ]; then
    start noexec 18083 XDG_STATE_HOME=/noexec
    serves noexec 18083 "/tmp/selkies-bundle-$(id -u)"
    [ -z "$(find /noexec -type f -name Xvfb | head -n 1)" ] \
        || fail "it unpacked into a directory it cannot run from"
fi
echo "the executable runs on its own"
