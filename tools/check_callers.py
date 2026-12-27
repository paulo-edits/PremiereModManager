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
    win_start = 0x22000000
    win_size = 0x00400000
    f.seek(text_sec[3] + (win_start - text_sec[1]))
    code = f.read(win_size)
    targets = {
        0x22235860: "Draw.AudioClip.Waveform",
        0x22235650: "Draw.AudioClip.WaveformLabels",
        0x2220AEA0: "Draw.VideoClip.DrawThumbnails",
        0x221FC950: "Update.AudioClip.Waveform",
        0x2220FF30: "Update.VideoClip.ThumbRenders",
    }
    for i in range(len(code) - 5):
        if code[i] == 0xE8:
            rel = struct.unpack_from("<i", code, i + 1)[0]
            t = win_start + i + 5 + rel
            if t in targets:
                after = code[i + 5 : i + 21]
                print(f"CALL {targets[t]:30s} at 0x{win_start+i:08X} | next 16B: {after.hex(' ')}")
