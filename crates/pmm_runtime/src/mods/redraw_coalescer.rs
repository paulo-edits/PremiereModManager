#![allow(non_snake_case)]

use pmm_core::pe::hook_iat_main;
use pmm_core::win32::*;
use pmm_core::{Mod, ModContext};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

const MAX_SLOTS: usize = 32;
const MAX_RECTS_PER_HWND: usize = 8;

struct HwndDirty {
    hwnd: usize,
    rects: Vec<RECT>,
    erase: bool,
    last_flush: u64,
}

static DIRTY_TABLE: OnceLock<Mutex<Vec<HwndDirty>>> = OnceLock::new();
static LAST_BURST_TICK: AtomicU64 = AtomicU64::new(0);
static STOP_FLUSHER: AtomicBool = AtomicBool::new(false);
static ORIG_INVALIDATE_RECT: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_UPDATE_WINDOW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_REDRAW_WINDOW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

type FnInvalidateRect = unsafe extern "system" fn(HWND, *const RECT, BOOL) -> BOOL;
type FnUpdateWindow = unsafe extern "system" fn(HWND) -> BOOL;
type FnRedrawWindow = unsafe extern "system" fn(HWND, *const RECT, HRGN, UINT) -> BOOL;

pub fn mark_input_burst() {
    LAST_BURST_TICK.store(tick_now(), Ordering::Relaxed);
}

pub fn clear_burst() {
    LAST_BURST_TICK.store(0, Ordering::Relaxed);
}

pub fn stop_flusher() {
    STOP_FLUSHER.store(true, Ordering::Release);
}

#[inline]
fn in_burst(now: u64) -> bool {
    let t = LAST_BURST_TICK.load(Ordering::Relaxed);
    t != 0 && now.saturating_sub(t) <= 120
}

#[inline]
fn rects_near_or_overlap(a: &RECT, b: &RECT) -> bool {
    const PAD: i32 = 8;
    a.left <= b.right + PAD
        && b.left <= a.right + PAD
        && a.top <= b.bottom + PAD
        && b.top <= a.bottom + PAD
}

