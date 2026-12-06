#!/usr/bin/env bash
# Prints trace details the runner's messages leave out. For each rebind and
# migration run under a runner log directory, the datagrams around every
# change of the client's address: the runner's rebind check wants the
# server's first one on a new path to carry a PATH_CHALLENGE, and its
# message says only that it did not. For keyupdate runs, the first 1-RTT
# packets whose key phase could not be read. For both, the connection IDs
# each side announced, and the first bytes of each packet the trace could
# not read.
#
#   giong-quic/interop/paths.sh <out dir of run.sh>
#
# PATHS_LINES (default 6): datagrams printed after each change of address.
set -uo pipefail
lines=${PATHS_LINES:-6}
tshark --version 2>/dev/null | head -n 1

# Wireshark 4.6 prints frame types as 0x and sixteen digits: three are
# enough (0x01e for HANDSHAKE_DONE).
short_types() {
    sed -E 's/0x0{13}([0-9a-f]{3})/0x\1/g'
}

# The connection IDs each side announced: the source IDs of its long
# packets and those of its NEW_CONNECTION_ID frames, with when it retired
# one. A 1-RTT packet to an ID missing here is one the trace cannot read
# ("Unknown QUIC connection").
cids() {
    tshark -r "$1" -o "tls.keylog_file:$2" \
        -Y 'quic.long.packet_type || quic.nci.connection_id || quic.rci.sequence' \
        -T fields -E separator='|' -e frame.time_relative -e udp.srcport -e quic.scid \
        -e quic.nci.sequence -e quic.nci.connection_id -e quic.rci.sequence \
        2>/dev/null |
    awk -F'|' '{
        dir = ($2 == 443) ? "S" : "C"
        line = dir " scid " $3 " new " $4 ":" $5 " retired " $6
        if (!(line in seen)) { seen[line] = 1; print "  ids " $1 " " line }
    }' | head -n 30
}

# Why the trace could not read a packet: the TLS handshake as the trace saw
# it (handshake types, cipher suite, key share groups, versions), the labels
# of the key log, and Wireshark's own message for the first 1-RTT packets
# it could not read.
unread() {
    tshark -r "$1" -o "tls.keylog_file:$2" -Y 'tls.handshake.type' \
        -T fields -E separator='|' -e frame.time_relative -e udp.srcport \
        -e tls.handshake.type -e tls.handshake.ciphersuite \
        -e tls.handshake.extensions_key_share_group \
        -e tls.handshake.extensions.supported_version 2>/dev/null |
        awk -F'|' '{ print "  tls " $1 " " (($2 == 443) ? "S" : "C") " types " $3 " suites " substr($4, 1, 60) " groups " $5 " versions " $6 }' |
        head -n 8
    printf '  key log:'
    awk '{ print $1 }' "$2" | sort | uniq -c | awk '{ printf " %s x%s", $2, $1 }'
    echo
    tshark -r "$1" -o "tls.keylog_file:$2" -Y 'quic.header_form == 0 && !quic.frame_type' \
        -T fields -E separator='|' -e frame.time_relative -e udp.srcport \
        -e quic.dcid -e _ws.expert.message 2>/dev/null |
        awk -F'|' '{ print "  unread " $1 " " (($2 == 443) ? "S" : "C") " dcid " $3 " " $4 }' |
        head -n 3
    # The server's first datagrams, packet by packet: header form, long
    # type, version, packet number and length as read, and the first bytes.
    tshark -r "$1" -o "tls.keylog_file:$2" -Y 'udp.srcport == 443' -c 400 \
        -T fields -E separator='|' -e frame.time_relative -e udp.length \
        -e quic.header_form -e quic.long.packet_type -e quic.version \
        -e quic.packet_number -e quic.packet_length -e quic.key_phase \
        -e quic.frame_type -e udp.payload 2>/dev/null |
        awk -F'|' 'NR <= 8 { print "  server " $1 " len " $2 " form " $3 " type " $4 " version " $5 " pn " $6 " plen " $7 " kp " $8 " frames " $9 " head " substr($10, 1, 24) }'
}

find "$1" -path '*/rebind-*/sim/trace_node_right.pcap' -o \
    -path '*/connectionmigration/sim/trace_node_right.pcap' | sort |
