#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Build the Windows programs of a release on Linux: selkies.exe with the web
# client in it, selkies-display-agent.exe, selkies-camera.dll, the camera
# Windows 11 loads, and selkies-setup.dll, the installer's own steps, for
# x86_64-pc-windows-gnu with mingw-w64, and beside them what else the installer
# carries (msi.sh).
#
# The codec libraries are the ones the Linux releases link, built from the same
# commits with the same patches (infra/packaging/codecs.sh). They, the C++
# library, and GCC's and the thread library's runtimes go into the programs, so
# that these need nothing Windows 10 does not have: a program that imports
# anything else fails the build.
#
# Usage: build.sh <output directory>
#   SELKIES_VERSION    the version stamped into the programs (0.0.0.dev0)
#   SELKIES_BUILD_DIR  where it builds (build/windows)
#   SELKIES_CARGO_PROFILE  the profile (release)
#   SELKIES_GAMEPAD_DRIVER_PACKAGE  a folder with the signed package of Selkies' gamepad
#                      driver (crates/selkies-pads/README.md): the server is built
#                      to use it, and msi.sh packs it; unset in every release
#   SELKIES_LINT       set, runs clippy over each program first
#   SELKIES_CLIENT     set, makes the native client, selkies-client.exe, in place of
#                      the server's programs, and takes no web client and no codecs
#   SELKIES_TESTS      set, makes the unit tests of the server, pixelflux, pelorus,
#                      the camera, and the installer's steps in place of the programs,
#                      a *-tests.exe each, and the camera's library
#                      (scripts/ci/windows-tests.ps1)
set -eu

REPO="$(cd "$(dirname "$(readlink -f "$0")")/../.." && pwd)"
mkdir -p "${1:?usage: build.sh <output directory>}"
OUT="$(cd "$1" && pwd)"
VERSION="${SELKIES_VERSION:-0.0.0.dev0}"
[ -z "${SELKIES_GAMEPAD_DRIVER_PACKAGE:-}" ] || SELKIES_GAMEPAD_DRIVER_PACKAGE="$(cd "${SELKIES_GAMEPAD_DRIVER_PACKAGE}" && pwd)"
BUILD="${SELKIES_BUILD_DIR:-${REPO}/build/windows}"
TARGET=x86_64-pc-windows-gnu
PROFILE="${SELKIES_CARGO_PROFILE:-release}"
export CROSS=x86_64-w64-mingw32

[ -n "${SELKIES_CLIENT:-}" ] || test -f "${REPO}/dist/web/index.html" || {
    echo "no web client in dist/web; build it with scripts/ci/build-web.sh" >&2
    exit 1
}
mkdir -p "${BUILD}"
[ -n "${SELKIES_CLIENT:-}" ] || [ -f "${BUILD}/codecs/done" ] || {
    sh "${REPO}/infra/packaging/codecs.sh" "${BUILD}/codecs" "${REPO}/crates/pixelflux"
    touch "${BUILD}/codecs/done"
}

