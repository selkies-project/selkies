#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Build the bundle's X servers into <tree>: XLibre's Xvfb with the Selkies
# patches (addons/base/patches), the upstream Xwayland (XLibre carries none
# since it dropped Xwayland), the xkbcomp both of them run, and the
# xkeyboard-config data they and the server's xkbcommon read.
#
# Xvfb is XLibre's because the distributions' has neither glamor nor DRI3, so
# GL clients render in software even with a GPU present; XLibre's has both, on
# Mesa's GBM and on NVIDIA's own EGL. Its patches: xvfb-gpu-screen-pixmap keeps
# the screen pixmap on the GPU and sizes the framebuffer to the RandR screen;
# xvfb-hotplug-outputs gives the server spare outputs with CRTCs of their own
# that Selkies plugs in as a display is added; xvfb-syncobj-present lets a DRI3
# client synchronize its presents explicitly, as the NVIDIA driver's must;
# xvfb-tablet adds a stylus and an eraser XTEST drives, so a browser's pen
# keeps its pressure and tilt; xvfb-vblank-rate runs the vblank the server
# fakes at the rate the session is captured at, to the millihertz;
# xvfb-vidmode tells a GLX client that rate through XFree86-VidModeExtension,
# which Mesa's glXGetMscRateOML reads; xvfb-zero-copy-semaphore signals a GPU
# semaphore the capture shares with glamor after its blit, so the encoder
# waits for it on the GPU rather than on the CPU; and
# xvfb-zero-copy-shared-framebuffer keeps a system-memory screen in a memfd
# the capture reads in place, told where it changed without a round trip. The
# bundle and the images run this one build (addons/base installs it).
#
# The servers run beside the host's GPU driver in one process (glamor loads the
# host's EGL, and with it the libraries that driver links), so they carry no
# shared library of their own that a driver could also want in a newer version:
# every dependency is built here from its pinned release as a static archive
# and linked in, the only shared libraries they need are glibc's, and libgbm,
# which only the host can supply, is reached through a loader that opens it at
# run time and leaves the server in software where the host has none
# (gbm-loader.c). Their GL goes through libepoxy, which opens libEGL.so.1 at
# run time: on glibc that is the bundle's libglvnd, which their run path finds
# in lib/selkies and which hands every call to the host's driver through the
# vendor files the driver installs. glvnd is the one library they share with a
# driver that is carried anyway, because its vendor interface is the one both
# sides keep compatible, a host's own glvnd is not a given (a container runtime
# injects a driver's vendor libraries alone), and the server's process takes
# the same copy. musl's has none: Alpine's Mesa is its own libEGL. They find their xkb data and xkbcomp relative to their own
# directory (patches/*-relative-xkb.patch), their font path is the built-in
# fonts, and their compiled keymaps go to the runtime directory, so the tree
# runs wherever it is unpacked. Their GLX, where glamor does not provide it,
# loads the host's Mesa software driver from the first of the distributions'
# DRI directories (DRI_DIRS) that holds it, where the builder's dri.pc names
# its own alone.
#
# Runs inside the target's builder image, whose C library is the bundle's
# floor, once into the bundle's toolchain image (infra/bundle/Dockerfile)
# under SELKIES_TOOLCHAIN, where every later build takes the servers it left.
# Each source is fetched once into SELKIES_SOURCE_CACHE (default <build>/sources)
# and checked against the digest pinned here.
#
# Usage: xservers.sh <tree>
#   writes <tree>/libexec/selkies/{Xvfb,Xwayland,xkbcomp} and <tree>/share/selkies/xkb
set -eux
TREE="$(mkdir -p "${1:?usage: xservers.sh <tree>}" && readlink -f "$1")"
REPO="$(dirname "$(readlink -f "$0")")/../.."
BUILD="${SELKIES_TOOLCHAIN:-${SELKIES_BUILD_DIR:-/build}}/xservers"
CACHE="${SELKIES_SOURCE_CACHE:-${BUILD}/sources}"
DEPS="${BUILD}/deps"
JOBS="$(nproc)"
mkdir -p "${BUILD}/src" "${CACHE}" "${DEPS}"

