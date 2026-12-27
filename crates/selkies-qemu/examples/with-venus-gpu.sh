#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Run a command with the DRM paths for Selkies and the CUDA device for a
# companion such as Lupine selected from one physical NVIDIA GPU.
set -euo pipefail

fail() {
    printf '%s\n' "$1" >&2
    exit 1
}

[[ $# -ge 2 && $1 =~ ^GPU-[[:xdigit:]]{8}(-[[:xdigit:]]{4}){3}-[[:xdigit:]]{12}$ ]] ||
    fail "Usage: with-venus-gpu.sh GPU-uuid command [arguments ...]"
gpu=$1
shift

# CUDA ordinals can differ from nvidia-smi indices. Accept 0 only when
# the whole inventory is the requested GPU. Keep an empty mask empty.
if [[ -n ${CUDA_VISIBLE_DEVICES+x} && $CUDA_VISIBLE_DEVICES != "$gpu" ]]; then
    [[ $CUDA_VISIBLE_DEVICES == 0 ]] || fail "Expected a single, matching CUDA allocation"
    inventory=$(nvidia-smi --query-gpu=uuid --format=csv,noheader,nounits)
    [[ $inventory == "$gpu" ]] || fail "Use the full CUDA UUID on a multi-GPU host"
fi

# nvidia-smi reports eight digits for the PCI domain, sysfs uses four.
row=$(nvidia-smi --id="$gpu" --query-gpu=uuid,pci.bus_id --format=csv,noheader,nounits)
[[ $row =~ ^([^,]+),[[:blank:]]*0000([[:xdigit:]]{4}:[[:xdigit:]]{2}:[[:xdigit:]]{2}\.[0-7])$ ]] ||
    fail "Expected one NVIDIA GPU with a PCI address"
actual=${BASH_REMATCH[1]}
[[ $actual == "$gpu" ]] || fail "GPU identity mismatch"
pci=${BASH_REMATCH[2],,}

nodes=()
for entry in /sys/bus/pci/devices/"$pci"/drm/renderD[0-9]*; do
    [[ -e $entry/dev ]] || continue
    node=/dev/dri/${entry##*/}
    [[ -c $node && -r $node && -w $node ]] || continue
    read -r numbers < "$entry/dev"
    IFS=: read -r major minor <<< "$(stat -Lc '%t:%T' "$node")"
    [[ $((16#$major)):$((16#$minor)) == "$numbers" ]] || fail "Unexpected DRM device"
    nodes+=("$node")
done
[[ ${#nodes[@]} == 1 ]] || fail "Expected one accessible render node for the GPU"

export SELKIES_RENDER_DRI="${nodes[0]}" SELKIES_ENCODE_DRI="${nodes[0]}"
export CUDA_VISIBLE_DEVICES="$gpu"
exec -- "$@"
