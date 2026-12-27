#!/bin/bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Prove that `s6-svc -r` is enough for each sound service of an image: what the
# service had started is gone, one of each runs, and the sound server lets a
# client record. PipeWire's restart takes the other two with it.
#
# Usage: verify-image-sound.sh <image>
set -euo pipefail

IMAGE="${1:?usage: verify-image-sound.sh <image>}"
NAME="selkies-image-sound-$$"
trap 'docker rm -f "${NAME}" > /dev/null 2>&1 || true' EXIT
docker run -d --name "${NAME}" "${IMAGE}" > /dev/null

docker exec -i "${NAME}" bash -s << 'INSIDE'
set -u
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp/runtime-ubuntu}"
ALL="pipewire wireplumber pipewire-pulse"

pids() { pgrep -x "$1" | sort | paste -sd' '; }
records() {
    timeout 5 ffmpeg -loglevel error -f pulse -i default -t 0.2 -f null - < /dev/null > /dev/null 2>&1
}
# Each runs once, as another process than before where it is named, and answers
is_well() {
    local service now
    for service in ${ALL}; do
        now="$(pids "${service}")"
        [[ "${now}" =~ ^[0-9]+$ ]] || return 1
        case " $1 " in *" ${service} "*) [ "${now}" != "${was[${service}]}" ] || return 1 ;; esac
    done
    [ "$(pgrep -xc dbus-run-sessio)" = 3 ] && timeout 5 pw-cli info 0 > /dev/null 2>&1 && records
}
wait_well() {
    for _ in {1..30}; do
        is_well "$1" && return 0
        sleep 1
    done
    echo "FAIL $2"
    ps -eo pid,ppid,pgid,etimes,args | grep -E '[p]ipewire|[w]ireplumber|[d]bus-run'
    exit 1
}

declare -A was=()
wait_well "" "the sound services come up"
for service in pipewire-pulse wireplumber pipewire; do
    for each in ${ALL}; do was[${each}]="$(pids "${each}")"; done
    renewed="${service}"
    [ "${service}" != pipewire ] || renewed="${ALL}"
    s6-svc -r "/etc/service/${service}"
    wait_well "${renewed}" "${service} restarts, alone and answering"
    echo "PASS ${service} restarts, alone and answering"
done
INSIDE
