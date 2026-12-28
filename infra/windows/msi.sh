#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Pack the Windows programs build.sh left in a directory into the installer
# selkies-<version>-x86_64.msi beside them (selkies.wxs). It is a step of its
# own, so what is packed can be looked at, or exchanged for a signed copy, first.
#
# wixl, of GNOME's msitools, builds it on any system. It has no element for the
# search for a folder and leaves the properties a search sets out of the ones
# that reach the elevated half of an installation, so both are written into the
# finished tables. So is what a person is told where a step of ours fails, the one that
# installs the service among them (crates/selkies-setup). The library's
# dialog for a setup that is resumed comes up for one that was told its features on the
# command line too, and speaks of completing an installation that is complete: it is
# kept to the first. Where another installer has taken over (HandOn), what is left of the
# dialogs, and the installation behind them, is passed over.
#
# Where the directory holds the native client, which build.sh makes in place of the
# server's programs, the installer is selkies-client-<version>-x86_64.msi
# (selkies-client.wxs), which needs neither.
#
# The folder `driver` in the directory, where build.sh made one, is the signed
# package of the gamepad driver, which the installer then offers. Without one, as
# in every release, the installer has nothing of it.
#
# Usage: msi.sh <directory> <version>
set -eu

DIR="$(cd "${1:?usage: msi.sh <directory> <version>}" && pwd)"
VERSION="${2:?usage: msi.sh <directory> <version>}"
HERE="$(dirname "$(readlink -f "$0")")"
# Windows Installer compares three numbers and takes no suffix
NUMBERS="$(printf '%s' "${VERSION}" | sed -nE 's/^([0-9]+\.[0-9]+\.[0-9]+)((a|b|rc)[0-9]+|\.(post|dev)[0-9]+)?$/\1/p')"
[ -n "${NUMBERS}" ] || { echo "msi.sh: ${VERSION} is not a version (1.2.3, 2.0.0rc0)" >&2; exit 1; }
# The language of the programs' version fields (build.sh). Windows Installer takes a file of the same
# version and another language for another file, or one of no language, and a repair would exchange
# the programs while they run.
# shellcheck disable=SC2016  # the backquotes are the tables' own
LANGUAGE='UPDATE `File` SET `Language` = '"'1033'"' WHERE `Version` IS NOT NULL'
SOURCE="$(mktemp --suffix=.wxs)"
trap 'rm -f "${SOURCE}"' EXIT
# The description $1 as wixl is to have it. Windows Installer takes a version of zeros, which a
# development build has, for none, and one in the installer for a newer file: without it, wixl enters
# the hash of the file instead, and one that is there and the same is let be.
describe() {
    case "${NUMBERS}" in
        0.0.0) sed 's/ DefaultVersion="[^"]*"//' "$1" ;;
        *) cat "$1" ;;
    esac > "${SOURCE}"
}
if [ -f "${DIR}/selkies-client.exe" ]; then
    MSI="${DIR}/selkies-client-${VERSION}-x86_64.msi"
    describe "${HERE}/selkies-client.wxs"
    wixl --arch x64 --ext ui -D "Version=${NUMBERS}" -D "FullVersion=${VERSION}" -D "Files=${DIR}" \
        --output "${MSI}" "${SOURCE}"
    msibuild "${MSI}" -q "${LANGUAGE}"
    echo "${MSI}"
    exit
fi
MSI="${DIR}/selkies-${VERSION}-x86_64.msi"

# wixl passes over the conditions of the WiX language, so the parts are marked
WITHOUT="gamepads"
[ ! -d "${DIR}/driver" ] || WITHOUT="no gamepads"
describe "${HERE}/selkies.wxs"
sed -i "/<!-- ${WITHOUT} -->/,/<!-- end of ${WITHOUT} -->/d" "${SOURCE}"
wixl --arch x64 --ext ui -D "Version=${NUMBERS}" -D "FullVersion=${VERSION}" -D "Files=${DIR}" \
    --output "${MSI}" "${SOURCE}"
# shellcheck disable=SC2016  # the backquotes are the tables' own
msibuild "${MSI}" -q "${LANGUAGE}" 'CREATE TABLE `DrLocator` (`Signature_` CHAR(72) NOT NULL, `Parent` CHAR(72), `Path` CHAR(255), `Depth` SHORT PRIMARY KEY `Signature_`, `Parent`, `Path`)' \
    "INSERT INTO \`DrLocator\` (\`Signature_\`, \`Path\`, \`Depth\`) VALUES ('HandMade', '[ProgramFiles64Folder]Selkies', 0)" \
    "INSERT INTO \`AppSearch\` (\`Property\`, \`Signature_\`) VALUES ('HANDMADE', 'HandMade')" \
    "INSERT INTO \`Error\` (\`Error\`, \`Message\`) VALUES (25001, 'A step of the setup did not finish: [2], [3]. What was done so far is taken back. For the service, the Event Viewer has the reason, under Windows Logs, Application, at the end of the entry with the source Selkies.')" \
    "INSERT INTO \`Error\` (\`Error\`, \`Message\`) VALUES (25002, 'Selkies is installed, but the installer could not keep a copy of itself: [3]. Leave the file you opened where it is: Windows needs it to repair Selkies or to add a choice.')" \
    "INSERT INTO \`Error\` (\`Error\`, \`Message\`) VALUES (25003, 'Nothing was changed. Windows takes the files of Selkies out of an installer with the name it was first installed from, [2], and there is none in the folder of the one that was opened. Give the one that was opened this name, and start it again.')" \
    "UPDATE \`InstallUISequence\` SET \`Condition\` = 'Installed AND RESUME' WHERE \`Action\` = 'ResumeDlg'" \
    "UPDATE \`InstallUISequence\` SET \`Condition\` = 'Installed AND NOT RESUME AND NOT Preselected AND NOT PATCH AND NOT HandedOn' WHERE \`Action\` = 'MaintenanceWelcomeDlg'" \
    "UPDATE \`InstallUISequence\` SET \`Condition\` = 'NOT HandedOn' WHERE \`Action\` = 'ProgressDlg'" \
    "UPDATE \`InstallUISequence\` SET \`Condition\` = 'NOT HandedOn' WHERE \`Action\` = 'ExecuteAction'" \
    "UPDATE \`InstallUISequence\` SET \`Condition\` = 'NOT HandedOn' WHERE \`Action\` = 'ExitDialog'" \
    "UPDATE \`Property\` SET \`Value\` = 'NEWER;REPLACED;SERVICEFOUND;SERVICEKEPT;FIREWALLKEPT;HANDMADE' WHERE \`Property\` = 'SecureCustomProperties'"
DIALOGS="$(msiinfo export "${MSI}" InstallUISequence)"
echo "${DIALOGS}" | grep -q '^ResumeDlg.Installed AND RESUME.' ||
    { echo "msi.sh: the dialog library has no ResumeDlg to change" >&2; exit 1; }
[ "$(echo "${DIALOGS}" | grep -c 'NOT HandedOn')" = 4 ] ||
    { echo "msi.sh: the dialog library has other dialogs than those to pass over" >&2; exit 1; }
echo "${MSI}"
