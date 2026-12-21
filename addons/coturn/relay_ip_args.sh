#!/bin/sh

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Prints the coTURN --relay-ip options for the external IP in $1, or nothing.
#
# Relaying from the wildcard addresses, coTURN maps a peer that names its
# external IP onto the wildcard relay address and refuses it as a zero address.
# Where the external IP is an address of this host's own (host networking on a
# public interface, or a container whose public address could not be resolved),
# that peer is the Selkies server's own host candidate, so a client allowed only
# relay candidates never connects. Relaying from that address makes the mapping
# the identity; the other family keeps its wildcard relay. Any other external IP
# (one a NAT forwards, or loopback) is left to the wildcard relays.
awk -v a="$1" '
function pad(g) { return substr("0000" g, length(g) + 1) }
# The 32 hex digits /proc/net/if_inet6 lists an IPv6 address as.
function hex6(s,    halves, l, r, nl, nr, i, out) {
    nl = split(s, halves, "::")
    if (nl > 1) { nl = split(halves[1], l, ":"); nr = split(halves[2], r, ":") }
    else { nl = split(s, l, ":"); nr = 0 }
    out = ""
    for (i = 1; i <= nl; i++) out = out pad(l[i])
    for (i = nl + nr; i < 8; i++) out = out "0000"
    for (i = 1; i <= nr; i++) out = out pad(r[i])
    return tolower(out)
}
BEGIN {
    gsub(/[][]/, "", a)
    if (a == "" || a ~ /^127\./ || a == "::1") exit
    if (index(a, ":")) {
        want = hex6(a)
        while ((getline line < "/proc/net/if_inet6") > 0) {
            split(line, f, " ")
            if (f[1] == want) { print "--relay-ip=" a " --relay-ip=0.0.0.0"; exit }
        }
        exit
    }
    # fib_trie names each local IPv4 address on a "|-- addr" line followed by "/32 host LOCAL".
    while ((getline line < "/proc/net/fib_trie") > 0) {
        if (line ~ /\|-- /) { split(line, f, " "); last = f[2] }
        else if (line ~ /\/32 host LOCAL/ && last == a) { print "--relay-ip=" a " --relay-ip=::"; exit }
    }
}'
