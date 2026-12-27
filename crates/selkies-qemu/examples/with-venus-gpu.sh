#!/usr/bin/env bash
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

# nvidia-smi reports eight digits for the PCI domain, sysfs uses four.
row=$(nvidia-smi --id="$gpu" --query-gpu=index,uuid,pci.bus_id --format=csv,noheader,nounits)
[[ $row =~ ^([0-9]+),[[:blank:]]*([^,]+),[[:blank:]]*0000([[:xdigit:]]{4}:[[:xdigit:]]{2}:[[:xdigit:]]{2}\.[0-7])$ ]] ||
    fail "Expected one NVIDIA GPU with a PCI address"
index=${BASH_REMATCH[1]}
actual=${BASH_REMATCH[2]}
pci=${BASH_REMATCH[3],,}
[[ $actual == "$gpu" ]] || fail "GPU identity mismatch"
if [[ -n ${CUDA_VISIBLE_DEVICES+x} && $CUDA_VISIBLE_DEVICES != "$gpu" && $CUDA_VISIBLE_DEVICES != "$index" ]]; then
    fail "Expected a single, matching CUDA allocation"
fi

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
