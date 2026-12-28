#!/usr/bin/env python3
"""Has Windows take the DLLs a released floe.exe is linked with from System32
alone (app/src/system32.rs): names the load configuration in the program's
header where the linker did not (GNU ld), and checks that it is there.

    system32.py floe.exe...

To be run before the program is signed, as it changes the program.
"""
import struct
import sys

SIZE = 320
FLAGS_AT = 78
SEARCH_SYSTEM32 = 0x800
LOAD_CONFIG = 10  # its entry among the data directories
CONFIG = (struct.pack("<I", SIZE) + bytes(FLAGS_AT - 4)
          + struct.pack("<H", SEARCH_SYSTEM32) + bytes(SIZE - FLAGS_AT - 2))


def put(path):
    with open(path, "rb") as f:
        exe = bytearray(f.read())
    pe = struct.unpack_from("<I", exe, 0x3C)[0]
    if exe[:2] != b"MZ" or exe[pe:pe + 4] != b"PE\0\0":
        raise ValueError("not a Windows program")
    sections, = struct.unpack_from("<H", exe, pe + 6)
    optional_size, = struct.unpack_from("<H", exe, pe + 20)
    optional = pe + 24
    if struct.unpack_from("<H", exe, optional)[0] != 0x20B:
        raise ValueError("not a 64-bit program")
    entry = optional + 112 + 8 * LOAD_CONFIG
    ranges = []
    for i in range(sections):
        _, rva, raw_size, raw = struct.unpack_from("<4I", exe, optional + optional_size + 40 * i + 8)
        ranges.append((rva, raw, raw_size))
    at = exe.find(CONFIG)
    if at < 0 or exe.find(CONFIG, at + 1) >= 0:
        raise ValueError("no load configuration of Floe's in it, or more than one")
    rva = next((rva + at - raw for rva, raw, size in ranges if raw <= at and at + SIZE <= raw + size), None)
    if rva is None:
        raise ValueError("its load configuration is in no section")
    named = struct.unpack_from("<2I", exe, entry)
    if named == (rva, SIZE):
        return "named by the linker"
    if named != (0, 0):
        raise ValueError("it has another load configuration")
    struct.pack_into("<2I", exe, entry, rva, SIZE)
    with open(path, "wb") as f:
        f.write(exe)
    return "named now"


for program in sys.argv[1:]:
    try:
        print(f"{program}: load configuration {put(program)}")
    except (OSError, ValueError, struct.error) as e:
        sys.exit(f"{program}: {e}")