# The build tools and headers come from infra/bundle/deps.sh
export PATH="/opt/python/cp312-cp312/bin:${PATH}"
export PKG_CONFIG_PATH="${DEPS}/lib/pkgconfig:${DEPS}/share/pkgconfig"
export CFLAGS="-O2 -fPIC" CXXFLAGS="-O2 -fPIC"
export ACLOCAL_PATH="${DEPS}/share/aclocal"

# fetch <url> <sha256>: the source, unpacked under src/, its directory printed
# Each step returns its failure: busybox's sh does not exit on one inside $(...)
fetch() {
    name="$(basename "$1")"
    if [ ! -f "${CACHE}/${name}" ]; then
        case "$1" in
            # X.Org's CDN, and the host behind it, which answers GitHub's runners unevenly. The
            # CDN is asked once: at times it redirects over plain HTTP, which no wait changes
            https://www.x.org/releases/*)
                FETCH_ATTEMPTS=1 sh "${REPO}/scripts/ci/fetch.sh" "$1" "${CACHE}/${name}.part" "$2" \
                    || sh "${REPO}/scripts/ci/fetch.sh" \
                        "https://xorg.freedesktop.org/archive/${1#https://www.x.org/releases/}" \
                        "${CACHE}/${name}.part" "$2" || return 1
                ;;
            *) sh "${REPO}/scripts/ci/fetch.sh" "$1" "${CACHE}/${name}.part" "$2" || return 1 ;;
        esac
        mv "${CACHE}/${name}.part" "${CACHE}/${name}" || return 1
    fi
    echo "$2  ${CACHE}/${name}" | sha256sum -c - >&2 || return 1
    dir="${BUILD}/src/${3:-$(echo "${name}" | sed -E 's/\.tar\.(gz|xz)$//')}"
    rm -rf "${dir}"
    mkdir -p "${dir}"
    tar -xf "${CACHE}/${name}" -C "${dir}" --strip-components=1 || return 1
    echo "${dir}"
}

# autotools <dir> [configure args]: a static archive installed under DEPS
autotools() {
    dir="$1"
    shift
    (cd "${dir}" && ./configure --prefix="${DEPS}" --libdir="${DEPS}/lib" \
        --enable-static --disable-shared --with-pic "$@" > /dev/null \
        && make -j"${JOBS}" > /dev/null && make install > /dev/null)
}

# mesonbuild <dir> [meson args]: the same through meson
mesonbuild() {
    dir="$1"
    shift
    meson setup "${dir}/build" "${dir}" --prefix="${DEPS}" --libdir=lib \
        --buildtype=release --default-library=static -Db_staticpic=true \
        -Dprefer_static=true --wrap-mode=nodownload "$@"
    ninja -C "${dir}/build" install > /dev/null
}

if ldd --version 2>&1 | grep -qi musl; then LIBC=musl; else LIBC=gnu; fi

# The servers as an earlier run built them, where nothing they are built from
# has changed since. Only files the toolchain image is built from may count: one
# more here, and no bundle build finds the servers that image holds.
KEY="$(cat "$0" "${REPO}/infra/bundle/gbm-loader.c" "${REPO}/infra/bundle/gl-loader.c" \
    "${REPO}"/infra/bundle/patches/*.patch "${REPO}"/addons/base/patches/xvfb-*.patch \
    | sha256sum | cut -c1-16)"
BUILT="${BUILD}/built-${KEY}"
if [ -d "${BUILT}" ]; then
    mkdir -p "${TREE}/libexec/selkies" "${TREE}/share/selkies" "${TREE}/lib/selkies"
    cp -a "${BUILT}/libexec/selkies/." "${TREE}/libexec/selkies/"
    cp -a "${BUILT}/lib/selkies/." "${TREE}/lib/selkies/"
    rm -rf "${TREE}/share/selkies/xkb"
    cp -a "${BUILT}/share/selkies/xkb" "${TREE}/share/selkies/xkb"
    exit 0
