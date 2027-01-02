#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Installs Selkies on this Linux machine, or upgrades it:
#   curl -fsSL https://docs.selkies.io/install.sh | sh
#
# Takes the newest release's package for the system's package manager, checks it
# against the release's SHA256SUMS, installs it, and writes a password for the
# first start where there is none. A system without one of the package managers,
# or whose /usr is read-only, gets the AppImage in ~/.local/bin, and so does a
# user who has one there, which a package would leave as it is, and often first
# on the PATH.
#
# Settings, by environment:
#   SELKIES_VERSION   the release to install in place of the newest, by its tag
#   SELKIES_FORMAT    deb, rpm, apk, arch, or appimage in place of the one found
set -eu

REPO=https://github.com/selkies-project/selkies
GUIDE=https://docs.selkies.io/native

say() { printf '%s\n' "$*"; }
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }
has() { command -v "$1" > /dev/null 2>&1; }

get() {
    if has curl; then
        curl -fsSL --proto '=https' --retry 3 -o "$2" "$1"
    else
        wget -q -O "$2" "$1"
    fi
}

# The tag the newest release's page redirects to; no API, whose limit an address shares.
newest() {
    if has curl; then
        curl -fsSLI --proto '=https' -o /dev/null -w '%{url_effective}\n' "${REPO}/releases/latest"
    else
        wget -S --spider "${REPO}/releases/latest" 2>&1 | sed -n 's/^ *[Ll]ocation: *\([^ ]*\).*/\1/p' | tail -n 1
    fi | sed -n 's|.*/tag/||p' # curl names the page it did not reach as well
}

as_root() {
    if [ "$(id -u)" -eq 0 ]; then
        "$@"
    elif has sudo; then
        sudo "$@"
    elif has doas; then
        doas "$@"
    else
        die "installing a package needs root, and there is no sudo or doas; SELKIES_FORMAT=appimage needs neither"
    fi
}

# Whether $1 is an AppImage, by the mark its format has in the ELF header.
is_appimage() {
    [ -f "$1" ] && [ "$(dd if="$1" bs=1 skip=8 count=2 2> /dev/null)" = AI ]
}

format() {
    if is_appimage "${HOME}/.local/bin/selkies"; then
        echo appimage
        return
    fi
    # A package manager cannot install to a read-only /usr, even as root.
    if has findmnt; then
        case ",$(findmnt -nro OPTIONS --target /usr 2> /dev/null || true)," in
            *,ro,*) echo appimage; return ;;
        esac
    fi
    # shellcheck source=/dev/null
    id="$(. /etc/os-release 2> /dev/null && printf '%s' "${ID:-} ${ID_LIKE:-}")" || id=""
    if [ -e /run/ostree-booted ] || [ "${id%% *}" = steamos ]; then
        echo appimage
    # Such a system may have apt as well, and no package of its own in it
    elif has rpm && case " ${id} " in *" fedora "* | *" rhel "* | *" suse "*) true ;; *) false ;; esac; then
        echo rpm
    elif has apt-get; then
        echo deb
    elif has dnf || has yum || has zypper; then
        echo rpm
    elif has apk; then
        echo apk
    elif has pacman && [ "$1" = x86_64 ]; then
        echo arch
    else
        echo appimage
    fi
}

# A release named in SELKIES_VERSION may be older than the installed one, or, as the
# pre-releases all have one package version, look the same: it replaces it all the same.
# yum also fails where it is to install what is there.
install_package() {
    case "$1" in
        deb)
            as_root env DEBIAN_FRONTEND=noninteractive \
                apt-get install -y ${SELKIES_VERSION:+--allow-downgrades --reinstall} "$2"
            ;;
        rpm)
            verb=install
            if rpm -q "$(rpm -qp "$2" 2> /dev/null)" > /dev/null 2>&1; then
                verb=reinstall
            fi
            if has dnf; then
                as_root dnf "${verb}" -y "$2"
            elif has zypper; then
                # The packages up to 2.3.1 ask for libgcc, which openSUSE calls
                # libgcc_s1; they need nothing else but the C library
                as_root rpm -U --replacepkgs --oldpackage --nodeps "$2"
            else
                as_root yum "${verb}" -y "$2"
            fi
            ;;
        apk) as_root apk add --allow-untrusted "$2" ;;
        arch) as_root pacman -U --noconfirm "$2" ;;
        appimage)
            mkdir -p "${HOME}/.local/bin"
            # Whole beside the old one first, which a full disk then leaves as it was
            new="${HOME}/.local/bin/.selkies.new"
            if ! install -m 755 "$2" "${new}" || ! mv -f "${new}" "${HOME}/.local/bin/selkies"; then
                rm -f "${new}"
                die "could not write ${HOME}/.local/bin/selkies"
            fi
            ;;
    esac
}

