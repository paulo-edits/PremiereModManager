import struct

p = r"C:\Program Files\Adobe\Adobe Premiere Pro 2027\Adobe Premiere Pro.exe"
with open(p, "rb") as f:
    mz = f.read(64)
    pe_off = struct.unpack_from("<I", mz, 0x3C)[0]
    f.seek(pe_off)
    f.read(4)
    coff = f.read(20)
    num_sec, _, _, _, opt_sz, _ = struct.unpack_from("<HIIIHH", coff, 2)
    f.read(opt_sz)
    secs = []
    for _ in range(num_sec):
        s = f.read(40)
        name = s[:8].rstrip(b"\x00").decode("ascii", "ignore")
        vsize, vaddr, rsize, raddr = struct.unpack_from("<IIII", s, 8)
        secs.append((name, vaddr, vsize, raddr, rsize))
    text_sec = [s for s in secs if s[0] == ".text"][0]

    for label, rva in [("SetZoomAroundPoint", 0x21F6F570), ("SetViewRange", 0x21F81100)]:
        f.seek(text_sec[3] + (rva - text_sec[1]))
        b = f.read(36)
        print(f"{label} @ 0x{rva:08X}:", b.hex(" "))
        needle = b[:32]
        hits = []
        off = 0
        chunk = 32 * 1024 * 1024
        while off < text_sec[4]:
            f.seek(text_sec[3] + off)
            buf = f.read(min(chunk + 32, text_sec[4] - off))
            idx = 0
            while True:
                pos = buf.find(needle, idx)
                if pos == -1:
                    break
                hits.append(text_sec[1] + off + pos)
                idx = pos + 1
            off += chunk
        print("  Exact 32B uniqueness hits:", [hex(h) for h in hits])
