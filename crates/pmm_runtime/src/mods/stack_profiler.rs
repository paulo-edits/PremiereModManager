#![allow(non_snake_case)]

use pmm_core::win32::*;
use pmm_core::{base_dir, Mod, ModContext};
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

const THREAD_SUSPEND_RESUME: DWORD = 0x0002;
const THREAD_GET_CONTEXT: DWORD = 0x0008;
// CONTEXT_AMD64 | CONTEXT_CONTROL | CONTEXT_INTEGER | CONTEXT_FLOATING_POINT
const CONTEXT_AMD64_FULL: DWORD = 0x0010_000B;
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: DWORD = 0x0000_0004;
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: DWORD = 0x0000_0002;
const UNW_FLAG_NHANDLER: DWORD = 0;
const MAX_FRAMES: usize = 40;

#[repr(C, align(16))]
struct X64Context {
    data: [u8; 1232],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct RuntimeFunction {
    begin_address: u32,
    end_address: u32,
    unwind_data: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetThreadContext(hThread: HANDLE, lpContext: *mut X64Context) -> BOOL;
    fn RtlLookupFunctionEntry(
        ControlPc: u64,
        ImageBase: *mut u64,
        HistoryTable: *mut c_void,
    ) -> *const RuntimeFunction;
    fn RtlVirtualUnwind(
        HandlerType: DWORD,
        ImageBase: u64,
        ControlPc: u64,
        FunctionEntry: *const RuntimeFunction,
        ContextRecord: *mut X64Context,
        HandlerData: *mut *mut c_void,
        EstablisherFrame: *mut u64,
        ContextPointers: *mut c_void,
    ) -> *mut c_void;
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static UI_TID: AtomicU32 = AtomicU32::new(0);
pub static IN_PAINT: AtomicBool = AtomicBool::new(false);
pub static IN_WHEEL: AtomicBool = AtomicBool::new(false);
pub static CURRENT_PAINT_START_QPC: AtomicU64 = AtomicU64::new(0);

// Lock-free timing ring buffers (microseconds)
const RING_CAP: usize = 4096;
static PAINT_RING: [AtomicU32; RING_CAP] = [const { AtomicU32::new(0) }; RING_CAP];
static PAINT_COUNT: AtomicU64 = AtomicU64::new(0);
static WHEEL_RING: [AtomicU32; RING_CAP] = [const { AtomicU32::new(0) }; RING_CAP];
static WHEEL_COUNT: AtomicU64 = AtomicU64::new(0);
static QPC_FREQ: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn record_ui_thread() {
    if ENABLED.load(Ordering::Relaxed) && UI_TID.load(Ordering::Relaxed) == 0 {
        let tid = unsafe { GetCurrentThreadId() };
        let _ = UI_TID.compare_exchange(0, tid, Ordering::AcqRel, Ordering::Relaxed);
    }
}

pub fn record_paint_duration_qpc(start_qpc: u64) {
    if !ENABLED.load(Ordering::Relaxed) || start_qpc == 0 {
        return;
    }
    let freq = QPC_FREQ.load(Ordering::Relaxed);
    if freq == 0 {
        return;
    }
    let dt = qpc_now().saturating_sub(start_qpc);
    let us = ((dt as u128 * 1_000_000) / freq as u128).min(u32::MAX as u128) as u32;
    let idx = (PAINT_COUNT.fetch_add(1, Ordering::Relaxed) as usize) & (RING_CAP - 1);
    PAINT_RING[idx].store(us, Ordering::Relaxed);
}

pub fn record_wheel_duration_qpc(start_qpc: u64) {
    if !ENABLED.load(Ordering::Relaxed) || start_qpc == 0 {
        return;
    }
    let freq = QPC_FREQ.load(Ordering::Relaxed);
    if freq == 0 {
        return;
    }
    let dt = qpc_now().saturating_sub(start_qpc);
    let us = ((dt as u128 * 1_000_000) / freq as u128).min(u32::MAX as u128) as u32;
    let idx = (WHEEL_COUNT.fetch_add(1, Ordering::Relaxed) as usize) & (RING_CAP - 1);
    WHEEL_RING[idx].store(us, Ordering::Relaxed);
}

#[inline]
fn ctx_u64(ctx: &X64Context, offset: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&ctx.data[offset..offset + 8]);
    u64::from_le_bytes(b)
}

#[inline]
fn set_ctx_u64(ctx: &mut X64Context, offset: usize, val: u64) {
    ctx.data[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}

#[derive(Copy, Clone, Default)]
struct RawFrame {
    image_base: u64,
    func_rva: u64,
    rip: u64,
}

/// Unwinds up to `MAX_FRAMES` from a suspended thread's context using ONLY stack memory
/// (zero heap allocations, zero locks).
unsafe fn unwind_suspended(ctx: &mut X64Context, out: &mut [RawFrame; MAX_FRAMES]) -> usize {
    let init_rsp = ctx_u64(ctx, 0x98);
    let mut count = 0;

    for _ in 0..MAX_FRAMES {
        let rip = ctx_u64(ctx, 0xF8);
        let rsp = ctx_u64(ctx, 0x98);
        if rip < 0x10000 || rip > 0x0000_7FFF_FFFF_FFFF {
            break;
        }

        let mut image_base: u64 = 0;
        let func = RtlLookupFunctionEntry(rip, &mut image_base, null_mut());
        let func_rva = if !func.is_null() && image_base != 0 {
            (*func).begin_address as u64
        } else if image_base != 0 {
            rip.saturating_sub(image_base)
        } else {
            0
        };

        out[count] = RawFrame {
            image_base,
            func_rva,
            rip,
        };
        count += 1;

        if !func.is_null() {
            let mut handler_data: *mut c_void = null_mut();
            let mut establisher: u64 = 0;
            RtlVirtualUnwind(
                UNW_FLAG_NHANDLER,
                image_base,
                rip,
                func,
                ctx,
                &mut handler_data,
                &mut establisher,
                null_mut(),
            );
            let next_rsp = ctx_u64(ctx, 0x98);
            let next_rip = ctx_u64(ctx, 0xF8);
            if next_rip == 0 || next_rsp < rsp || next_rsp.saturating_sub(init_rsp) > 0x20_0000 {
                break;
            }
        } else {
            // Leaf function: return address is at [RSP]
            if rsp < init_rsp
                || rsp.saturating_sub(init_rsp) > 0x20_0000
                || (rsp & 7) != 0
            {
                break;
            }
            let ret_addr = *(rsp as *const u64);
            set_ctx_u64(ctx, 0xF8, ret_addr);
            set_ctx_u64(ctx, 0x98, rsp + 8);
        }
    }

    count
}

struct ModResolver {
    by_base: HashMap<u64, String>,
}

impl ModResolver {
    fn new() -> Self {
        Self {
            by_base: HashMap::new(),
        }
    }

    unsafe fn resolve(&mut self, f: RawFrame) -> (String, u64) {
        let mut base = f.image_base;
        if base == 0 {
            let mut hmod: HMODULE = null_mut();
            let ok = GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                f.rip as *const c_void,
                &mut hmod,
            );
            if ok != 0 && !hmod.is_null() {
                base = hmod as u64;
            }
        }
        if base == 0 {
            return ("<unknown>".to_string(), f.rip);
        }

        let name = self
            .by_base
            .entry(base)
            .or_insert_with(|| {
                let mut buf = [0u16; 512];
                let len = GetModuleFileNameW(base as HMODULE, buf.as_mut_ptr(), buf.len() as DWORD);
                let full = if len > 0 {
                    String::from_utf16_lossy(&buf[..len as usize])
                } else {
                    "<unnamed>".to_string()
                };
                full.rsplit('\\').next().unwrap_or(&full).to_string()
            })
            .clone();

        let rva = if f.func_rva != 0 {
            f.func_rva
        } else {
            f.rip.saturating_sub(base)
        };
        (name, rva)
    }
}

fn summarize_ring(ring: &[AtomicU32; RING_CAP], total_count: u64) -> Option<(u64, f64, f64, f64, f64, f64)> {
    let n = (total_count as usize).min(RING_CAP);
    if n == 0 {
        return None;
    }
    let mut vals: Vec<u32> = Vec::with_capacity(n);
    for i in 0..n {
        let v = ring[i].load(Ordering::Relaxed);
        if v > 0 {
            vals.push(v);
        }
    }
    if vals.is_empty() {
        return None;
    }
    vals.sort_unstable();
    let sum: u64 = vals.iter().map(|&v| v as u64).sum();
    let avg = (sum as f64 / vals.len() as f64) / 1000.0;
    let p50 = vals[vals.len() / 2] as f64 / 1000.0;
    let p95 = vals[(vals.len() * 95) / 100] as f64 / 1000.0;
    let p99 = vals[((vals.len() * 99) / 100).min(vals.len() - 1)] as f64 / 1000.0;
    let max = *vals.last().unwrap() as f64 / 1000.0;
    Some((total_count, avg, p50, p95, p99, max))
}

#[derive(Default)]
struct SampleBucket {
    total: u64,
    self_mod: HashMap<String, u64>,
    self_fn: HashMap<(String, u64), u64>,
    incl_fn: HashMap<(String, u64), u64>,
    // Top call chains for key bottleneck buckets: (leaf_mod, premiere_chain) -> count
    hot_chains: HashMap<String, u64>,
}

impl SampleBucket {
    unsafe fn record(&mut self, frames: &[RawFrame], resolver: &mut ModResolver) {
        if frames.is_empty() {
            return;
        }
        self.total += 1;

        let mut resolved: Vec<(String, u64)> = Vec::with_capacity(frames.len());
        for &fr in frames {
            resolved.push(resolver.resolve(fr));
        }

        // Exclusive (leaf)
        let (ref leaf_mod, leaf_rva) = resolved[0];
        *self.self_mod.entry(leaf_mod.clone()).or_insert(0) += 1;
        *self
            .self_fn
            .entry((leaf_mod.clone(), leaf_rva))
            .or_insert(0) += 1;

        // Inclusive (deduplicated per sample to handle recursion cleanly)
        let mut seen: Vec<(String, u64)> = Vec::with_capacity(resolved.len());
        for pair in &resolved {
            if !seen.contains(pair) {
                seen.push(pair.clone());
                *self.incl_fn.entry(pair.clone()).or_insert(0) += 1;
            }
        }

        // Build compact call chain: leaf + first 4 Adobe Premiere Pro.exe frames
        let mut chain = format!("{leaf_mod}+0x{leaf_rva:X}");
        let mut ppro_frames = 0;
        for (m, rva) in resolved.iter().skip(1) {
            if m.eq_ignore_ascii_case("Adobe Premiere Pro.exe") {
                chain.push_str(&format!(" <- PPro+0x{rva:X}"));
                ppro_frames += 1;
                if ppro_frames >= 4 {
                    break;
                }
            } else if ppro_frames == 0 && !m.eq_ignore_ascii_case(leaf_mod) {
                // Keep first non-leaf DLL transition (e.g., ntdll <- ucrtbase <- d2d1 <- PPro)
                chain.push_str(&format!(" <- {m}+0x{rva:X}"));
            }
        }
        *self.hot_chains.entry(chain).or_insert(0) += 1;
    }

