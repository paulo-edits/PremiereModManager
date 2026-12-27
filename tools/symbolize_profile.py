import os
import re
import struct
import sys

PPRO_EXE = r"C:\Program Files\Adobe\Adobe Premiere Pro 2027\Adobe Premiere Pro.exe"
SYS32 = r"C:\Windows\System32"
PROFILE_PATH = os.path.join("target", "release", "pmm_profile.txt")


def parse_pe_sections(f):
    f.seek(0)
    mz = f.read(64)
    if mz[:2] != b"MZ":
        return None
    pe_off = struct.unpack_from("<I", mz, 0x3C)[0]
    f.seek(pe_off)
    if f.read(4) != b"PE\x00\x00":
        return None
    coff = f.read(20)
    num_sec, _, _, _, opt_sz, _ = struct.unpack_from("<HIIIHH", coff, 2)
    opt = f.read(opt_sz)
    magic = struct.unpack_from("<H", opt, 0)[0]
    # PE32+ (0x20b): DataDirectory starts at offset 112 (0x70)
    dd_off = 112 if magic == 0x20B else 96
    export_rva, export_sz = struct.unpack_from("<II", opt, dd_off)
    secs = []
    for _ in range(num_sec):
        s = f.read(40)
        name = s[:8].rstrip(b"\x00").decode("ascii", "ignore")
        vsize, vaddr, rsize, raddr = struct.unpack_from("<IIII", s, 8)
        secs.append((name, vaddr, vsize, raddr, rsize))
    return secs, export_rva, export_sz


def rva_to_off(secs, rva):
    for _, vaddr, vsize, raddr, rsize in secs:
        span = max(vsize, rsize)
        if vaddr <= rva < vaddr + span:
            return raddr + (rva - vaddr)
    return None


def load_dll_exports(dll_name):
    path = os.path.join(SYS32, dll_name)
    if not os.path.exists(path):
        return []
    try:
        with open(path, "rb") as f:
            parsed = parse_pe_sections(f)
            if not parsed:
                return []
            secs, exp_rva, exp_sz = parsed
            if exp_rva == 0 or exp_sz == 0:
                return []
            off = rva_to_off(secs, exp_rva)
            if off is None:
                return []
            f.seek(off)
            exp = f.read(40)
            num_funcs, num_names, addr_funcs, addr_names, addr_ords = struct.unpack_from(
                "<IIIII", exp, 20
            )
            f_off = rva_to_off(secs, addr_funcs)
            n_off = rva_to_off(secs, addr_names)
            o_off = rva_to_off(secs, addr_ords)
            if None in (f_off, n_off, o_off):
                return []
            f.seek(f_off)
            funcs = struct.unpack(f"<{num_funcs}I", f.read(num_funcs * 4))
            f.seek(n_off)
            names = struct.unpack(f"<{num_names}I", f.read(num_names * 4))
            f.seek(o_off)
            ords = struct.unpack(f"<{num_names}H", f.read(num_names * 2))

            syms = []
            for i in range(num_names):
                ord_idx = ords[i]
                if ord_idx >= num_funcs:
                    continue
                fn_rva = funcs[ord_idx]
                if exp_rva <= fn_rva < exp_rva + exp_sz:
                    continue  # forwarded export
                noff = rva_to_off(secs, names[i])
                if noff is None:
                    continue
                f.seek(noff)
                raw = f.read(128).split(b"\x00", 1)[0]
                syms.append((fn_rva, raw.decode("ascii", "ignore")))
            syms.sort(key=lambda x: x[0])
            return syms
    except Exception:
        return []


def resolve_export(syms, rva):
    if not syms:
        return None
    lo, hi = 0, len(syms) - 1
    best = None
    while lo <= hi:
        mid = (lo + hi) // 2
        if syms[mid][0] <= rva:
            best = syms[mid]
            lo = mid + 1
        else:
            hi = mid - 1
    if best and rva - best[0] < 0x10000:
        diff = rva - best[0]
        return f"{best[1]}+0x{diff:X}" if diff else best[1]
    return None


