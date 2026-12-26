#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Build the native client's program for Linux, selkies-client, inside the bare
# builder image of the server's glibc bundle (infra/client/build.sh picks it),
# whose C library is the program's floor.
#
# The C++ runtime and the unwinder go into the program, as they do into the
# server. What it links is then the C library, ALSA's, and udev's; the display,
# the graphics driver, and a decoder of the host's it opens at run time, and
# starts without any of them it can do without.
#
# Usage: build-in-image.sh <out-dir>   (SELKIES_VERSION stamps the version)
set -eux
OUT="$(mkdir -p "${1:?usage: build-in-image.sh <out-dir>}" && readlink -f "$1")"
REPO="$(dirname "$(readlink -f "$0")")/../.."
BUILD="${SELKIES_BUILD_DIR:-/build}"
export RUSTUP_HOME="${RUSTUP_HOME:-/opt/rust/rustup}" CARGO_HOME="${CARGO_HOME:-/opt/rust/cargo}"
export PATH="${CARGO_HOME}/bin:/opt/python/cp312-cp312/bin:${PATH}"

sh "${REPO}/infra/packaging/portable-deps.sh"
if command -v dnf > /dev/null; then
    dnf install -y --disablerepo='epel*' alsa-lib-devel
else
    yum install -y --disablerepo='epel*' --disablerepo='centos-sclo*' alsa-lib-devel
fi
sh "${REPO}/infra/packaging/rust.sh"

RUNTIME="${BUILD}/static-runtime"
mkdir -p "${RUNTIME}"
for archive in libstdc++.a libgcc_eh.a libgcc.a; do
    path="$(g++ -print-file-name="${archive}")"
    [ -f "${path}" ] || { echo "the compiler has no ${archive}" >&2; exit 1; }
    ln -sf "$(readlink -f "${path}")" "${RUNTIME}/${archive}"
done
echo "INPUT(${RUNTIME}/libgcc_eh.a ${RUNTIME}/libgcc.a)" > "${RUNTIME}/libgcc_s.so"
export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }-L native=${RUNTIME}"

SRC="${BUILD}/src"
rm -rf "${SRC}"
mkdir -p "${SRC}"
cp -a "${REPO}/Cargo.toml" "${REPO}/Cargo.lock" "${REPO}/crates" "${SRC}/"
chmod -R u+w "${SRC}"
sh "${REPO}/infra/packaging/stamp-version.sh" "${SRC}" "${SELKIES_VERSION:-0.0.0}"
PROFILE="${SELKIES_CARGO_PROFILE:-release}"
CARGO_TARGET_DIR="${BUILD}/target" cargo build --profile "${PROFILE}" --locked -p selkies-client \
    --manifest-path "${SRC}/Cargo.toml"

# Everything it links has to be one of these, which every desktop has
linked="$(objdump -p "${BUILD}/target/${PROFILE}/selkies-client" | sed -n 's/^ *NEEDED *//p')"
[ -n "${linked}" ] || { echo "the program links nothing" >&2; exit 1; }
if echo "${linked}" | grep -vE '^(lib(c|m)\.so\.6|libdl\.so\.2|librt\.so\.1|libpthread\.so\.0|ld-linux-.*|libasound\.so\.2|libudev\.so\.[01])$'; then
    echo "the program links the libraries above, which a desktop may not have" >&2
    exit 1
fi
install -m755 "${BUILD}/target/${PROFILE}/selkies-client" "${OUT}/selkies-client"
