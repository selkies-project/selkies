#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Put the newest pre-release's server for Linux on x86_64 into a folder, for the
# native client's sessions (verify-client-session.sh), checked against the
# pre-release's list of hashes. The client's jobs do not wait for the server the
# same run builds.
#
# Usage: client-test-server.sh <new folder>   (needs gh with a token that reads the repository)
# The program is then <new folder>/server/bin/selkies.
set -eu

OUT="${1:?usage: client-test-server.sh <new folder>}"
REPOSITORY="${GITHUB_REPOSITORY:-selkies-project/selkies}"
HERE="$(dirname "$(readlink -f "$0")")"
mkdir "${OUT}"
cd "${OUT}"
# A pre-release that is just being made may not have its files yet, so a later attempt asks again
# which is the newest one. The files come from their addresses: GitHub's API at times has no release
# under a tag that it lists
# shellcheck disable=SC2016  # the inner shell expands them
FETCH_ATTEMPTS=1 "${HERE}/retry.sh" 5 60 sh -euc '
    tag="$(gh release list --repo "$1" --limit 30 --json tagName,isPrerelease,isDraft \
        --jq "[.[] | select(.isPrerelease and (.isDraft | not))][0].tagName // empty")"
    [ -n "${tag}" ]
    from="https://github.com/$1/releases/download/${tag}"
    "$2/fetch.sh" "${from}/SHA256SUMS" SHA256SUMS
    file="$(sed -n "s/^[0-9a-f]*  \(selkies-[0-9][^ ]*-x86_64-linux-gnu\.tar\.gz\)\$/\1/p" SHA256SUMS)"
    "$2/fetch.sh" "${from}/${file}" "${file}"
    sha256sum --check --strict --ignore-missing SHA256SUMS
    echo "the server of pre-release ${tag}"' sh "${REPOSITORY}" "${HERE}"
mkdir server
tar -xzf selkies-[0-9]*-x86_64-linux-gnu.tar.gz -C server --strip-components=1
server/bin/selkies --version