fi

# own_archives <meson build directory>: every archive its link lines name was
# built here, none of it the build image's, but for the C library's own
own_archives() {
    foreign="$(grep -oE '[^ =]+' "$1/build.ninja" | grep -E '^/.*\.a$' | sort -u \
        | grep -vF "${BUILD}/" | grep -vE '/lib(c|m|dl|pthread|rt|util)\.a$' || true)"
    [ -z "${foreign}" ] || { echo "$1 links ${foreign}" >&2; return 1; }
}

# The static dependencies, once per build directory: a rerun after a failure in
# the servers below starts from them.
if [ ! -f "${DEPS}/.complete" ]; then
d="$(fetch https://github.com/madler/zlib/releases/download/v1.3.1/zlib-1.3.1.tar.gz \
    9a93b2b7dfdac77ceba5a558a580e74667dd6fede4585b91eefb60f03b72df23)"
(cd "${d}" && CFLAGS="${CFLAGS}" ./configure --prefix="${DEPS}" --libdir="${DEPS}/lib" --static \
    > /dev/null && make -j"${JOBS}" > /dev/null && make install > /dev/null)
d="$(fetch https://github.com/libffi/libffi/releases/download/v3.4.6/libffi-3.4.6.tar.gz \
    b0dea9df23c863a7a50e825440f3ebffabd65df1497108e5d437747843895a4e)"
autotools "${d}" --disable-docs --disable-multi-os-directory
# OpenSSL's libcrypto, for the servers' SHA-1 (RENDER's glyph cache): a static
# archive of the digests and the provider they are fetched through, with every
# protocol and algorithm the servers have no use for left out, and its
# configuration file never read, so a host's cannot change what it computes
d="$(fetch https://github.com/openssl/openssl/releases/download/openssl-4.1.0/openssl-4.1.0.tar.gz \
    50c17baf54cb008f6ce42d50deb4b28050a1aad711636cabd4b241c7e90cc2fd)"
(cd "${d}" && ./Configure --prefix="${DEPS}" --libdir=lib no-shared no-module no-tests no-docs \
    no-apps no-autoload-config no-tls no-dtls no-quic no-sock no-http no-ocsp no-cms no-ts no-ct \
    no-cmp no-srp no-psk no-comp no-dso no-aria no-bf no-blake2 no-camellia no-cast no-chacha \
    no-poly1305 no-des no-dh no-dsa no-ec no-ecx no-idea no-md4 no-mdc2 no-ocb no-rc2 no-rc4 \
    no-rc5 no-rmd160 no-scrypt no-seed no-siphash no-siv no-sm2 no-sm3 no-sm4 no-whirlpool \
    no-gost no-argon2 no-ml-dsa no-ml-kem no-slh-dsa no-lms no-cmac no-ui-console \
    no-thread-pool > /dev/null && make -j"${JOBS}" build_libs > /dev/null \
    && make install_dev > /dev/null)
d="$(fetch https://www.x.org/releases/individual/proto/xorgproto-2024.1.tar.xz \
    372225fd40815b8423547f5d890c5debc72e88b91088fbfb13158c20495ccb59)"
mesonbuild "${d}"
d="$(fetch https://www.x.org/releases/individual/proto/xcb-proto-1.17.0.tar.xz \
    2c1bacd2110f4799f74de6ebb714b94cf6f80fb112316b1219480fd22562148c)"
(cd "${d}" && ./configure --prefix="${DEPS}" > /dev/null && make install > /dev/null)
d="$(fetch https://www.x.org/releases/individual/lib/xtrans-1.6.0.tar.xz \
    faafea166bf2451a173d9d593352940ec6404145c5d1da5c213423ce4d359e92)"