# A password of its own for the first start, which only this user can read.
password() {
    file="${HOME}/.config/selkies/password"
    [ ! -s "${file}" ] || return 0
    mkdir -p "${HOME}/.config/selkies"
    # One that is there and empty keeps its rights, which may let others read it
    (umask 077 && : >> "${file}") && chmod 600 "${file}"
    od -An -N9 -tx1 /dev/urandom | tr -d ' \n' > "${file}"
}

# The paths with a tilde are shown to be typed, not used here.
# shellcheck disable=SC2088
main() {
    [ "$(uname -s)" = Linux ] || die "this installs on Linux; for Windows see https://docs.selkies.io/main/windows"
    has curl || has wget || die "curl or wget is needed"
    has sha256sum || die "sha256sum is needed"
    case "$(uname -m)" in
        x86_64 | amd64) arch=x86_64; deb_arch=amd64 ;;
        aarch64 | arm64) arch=aarch64; deb_arch=arm64 ;;
        *) die "there is no package for $(uname -m)" ;;
    esac
    format="${SELKIES_FORMAT:-$(format "${arch}")}"
    version="${SELKIES_VERSION:-$(newest)}"
    [ -n "${version}" ] || die "could not find the newest release; name one in SELKIES_VERSION"
    case "${format}" in
        deb) end="${deb_arch}.deb" ;;
        rpm | apk) end="${arch}.${format}" ;;
        arch) end="${arch}.pkg.tar.zst" ;;
        appimage) end="${arch}.AppImage" ;;
        *) die "there is no format ${format}: deb, rpm, apk, arch, or appimage" ;;
    esac
    if [ "${format}" = appimage ] && [ -e /etc/NIXOS ]; then
        die "NixOS runs neither the packages nor the AppImage; take the container: https://docs.selkies.io/start"
    fi

    dir="$(mktemp -d)"
    trap 'rm -rf "${dir}"' EXIT
    trap 'exit 1' HUP INT TERM
    # apt reads the package as a user of its own
    chmod 755 "${dir}"
    get "${REPO}/releases/download/${version}/SHA256SUMS" "${dir}/SHA256SUMS" || die "could not download SHA256SUMS of ${version}"
    # The list names the file: a pre-release's tag is a commit, its files' version is not
    line=""
    while [ -z "${line}" ] && read -r sum file; do
        file="${file#\*}"
        case "${file}" in
            selkies-[0-9]*-*) [ "${file#selkies-*-}" != "${end}" ] || line="${sum}  ${file}" ;;
        esac
    done < "${dir}/SHA256SUMS"
    [ -n "${line}" ] || die "release ${version} has no selkies-*-${end}"
    say "Selkies ${version}: ${file}"
    get "${REPO}/releases/download/${version}/${file}" "${dir}/${file}" || die "could not download ${file}"
    echo "${sum}  ${dir}/${file}" | sha256sum -c - > /dev/null || die "${file} is not the file the release lists"
    install_package "${format}" "${dir}/${file}"

    program=/usr/bin/selkies
    selkies="${program}"
    if [ "${format}" = appimage ]; then
        program="${HOME}/.local/bin/selkies"
        selkies="~/.local/bin/selkies"
    fi
    other="$(command -v selkies || true)"
    if [ -n "${other}" ] && [ "$(readlink -f "${other}")" = "$(readlink -f "${program}")" ]; then
        selkies=selkies
        other=""
    fi
    if [ "${format}" = appimage ]; then
        # Without FUSE, as in most containers, an AppImage cannot be mounted
        if ! [ -e /dev/fuse ] || ! { has fusermount || has fusermount3; }; then
            selkies="APPIMAGE_EXTRACT_AND_RUN=1 ${selkies}"
        fi
    fi
    say ""
    say "Selkies ${version} is installed. Its own desktop, in your browser:"
    say ""
    if [ "$(id -u)" -eq 0 ]; then
        say "    ${selkies}        # as the user whose desktop it is to be; it says how to set the password"
    else
        password
        say "    SELKIES_BASIC_AUTH_PASSWORD_FILE=~/.config/selkies/password ${selkies}"
        say ""
        say "Then open https://localhost:8080 and sign in as $(id -un); 'cat ~/.config/selkies/password'"
        say "shows the password. The browser warns once, as the certificate is the server's own."
    fi
    if [ -n "${other}" ]; then
        say ""
        say "'selkies' alone starts another one, ${other}, which was not changed."
        say "Remove that one to start this one by its name."
    fi
    say ""
    say "It answers this machine alone until you add SELKIES_PUBLIC=true. The rest: ${GUIDE}"
}

main "$@"
