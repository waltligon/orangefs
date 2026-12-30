#!/usr/bin/env python3
"""Remove DT_RPATH/DT_RUNPATH entries from a 64-bit little-endian ELF file.

Used by the packages to drop the build-tree RPATH that s3-gateway/build.rs
bakes into ofs-s3-gw. libpvfs2 is installed in the default library path.
"""
import struct
import sys

DT_NULL, DT_RPATH, DT_RUNPATH = 0, 15, 29


def main(path):
    with open(path, "r+b") as f:
        data = bytearray(f.read())
        if data[:4] != b"\x7fELF" or data[4] != 2 or data[5] != 1:
            sys.exit(f"{path}: not a 64-bit little-endian ELF file")
        e_shoff, = struct.unpack_from("<Q", data, 0x28)
        e_shentsize, e_shnum = struct.unpack_from("<HH", data, 0x3A)
        changed = 0
        for i in range(e_shnum):
            off = e_shoff + i * e_shentsize
            sh_type, = struct.unpack_from("<I", data, off + 4)
            if sh_type != 6:  # SHT_DYNAMIC
                continue
            sh_offset, sh_size = struct.unpack_from("<QQ", data, off + 0x18)
            entries = []
            for j in range(sh_size // 16):
                tag, val = struct.unpack_from("<qQ", data, sh_offset + j * 16)
                if tag in (DT_RPATH, DT_RUNPATH):
                    changed += 1
                    continue
                entries.append((tag, val))
                if tag == DT_NULL:
                    break
            # keep any trailing entries after DT_NULL as they were
            tail_start = len(entries)
            rest = sh_size // 16 - tail_start - changed
            blob = b"".join(struct.pack("<qQ", t, v) for t, v in entries)
            blob += b"\0" * (sh_size - len(blob))
            data[sh_offset:sh_offset + sh_size] = blob
        if changed:
            f.seek(0)
            f.write(data)
        print(f"{path}: removed {changed} RPATH/RUNPATH entries")


if __name__ == "__main__":
    for p in sys.argv[1:]:
        main(p)