    fn write_report(&self, f: &mut std::fs::File, title: &str) {
        let _ = writeln!(f, "\n================ {title} (samples: {}) ================", self.total);
        if self.total == 0 {
            return;
        }
        let tot = self.total as f64;

        let _ = writeln!(f, "--- Exclusive by Module ---");
        let mut mods: Vec<_> = self.self_mod.iter().collect();
        mods.sort_by(|a, b| b.1.cmp(a.1));
        for (m, &c) in mods.into_iter().take(15) {
            let _ = writeln!(f, "  {:>5.1}%  {:>5}x  {}", (c as f64 / tot) * 100.0, c, m);
        }

        let _ = writeln!(f, "--- Top 20 Exclusive Functions (Self) ---");
        let mut sfn: Vec<_> = self.self_fn.iter().collect();
        sfn.sort_by(|a, b| b.1.cmp(a.1));
        for ((m, rva), &c) in sfn.into_iter().take(20) {
            let _ = writeln!(
                f,
                "  {:>5.1}%  {:>5}x  {}+0x{:X}",
                (c as f64 / tot) * 100.0,
                c,
                m,
                rva
            );
        }

        let _ = writeln!(f, "--- Top 25 Inclusive Premiere Functions ---");
        let mut ifn: Vec<_> = self
            .incl_fn
            .iter()
            .filter(|((m, _), _)| m.eq_ignore_ascii_case("Adobe Premiere Pro.exe"))
            .collect();
        ifn.sort_by(|a, b| b.1.cmp(a.1));
        for ((m, rva), &c) in ifn.into_iter().take(25) {
            let _ = writeln!(
                f,
                "  {:>5.1}%  {:>5}x  {}+0x{:X}",
                (c as f64 / tot) * 100.0,
                c,
                m,
                rva
            );
        }

        let _ = writeln!(f, "--- Top 30 Hot Call-Stacks (Leaf <- Callers) ---");
        let mut ch: Vec<_> = self.hot_chains.iter().collect();
        ch.sort_by(|a, b| b.1.cmp(a.1));
        for (chain, &c) in ch.into_iter().take(30) {
            let _ = writeln!(
                f,
                "  {:>5.1}%  {:>5}x  {}",
                (c as f64 / tot) * 100.0,
                c,
                chain
            );
        }
    }
}

pub struct StackProfilerMod;

impl Mod for StackProfilerMod {
    fn id(&self) -> &'static str {
        "stack_profiler"
    }

