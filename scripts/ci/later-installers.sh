#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Packs two later installers around the programs of <directory>, a development build's, for the
# checks of an upgrade on Windows: 255.0.0rc1 and the 255.0.0 that follows it. The version in the
# fields Windows reads is made to match, which a release has and a development build has not. Both
# have the same one there, as every pre-release and its release do.
#
# Usage: later-installers.sh <directory> <folder for the installers>
set -eu

DIR="${1:?usage: later-installers.sh <directory> <folder for the installers>}"
OUT="${2:?usage: later-installers.sh <directory> <folder for the installers>}"

for program in "${DIR}"/*.exe "${DIR}"/*.dll; do
    [ -f "${program}" ] || continue
    # shellcheck disable=SC2016  # the expression is Perl's
    perl -0777 -pi -e 's/(\xbd\x04\xef\xfe\0\0\x01\0)\0{16}/$1 . pack("V4", 255 << 16, 0, 255 << 16, 0)/e
        or die "$ARGV has no version of zeros\n"' "${program}"
done
mkdir -p "${OUT}"
for version in 255.0.0rc1 255.0.0; do
    "$(dirname "$0")/../../infra/windows/msi.sh" "${DIR}" "${version}"
    mv "${DIR}"/selkies-*"${version}"-x86_64.msi "${OUT}/"
done