class PProInspector:
    def __init__(self, path):
        self.f = open(path, "rb")
        self.secs, _, _ = parse_pe_sections(self.f)
        self.text = [s for s in self.secs if s[0] == ".text"][0]
        self.rdata = [s for s in self.secs if s[0] == ".rdata"][0]
        self.pdata = [s for s in self.secs if s[0] == ".pdata"][0]
        self.f.seek(self.pdata[3])
        self.pdata_bytes = self.f.read(self.pdata[4])
        self.n_funcs = len(self.pdata_bytes) // 12
        self.cache = {}

    def find_func(self, rva):
        lo, hi = 0, self.n_funcs - 1
        while lo <= hi:
            mid = (lo + hi) // 2
            begin, end, _ = struct.unpack_from("<III", self.pdata_bytes, mid * 12)
            if rva < begin:
                hi = mid - 1
            elif rva >= end:
                lo = mid + 1
            else:
                return (begin, end)
        return None

    def read_string_at_rva(self, rva):
        rv_start, rv_size, rr_off, rr_size = self.rdata[1], self.rdata[2], self.rdata[3], self.rdata[4]
        if not (rv_start <= rva < rv_start + min(rv_size, rr_size)):
            return None
        self.f.seek(rr_off + (rva - rv_start))
        raw = self.f.read(96)
        # Try ASCII
        end = raw.find(b"\x00")
        if end >= 4:
            cand = raw[:end]
            if all(32 <= b < 127 for b in cand):
                return cand.decode("ascii")
        # Try UTF-16LE
        chars = []
        for i in range(0, len(raw) - 1, 2):
            ch = raw[i] | (raw[i + 1] << 8)
            if ch == 0:
                break
            if 32 <= ch < 127:
                chars.append(chr(ch))
            else:
                chars = []
                break
        if len(chars) >= 4:
            return "".join(chars)
        return None

    def describe_func(self, rva):
        if rva in self.cache:
            return self.cache[rva]
        fn = self.find_func(rva)
        if not fn:
            self.cache[rva] = ""
            return ""
        begin, end = fn
        size = min(end - begin, 4096)
        off = rva_to_off(self.secs, begin)
        if off is None:
            self.cache[rva] = ""
            return ""
        self.f.seek(off)
        code = self.f.read(size)
        hints = []
        for i in range(len(code) - 7):
            if code[i] in (0x48, 0x4C) and code[i + 1] == 0x8D and (code[i + 2] & 0xC7) == 0x05:
                disp = struct.unpack_from("<i", code, i + 3)[0]
                ref = begin + i + 7 + disp
                s = self.read_string_at_rva(ref)
                if s and s not in hints:
                    hints.append(s)
                    if len(hints) >= 3:
                        break
        desc = f"[{end - begin}B]" + (f" strings={hints}" if hints else "")
        self.cache[rva] = desc
        return desc


def main():
    path = sys.argv[1] if len(sys.argv) > 1 else PROFILE_PATH
    if not os.path.exists(path):
        print(f"Profile not found: {path}")
        sys.exit(1)

    with open(path, "r", encoding="utf-8", errors="ignore") as f:
        text = f.read()

    dll_cache = {}
    ppro = PProInspector(PPRO_EXE) if os.path.exists(PPRO_EXE) else None

    token_re = re.compile(r"(Adobe Premiere Pro\.exe|[A-Za-z0-9_.\-]+\.(?:dll|exe)|PPro)\+0x([0-9A-Fa-f]+)")

    def repl(m):
        mod, hex_rva = m.group(1), m.group(2)
        rva = int(hex_rva, 16)
        if mod in ("Adobe Premiere Pro.exe", "PPro"):
            if ppro:
                d = ppro.describe_func(rva)
                if d:
                    return f"{mod}+0x{rva:X} {d}"
            return m.group(0)
        low = mod.lower()
        if low not in dll_cache:
            dll_cache[low] = load_dll_exports(mod)
        sym = resolve_export(dll_cache[low], rva)
        if sym:
            return f"{mod}!{sym}"
        return m.group(0)

    for line in text.splitlines():
        print(token_re.sub(repl, line))


if __name__ == "__main__":
    main()