autotools "${d}" --disable-docs
d="$(fetch https://www.x.org/releases/individual/lib/libXau-1.0.12.tar.xz \
    74d0e4dfa3d39ad8939e99bda37f5967aba528211076828464d2777d477fc0fb)"
autotools "${d}"
d="$(fetch https://www.x.org/releases/individual/lib/libXdmcp-1.1.5.tar.xz \
    d8a5222828c3adab70adf69a5583f1d32eb5ece04304f7f8392b6a353aa2228c)"
autotools "${d}" --disable-docs
d="$(fetch https://www.x.org/releases/individual/lib/libxcb-1.17.0.tar.xz \
    599ebf9996710fea71622e6e184f3a8ad5b43d0e5fa8c4e407123c88a59a6d55)"
autotools "${d}" --disable-devel-docs --without-doxygen
d="$(fetch https://www.x.org/releases/individual/lib/libX11-1.8.12.tar.xz \
    fa026f9bb0124f4d6c808f9aef4057aad65e7b35d8ff43951cef0abe06bb9a9a)"
autotools "${d}" --disable-specs --disable-xf86bigfont --without-xmlto --without-fop
d="$(fetch https://www.x.org/releases/individual/lib/libxshmfence-1.3.3.tar.xz \
    d4a4df096aba96fea02c029ee3a44e11a47eb7f7213c1a729be83e85ec3fde10)"
autotools "${d}"
# FreeType, through which libXfont2 opens the scalable core fonts (Type1, TrueType)
# a distribution installs for the X11 applications that ask for them
d="$(fetch https://downloads.sourceforge.net/project/freetype/freetype2/2.15.0/freetype-2.15.0.tar.xz \
    93cd47eb719c325107f2d3cf087d06299e944c3b48a40b55537302304dea1dd5)"
autotools "${d}" --with-zlib=yes --with-bzip2=no --with-png=no --with-harfbuzz=no --with-brotli=no
d="$(fetch https://www.x.org/releases/individual/lib/libfontenc-1.1.10.tar.xz \
    daa186a49e3cc2b6fc585ca09971351e6f010f618abc6a164eda82e42e4aa4d6)"
autotools "${d}"
d="$(fetch https://www.x.org/releases/individual/lib/libXfont2-2.0.10.tar.xz \
    cef1f4ad9cd69f439bb1ac484bdc8f9d7f8e70215b92d8ca86b96e31513e5f9c)"
autotools "${d}" --disable-devel-docs --disable-selective-werror
d="$(fetch https://www.x.org/releases/individual/lib/libxkbfile-1.1.3.tar.xz \
    a9b63eea997abb9ee6a8b4fbb515831c841f471af845a09de443b28003874bec)"
mesonbuild "${d}"
d="$(fetch https://www.x.org/releases/individual/lib/libxcvt-0.1.3.tar.xz \
    a929998a8767de7dfa36d6da4751cdbeef34ed630714f2f4a767b351f2442e01)"
mesonbuild "${d}"
# libxcvt's build makes a shared library alone, so its one file is archived here
# shellcheck disable=SC2086  # CFLAGS is a list of flags
cc ${CFLAGS} -I"${d}/include" -c "${d}/lib/libxcvt.c" -o "${BUILD}/libxcvt.o"
ar rcs "${DEPS}/lib/libxcvt.a" "${BUILD}/libxcvt.o"
rm -f "${DEPS}"/lib/libxcvt.so*
d="$(fetch https://www.cairographics.org/releases/pixman-0.46.4.tar.gz \
    d09c44ebc3bd5bee7021c79f922fe8fb2fb57f7320f55e97ff9914d2346a591c)"
mesonbuild "${d}" -Dtests=disabled -Ddemos=disabled -Dgtk=disabled -Dlibpng=disabled
d="$(fetch https://dri.freedesktop.org/libdrm/libdrm-2.4.125.tar.xz \
    d4bae92797a50f81a93524762e0410a49cd84cfa0f997795bc0172ac8fb1d96a)"