SRC="${BUILD}/src"
rm -rf "${SRC}"
mkdir -p "${SRC}"
cp -a "${REPO}/Cargo.toml" "${REPO}/Cargo.lock" "${REPO}/crates" "${SRC}/"
# The names of the keys come out of the web client's source, and tests read words of the page there
mkdir -p "${SRC}/web/selkies-web-core/lib"
cp -a "${REPO}"/web/selkies-web-core/lib/*.ts "${SRC}/web/selkies-web-core/lib/"
sh "${REPO}/infra/packaging/stamp-version.sh" "${SRC}" "${VERSION}"

if [ -z "${SELKIES_CLIENT:-}" ]; then
    # shellcheck disable=SC1091  # written by codecs.sh
    . "${BUILD}/codecs/env.sh"
fi
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_LIBDIR="${BUILD}/codecs/lib/pkgconfig"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="${CROSS}-gcc"
export CC_x86_64_pc_windows_gnu="${CROSS}-gcc" CXX_x86_64_pc_windows_gnu="${CROSS}-g++" AR_x86_64_pc_windows_gnu="${CROSS}-ar"
# The headers' names are written in the case Windows ignores
mkdir -p "${BUILD}/include" "${BUILD}/static"
echo '#include <windows.h>' > "${BUILD}/include/Windows.h"
echo '#include <setupapi.h>' > "${BUILD}/include/SetupAPI.h"
export CXXFLAGS_x86_64_pc_windows_gnu="-I${BUILD}/include"
export BINDGEN_EXTRA_CLANG_ARGS="--target=${CROSS} ${BINDGEN_EXTRA_CLANG_ARGS:--isystem /usr/${CROSS}/include}"
# The linker takes the first of a name it finds, which is the archive in a folder that holds no
# import library; what unwinds the stack is an archive of another name. The symbols of pixelflux's library for Python are more than one can export.
for archive in libstdc++.a libwinpthread.a libpthread.a; do
    cp "$("${CROSS}-g++" -print-file-name="${archive}")" "${BUILD}/static/"
done
cp "$("${CROSS}-g++" -print-file-name=libgcc_eh.a)" "${BUILD}/static/libgcc_s.a"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-L native=${BUILD}/static -C link-arg=-Wl,--exclude-all-symbols"
export SELKIES_WEB_DIST="${REPO}/dist/web" CARGO_TARGET_DIR="${BUILD}/target"
cd "${SRC}"

# The fields Windows shows of a program under Properties, the same product and
# version in each, and its icon. The strings are UTF-8 to windres.
NUMBERS="$(printf '%s' "${VERSION}" | sed -nE 's/^([0-9]+)\.([0-9]+)\.([0-9]+).*$/\1,\2,\3,0/p')"
[ -n "${NUMBERS}" ] || { echo "build.sh: ${VERSION} does not begin with three numbers" >&2; exit 1; }
# The libraries of Windows 10 the programs may need; one that is not here is looked up, then added
SYSTEM='advapi32|avrt|bcrypt|bcryptprimitives|cfgmgr32|combase|crypt32|d3d11|d3dcompiler_47|dwmapi|dxgi|gdi32|imm32|iphlpapi|kernel32|ktmw32|mmdevapi|msi|msvcrt|ncrypt|netapi32|newdev|ntdll|ole32|oleaut32|opengl32|pdh|powrprof|propsys|psapi|rpcrt4|secur32|setupapi|shell32|shlwapi|uiautomationcore|user32|userenv|uxtheme|winmm|ws2_32|wtsapi32'
# Fail for a program that needs any other
check_imports() {
    imports="$("${CROSS}-objdump" -p "$1" | sed -n 's/^.*DLL Name: //p' | sort -fu)"
    [ -n "${imports}" ] || { echo "build.sh: $1 imports nothing" >&2; exit 1; }
    if echo "${imports}" | grep -viE "^((api-ms-win-core-[a-z0-9-]+|${SYSTEM})\.dll|winspool\.drv)\$"; then
        echo "build.sh: $1 needs the libraries above, which are not known to be in every Windows 10" >&2
        exit 1
    fi
}
# Compile the fields of the file $1, which is $2, for the linker to put into it, with the resources $3
resources() {
    file="$1" what="$2" more="${3:-}" name="${1%.*}" type=1
    [ "${file}" = "${name}.exe" ] || type=2
    cat > "${BUILD}/${name}.rc" << EOF
1 ICON "${REPO}/docs/assets/logo/favicon.ico"
${more}
1 VERSIONINFO FILEVERSION ${NUMBERS} PRODUCTVERSION ${NUMBERS} FILEOS 0x40004 FILETYPE ${type}
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "Selkies Project"
      VALUE "ProductName", "Selkies"
      VALUE "ProductVersion", "${VERSION}"
      VALUE "FileVersion", "${VERSION}"
      VALUE "FileDescription", "${what}"
      VALUE "InternalName", "${name}"
      VALUE "OriginalFilename", "${file}"
      VALUE "LegalCopyright", "The Selkies contributors; licenses in THIRD-PARTY-NOTICES.txt"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
EOF
    "${CROSS}-windres" --codepage=65001 "${BUILD}/${name}.rc" "${BUILD}/${name}.res.o"
}
# The library of the crate $1, which is $2, has the features $3, and exports $4
build_library() {
    library="$1" exports="$4"
    resources "${library}.dll" "$2"
    [ -z "${SELKIES_LINT:-}" ] ||
        cargo clippy --profile "${PROFILE}" --locked --target "${TARGET}" -p "${library}" --all-features --all-targets -- -D warnings
    cargo rustc --profile "${PROFILE}" --locked --target "${TARGET}" -p "${library}" --lib --features "$3" --crate-type cdylib -- \
        -C link-arg="${BUILD}/${library}.res.o"
    cp "${CARGO_TARGET_DIR}/${TARGET}/${PROFILE_DIR:-${PROFILE}}/$(echo "${library}" | tr - _).dll" "${OUT}/${library}.dll"
    check_imports "${OUT}/${library}.dll"
    "${CROSS}-objdump" -p "${OUT}/${library}.dll" > "${BUILD}/${library}.txt"
    for export in ${exports}; do
        grep -q " ${export}\$" "${BUILD}/${library}.txt" || {
            echo "build.sh: ${library}.dll does not export ${export}" >&2
            exit 1
        }
    done
}
# The camera's, for the installer or the tests
build_camera() {
    build_library selkies-camera "Selkies camera" dll "DllGetClassObject DllCanUnloadNow"
}
if [ -n "${SELKIES_TESTS:-}" ]; then
    # Unoptimized, as tests are elsewhere, and without what a debugger reads
    export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_DEV_STRIP=symbols
    cargo test --locked --target "${TARGET}" -p selkies -p pixelflux -p pelorus -p selkies-camera -p selkies-setup --features selkies/gamepad-driver,selkies-camera/client,selkies-camera/dll --lib --no-run --message-format json-render-diagnostics > "${BUILD}/tests.json"
    for name in selkies pixelflux pelorus selkies_camera selkies_setup; do
        made="$(jq -r "select(.profile.test and .target.name == \"${name}\") | .executable" "${BUILD}/tests.json")"
        cp "${made}" "${OUT}/${name}-tests.exe"
        check_imports "${OUT}/${name}-tests.exe"
    done
    PROFILE=dev PROFILE_DIR=debug
    build_camera
    exit
fi

# What the service writes to the event log: one message that is the text of the entry
# (crates/selkies/src/commands/service/source.rs), with the bit of a program's own messages
printf 'MessageId=1\nLanguage=English\n%%1\n.\n' > "${BUILD}/events.mc"
"${CROSS}-windmc" --customflag --headerdir="${BUILD}" --rcdir="${BUILD}" "${BUILD}/events.mc"

PROGRAMS="selkies selkies-display-agent"
[ -z "${SELKIES_CLIENT:-}" ] || PROGRAMS=selkies-client
for program in ${PROGRAMS}; do
    features="" more=""
    case "${program}" in
        selkies-client)
            what="Selkies Client, opens Selkies desktops"
            more="1 24 \"${REPO}/infra/windows/selkies-client.manifest\""
            ;;
        selkies)
            what="Selkies, streams this desktop to a web browser"
            more="1 MESSAGETABLE \"${BUILD}/MSG00001.bin\""
            [ -z "${SELKIES_GAMEPAD_DRIVER_PACKAGE:-}" ] || features="--features gamepad-driver"
            ;;
        *) what="Selkies display agent" ;;
    esac
    resources "${program}.exe" "${what}" "${more}"
    # shellcheck disable=SC2086  # a list
    [ -z "${SELKIES_LINT:-}" ] ||
        cargo clippy --profile "${PROFILE}" --locked --target "${TARGET}" -p "${program}" ${features} --all-targets -- -D warnings
    # shellcheck disable=SC2086  # a list
    cargo rustc --profile "${PROFILE}" --locked --target "${TARGET}" -p "${program}" --bin "${program}" ${features} -- \
        -C link-arg="${BUILD}/${program}.res.o"
    cp "${CARGO_TARGET_DIR}/${TARGET}/${PROFILE}/${program}.exe" "${OUT}/"
    check_imports "${OUT}/${program}.exe"
done
[ -n "${SELKIES_CLIENT:-}" ] || {
    build_camera
    # Every function the installer calls
    build_library selkies-setup "Selkies setup" "" \
        "$(sed -n 's/.* DllEntry="\([^"]*\)".*/\1/p' "${REPO}/infra/windows/selkies.wxs" | sort -u | tr '\n' ' ')"
}

if [ -n "${SELKIES_GAMEPAD_DRIVER_PACKAGE:-}" ]; then
    mkdir -p "${OUT}/driver"
    for file in inf cat dll; do
        cp "${SELKIES_GAMEPAD_DRIVER_PACKAGE}/selkies-pads.${file}" "${OUT}/driver/"
    done
fi
cp "${REPO}/docs/assets/logo/favicon.ico" "${OUT}/"
cp "${REPO}/LICENSE" "${OUT}/LICENSE.txt"
CODECS="${BUILD}/codecs/src"
[ -z "${SELKIES_CLIENT:-}" ] || CODECS=client
sh "${REPO}/infra/windows/notices.sh" "${CODECS}" "${TARGET}" > "${OUT}/THIRD-PARTY-NOTICES.txt"