    fn name(&self) -> &'static str {
        "WM_PAINT & WM_MOUSEWHEEL Unwinding Call-Stack Profiler (opt-in)"
    }

    fn default_enabled(&self) -> bool {
        false
    }

    fn init(&self, _ctx: &ModContext) -> Result<String, String> {
        let mut freq: i64 = 0;
        unsafe { QueryPerformanceFrequency(&mut freq) };
        QPC_FREQ.store(freq.max(1) as u64, Ordering::Relaxed);
        ENABLED.store(true, Ordering::Release);

        let Some(out_dir) = base_dir().cloned() else {
            return Err("base_dir not initialized".to_string());
        };

        thread::spawn(move || {
            let mut h_thread: HANDLE = null_mut();
            let mut cur_tid: u32 = 0;
            let mut resolver = ModResolver::new();
            let mut paint_bucket = SampleBucket::default();
            let mut slow_paint_bucket = SampleBucket::default();
            let mut wheel_bucket = SampleBucket::default();
            let mut ticks: u32 = 0;

            loop {
                let tid = UI_TID.load(Ordering::Acquire);
                if tid != 0 && tid != cur_tid {
                    unsafe {
                        if !h_thread.is_null() {
                            CloseHandle(h_thread);
                        }
                        h_thread = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT, 0, tid);
                        cur_tid = tid;
                    }
                }

                let in_paint = IN_PAINT.load(Ordering::Relaxed);
                let in_wheel = IN_WHEEL.load(Ordering::Relaxed);
                let is_slow_paint = if in_paint {
                    let st = CURRENT_PAINT_START_QPC.load(Ordering::Relaxed);
                    let freq = QPC_FREQ.load(Ordering::Relaxed);
                    st != 0 && freq != 0 && qpc_now().saturating_sub(st) * 1000 / freq >= 12
                } else {
                    false
                };

                if !h_thread.is_null() && (in_paint || in_wheel) {
                    let mut raw_frames = [RawFrame::default(); MAX_FRAMES];
                    let mut n_frames = 0usize;

                    unsafe {
                        if SuspendThread(h_thread) != u32::MAX {
                            let mut ctx = X64Context { data: [0u8; 1232] };
                            ctx.data[0x30..0x34]
                                .copy_from_slice(&CONTEXT_AMD64_FULL.to_le_bytes());
                            if GetThreadContext(h_thread, &mut ctx) != 0 {
                                n_frames = unwind_suspended(&mut ctx, &mut raw_frames);
                            }
                            ResumeThread(h_thread);
                        }
                    }

                    if n_frames > 0 {
                        unsafe {
                            if in_paint {
                                paint_bucket.record(&raw_frames[..n_frames], &mut resolver);
                                if is_slow_paint {
                                    slow_paint_bucket.record(&raw_frames[..n_frames], &mut resolver);
                                }
                            }
                            if in_wheel {
                                wheel_bucket.record(&raw_frames[..n_frames], &mut resolver);
                            }
                        }
                    }
                }

                ticks += 1;
                if ticks >= 300 && (paint_bucket.total > 0 || wheel_bucket.total > 0) {
                    ticks = 0;
                    let path = out_dir.join("pmm_profile.txt");
                    if let Ok(mut f) = OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .open(&path)
                    {
                        let _ = writeln!(f, "=== PremiereModManager Real Call-Stack & Frame-Time Profile ===");
                        if let Some((cnt, avg, p50, p95, p99, max)) =
                            summarize_ring(&PAINT_RING, PAINT_COUNT.load(Ordering::Relaxed))
                        {
                            let _ = writeln!(
                                f,
                                "WM_PAINT   duration: count={cnt} avg={avg:.2}ms p50={p50:.2}ms p95={p95:.2}ms p99={p99:.2}ms max={max:.2}ms"
                            );
                        }
                        if let Some((cnt, avg, p50, p95, p99, max)) =
                            summarize_ring(&WHEEL_RING, WHEEL_COUNT.load(Ordering::Relaxed))
                        {
                            let _ = writeln!(
                                f,
                                "WM_WHEEL   duration: count={cnt} avg={avg:.2}ms p50={p50:.2}ms p95={p95:.2}ms p99={p99:.2}ms max={max:.2}ms"
                            );
                        }
                        slow_paint_bucket.write_report(&mut f, "SLOW WM_PAINT (>12ms ONLY)");
                        paint_bucket.write_report(&mut f, "WM_PAINT (ALL)");
                        wheel_bucket.write_report(&mut f, "WM_MOUSEWHEEL");
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
        });
        Ok("unwinding WM_PAINT + WM_MOUSEWHEEL stacks & frame times to pmm_profile.txt".to_string())
    }
}