mesonbuild "${d}" -Dintel=disabled -Dradeon=disabled -Damdgpu=disabled -Dnouveau=disabled \
    -Dvmwgfx=disabled -Dfreedreno=disabled -Dvc4=disabled -Detnaviv=disabled -Dtests=false \
    -Dman-pages=disabled -Dvalgrind=disabled -Dcairo-tests=disabled -Dudev=false
d="$(fetch https://github.com/anholt/libepoxy/archive/refs/tags/1.5.10.tar.gz \
    a7ced37f4102b745ac86d6a70a9da399cc139ff168ba6b8002b4d8d43c900c15 libepoxy-1.5.10)"
mesonbuild "${d}" -Dglx=no -Dx11=false -Degl=yes -Dtests=false -Ddocs=false
d="$(fetch https://gitlab.freedesktop.org/wayland/wayland/-/releases/1.23.1/downloads/wayland-1.23.1.tar.xz \
    864fb2a8399e2d0ec39d56e9d9b753c093775beadc6022ce81f441929a81e5ed)"
mesonbuild "${d}" -Ddocumentation=false -Dtests=false -Ddtd_validation=false
d="$(fetch https://gitlab.freedesktop.org/wayland/wayland-protocols/-/releases/1.44/downloads/wayland-protocols-1.44.tar.xz \
    3df1107ecf8bfd6ee878aeca5d3b7afd81248a48031e14caf6ae01f14eebb50e)"
mesonbuild "${d}" -Dtests=false
touch "${DEPS}/.complete"
fi

# libwayland-server as a shared library as well, which the server opens at run
# time (wayland-sys's dlopen) and the bundle carries for a host without one
if [ ! -f "${DEPS}/lib/libwayland-server.so.0" ]; then
    d="$(fetch https://gitlab.freedesktop.org/wayland/wayland/-/releases/1.23.1/downloads/wayland-1.23.1.tar.xz \
        864fb2a8399e2d0ec39d56e9d9b753c093775beadc6022ce81f441929a81e5ed)"
    meson setup "${d}/build" "${d}" --prefix="${DEPS}" --libdir=lib --buildtype=release \
        --default-library=both -Db_staticpic=true --wrap-mode=nodownload \
        -Ddocumentation=false -Dtests=false -Ddtd_validation=false
    ninja -C "${d}/build" install > /dev/null
fi

# The libgbm loader, found by pkg-config in place of the host's libgbm
cc -O2 -fPIC -c "${REPO}/infra/bundle/gbm-loader.c" -o "${BUILD}/gbm-loader.o"
ar rcs "${DEPS}/lib/libgbm.a" "${BUILD}/gbm-loader.o"
gbm_version="$(PKG_CONFIG_PATH='' pkg-config --modversion gbm 2> /dev/null || echo 23.1.4)"
cat > "${DEPS}/lib/pkgconfig/gbm.pc" <<EOF
prefix=${DEPS}
libdir=\${prefix}/lib
Name: gbm
Description: libgbm, loaded from the host at run time
Version: ${gbm_version}
Libs: -L\${libdir} -lgbm
Libs.private: -ldl -lpthread
Cflags:
EOF

# GL through libepoxy, which resolves every entry point at run time: the
# servers' indirect GLX dispatch calls GL directly, and linking the host's
# libGL for it would leave a host without one unable to start the server.
echo '#include <epoxy/gl.h>' > "${DEPS}/include/GL/gl.h"
cp "${DEPS}/include/GL/gl.h" "${DEPS}/include/GL/glext.h"
cc -O2 -fPIC -c "${REPO}/infra/bundle/gl-loader.c" -o "${BUILD}/gl-loader.o"
ar rcs "${DEPS}/lib/libselkies-gl.a" "${BUILD}/gl-loader.o"
cat > "${DEPS}/lib/pkgconfig/gl.pc" <<EOF
prefix=${DEPS}
libdir=\${prefix}/lib
includedir=\${prefix}/include
Name: gl
Description: GL through libepoxy, and glXGetProcAddress from the host at run time
Version: 1.2
Requires: epoxy
Libs: -L\${libdir} -lselkies-gl
Libs.private: -ldl -lpthread
Cflags: -I\${includedir}
EOF

