#!/usr/bin/env python3
"""How much RFC 8879 certificate compression saves on the chains of
bench/mldsa/certs: the TLS 1.3 Certificate message a server sends (leaf and
intermediate), raw and compressed with zlib (always), brotli and zstd (when
their Python modules are installed), at their highest levels.

    python3 bench/cert-compression.py > bench/results/mldsa/compression.tsv

ML-DSA keys and signatures are random-looking bytes, so compression has
only the names and extensions around them to work on.
"""
import base64
import os
import re
import sys
import zlib

CERTS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "mldsa", "certs")


def der(name):
    text = open(os.path.join(CERTS, name)).read()
    body = re.search(r"-----BEGIN CERTIFICATE-----(.*?)-----END", text, re.S).group(1)
    return base64.b64decode("".join(body.split()))


def certificate_message(certs):
    # certificate_request_context, then the list: each entry a 3-byte
    # length, the certificate and empty extensions.
    entries = b"".join(len(c).to_bytes(3, "big") + c + b"\x00\x00" for c in certs)
    return b"\x00" + len(entries).to_bytes(3, "big") + entries


compressors = {"zlib": lambda b: zlib.compress(b, 9)}
try:
    import brotli

    compressors["brotli"] = lambda b: brotli.compress(b, quality=11)
except ImportError:
    print("brotli not installed: no brotli column", file=sys.stderr)
try:
    import zstandard

    compressors["zstd"] = lambda b: zstandard.ZstdCompressor(level=19).compress(b)
except ImportError:
    print("zstandard not installed: no zstd column", file=sys.stderr)

print("\t".join(["chain", "leaf", "intermediate", "certificate message"] + list(compressors)))
for chain in ["p256", "mldsa65"]:
    leaf, inter = der(f"{chain}-leaf.pem"), der(f"{chain}-intermediate.pem")
    message = certificate_message([leaf, inter])
    sizes = [str(len(f(message))) for f in compressors.values()]
    print("\t".join([chain, str(len(leaf)), str(len(inter)), str(len(message))] + sizes))
