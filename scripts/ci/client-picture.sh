#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Look at a picture of a screen that shows the native client.
#
# `hub` proves a phone's screen with the hub on it: the program has drawn the
# whole of it, down to the last row, and nothing of the hub lies under the clock,
# the bars, or the camera's cutout. The hub is found by its accent color, the
# pink of the icon in its corner and of its buttons. The program logs how many
# pixels the system covers: "insets in pixels: <top> <right> <bottom> <left>".
#
# `fields` prints where the four fields of tests/tools/x11_fields.c are, for
# verify-client-session.sh: "<field> <left> <top> <right> <bottom>" for each.
#
# `button` prints the middle of the first button of the notices in the picture's upper half,
# "<x> <y>": the uppermost rows that begin in the accent color. `answer` prints the same of the
# button that a question in the middle of the picture proposes: the tallest such rows there.
#
# Usage: client-picture.sh hub <picture> <file with the program's log>
#        client-picture.sh fields|button|answer <picture>
#   The picture is a BMP or what Android's `screencap` writes without -p.
set -eu

WHAT="${1:?usage: client-picture.sh hub|fields|button|answer <picture> [<log>]}"
PICTURE="${2:?names no picture}"

# The number of $2 bytes at byte $1 of the picture. Both kinds and all runners are little-endian.
number() {
    od -An -v "-tu$2" -j "$1" -N "$2" "${PICTURE}" | tr -d ' '
}

if [ "$(head -c 2 "${PICTURE}" | tr -d '\0')" = BM ]; then
    start="$(number 10 4)" width="$(number 18 4)" height="$(od -An -v -td4 -j 22 -N 4 "${PICTURE}" | tr -d ' ')"
    bytes=$(($(number 28 2) / 8)) red=3 green=2 blue=1
    if [ "$(number 30 4)" = 3 ]; then
        # The place of each color in a pixel is a mask
        byte() { case "$(number "$1" 4)" in 255) echo 1 ;; 65280) echo 2 ;; 16711680) echo 3 ;; *) echo 4 ;; esac; }
        red="$(byte 54)" green="$(byte 58)" blue="$(byte 62)"
    fi
    # Rows end on a multiple of four bytes, and run from the bottom up unless the height is negative
    line=$(((width * bytes + 3) / 4 * 4)) up=1
    [ "${height}" -gt 0 ] || { height=$((-height)); up=0; }
else
    start=16 width="$(number 0 4)" height="$(number 4 4)" bytes=4 red=1 green=2 blue=3 line=$((width * 4)) up=0
fi

# Prints "<y> <x> <red> <green> <blue>" for every fourth pixel of the rows from $1 to $2, each $3
rows() {
    y="$1"
    while [ "${y}" -lt "$2" ]; do
        at="${y}"
        [ "${up}" = 0 ] || at=$((height - 1 - y))
        echo "row ${y}"
        od -An -v -tu1 -j "$((start + at * line))" -N "$((width * bytes))" "${PICTURE}"
        y=$((y + $3))
    done | awk -v bytes="${bytes}" -v red="${red}" -v green="${green}" -v blue="${blue}" '
        $1 == "row" { y = $2; n = 0; next }
        { for (i = 1; i <= NF; i++) {
            c[n % bytes + 1] = $i; n++
            if (n % bytes == 0 && (n / bytes - 1) % 4 == 0) print y, n / bytes - 1, c[red], c[green], c[blue]
        } }'
}

