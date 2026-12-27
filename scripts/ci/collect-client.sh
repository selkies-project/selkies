#!/usr/bin/env bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Put the native client's files among those of a release or a pre-release, by
# name, so that nothing else an artifact holds goes with them (pictures of the
# window lie beside the programs). A system whose job did not pass is left out
# and said, in the log and the run's summary; one whose job passed has to have
# every file.
#
# Usage: collect-client.sh <folder of artifacts> <release folder> <version>
#   CLIENT          how client.yaml ended: Linux and Windows
#   CLIENT_MACOS    how client-macos.yaml ended with `programs`
#   CLIENT_ANDROID  how the signing ended. A package that is not there was not
#                   signed for want of the key, which is said and is no failure
#   Each is `success`, `skipped` where nothing of the client changed, or a failure.
#
# Writes `carried`, the systems whose files are there, to GITHUB_OUTPUT.
set -euo pipefail
FROM="${1:?usage: collect-client.sh <artifacts> <release folder> <version>}"
TO="${2:?names no release folder}"
VERSION="${3:?names no version}"
NAME="selkies-client-${VERSION}"
carried=()

say() {
  echo "::$1::$2"
  printf '### The native client\n\n%s.\n\n' "${2^}" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
}

# Takes the files $3... of the system $1, whose job ended as $2
take() {
  local system="$1" result="$2" file at
  shift 2
  case "${result}" in
    success) ;;
    skipped) echo "nothing was built for ${system}"; return ;;
    *) say warning "the job for ${system} ended as ${result:-nothing}, so its files are left out"; return ;;
  esac
  for file in "$@"; do
    at="$(find "${FROM}" -type f -name "${file}" -print -quit)"
    [[ -n "${at}" ]] || { echo "::error::no ${file} in the run's artifacts"; exit 1; }
    [[ ! -e "${TO}/${file}" ]] || { echo "::error::${file} is there already"; exit 1; }
    mv "${at}" "${TO}/"
  done
  carried+=("${system}")
}

mkdir -p "${TO}"
take Linux "${CLIENT:-}" "${NAME}-x86_64-linux-gnu.tar.gz" "${NAME}-aarch64-linux-gnu.tar.gz" \
  "${NAME}-x86_64.AppImage" "${NAME}-aarch64.AppImage"
take Windows "${CLIENT:-}" "${NAME}-x86_64.msi" "${NAME}-x86_64.exe"
take macOS "${CLIENT_MACOS:-}" "${NAME}-macos.dmg"
if [[ "${CLIENT_ANDROID:-}" = success && -z "$(find "${FROM}" -type f -name "${NAME}-android.apk" -print -quit)" ]]; then
  say notice "the package for Android is left out until its permanent key exists"
else
  take Android "${CLIENT_ANDROID:-}" "${NAME}-android.apk"
fi

list="$(printf '%s, ' "${carried[@]}")"
echo "the native client is there for: ${list%, }"
echo "carried=${list%, }" >> "${GITHUB_OUTPUT:-/dev/null}"
