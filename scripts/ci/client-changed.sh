#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Print `true` where the tree differs from a commit in what the native client is
# built from, and `false` where it does not (.github/workflows/ci.yaml): the
# crates of this repository that selkies-client and the browser's build of its
# interface depend on, the lock file, and the scripts that build and check them.
# Without a commit to compare with, or one that cannot be fetched, it prints
# `true`.
#
# Usage: client-changed.sh [<commit>]   (from the repository root; needs cargo)
set -eu

BASE="${1:-}"
if [ -z "${BASE}" ] || ! { git cat-file -e "${BASE}^{commit}" 2> /dev/null ||
    git fetch --quiet --depth=1 origin "${BASE}" >&2; }; then
    echo true
    exit
fi
ROOT="$(git rev-parse --show-toplevel)"
crates="$(cargo tree --quiet --locked --target all -e all --prefix none -f '{p}' -p selkies-client -p selkies-ui-wasm \
    | sed -nE "s|^[^ ]+ v[^ ]+ (\\(proc-macro\\) )?\\(${ROOT}/([^)]+)\\).*|\\2|p" | sort -u)"
[ -n "${crates}" ] || { echo "client-changed.sh: selkies-client depends on no crate of ${ROOT}" >&2; exit 1; }
# shellcheck disable=SC2086  # a list of folders without spaces
if git diff --quiet "${BASE}" HEAD -- ${crates} Cargo.toml Cargo.lock infra/client infra/windows infra/appimage \
    infra/packaging infra/bundle/toolchain.sh infra/bundle/Dockerfile scripts/ci/build-wasm.sh 'scripts/ci/*client*' \
    scripts/ci/android-emulator.sh scripts/ci/later-installers.sh tests/tools/x11_fields.c addons/base/fetch-verified \
    '.github/workflows/client*.yaml'; then
    echo false
else
    echo true
fi
