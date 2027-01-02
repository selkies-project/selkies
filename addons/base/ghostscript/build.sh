#!/bin/sh

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Ubuntu's Ghostscript, built again from the archive's source so that it reads
# Brotli with the system's library: build.sh <directory for the packages>
#
# Ubuntu 26.04 builds Ghostscript with the copy of Brotli in its source, which
# an update to the brotli package does not reach (CVE-2026-111497). The
# directory stays empty where there is nothing to mend: the source has no such
# copy (Debian Trixie), or the archive's package has the fix by now.
#
# The version is the archive's with "+selkies1", so the next one Ubuntu
# publishes takes its place by itself. Run as root in a container of the
# distribution and nowhere else, since it installs what the build needs.

set -eu

out="$1"
here="$(cd "$(dirname "$0")" && pwd)"
export DEBIAN_FRONTEND=noninteractive
mkdir -p "${out}"

sed -i 's/^Types: deb$/Types: deb deb-src/' /etc/apt/sources.list.d/*.sources
apt-get update
apt-get install --no-install-recommends -y dpkg-dev

# apt checks the source against the archive's signature
work="$(mktemp -d)"
chmod 755 "${work}"
cd "${work}"
apt-get source ghostscript
cd ghostscript-*/
version="$(dpkg-parsechangelog -S Version)"

if [ ! -d brotli ]; then
    echo "ghostscript ${version} has no Brotli of its own"
elif grep -q libbrotli-dev debian/control || grep -q CVE-2026-111497 debian/changelog ||
    dpkg --compare-versions "${version}" ge 10.07.1; then
    echo "ghostscript ${version} has the fix"
else
    apt-get build-dep --no-install-recommends --arch-only -y ghostscript
    apt-get install --no-install-recommends -y libbrotli-dev patch

    # The option to build without the copy does nothing of use in 10.06. This is
    # GhostPDL's own commit that mended it, as it stands there:
    # https://github.com/ArtifexSoftware/ghostpdl/commit/345290d8d4736218930a91a9c86ef1d1091702a3
    patch -p1 --forward --fuzz=0 < "${here}/ghostpdl-345290d8d473.patch"
    rm -rf brotli
    sed -i 's/--without-pcl /--without-pcl --without-local-brotli /' debian/rules
    # The packages for every architecture stay the archive's
    sed -i "s/\${source:Version}/${version}/" debian/control
    # The source, for whoever has only the image: of a package's documentation
    # the images keep this file alone
    sed -i "s|^Format: .*|&\nComment: Built by Selkies with the system's Brotli, from this source:\n https://launchpad.net/ubuntu/+source/ghostscript/${version}\n with this change applied:\n https://github.com/ArtifexSoftware/ghostpdl/commit/345290d8d4736218930a91a9c86ef1d1091702a3\n by this script, which holds the change as well:\n https://github.com/selkies-project/selkies/tree/main/addons/base/ghostscript|" debian/copyright
    {
        printf 'ghostscript (%s+selkies1) %s; urgency=medium\n\n' "${version}" "$(dpkg-parsechangelog -S Distribution)"
        printf "  * Read Brotli with the system's library (CVE-2026-111497).\n\n"
        printf ' -- Selkies Project <pypi@linuxserver.io>  %s\n\n' "$(dpkg-parsechangelog -S Date)"
        cat debian/changelog
    } > "${work}/changelog"
    mv "${work}/changelog" debian/changelog

    # The package's own tests run with it
    dpkg-buildpackage -B -uc -us

    # Nothing is handed on unless the library uses the system's Brotli, which the
    # configuration would do without if it did not find it, and holds no other:
    # the words are the beginning of Brotli's built-in dictionary
    dpkg-deb -x "${work}"/libgs10_*.deb "${work}/unpacked"
    library="$(find "${work}/unpacked" -type f -name 'libgs.so.*')"
    if ! dpkg-deb -f "${work}"/libgs10_*.deb Depends | grep -q libbrotli1; then
        echo "the library does not use the system's Brotli" >&2
        exit 1
    elif [ -z "${library}" ] || grep -qaF timedownlifeleftback "${library}"; then
        echo "the library has a Brotli of its own" >&2
        exit 1
    fi
    for package in ghostscript libgs10; do
        mv "${work}/${package}_"*.deb "${out}/"
    done
    echo "ghostscript ${version}+selkies1 built"
fi