# EGL for its version and headers alone: the servers reach it through libepoxy
# too, and the private requirements of a distribution's egl.pc would put its
# static X libraries on their link line.
egl_version="$(PKG_CONFIG_PATH='' pkg-config --modversion egl 2> /dev/null || echo 1.5)"
cat > "${DEPS}/lib/pkgconfig/egl.pc" <<EOF
Name: egl
Description: EGL through libepoxy
Version: ${egl_version}
EOF

# libglvnd's EGL and GL front ends, reading the vendor files the host's drivers
# install under /etc and /usr/share, each finding the others beside it
mkdir -p "${TREE}/lib/selkies"
if [ "${LIBC}" = gnu ]; then
    # From its GitHub mirror, the same commit: GitLab makes the archive anew, and not all of its
    # servers make the same bytes of it
    d="$(fetch https://github.com/NVIDIA/libglvnd/archive/refs/tags/v1.7.0.tar.gz \
        073e7292788d4d3eeb45ea6c7bdcce9bfdb3b3eef8d7dbd47f2f30dce046ef98 libglvnd-1.7.0)"
    meson setup "${d}/build" "${d}" --prefix=/usr --sysconfdir=/etc --libdir=lib \
        --buildtype=release --wrap-mode=nodownload -Dx11=disabled -Dglx=disabled -Dheaders=false
    DESTDIR="${BUILD}/glvnd" ninja -C "${d}/build" install > /dev/null
    for lib in libEGL.so.1 libGLdispatch.so.0 libGLESv2.so.2 libGLESv1_CM.so.1 libOpenGL.so.0; do
        cp -L "${BUILD}/glvnd/usr/lib/${lib}" "${TREE}/lib/selkies/${lib}"
        patchelf --set-rpath "\$ORIGIN" "${TREE}/lib/selkies/${lib}"
    done
fi

# The servers' libEGL.so.1 beside the rest of the bundle's libraries
RUNPATH_FLAGS="-Wl,--enable-new-dtags -Wl,-rpath,\$ORIGIN/../../lib/selkies"

# memfd_create where the C library has none (glibc before 2.27): the servers'
# configuration probes for it, and without it they put the MIT-SHM segments a
# client asks the server for (Qt's backing stores) in files under /run/shm,
# /var/tmp, or /tmp, and Xwayland its buffers in the runtime directory, rather
# than in memory. The system call stands in for the wrapper, linked into every
# program the two configurations link, probes included, and headers that add
# to the system's sys/mman.h and fcntl.h what glibc 2.27's add. A kernel
# without memfd (before 3.17) fails the call, which the servers fall back from.
MEMFD_CFLAGS="" MEMFD_LDFLAGS=""
if ! printf '#define _GNU_SOURCE\n#include <sys/mman.h>\nint main(void) { return memfd_create("", 0); }\n' \
        | cc -x c -o /dev/null - 2> /dev/null; then
    mkdir -p "${DEPS}/memfd/include/sys"
    cat > "${DEPS}/memfd/include/sys/mman.h" <<'EOF'
#include_next <sys/mman.h>
#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001U
#define MFD_ALLOW_SEALING 0x0002U
#endif
#ifdef __USE_GNU
extern int memfd_create(const char *__name, unsigned int __flags);
#endif
EOF
    cat > "${DEPS}/memfd/include/fcntl.h" <<'EOF'
