#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Build the native client's package for Android,
# selkies-client-<version>-android.apk, for arm64 and x86_64 devices, with
# nothing but the SDK's own tools and a JDK: the client is a library that the
# system's NativeActivity loads (infra/client/AndroidManifest.xml). The one Java
# class is the view the keyboard on the screen writes in, so there is no build
# system for it.
#
# It is signed with a key made for the run, which installs it on a device that
# has no copy signed otherwise, unless SELKIES_ANDROID_KEYSTORE names a
# keystore with one key, and SELKIES_ANDROID_KEYSTORE_PASSWORD holds its
# password.
#
# Takes an SDK (ANDROID_HOME) with build tools and a platform, an NDK
# (ANDROID_NDK_HOME), whose licenses whoever installed them accepted, a JDK,
# rustup, and zip.
#
# Usage: android.sh <out-dir>   (SELKIES_VERSION stamps the version)
set -eux
OUT="$(mkdir -p "${1:?usage: android.sh <out-dir>}" && readlink -f "$1")"
cd "$(readlink -f "$(dirname "$0")")/../.."
VERSION="${SELKIES_VERSION:-0.0.0.dev0}"
# Android compares one number, and takes none below 1
CODE="$(printf '%s' "${VERSION}" | sed -nE 's/^([0-9]+)\.([0-9]+)\.([0-9]+).*$/\1 \2 \3/p' \
    | awk '{ print $1 * 1000000 + $2 * 10000 + $3 * 100 + 1 }')"
[ -n "${CODE}" ] || { echo "android.sh: ${VERSION} does not begin with three numbers" >&2; exit 1; }
NDK="${ANDROID_NDK_HOME:?names no Android NDK}"
# The newest that is finished: a preview's name ends in letters or a beta's number
newest() { find "${ANDROID_HOME:?names no Android SDK}/$1" -mindepth 1 -maxdepth 1 | grep -E "/$2[0-9.]+\$" | sort -V | tail -n 1; }
TOOLS="$(newest build-tools '')"
PLATFORM="$(newest platforms android-)/android.jar"
LLVM="${NDK}/toolchains/llvm/prebuilt/linux-x86_64"
WORK="${SELKIES_BUILD_DIR:-${PWD}/build}/client-android"
PROFILE="${SELKIES_CARGO_PROFILE:-release}"
# The oldest system it runs on, Android 9, which the manifest is told too
API=28
export ANDROID_NDK_ROOT="${NDK}" PATH="${LLVM}/bin:${PATH}"

rm -rf "${WORK}/src" "${WORK}/package" "${WORK}/res"
mkdir -p "${WORK}/src" "${WORK}/res/mipmap-xxxhdpi" "${WORK}/res/values"
cp -a Cargo.toml Cargo.lock crates "${WORK}/src/"
sh infra/packaging/stamp-version.sh "${WORK}/src" "${VERSION}"
for pair in aarch64:arm64-v8a x86_64:x86_64; do
    target="${pair%%:*}-linux-android"
    name="$(echo "${target}" | tr - _)"
    upper="$(echo "${name}" | tr '[:lower:]' '[:upper:]')"
    # Memory pages are 16 KB on newer devices
    env "CC_${name}=${target}${API}-clang" "CXX_${name}=${target}${API}-clang++" "AR_${name}=llvm-ar" \
        "CARGO_TARGET_${upper}_LINKER=${target}${API}-clang" \
        "CARGO_TARGET_${upper}_RUSTFLAGS=-C link-arg=-Wl,-z,max-page-size=16384" CARGO_TARGET_DIR="${WORK}/target" \
        cargo build --profile "${PROFILE}" --locked -p selkies-client --lib --target "${target}" \
        --manifest-path "${WORK}/src/Cargo.toml"
    library="${WORK}/package/lib/${pair#*:}"
    install -Dm755 "${WORK}/target/${target}/${PROFILE}/libselkies_client.so" "${library}/libselkies_client.so"
    # The C++ library, which the software decoder links
    install -Dm755 "${LLVM}/sysroot/usr/lib/${target}/libc++_shared.so" "${library}/libc++_shared.so"
    if llvm-readelf -d "${library}/libselkies_client.so" | sed -n 's/.*NEEDED.*\[\(.*\)\]/\1/p' \
        | grep -vE '^lib(c|m|dl|log|android|EGL|GLESv2|aaudio|OpenSLES|nativewindow|mediandk|camera2ndk|c\+\+_shared)\.so$'; then
        echo "android.sh: the library needs those above, which a device may not have" >&2
        exit 1
    fi
done
mkdir -p "${WORK}/package/assets"
cp LICENSE "${WORK}/package/assets/LICENSE.txt"
sh infra/windows/notices.sh client aarch64-linux-android > "${WORK}/package/assets/THIRD-PARTY-NOTICES.txt"

cp docs/assets/logo/icon-192x192.png "${WORK}/res/mipmap-xxxhdpi/icon.png"
cp infra/client/android-theme.xml "${WORK}/res/values/theme.xml"
"${TOOLS}/aapt2" compile --dir "${WORK}/res" -o "${WORK}/res.zip"
"${TOOLS}/aapt2" link -I "${PLATFORM}" --manifest infra/client/AndroidManifest.xml --min-sdk-version "${API}" \
    --target-sdk-version 35 --version-name "${VERSION}" --version-code "${CODE}" -o "${WORK}/bare.apk" "${WORK}/res.zip"
# The view the keyboard on the screen writes in, and what takes links (infra/client/android), the only
# Java there is
rm -rf "${WORK}/classes" "${WORK}/dex"
mkdir -p "${WORK}/classes" "${WORK}/dex"
javac --release 11 -Xlint:all,-options -classpath "${PLATFORM}" -d "${WORK}/classes" \
    infra/client/android/org/selkies/client/*.java
find "${WORK}/classes" -name '*.class' -print0 \
    | xargs -0 "${TOOLS}/d8" --release --lib "${PLATFORM}" --min-api "${API}" --output "${WORK}/dex"
(cd "${WORK}/dex" && zip -q "${WORK}/bare.apk" classes.dex)
# The libraries are loaded out of the package where they lie, so they are neither compressed nor off a page
(cd "${WORK}/package" && zip -q -r "${WORK}/bare.apk" assets && zip -q -0 -r "${WORK}/bare.apk" lib)
APK="${OUT}/selkies-client-${VERSION}-android.apk"
"${TOOLS}/zipalign" -f -P 16 4 "${WORK}/bare.apk" "${APK}"

KEYSTORE="${SELKIES_ANDROID_KEYSTORE:-}"
export KEYSTORE_PASSWORD="${SELKIES_ANDROID_KEYSTORE_PASSWORD:-for-one-run}"
if [ -z "${KEYSTORE}" ]; then
    KEYSTORE="${WORK}/for-one-run.p12"
    rm -f "${KEYSTORE}"
    keytool -genkeypair -keystore "${KEYSTORE}" -storetype PKCS12 -storepass:env KEYSTORE_PASSWORD -alias selkies \
        -keyalg EC -groupname secp256r1 -validity 365 -dname "CN=Selkies for one run of its tests"
fi
"${TOOLS}/apksigner" sign --ks "${KEYSTORE}" --ks-pass env:KEYSTORE_PASSWORD "${APK}"
"${TOOLS}/apksigner" verify "${APK}"
ls -la "${APK}"
