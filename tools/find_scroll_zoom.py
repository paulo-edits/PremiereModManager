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
        b"dvaui::UI_ScrollView::SmoothScrollScale\x00",
        b"FE.Prefs.Timeline.MouseScroll.Vertically\x00",
        b"MouseWheelDelta\x00",
        b"dvaui.controls.UI_ScrollView\x00",
        b"Timeline.TimelineView\x00",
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
            print(f"NOT FOUND: {nm}")

    # Scan full .text in 32MB chunks for RIP-relative LEA (48/4C 8D modrm disp32) pointing to any target_rva!
    chunk_sz = 32 * 1024 * 1024
    text_va, text_ra, text_rs = text_sec[1], text_sec[3], text_sec[4]
    print("\n=== Scanning .text for xrefs ===")
    off = 0
    while off < text_rs:
        f.seek(text_ra + off)
        buf = f.read(min(chunk_sz + 8, text_rs - off))
        base_va = text_va + off
        # Fast scan using 0x8D byte index
        i = 1
        n = len(buf) - 6
        while True:
            i = buf.find(b"\x8d", i, n)
            if i == -1:
                break
            b0 = buf[i - 1]
            if b0 in (0x48, 0x4C) and (buf[i + 1] & 0xC7) == 0x05:
                disp = struct.unpack_from("<i", buf, i + 2)[0]
                ref = base_va + (i - 1) + 7 + disp
                if ref in target_rvas:
                    loc = base_va + (i - 1)
                    fn = find_func(loc)
                    fstr = f"0x{fn[0]:08X}..0x{fn[1]:08X} ({fn[1]-fn[0]}B)" if fn else "no .pdata"
                    print(f"  0x{loc:08X} ({fstr}) -> {target_rvas[ref]}")
            i += 1
        off += chunk_sz