#include_next <fcntl.h>
#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#define F_GET_SEALS 1034
#define F_SEAL_SEAL 0x0001
#define F_SEAL_SHRINK 0x0002
#define F_SEAL_GROW 0x0004
#define F_SEAL_WRITE 0x0008
#endif
EOF
    cat > "${BUILD}/memfd.c" <<'EOF'
#include <sys/syscall.h>
#include <unistd.h>
#if !defined(SYS_memfd_create) && defined(__x86_64__)
#define SYS_memfd_create 319
#endif
int memfd_create(const char *name, unsigned int flags)
{
    return syscall(SYS_memfd_create, name, flags);
}
EOF
    cc -O2 -fPIC -c "${BUILD}/memfd.c" -o "${DEPS}/memfd/memfd.o"
    MEMFD_CFLAGS=" -I${DEPS}/memfd/include" MEMFD_LDFLAGS=" ${DEPS}/memfd/memfd.o"
fi

# Paths the servers resolve against their own directory, libexec/selkies
XKB_ARGS="-Dxkb_dir=../../share/selkies/xkb -Dxkb_bin_dir=. -Dxkb_output_dir=/var/lib/xkb \
    -Ddefault_font_path=built-ins -Dsha1=libcrypto -Dxdmcp=false -Dxdm-auth-1=false \
    -Dxselinux=false -Ddtrace=false -Dlibunwind=false -Ddocs=false -Ddevel-docs=false"

DRI_DIRS="/usr/lib/$(uname -m)-linux-gnu/dri:/usr/lib64/dri:/usr/lib/dri"
mkdir -p "${BUILD}/dri-pc"
sed "s|^dridriverdir=.*|dridriverdir=${DRI_DIRS}|" "$(pkg-config --variable=pcfiledir dri)/dri.pc" \
    > "${BUILD}/dri-pc/dri.pc"
grep -qxF "dridriverdir=${DRI_DIRS}" "${BUILD}/dri-pc/dri.pc"
export PKG_CONFIG_PATH="${BUILD}/dri-pc:${PKG_CONFIG_PATH}"

d="$(fetch https://www.x.org/releases/individual/xserver/xwayland-24.1.15.tar.xz \
    7311b4bcda22cfc19cb99680eb1c35cfc1ea885981310639f0429fe2948c122e)"
for p in "${REPO}"/infra/bundle/patches/xwayland-*.patch; do
    patch -d "${d}" -p1 < "${p}"
done
# shellcheck disable=SC2086  # XKB_ARGS is a list of options
CFLAGS="${CFLAGS}${MEMFD_CFLAGS}" LDFLAGS="${RUNPATH_FLAGS}${MEMFD_LDFLAGS}" meson setup "${d}/build" "${d}" \
    --buildtype=release -Dprefer_static=true --wrap-mode=nodownload ${XKB_ARGS} -Dxvfb=false \
    -Dglamor=true -Ddri3=true -Dglx=true -Dxwayland_ei=false \
    -Dlibdecor=false -Dsecure-rpc=false -Dsystemd_notify=false -Ddocs-pdf=false -Dxcsecurity=true
own_archives "${d}/build"
ninja -C "${d}/build" hw/xwayland/Xwayland
install -Dm755 "${d}/build/hw/xwayland/Xwayland" "${TREE}/libexec/selkies/Xwayland"

XLIBRE_TAG="xlibre-xserver-25.2.4"
d="$(fetch "https://github.com/X11Libre/xserver/archive/refs/tags/${XLIBRE_TAG}.tar.gz" \
    e7d73947858b822bad93e331d48d86476fd44c986b274f2363e7bf217511a381 xlibre)"
for p in "${REPO}"/addons/base/patches/xvfb-*.patch "${REPO}"/infra/bundle/patches/xlibre-*.patch; do
    patch -d "${d}" -p1 < "${p}"
