use crate::win32::*;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};

/// Allocates an executable 4 KB page for x64 inline trampolines.
pub unsafe fn alloc_trampoline_page() -> *mut u8 {
    VirtualAlloc(
        null_mut(),
        4096,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_EXECUTE_READWRITE,
    ) as *mut u8
}

/// Installs an x64 absolute-jump inline detour at `target_fn` (`stolen_len >= 14`),
/// copying the exact original `stolen_len` prologue bytes (which must contain no
/// RIP-relative instructions) into `tramp_buf` followed by a jump back to `target_fn + stolen_len`.
pub unsafe fn install_inline_detour(
    target_fn: *mut u8,
    stolen_len: usize,
    hook_fn: *const c_void,
    tramp_buf: *mut u8,
    tramp_store: &AtomicPtr<c_void>,
) -> bool {
    if target_fn.is_null() || tramp_buf.is_null() || stolen_len < 14 {
        return false;
    }

    // 1. Copy original prologue + jump back into trampoline
    std::ptr::copy_nonoverlapping(target_fn, tramp_buf, stolen_len);
    let jmp_back = tramp_buf.add(stolen_len);
    std::ptr::copy_nonoverlapping([0xFFu8, 0x25, 0, 0, 0, 0].as_ptr(), jmp_back, 6);
    std::ptr::copy_nonoverlapping(
        (target_fn.add(stolen_len) as u64).to_le_bytes().as_ptr(),
        jmp_back.add(6),
        8,
    );
    tramp_store.store(tramp_buf as *mut c_void, Ordering::Release);

    // 2. Patch entry of target_fn with 14-byte absolute jump to hook_fn (+ NOPs)
    let mut old_prot: DWORD = 0;
    if VirtualProtect(
        target_fn as *mut c_void,
        stolen_len,
        PAGE_EXECUTE_READWRITE,
        &mut old_prot,
    ) == 0
    {
        return false;
    }
    let mut patch = vec![0x90u8; stolen_len];
    patch[0..6].copy_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]);
    patch[6..14].copy_from_slice(&(hook_fn as u64).to_le_bytes());
    std::ptr::copy_nonoverlapping(patch.as_ptr(), target_fn, stolen_len);

    let mut dummy: DWORD = 0;
    VirtualProtect(target_fn as *mut c_void, stolen_len, old_prot, &mut dummy);
    let proc = GetCurrentProcess();
    FlushInstructionCache(proc, target_fn as *const c_void, stolen_len);
    FlushInstructionCache(proc, tramp_buf as *const c_void, stolen_len + 14);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static ORIG_TRAMP: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
    static HOOK_HITS: AtomicU64 = AtomicU64::new(0);

    unsafe extern "system" fn my_hook(x: u64) -> u64 {
        HOOK_HITS.fetch_add(1, Ordering::SeqCst);
        let orig: unsafe extern "system" fn(u64) -> u64 =
            std::mem::transmute(ORIG_TRAMP.load(Ordering::Acquire));
        orig(x) + 10
    }

    #[test]
    fn test_inline_detour_roundtrip() {
        unsafe {
            let page = alloc_trampoline_page();
            assert!(!page.is_null());

            // Synthesize a clean 18-byte x64 function at page+256:
            //   14 NOPs + `mov rax, rcx` (48 89 C8) + `ret` (C3)
            let target = page.add(256);
            let mut body = [0x90u8; 18];
            body[14..18].copy_from_slice(&[0x48, 0x89, 0xC8, 0xC3]);
            std::ptr::copy_nonoverlapping(body.as_ptr(), target, 18);

            assert!(install_inline_detour(
                target,
                14,
                my_hook as *const c_void,
                page,
                &ORIG_TRAMP
            ));

            let f: unsafe extern "system" fn(u64) -> u64 = std::mem::transmute(target);
            assert_eq!(f(32), 42);
            assert_eq!(HOOK_HITS.load(Ordering::SeqCst), 1);
        }
    }
}