# A row or column belongs to a field where it holds at least half as much of its color as the
# fullest one, so a stray color in the interface is none
if [ "${WHAT}" = fields ]; then
    rows 0 "${height}" 8 | awk '
        function near(r, g, b) { return ($3-r)^2 < 2500 && ($4-g)^2 < 2500 && ($5-b)^2 < 2500 }
        {
            f = near(200, 40, 40) ? "red" : near(40, 160, 60) ? "green" : near(40, 60, 200) ? "blue" : \
                near(220, 200, 40) ? "yellow" : ""
            y = $1
            if (f != "") { down[f, y]++; across[f, $2]++; if ($2 > right) right = $2 }
        }
        function span(count, f, last, step,    i, most) {
            most = 0; first = -1
            for (i = 0; i <= last; i += step) if (count[f, i] > most) most = count[f, i]
            for (i = 0; i <= last; i += step) if (most > 4 && count[f, i] * 2 >= most) { if (first < 0) first = i; end = i }
        }
        END {
            split("red green blue yellow", names, " ")
            for (n = 1; n <= 4; n++) {
                span(across, names[n], right, 4); left = first; far = end
                span(down, names[n], y, 8)
                if (left >= 0 && first >= 0) print names[n], left, first, far + 4, end + 8
            }
        }'
    exit
fi

if [ "${WHAT}" = button ]; then
    # The button runs from the accent's pink to its violet, so its rows have less of the pink than the
    # line along its upper edge, and no line is as high as a button
    rows 0 "$((height / 2))" 8 | awk -v least="$((width / 90))" -v high="$((width / 36))" '
        $3 > 170 && $4 < 100 && $5 > 60 && $5 < 160 { many[$1]++; sum[$1] += $2 }
        { last = $1 }
        END {
            for (y = 0; y <= last + 8; y += 8) {
                if (many[y] > least) { n++; down += y; across += sum[y] / many[y]; continue }
                if (n * 8 >= high) { print int(across / n), int(down / n); exit }
                n = down = across = 0
            }
        }'
    exit
fi

if [ "${WHAT}" = answer ]; then
    # The button runs from the accent's pink to its violet. So does the line along the question's upper
    # edge, which is lower than any button.
    rows "$((height / 4))" "$((height * 3 / 4))" 8 | awk '
        $3 > 125 && $4 > 55 && $4 < 110 && $5 > 110 { many[$1]++; sum[$1] += $2 }
        NR == 1 { from = $1 }
        { last = $1 }
        END {
            for (y = from; y <= last + 8; y += 8) {
                if (many[y] > 12) { n++; down += y; across += sum[y] / many[y]; continue }
                if (n > best) { best = n; x = across / n; at = down / n }
                n = down = across = 0
            }
            if (best > 2) print int(x), int(at)
        }'
    exit
fi

LOG="${3:?names no log}"
insets="$(sed -n 's/.*insets in pixels: \([0-9 ]*[0-9]\).*/\1/p' "${LOG}" | tail -n 1)"
# shellcheck disable=SC2086  # the four numbers, one word each
set -- ${insets:-0 0 0 0}
top="$1" right="$2" bottom="$3" left="$4"
echo "the screen is ${width}x${height}, and the system covers ${top} ${right} ${bottom} ${left} of it"
[ "$((top + right + bottom + left))" -gt 0 ] || { echo "::error::the program knows of no insets on a phone"; exit 1; }

failed=0
# The hub's ground is dark and no black, which is what the screen shows where nothing is drawn. The
# system draws its own bar in the middle of the last rows.
rows "$((height - 1))" "${height}" 1 | awk -v width="${width}" '
    ($2 < width / 8 || $2 > width * 7 / 8) && $3 + $4 + $5 < 12 { black++ } END { exit black > 0 }' ||
    { echo "::error::the program has not drawn the last row of the screen"; failed=1; }
rows 0 "${height}" 8 | awk -v t="${top}" -v r="$((width - right))" -v b="$((height - bottom))" -v l="${left}" '
    $3 > 170 && $4 < 100 && $5 > 60 && $5 < 160 {
        if ($1 < t || $1 >= b || $2 < l || $2 >= r) { out++; where = $2 " " $1 } else kept++
    }
    END {
        if (!kept) { print "::error::the hub is not in the picture"; exit 1 }
        if (out) { print "::error::the hub lies under what the system covers, as at " where; exit 1 }
    }' || failed=1
[ "${failed}" = 0 ] || exit 1
echo "ok: the program draws the whole screen, and the hub lies clear of the system's own"