done
# shellcheck disable=SC2086  # XKB_ARGS is a list of options
CFLAGS="${CFLAGS}${MEMFD_CFLAGS}" LDFLAGS="${RUNPATH_FLAGS}${MEMFD_LDFLAGS}" meson setup "${d}/build" "${d}" \
    --buildtype=release -Dprefer_static=true --wrap-mode=nodownload ${XKB_ARGS} -Dxvfb=true \
    -Dglamor=true -Dgbm=true -Ddri3=true -Dglx=true -Dxcsecurity=true \
    -Dxorg=false -Dxnest=false -Dxephyr=false -Dxwin=false -Dxquartz=false -Dxfbdev=false \
    -Dudev=false -Dudev_kms=false -Dsystemd_logind=false -Dseatd_libseat=false -Dpciaccess=false \
    -Dtests=false
own_archives "${d}/build"
ninja -C "${d}/build" hw/vfb/Xvfb
install -Dm755 "${d}/build/hw/vfb/Xvfb" "${TREE}/libexec/selkies/Xvfb"
usage="$("${TREE}/libexec/selkies/Xvfb" -help 2>&1 || true)"
grep -q -- '-glamor' <<EOF
${usage}
EOF

d="$(fetch https://www.x.org/releases/individual/app/xkbcomp-1.4.7.tar.xz \
    0a288114e5f44e31987042c79aecff1ffad53a8154b8ec971c24a69a80f81f77)"
(cd "${d}" && ./configure --prefix="${DEPS}" PKG_CONFIG="pkg-config --static" > /dev/null \
    && make -j"${JOBS}" > /dev/null)
install -Dm755 "${d}/xkbcomp" "${TREE}/libexec/selkies/xkbcomp"

d="$(fetch https://www.x.org/releases/individual/data/xkeyboard-config/xkeyboard-config-2.44.tar.xz \
    54d2c33eeebb031d48fa590c543e54c9bcbd0f00386ebc6489b2f47a0da4342a)"
meson setup "${d}/build" "${d}" --prefix="${BUILD}/xkb" -Dxorg-rules-symlinks=true \
    -Dcompat-rules=true -Dnls=false
ninja -C "${d}/build" install > /dev/null
rm -rf "${TREE}/share/selkies/xkb"
mkdir -p "${TREE}/share/selkies"
cp -a "${BUILD}/xkb/share/X11/xkb" "${TREE}/share/selkies/xkb"
test -f "${TREE}/share/selkies/xkb/rules/evdev"

# Nothing but glibc: anything else is a copy the host's driver could clash with in
# the server's process, or a library a bare host lacks
for bin in Xvfb Xwayland xkbcomp; do
    other="$(readelf -d "${TREE}/libexec/selkies/${bin}" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' \
        | grep -vxE 'lib(c|m|dl|pthread|rt)\.so\.[0-9]+|ld-linux[-a-z0-9_]*\.so\.[0-9]+|(ld|libc)\.musl-[a-z0-9_]+\.so\.1' || true)"
    [ -z "${other}" ] || { echo "${bin} links ${other}" >&2; exit 1; }
done
for bin in Xvfb Xwayland; do
    readelf -d "${TREE}/libexec/selkies/${bin}" | grep -F 'RUNPATH' | grep -qF "\$ORIGIN/../../lib/selkies"
done

rm -rf "${BUILD}"/built-*
mkdir -p "${BUILT}/libexec/selkies" "${BUILT}/share/selkies" "${BUILT}/lib/selkies"
for lib in libEGL.so.1 libGLdispatch.so.0 libGLESv2.so.2 libGLESv1_CM.so.1 libOpenGL.so.0; do
    [ ! -f "${TREE}/lib/selkies/${lib}" ] || cp -a "${TREE}/lib/selkies/${lib}" "${BUILT}/lib/selkies/"
done
for bin in Xvfb Xwayland xkbcomp; do
    cp -a "${TREE}/libexec/selkies/${bin}" "${BUILT}/libexec/selkies/"
done
cp -a "${TREE}/share/selkies/xkb" "${BUILT}/share/selkies/xkb"
