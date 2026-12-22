#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Download a URL, waiting as long as the server asks when it rate-limits.
#
# curl retries 429 and 5xx by itself and honors their Retry-After, but GitHub
# reports a secondary rate limit as 403, and a release download whose signed
# address has expired as 618, which curl treats as hard failures. Each attempt
# starts over from the URL, so it is given a new address. This loop reads
# Retry-After off that response and sleeps for it, falling back to a widening
# delay when the header is absent.
#
# A SHA-256, where given, is what the download has to hash to: a file that does
# not, such as a page a busy server sends in its place, is removed and counts as
# a failed attempt.
#
# Usage: fetch.sh <url> <output-path> [sha256]

set -eu

URL="${1:?usage: fetch.sh <url> <output-path> [sha256]}"
OUT="${2:?usage: fetch.sh <url> <output-path> [sha256]}"
SHA256="${3:-}"
ATTEMPTS="${FETCH_ATTEMPTS:-5}"
BACKOFF="${FETCH_BACKOFF:-30}"

attempt=1
while :; do
    why=
    headers="$(mktemp)"
    if curl --proto '=https' -fsSL --retry 3 --retry-max-time 120 --connect-timeout 30 -D "${headers}" -o "${OUT}" "${URL}"; then
        actual="$(sha256sum "${OUT}" | cut -d' ' -f1)"
        if [ "${actual}" = "${SHA256:-${actual}}" ]; then
            rm -f "${headers}"
            exit 0
        fi
        why=", $(wc -c < "${OUT}") bytes that hash to ${actual}, not ${SHA256}"
        rm -f "${OUT}"
    fi
    # The last status line and Retry-After win: -L means redirects add their own
    status="$(awk 'tolower($0) ~ /^http\// { s = $2 } END { print s }' "${headers}")"
    delay="$(awk 'tolower($0) ~ /^retry-after:/ { gsub(/\r/, "", $2); d = $2 } END { print d }' "${headers}")"
    rm -f "${headers}"

    if [ "${attempt}" -ge "${ATTEMPTS}" ]; then
        echo "fetch: giving up on ${URL} after ${attempt} attempts (HTTP ${status:-?}${why})" >&2
        exit 1
    fi
    case "${delay}" in
        '' | *[!0-9]*) delay="$((BACKOFF * attempt))" ;;
    esac
    echo "fetch: HTTP ${status:-?}${why} for ${URL}, waiting ${delay}s (attempt ${attempt}/${ATTEMPTS})" >&2
    sleep "${delay}"
    attempt="$((attempt + 1))"
done
