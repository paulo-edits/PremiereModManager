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
    rdata_sec = [s for s in secs if s[0] == ".rdata"][0]
    pdata_sec = [s for s in secs if s[0] == ".pdata"][0]

    f.seek(rdata_sec[3])
    rdata = f.read(rdata_sec[4])
    f.seek(pdata_sec[3])
    pdata = f.read(pdata_sec[4])
    n_funcs = len(pdata) // 12

    def find_func(rva):
        lo, hi = 0, n_funcs - 1
        while lo <= hi:
            mid = (lo + hi) // 2
            begin, end, _ = struct.unpack_from("<III", pdata, mid * 12)
            if rva < begin:
                hi = mid - 1
            elif rva >= end:
                lo = mid + 1
            else:
                return (begin, end)
        return None

    targets = [
        b"Draw.Timeline.TimelineView\x00",
        b"Draw.Timeline.TrackContentView\x00",
        b"Draw.Timeline.VideoClipDraw\x00",
        b"Draw.Timeline.AudioClipDraw\x00",
        b"Draw.Timeline.AudioClipDraw.Waveform\x00",
        b"Draw.Timeline.AudioClipDraw.WaveformLabels\x00",
        b"Draw.Timeline.VideoClip.DrawThumbnails\x00",
        b"Update.Timeline.AudioClip.Waveform\x00",
        b"Update.Timeline.VideoClip.UpdateThumbnailRenders\x00",
        b"D2D1CreateFactory\x00",
        b"D2D1CreateDevice\x00",
        b"D2D1CreateDeviceContext\x00",
    ]
    target_rvas = {}
    for t in targets:
        pos = rdata.find(t)
        nm = t[:-1].decode("ascii")
        if pos != -1:
            rva = rdata_sec[1] + pos
            target_rvas[rva] = nm
            print(f"String 0x{rva:08X}: {nm}")
        else:
            print(f"String NOT FOUND: {nm}")

    # Scan HandlerTimeline .text neighborhood (0x22000000..0x22400000) for RIP-relative LEAs
    win_start = 0x22000000
    win_size = 0x00400000
    file_off = text_sec[3] + (win_start - text_sec[1])
    f.seek(file_off)
    code = f.read(win_size)
    print("\n=== Xrefs in 0x22000000..0x22400000 ===")
    for i in range(len(code) - 7):
        if code[i] in (0x48, 0x4C) and code[i + 1] == 0x8D and (code[i + 2] & 0xC7) == 0x05:
            disp = struct.unpack_from("<i", code, i + 3)[0]
            ref = win_start + i + 7 + disp
            if ref in target_rvas:
                loc = win_start + i
                fn = find_func(loc)
                fstr = f"func 0x{fn[0]:08X}..0x{fn[1]:08X} ({fn[1]-fn[0]}B)" if fn else "no .pdata"
                print(f"  0x{loc:08X} ({fstr}) -> {target_rvas[ref]}")
