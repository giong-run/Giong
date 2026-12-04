#!/usr/bin/env bash
# Prints trace details the runner's messages leave out. For each rebind and
# migration run under a runner log directory, the datagrams around every
# change of the client's address: the runner's rebind check wants the
# server's first one on a new path to carry a PATH_CHALLENGE, and its
# message says only that it did not. For keyupdate runs, the first 1-RTT
# packets whose key phase could not be read.
#
#   giong-quic/interop/paths.sh <out dir of run.sh>
set -uo pipefail

find "$1" -path '*/rebind-*/sim/trace_node_right.pcap' -o \
    -path '*/connectionmigration/sim/trace_node_right.pcap' | sort |
while read -r pcap; do
    run=$(dirname "$(dirname "$pcap")")
    keys=$run/client/keys.log
    [ -s "$keys" ] || keys=$run/server/keys.log
    echo "== ${run#"$1"/}"
    # One line per datagram, the next six after each change of the
    # client's address as the server sees it: time, direction, the frame
    # types of its packets, the destination connection ID.
    tshark -r "$pcap" -o "tls.keylog_file:$keys" -Y quic \
        -T fields -E separator='|' -e frame.time_relative -e ip.src -e ipv6.src \
        -e udp.srcport -e ip.dst -e ipv6.dst -e udp.dstport -e quic.frame_type \
        -e quic.dcid 2>/dev/null |
    awk -F'|' '{
        if ($4 == 443) { client = $5 $6 ":" $7; dir = "S>C" } else { client = $2 $3 ":" $4; dir = "C>S" }
        if (client != last) { left = 6; print "-- client at " client; last = client }
        if (left > 0) { print "  " $1 " " dir " frames " $8 " dcid " $9; left-- }
    }' | head -n 80
done

# keyupdate: the runner fails a run as soon as one 1-RTT packet has no key
# phase bit to read ("Failed to read key phase bits"). The first of those,
# in each trace.
find "$1" -path '*/keyupdate/sim/trace_node_*.pcap' | sort |
while read -r pcap; do
    run=$(dirname "$(dirname "$pcap")")
    keys=$run/client/keys.log
    [ -s "$keys" ] || keys=$run/server/keys.log
    echo "== ${run#"$1"/} $(basename "$pcap")"
    tshark -r "$pcap" -o "tls.keylog_file:$keys" -Y 'quic.header_form == 0 && !quic.key_phase' \
        -T fields -E separator='|' -e frame.number -e frame.time_relative -e udp.srcport \
        -e udp.dstport -e udp.length -e quic.dcid -e _ws.expert.message 2>/dev/null | head -n 5
done
