#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Print the licenses of what the server's programs for Windows link, or the
# native client's on any system: every crate of the graph with the license it
# declares and the texts it carries, those of the C libraries it compiles among
# them, the codec libraries, and the runtime of the compiler. A text several of
# them share is printed once.
#
# Usage: notices.sh <sources of the codecs> <target>   (from the workspace's directory)
#        notices.sh client <target>
# Needs cargo and jq.
set -eu

CODECS="${1:?usage: notices.sh <sources of the codecs>|client <target>}"
TARGET="${2:?usage: notices.sh <sources of the codecs>|client <target>}"
set -- -p selkies -p selkies-display-agent -p selkies-camera -p selkies-setup
[ "${CODECS}" != client ] || set -- -p selkies-client
command -v sha256sum > /dev/null || sha256sum() { shasum -a 256; }
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
mkdir "${WORK}/texts"

# The texts under $2 are those of $1
take() {
    find "$2" -maxdepth "$3" -type f \( -iname 'licen[cs]e*' -o -iname '*-licen[cs]e*' -o -iname 'ofl*' -o -iname 'copying*' -o -iname 'copyright*' \
        -o -iname 'notice*' -o -iname 'patents*' \) ! -name '*.rs' ! -name '*.py' ! -name '*.sh' | sort \
        | while read -r text; do
        sum="$(sha256sum < "${text}" | cut -d' ' -f1)"
        [ -f "${WORK}/texts/${sum}" ] || { cp "${text}" "${WORK}/texts/${sum}"; echo "${sum}" >> "${WORK}/order"; }
        echo "$1" >> "${WORK}/texts/${sum}.of"
    done
}

cargo metadata --locked --format-version 1 --filter-platform "${TARGET}" \
    | jq -r '.packages[] | "\(.name) v\(.version)\t\(.license // "no license named")\t\(.manifest_path)"' > "${WORK}/known"
cargo tree --locked --target "${TARGET}" "$@" -e normal --prefix none -f '{p}' \
    | sed -nE 's/^([^ ]+ v[^ ]+).*/\1/p' | sort -u > "${WORK}/linked"
TAB="$(printf '\t')"
while IFS="${TAB}" read -r crate license manifest; do
    grep -qxF "${crate}" "${WORK}/linked" || continue
    echo "${crate}: ${license}" >> "${WORK}/crates"
    take "${crate}" "$(dirname "${manifest}")" 3
done < "${WORK}/known"
for codec in "${CODECS}"/*/; do
    [ -d "${codec}" ] || continue
    take "$(basename "${codec}")" "${codec}" 1
done
for text in /usr/share/doc/mingw-w64-common/copyright /usr/share/doc/gcc-mingw-w64-base/copyright; do
    if [ -f "${text}" ]; then take "$(basename "$(dirname "${text}")")" "$(dirname "${text}")" 1; fi
done

if [ "${CODECS}" = client ]; then
    cat << EOF
Selkies is under the Mozilla Public License 2.0 (LICENSE.txt), and its source is at
https://github.com/selkies-project/selkies. Its native client also contains the
software below, each part under its own license. The C++ library and the runtime of
GCC, where they are in it, are under the GNU General Public License, version 3, with
the GCC Runtime Library Exception 3.1.

EOF
else
    cat << EOF
Selkies is under the Mozilla Public License 2.0 (LICENSE.txt). Its programs for
Windows also contain the software below, each part under its own license.

x264 and x265 are under the GNU General Public License, version 2 or later, and
libde265 is under the GNU Lesser General Public License, version 3 or later. The
source of all of them is public: the commits are named in
crates/pixelflux/pyproject.toml, and the changes to them are in
crates/pixelflux/patches, of the version of this program in
https://github.com/selkies-project/selkies, whose infra/windows/build.sh makes the
programs from them. The C++ library and the runtime of GCC are under the GNU
General Public License, version 3, with the GCC Runtime Library Exception 3.1.

The packages of the web client are listed in docs/licensing.md there.

EOF
fi
sort "${WORK}/crates"
while read -r sum; do
    printf '\n%s\n' "----------------------------------------------------------------------"
    sort -u "${WORK}/texts/${sum}.of" | paste -sd, - | sed 's/,/, /g' | fold -s -w 78
    printf '\n'
    cat "${WORK}/texts/${sum}"
done < "${WORK}/order"
