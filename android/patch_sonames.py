#!/usr/bin/env python3
"""Rewrite versioned shared-library names so Android will extract them.

The Android package manager only extracts native libraries named ``lib*.so``
from an APK. A Termux FFmpeg tree ships many libraries with versioned names
(``libavcodec.so.63``); this copies the tree and renames them to
``libavcodec_63.so``, patching DT_NEEDED and DT_SONAME entries in every ELF
so the loader still resolves the dependency graph.

usage: patch_sonames.py SRC_ROOT DEST_ROOT
"""

import os
import shutil
import struct
import sys


def load_segments(data):
    e_phoff = struct.unpack_from("<Q", data, 0x20)[0]
    e_phentsize = struct.unpack_from("<H", data, 0x36)[0]
    e_phnum = struct.unpack_from("<H", data, 0x38)[0]
    loads, dynamic = [], None
    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        p_type = struct.unpack_from("<I", data, off)[0]
        p_offset = struct.unpack_from("<Q", data, off + 8)[0]
        p_vaddr = struct.unpack_from("<Q", data, off + 16)[0]
        p_filesz = struct.unpack_from("<Q", data, off + 32)[0]
        if p_type == 1:
            loads.append((p_vaddr, p_offset, p_filesz))
        elif p_type == 2:
            dynamic = (p_offset, p_filesz)
    return loads, dynamic


def vaddr_to_offset(loads, vaddr):
    for p_vaddr, p_offset, p_filesz in loads:
        if p_vaddr <= vaddr < p_vaddr + p_filesz:
            return p_offset + (vaddr - p_vaddr)
    raise ValueError(f"vaddr {vaddr:#x} is not in a load segment")


def patch(path, renames):
    data = bytearray(open(path, "rb").read())
    if data[:4] != b"\x7fELF" or data[4] != 2:
        return 0
    loads, dynamic = load_segments(data)
    if dynamic is None:
        return 0
    dyn_off, dyn_size = dynamic
    entries = [
        struct.unpack_from("<qQ", data, dyn_off + i * 16) for i in range(dyn_size // 16)
    ]
    strtab = next((val for tag, val in entries if tag == 5), None)
    if strtab is None:
        return 0
    str_off = vaddr_to_offset(loads, strtab)
    changed = 0
    for tag, val in entries:
        if tag not in (1, 14):  # DT_NEEDED, DT_SONAME
            continue
        start = str_off + val
        end = data.index(b"\0", start)
        old = bytes(data[start:end]).decode()
        if old in renames:
            new = renames[old]
            if len(new) > len(old):
                raise ValueError(f"{old} -> {new}: name grew")
            data[start:end] = new.encode() + b"\0" * (len(old) - len(new))
            changed += 1
    open(path, "wb").write(data)
    return changed


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    src, dst = sys.argv[1], sys.argv[2]
    libdir = os.path.join(src, "lib")
    names = sorted(os.listdir(libdir))
    renames = {}
    for name in names:
        if not (name.startswith("lib") and name.endswith(".so")):
            base, rest = name.split(".so", 1)
            renames[name] = base + rest.replace(".", "_") + ".so"
    all_names = set(renames.values()) | {n for n in names if n not in renames}
    if len(all_names) != len(names):
        sys.exit("error: renamed libraries collide")

    if os.path.exists(dst):
        shutil.rmtree(dst)
    os.makedirs(os.path.join(dst, "lib"))
    os.makedirs(os.path.join(dst, "bin"))
    for name in names:
        shutil.copy2(
            os.path.join(libdir, name), os.path.join(dst, "lib", renames.get(name, name))
        )
    for name in ("ffmpeg", "ffprobe"):
        shutil.copy2(os.path.join(src, "bin", name), os.path.join(dst, "bin", name))

    targets = [os.path.join(dst, "bin", n) for n in ("ffmpeg", "ffprobe")] + [
        os.path.join(dst, "lib", n) for n in os.listdir(os.path.join(dst, "lib"))
    ]
    total = sum(patch(path, renames) for path in targets)
    print(f"renamed {len(renames)} libraries, rewrote {total} dynamic strings")


if __name__ == "__main__":
    main()
