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

    def r2o(rva):
        return text_sec[3] + (rva - text_sec[1])

    funcs = [
        ("Draw.AudioClip.Waveform", 0x22235860, 0x222360F1),
        ("Draw.AudioClip.WaveformLabels", 0x22235650, 0x22235857),
        ("Draw.VideoClip.DrawThumbnails", 0x2220AEA0, 0x2220B6B6),
        ("Update.AudioClip.Waveform", 0x221FC950, 0x221FD196),
        ("Update.VideoClip.ThumbRenders", 0x2220FF30, 0x222110D4),
        ("Draw.TrackContentView", 0x22078000, 0x22078406),
    ]
    for name, start, end in funcs:
        f.seek(r2o(start))
        pro = f.read(24)
        f.seek(r2o(end) - 24)
        epi = f.read(24)
        print(f"=== {name} (0x{start:08X}..0x{end:08X}) ===")
        print("  PROLOGUE:", pro.hex(" "))
        print("  EPILOGUE:", epi.hex(" "))
