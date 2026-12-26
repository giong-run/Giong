"""A network of its own for the process that calls `enter()`, and for what it starts (Linux).

Tests that run at the same time share the machine's ports: a port that one of them found
free, or let go of for a moment, can be another one's when it is bound. In a network of
its own a program has every port to itself.

It is a machine without neighbours: 127.0.0.0/8 and ::1, one address that is not a loopback
one (ADDRESS), and a default route on which nobody answers. What programs there send to any
other address is lost without an answer.

Standard library only.
"""
import ctypes
import fcntl
import os
import socket
import struct
from pathlib import Path

ADDRESS = "10.213.0.1"

CLONE_NEWUSER, CLONE_NEWNET = 0x10000000, 0x40000000
SIOCADDRT, SIOCSIFFLAGS, SIOCSIFADDR, SIOCSIFNETMASK = 0x890B, 0x8914, 0x8916, 0x891C
IFF_UP, IFF_RUNNING, RTF_UP = 0x1, 0x40, 0x1


def enter():
    """Moves this process into a network of its own. Raises OSError where that is not
    allowed (Ubuntu needs kernel.apparmor_restrict_unprivileged_userns=0)."""
    uid, gid = os.getuid(), os.getgid()
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.unshare(CLONE_NEWNET if uid == 0 else CLONE_NEWUSER | CLONE_NEWNET):
        raise OSError(ctypes.get_errno(), "unshare")
    if uid:
        # The same user inside: PostgreSQL refuses to run as root.
        Path("/proc/self/setgroups").write_text("deny")
        Path("/proc/self/uid_map").write_text(f"{uid} {uid} 1")
        Path("/proc/self/gid_map").write_text(f"{gid} {gid} 1")

    def address(ip):
        return struct.pack("H2x4s8x", socket.AF_INET, socket.inet_aton(ip))

    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        # The loopback interface starts down.
        fcntl.ioctl(s, SIOCSIFFLAGS, struct.pack("16sH22x", b"lo", IFF_UP | IFF_RUNNING))
        fcntl.ioctl(s, SIOCSIFADDR, struct.pack("16s16s8x", b"lo:1", address(ADDRESS)))
        fcntl.ioctl(s, SIOCSIFNETMASK, struct.pack("16s16s8x", b"lo:1", address("255.255.255.255")))
        # struct rtentry: the default route, on the loopback interface. The kernel drops
        # what comes back in on it for an address that is not this machine's.
        device = ctypes.create_string_buffer(b"lo")
        anywhere = address("0.0.0.0")
        fcntl.ioctl(s, SIOCADDRT, struct.pack(
            "@L16s16s16sHhLPhPLLH", 0, anywhere, anywhere, anywhere, RTF_UP, 0, 0, 0, 0,
            ctypes.addressof(device), 0, 0, 0))