#[inline]
fn union_rect(a: &RECT, b: &RECT) -> RECT {
    RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

#[inline]
fn rect_area(r: &RECT) -> i64 {
    let w = (r.right - r.left).max(0) as i64;
    let h = (r.bottom - r.top).max(0) as i64;
    w * h
}

/// Inserts `nr` into `rects`, merging ONLY overlapping/adjacent rects so disjoint UI regions
/// (e.g., timeline tracks vs. static toolbars/tabs/buttons) NEVER get swallowed into a single
/// giant bounding-box redraw!
fn add_disjoint_rect(rects: &mut Vec<RECT>, mut nr: RECT) {
    let mut i = 0;
    while i < rects.len() {
        if rects_near_or_overlap(&rects[i], &nr) {
            nr = union_rect(&rects[i], &nr);
            rects.swap_remove(i);
            // Re-check from start because the expanded rect may now touch an earlier rect
            i = 0;
        } else {
            i += 1;
        }
    }

    if rects.len() < MAX_RECTS_PER_HWND {
        rects.push(nr);
        return;
    }

    // If full, merge with whichever existing rect causes the smallest area growth
    let mut best_idx = 0usize;
    let mut best_growth = i64::MAX;
    for (idx, r) in rects.iter().enumerate() {
        let u = union_rect(r, &nr);
        let growth = rect_area(&u) - rect_area(r) - rect_area(&nr);
        if growth < best_growth {
            best_growth = growth;
            best_idx = idx;
        }
    }
    rects[best_idx] = union_rect(&rects[best_idx], &nr);
}

unsafe extern "system" fn hook_InvalidateRect(
    hwnd: HWND,
    rect: *const RECT,
    erase: BOOL,
) -> BOOL {
    let orig: FnInvalidateRect =
        std::mem::transmute(ORIG_INVALIDATE_RECT.load(Ordering::Acquire));
    let now = tick_now();
    if !rect.is_null() && in_burst(now) {
        let table = DIRTY_TABLE.get_or_init(|| Mutex::new(Vec::with_capacity(MAX_SLOTS)));
        let to_flush: (HWND, Vec<RECT>, BOOL);

        if let Ok(mut guard) = table.try_lock() {
            let h_key = hwnd as usize;
            let slot = if let Some(pos) = guard.iter().position(|e| e.hwnd == h_key) {
                &mut guard[pos]
            } else if guard.len() < MAX_SLOTS {
                guard.push(HwndDirty {
                    hwnd: h_key,
                    rects: Vec::with_capacity(MAX_RECTS_PER_HWND),
                    erase: false,
                    last_flush: 0,
                });
                guard.last_mut().unwrap()
            } else {
                drop(guard);
                return orig(hwnd, rect, erase);
            };

            add_disjoint_rect(&mut slot.rects, *rect);
            if erase != 0 {
                slot.erase = true;
            }

            if now.saturating_sub(slot.last_flush) < 12 {
                return 1;
            }

            let rects = std::mem::take(&mut slot.rects);
            let er = if slot.erase { 1 } else { 0 };
            slot.erase = false;
            slot.last_flush = now;
            to_flush = (hwnd, rects, er);
        } else {
            return orig(hwnd, rect, erase);
        }

        let (h, rects, er) = to_flush;
        for r in &rects {
            orig(h, r, er);
        }
        return 1;
    }
    orig(hwnd, rect, erase)
}

unsafe extern "system" fn hook_UpdateWindow(hwnd: HWND) -> BOOL {
    if in_burst(tick_now()) {
        return 1;
    }
    let orig: FnUpdateWindow = std::mem::transmute(ORIG_UPDATE_WINDOW.load(Ordering::Acquire));
    orig(hwnd)
}

unsafe extern "system" fn hook_RedrawWindow(
    hwnd: HWND,
    rect: *const RECT,
    rgn: HRGN,
    flags: UINT,
) -> BOOL {
    const RDW_UPDATENOW: UINT = 0x0100;
    const RDW_ERASENOW: UINT = 0x0200;
    let adj = if in_burst(tick_now()) {
        flags & !(RDW_UPDATENOW | RDW_ERASENOW)
    } else {
        flags
    };
    let orig: FnRedrawWindow = std::mem::transmute(ORIG_REDRAW_WINDOW.load(Ordering::Acquire));
    orig(hwnd, rect, rgn, adj)
}

pub struct RedrawCoalescerMod;

impl Mod for RedrawCoalescerMod {
    fn id(&self) -> &'static str {
        "redraw_coalescer"
    }

    fn name(&self) -> &'static str {
        "Disjoint-Rect Redraw & InvalidateRect Coalescer"
    }

    fn init(&self, _ctx: &ModContext) -> Result<String, String> {
        unsafe {
            let mut n = 0;
            if hook_iat_main(
                "USER32.dll",
                "InvalidateRect",
                hook_InvalidateRect as *mut c_void,
                &ORIG_INVALIDATE_RECT,
            ) {
                n += 1;
            }
            if hook_iat_main(
                "USER32.dll",
                "UpdateWindow",
                hook_UpdateWindow as *mut c_void,
                &ORIG_UPDATE_WINDOW,
            ) {
                n += 1;
            }
            if hook_iat_main(
                "USER32.dll",
                "RedrawWindow",
                hook_RedrawWindow as *mut c_void,
                &ORIG_REDRAW_WINDOW,
            ) {
                n += 1;
            }
            if n == 0 {
                return Err("no USER32 redraw imports found".to_string());
            }

            // Lightweight flusher thread ensures tail dirty rects always flush after burst ends
            thread::spawn(|| {
                while !STOP_FLUSHER.load(Ordering::Acquire) {
                    let now = tick_now();
                    if !in_burst(now) {
                        let p = ORIG_INVALIDATE_RECT.load(Ordering::Acquire);
                        if !p.is_null() {
                            let orig: FnInvalidateRect = std::mem::transmute(p);
                            let mut pending: Vec<(HWND, Vec<RECT>, BOOL)> = Vec::new();
                            if let Some(table) = DIRTY_TABLE.get() {
                                if let Ok(mut guard) = table.try_lock() {
                                    for slot in guard.iter_mut() {
                                        if !slot.rects.is_empty() {
                                            let rects = std::mem::take(&mut slot.rects);
                                            let er = if slot.erase { 1 } else { 0 };
                                            slot.erase = false;
                                            slot.last_flush = now;
                                            pending.push((slot.hwnd as HWND, rects, er));
                                        }
                                    }
                                }
                            }
                            for (h, rects, er) in pending {
                                if STOP_FLUSHER.load(Ordering::Acquire) {
                                    break;
                                }
                                if !h.is_null() && IsWindow(h) != 0 {
                                    for r in &rects {
                                        orig(h, r, er);
                                    }
                                }
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            });

            Ok(format!("{n}/3 USER32 hooks active (disjoint-rect coalescing)"))
        }
    }
}