while read -r pcap; do
    run=$(dirname "$(dirname "$pcap")")
    # Gióng's own key log first: the other side's may not be readable.
    case $run in
    */logs-giong-server/*) keys=$run/server/keys.log ;;
    *) keys=$run/client/keys.log ;;
    esac
    [ -s "$keys" ] || keys=$run/client/keys.log
    [ -s "$keys" ] || keys=$run/server/keys.log
    echo "== ${run#"$1"/}"
    # One line per datagram, the next PATHS_LINES after each change of the
    # client's address as the server sees it: time, direction, the frame
    # types of its packets, the destination connection ID, the path data.
    # Then every datagram with path data, the datagrams each way in each
    # second (a stall shows), and the last ten datagrams.
    tshark -r "$pcap" -o "tls.keylog_file:$keys" -Y quic \
        -T fields -E separator='|' -e frame.time_relative -e ip.src -e ipv6.src \
        -e udp.srcport -e ip.dst -e ipv6.dst -e udp.dstport -e quic.frame_type \
        -e quic.dcid -e udp.payload -e quic.path_challenge.data \
        -e quic.path_response.data 2>/dev/null | short_types |
    awk -F'|' -v lines="$lines" '{
        if ($4 == 443) { client = $5 $6 ":" $7; dir = "S>C" } else { client = $2 $3 ":" $4; dir = "C>S" }
        if (client != last) { left = lines; print "-- client at " client; last = client }
        # Not read: the first bytes, header and destination ID.
        raw = ($9 == "") ? " head " substr($10, 1, 42) : ""
        path = ($11 != "" ? " challenge " $11 : "") ($12 != "" ? " response " $12 : "")
        line = "  " $1 " " dir " frames " $8 " dcid " $9 raw path
        if (left > 0) { print line; left-- } else if (path != "") { print line }
        sec = int($1); count[sec, dir]++; if (sec > end) end = sec
        tail[NR % 10] = line; n = NR
    }
    END {
        printf "  per second, S>C/C>S:"
        for (s = 0; s <= end; s++) printf " %d:%d/%d", s, count[s, "S>C"], count[s, "C>S"]
        print ""
        print "  last datagrams:"
        for (i = n - 9; i <= n; i++) if (i > 0) print tail[i % 10]
    }'
    cids "$pcap" "$keys"
    unread "$pcap" "$keys"
done

# keyupdate: the runner fails a run as soon as one 1-RTT packet has no key
# phase bit to read ("Failed to read key phase bits"). The first of those,
# in each trace.
find "$1" -path '*/keyupdate/sim/trace_node_*.pcap' | sort |
while read -r pcap; do
    run=$(dirname "$(dirname "$pcap")")
    # Gióng's own key log first: the other side's may not be readable.
    case $run in
    */logs-giong-server/*) keys=$run/server/keys.log ;;
    *) keys=$run/client/keys.log ;;
    esac
    [ -s "$keys" ] || keys=$run/client/keys.log
    [ -s "$keys" ] || keys=$run/server/keys.log
    echo "== ${run#"$1"/} $(basename "$pcap")"
    tshark -r "$pcap" -o "tls.keylog_file:$keys" -Y 'quic.header_form == 0 && !quic.key_phase' \
        -T fields -E separator='|' -e frame.number -e frame.time_relative -e udp.srcport \
        -e udp.dstport -e udp.length -e quic.dcid -e _ws.expert.message -e udp.payload \
        2>/dev/null | awk -F'|' '{ $8 = substr($8, 1, 42); print }' OFS='|' | head -n 5
    cids "$pcap" "$keys"
done

# handshakeloss and handshakecorruption: one connection after another. A
# connection is known by the client's Source Connection ID in its long
# packets (the server's are sent to it); short packets go with the last one
# seen. For each one the server never sent HANDSHAKE_DONE on, its datagrams:
# time, direction, length, packet types, IDs, packet numbers and frame types
# (up to 40 lines, the first three such connections).
find "$1" -path '*/handshake*/sim/trace_node_left.pcap' | sort |
while read -r pcap; do
    run=$(dirname "$(dirname "$pcap")")
    # Gióng's own key log first: the other side's may not be readable.
    case $run in
    */logs-giong-server/*) keys=$run/server/keys.log ;;
    *) keys=$run/client/keys.log ;;
    esac
    [ -s "$keys" ] || keys=$run/client/keys.log
    [ -s "$keys" ] || keys=$run/server/keys.log
    echo "== ${run#"$1"/}"
    tshark -r "$pcap" -o "tls.keylog_file:$keys" -Y quic \
        -T fields -E separator='|' -e frame.time_relative -e udp.srcport \
        -e udp.dstport -e udp.length -e quic.long.packet_type -e quic.dcid \
        -e quic.scid -e quic.packet_number -e quic.frame_type 2>/dev/null |
        short_types |
        awk -F'|' '{
            dir = ($2 == 443) ? "S>C" : "C>S"
            if ($5 != "") {
                split((dir == "C>S") ? $7 : $6, ids, ",")
                if (ids[1] != "") conn = ids[1]
            }
            if (conn == "") next
            if (!(conn in seen)) { seen[conn] = 1; order[++n] = conn }
            if (dir == "S>C" && $9 ~ /(^|,)(30|0x01e)(,|$)/) done[conn] = 1
            if (count[conn] < 40) {
                lines[conn, ++count[conn]] = "  " $1 " " dir " len " $4 " types " $5 " dcid " $6 " scid " $7 " pn " $8 " frames " $9
            }
        }
        END {
            shown = 0
            for (i = 1; i <= n && shown < 3; i++) {
                c = order[i]
                if (c in done) continue
                shown++
                print "  -- connection " c " (" i " of " n "), no HANDSHAKE_DONE"
                for (j = 1; j <= count[c]; j++) print lines[c, j]
            }
            undone = 0
            for (i = 1; i <= n; i++) if (!(order[i] in done)) undone++
            print "  connections: " n ", without HANDSHAKE_DONE: " undone
        }'
done
