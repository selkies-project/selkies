#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Build the Rust interface for the browser, crates/selkies-ui-wasm, into one
# WebAssembly module, which build-web.sh puts into the web client. Run from the
# repository root.
#
# Where there is a rustup it takes the pin of infra/packaging/rust.sh and its
# wasm32-unknown-unknown target, installing what is missing, so every channel
# compiles with the same compiler whatever toolchain the host defaults to. A cargo
# without a rustup has to have that target.
#
# Usage: build-wasm.sh <file>
set -eux

FILE="${1:?usage: build-wasm.sh <file>}"
TARGET=wasm32-unknown-unknown
PATH="${CARGO_HOME:-${HOME}/.cargo}/bin:${PATH}"
if command -v rustup > /dev/null; then
    RUSTUP_TOOLCHAIN="$(sed -n 's/^PIN="\(.*\)"$/\1/p' infra/packaging/rust.sh)"
    # Asked of the installed toolchain first, which needs no network
    [ -d "$(RUSTUP_AUTO_INSTALL=0 rustc "+${RUSTUP_TOOLCHAIN}" --print target-libdir --target "${TARGET}" || true)" ] ||
        rustup toolchain install "${RUSTUP_TOOLCHAIN}" --profile minimal --target "${TARGET}"
    export RUSTUP_TOOLCHAIN
fi
# For its size: a page loads it, and it draws as fast as built for speed
CARGO_PROFILE_RELEASE_OPT_LEVEL=s cargo build --release --locked -p selkies-ui-wasm --target "${TARGET}"
mkdir -p "$(dirname "${FILE}")"
cp "${CARGO_TARGET_DIR:-target}/${TARGET}/release/selkies_ui_wasm.wasm" "${FILE}"
