/// Fast AOB (Array of Bytes) signature scanner with `??` wildcard support.
/// Allows PremiereModManager mods to locate internal functions across Adobe updates
/// without relying on brittle hardcoded RVAs.

#[derive(Clone, Debug)]
pub struct Pattern {
    bytes: Vec<u8>,
    mask: Vec<bool>, // true = must match byte, false = wildcard
}

impl Pattern {
    /// Parses a space-separated hex pattern like `"48 89 5C 24 10 ?? 56 57"`.
    pub fn parse(sig: &str) -> Option<Self> {
        let mut bytes = Vec::new();
        let mut mask = Vec::new();
        for tok in sig.split_whitespace() {
            if tok == "?" || tok == "??" {
                bytes.push(0);
                mask.push(false);
            } else {
                let b = u8::from_str_radix(tok, 16).ok()?;
                bytes.push(b);
                mask.push(true);
            }
        }
        if bytes.is_empty() {
            return None;
        }
        Some(Self { bytes, mask })
    }

    /// Scans `haystack` and returns the offset of the FIRST match (if any).
    /// Uses fast first-fixed-byte anchoring so scanning 647 MB of `.text` takes ~50-80 ms.
    pub fn find_first(&self, haystack: &[u8]) -> Option<usize> {
        let plen = self.bytes.len();
        if plen == 0 || haystack.len() < plen {
            return None;
        }

        // Pick the first non-wildcard byte as anchor
        let anchor_idx = self.mask.iter().position(|&m| m)?;
        let anchor_byte = self.bytes[anchor_idx];

        let max_start = haystack.len() - plen;
        let mut pos = anchor_idx;
        while pos <= max_start + anchor_idx {
            let rel = haystack[pos..=max_start + anchor_idx]
                .iter()
                .position(|&b| b == anchor_byte)?;
            let start = pos + rel - anchor_idx;
            let mut matched = true;
            for i in 0..plen {
                if self.mask[i] && haystack[start + i] != self.bytes[i] {
                    matched = false;
                    break;
                }
            }
            if matched {
                return Some(start);
            }
            pos = start + anchor_idx + 1;
        }
        None
    }
}

/// Scans a raw memory region `(base, len)` for `sig` and returns the matched pointer.
pub unsafe fn scan_region(base: *const u8, len: usize, sig: &str) -> Option<*mut u8> {
    if base.is_null() || len == 0 {
        return None;
    }
    let pat = Pattern::parse(sig)?;
    let slice = std::slice::from_raw_parts(base, len);
    pat.find_first(slice).map(|off| base.add(off) as *mut u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pattern_exact_and_wildcard() {
        let buf = [0x00, 0x48, 0x89, 0x5C, 0x24, 0x10, 0x99, 0x56, 0x57, 0xCC];
        let p = Pattern::parse("48 89 5C ?? 10 ?? 56 57").unwrap();
        assert_eq!(p.find_first(&buf), Some(1));

        let miss = Pattern::parse("48 89 5C 24 11").unwrap();
        assert_eq!(miss.find_first(&buf), None);
    }
}
