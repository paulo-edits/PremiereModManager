#![allow(non_snake_case, non_camel_case_types, dead_code, clippy::missing_safety_doc)]

use crate::{is_module_loaded, is_startup_enabled, list_processes, set_startup_enabled};
use pmm_core::manifest::{discover_mods, ModManifest};
use pmm_core::win32::*;
use std::cell::RefCell;
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CLASS_NAME: &str = "PremiereModsHubWindow";
const TIMER_REFRESH_ID: usize = 0x504D_0001;
const TIMER_TOAST_ID: usize = 0x504D_0002;

const WM_CLOSE: UINT = 0x0010;
const WM_SIZE: UINT = 0x0005;
const WM_GETMINMAXINFO: UINT = 0x0024;
const WM_ERASEBKGND: UINT = 0x0014;
const WM_SETCURSOR: UINT = 0x0020;
const WM_DPICHANGED: UINT = 0x02E0;
const WS_OVERLAPPEDWINDOW: DWORD = 0x00CF_0000;
const WS_VISIBLE: DWORD = 0x1000_0000;
const CW_USEDEFAULT: i32 = -2147483648;
const SW_RESTORE: i32 = 9;
const SW_SHOW: i32 = 5;
const IDC_ARROW: usize = 32512;
const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;
const DWMWA_USE_IMMERSIVE_DARK_MODE: DWORD = 20;
const DWMWA_USE_IMMERSIVE_DARK_MODE_OLD: DWORD = 19;
const D2DERR_RECREATE_TARGET: i32 = -2003238900; // 0x8899000C
const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;

// Color palette matching PremiereMods design system
const COL_BG: [f32; 4] = [0.067, 0.067, 0.075, 1.0]; // #111113
const COL_CARD: [f32; 4] = [0.094, 0.094, 0.106, 1.0]; // #18181b
const COL_CARD_HI: [f32; 4] = [0.122, 0.122, 0.141, 1.0]; // #1f1f24
const COL_INSET: [f32; 4] = [0.043, 0.043, 0.051, 1.0]; // #0b0b0d
const COL_TAB_ACTIVE: [f32; 4] = [0.153, 0.153, 0.180, 1.0]; // #27272e
const COL_BORDER: [f32; 4] = [1.0, 1.0, 1.0, 0.09];
const COL_BORDER_HI: [f32; 4] = [1.0, 1.0, 1.0, 0.16];
const COL_TEXT: [f32; 4] = [0.941, 0.941, 0.949, 1.0]; // #f0f0f2
const COL_MUTED: [f32; 4] = [0.545, 0.545, 0.588, 1.0]; // #8b8b96
const COL_FAINT: [f32; 4] = [0.369, 0.369, 0.408, 1.0]; // #5e5e68
const COL_PRIMARY: [f32; 4] = [0.298, 0.553, 1.0, 1.0]; // #4c8dff
const COL_OK: [f32; 4] = [0.133, 0.773, 0.369, 1.0]; // #22c55e
const COL_WARN: [f32; 4] = [0.918, 0.702, 0.031, 1.0]; // #eab308
const COL_ERR: [f32; 4] = [0.937, 0.267, 0.267, 1.0]; // #ef4444
const COL_TRACK_OFF: [f32; 4] = [0.169, 0.169, 0.200, 1.0]; // #2b2b33
const COL_TOAST_BG: [f32; 4] = [0.137, 0.137, 0.165, 0.98]; // #23232a
const COL_WHITE: [f32; 4] = [1.0, 1.0, 1.0, 1.0];

#[repr(C)]
struct Guid {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

const IID_ID2D1_FACTORY: Guid = Guid {
    d1: 0x06152247,
    d2: 0x6f50,
    d3: 0x465a,
    d4: [0x92, 0x45, 0x11, 0x8b, 0xfd, 0x3b, 0x60, 0x07],
};
const IID_IDWRITE_FACTORY: Guid = Guid {
    d1: 0xb859ee5a,
    d2: 0xd838,
    d3: 0x4b5b,
    d4: [0xa2, 0xe8, 0x1a, 0xdc, 0x7d, 0x93, 0xdb, 0x48],
};

#[repr(C)]
#[derive(Copy, Clone)]
struct D2D1PixelFormat {
    format: u32,
    alpha_mode: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct D2D1RenderTargetProperties {
    rt_type: u32,
    pixel_format: D2D1PixelFormat,
    dpi_x: f32,
    dpi_y: f32,
    usage: u32,
    min_level: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct D2D1HwndRenderTargetProperties {
    hwnd: HWND,
    pixel_w: u32,
    pixel_h: u32,
    present_options: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct D2D1RoundedRect {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    rx: f32,
    ry: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct D2D1Ellipse {
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct DWriteTextMetrics {
    left: f32,
    top: f32,
    width: f32,
    width_incl_ws: f32,
    height: f32,
    layout_width: f32,
    layout_height: f32,
    max_bidi_depth: u32,
    line_count: u32,
}

#[repr(C)]
struct MINMAXINFO {
    ptReserved: POINT,
    ptMaxSize: POINT,
    ptMaxPosition: POINT,
    ptMinTrackSize: POINT,
    ptMaxTrackSize: POINT,
}

#[link(name = "d2d1")]
extern "system" {
    fn D2D1CreateFactory(
        factoryType: u32,
        riid: *const Guid,
        pFactoryOptions: *const c_void,
        ppIFactory: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "dwrite")]
extern "system" {
    fn DWriteCreateFactory(
        factoryType: u32,
        iid: *const Guid,
        factory: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: HWND,
        dwAttribute: DWORD,
        pvAttribute: *const c_void,
        cbAttribute: DWORD,
    ) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn GetMessageW(lpMsg: *mut MSG, hWnd: HWND, wMsgFilterMin: UINT, wMsgFilterMax: UINT) -> BOOL;
    fn TranslateMessage(lpMsg: *const MSG) -> BOOL;
    fn DispatchMessageW(lpMsg: *const MSG) -> LRESULT;
    fn BeginPaint(hWnd: HWND, lpPaint: *mut PAINTSTRUCT) -> HDC;
    fn EndPaint(hWnd: HWND, lpPaint: *const PAINTSTRUCT) -> BOOL;
    fn FindWindowW(lpClassName: *const u16, lpWindowName: *const u16) -> HWND;
    fn SetForegroundWindow(hWnd: HWND) -> BOOL;
    fn GetSystemMetrics(nIndex: i32) -> i32;
    fn GetCursorPos(lpPoint: *mut POINT) -> BOOL;
    fn ScreenToClient(hWnd: HWND, lpPoint: *mut POINT) -> BOOL;
    fn SetProcessDpiAwarenessContext(value: isize) -> BOOL;
    fn GetDpiForWindow(hwnd: HWND) -> UINT;
    fn AdjustWindowRectExForDpi(
        lpRect: *mut RECT,
        dwStyle: DWORD,
        bMenu: BOOL,
        dwExStyle: DWORD,
        dpi: UINT,
    ) -> BOOL;
}

// COM helper signatures (verified against Windows SDK 10.0.26100.0 d2d1.h & dwrite.h)
type FnRelease = unsafe extern "system" fn(*mut c_void) -> u32;
type FnCreateHwndRT = unsafe extern "system" fn(
    *mut c_void,
    *const D2D1RenderTargetProperties,
    *const D2D1HwndRenderTargetProperties,
    *mut *mut c_void,
) -> i32;
type FnCreateSolidColorBrush = unsafe extern "system" fn(
    *mut c_void,
    *const [f32; 4],
    *const c_void,
    *mut *mut c_void,
) -> i32;
type FnSetBrushColor = unsafe extern "system" fn(*mut c_void, *const [f32; 4]);
type FnDrawLine =
    unsafe extern "system" fn(*mut c_void, u64, u64, *mut c_void, f32, *mut c_void);
type FnDrawRect =
    unsafe extern "system" fn(*mut c_void, *const [f32; 4], *mut c_void, f32, *mut c_void);
type FnFillRect = unsafe extern "system" fn(*mut c_void, *const [f32; 4], *mut c_void);
type FnDrawRoundedRect =
    unsafe extern "system" fn(*mut c_void, *const D2D1RoundedRect, *mut c_void, f32, *mut c_void);
type FnFillRoundedRect =
    unsafe extern "system" fn(*mut c_void, *const D2D1RoundedRect, *mut c_void);
type FnFillEllipse = unsafe extern "system" fn(*mut c_void, *const D2D1Ellipse, *mut c_void);
type FnDrawText = unsafe extern "system" fn(
    *mut c_void,
    *const u16,
    u32,
    *mut c_void,
    *const [f32; 4],
    *mut c_void,
    u32,
    u32,
);
type FnDrawTextLayout =
    unsafe extern "system" fn(*mut c_void, u64, *mut c_void, *mut c_void, u32);
type FnSetTextAA = unsafe extern "system" fn(*mut c_void, u32);
type FnPushClip = unsafe extern "system" fn(*mut c_void, *const [f32; 4], u32);
type FnPopClip = unsafe extern "system" fn(*mut c_void);
type FnClear = unsafe extern "system" fn(*mut c_void, *const [f32; 4]);
type FnBeginDraw = unsafe extern "system" fn(*mut c_void);
type FnEndDraw = unsafe extern "system" fn(*mut c_void, *mut u64, *mut u64) -> i32;
type FnSetDpi = unsafe extern "system" fn(*mut c_void, f32, f32);
type FnResize = unsafe extern "system" fn(*mut c_void, *const [u32; 2]) -> i32;
type FnCreateTextFormat = unsafe extern "system" fn(
    *mut c_void,
    *const u16,
    *mut c_void,
    u32,
    u32,
    u32,
    f32,
    *const u16,
    *mut *mut c_void,
) -> i32;
type FnCreateTextLayout = unsafe extern "system" fn(
    *mut c_void,
    *const u16,
    u32,
    *mut c_void,
    f32,
    f32,
    *mut *mut c_void,
) -> i32;
type FnSetTextAlign = unsafe extern "system" fn(*mut c_void, u32) -> i32;
type FnSetParaAlign = unsafe extern "system" fn(*mut c_void, u32) -> i32;
type FnSetWordWrap = unsafe extern "system" fn(*mut c_void, u32) -> i32;
type FnGetMetrics = unsafe extern "system" fn(*mut c_void, *mut DWriteTextMetrics) -> i32;

#[inline]
fn pack_f32x2(x: f32, y: f32) -> u64 {
    (x.to_bits() as u64) | ((y.to_bits() as u64) << 32)
}

#[inline]
unsafe fn com_release(p: *mut c_void) {
    if !p.is_null() {
        let vtbl = *(p as *const *const *const c_void);
        let rel: FnRelease = std::mem::transmute(*vtbl.add(2));
        rel(p);
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Tab {
    Mods,
    Logs,
    Settings,
}

#[derive(Clone)]
enum HitAction {
    SwitchTab(Tab),
    OpenModsFolder,
    OpenSdkFolder,
    OpenModDetail(String),
    BackToMods,
    ToggleMod(String),
    ToggleModSetting(String, String),
    ToggleRawLog,
    ToggleAutoAttach,
    ToggleStartup,
}

#[derive(Clone)]
struct HitRect {
    rc: [f32; 4],
    action: HitAction,
}

struct LogEvent {
    kind: u8, // 0 = info, 1 = ok, 2 = err
    text: String,
}

struct D2DRes {
    d2d_factory: *mut c_void,
    dw_factory: *mut c_void,
    rt: *mut c_void,
    brush: *mut c_void,
    fmt_brand: *mut c_void,
    fmt_title: *mut c_void,
    fmt_mod_title: *mut c_void,
    fmt_body: *mut c_void,
    fmt_body_bold: *mut c_void,
    fmt_small: *mut c_void,
    fmt_tab: *mut c_void,
    fmt_btn: *mut c_void,
    fmt_mono: *mut c_void,
    fmt_chev: *mut c_void,
}

impl D2DRes {
    unsafe fn new(hwnd: HWND, dpi: f32) -> Option<Self> {
        let mut d2d_factory: *mut c_void = null_mut();
        if D2D1CreateFactory(0, &IID_ID2D1_FACTORY, null(), &mut d2d_factory) < 0
            || d2d_factory.is_null()
        {
            return None;
        }
        let mut dw_factory: *mut c_void = null_mut();
        if DWriteCreateFactory(0, &IID_IDWRITE_FACTORY, &mut dw_factory) < 0
            || dw_factory.is_null()
        {
            com_release(d2d_factory);
            return None;
        }

        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc);
        let pw = (rc.right - rc.left).max(1) as u32;
        let ph = (rc.bottom - rc.top).max(1) as u32;

        let rt_props = D2D1RenderTargetProperties {
            rt_type: 0,
            pixel_format: D2D1PixelFormat {
                format: 87,    // DXGI_FORMAT_B8G8R8A8_UNORM
                alpha_mode: 1, // D2D1_ALPHA_MODE_PREMULTIPLIED
            },
            dpi_x: dpi,
            dpi_y: dpi,
            usage: 0,
            min_level: 0,
        };
        let hwnd_props = D2D1HwndRenderTargetProperties {
            hwnd,
            pixel_w: pw,
            pixel_h: ph,
            present_options: 0,
        };
        let fvtbl = *(d2d_factory as *const *const *const c_void);
        let create_rt: FnCreateHwndRT = std::mem::transmute(*fvtbl.add(14));
        let mut rt: *mut c_void = null_mut();
        if create_rt(d2d_factory, &rt_props, &hwnd_props, &mut rt) < 0 || rt.is_null() {
            com_release(dw_factory);
            com_release(d2d_factory);
            return None;
        }

        let rvtbl = *(rt as *const *const *const c_void);
        let set_text_aa: FnSetTextAA = std::mem::transmute(*rvtbl.add(34));
        set_text_aa(rt, 2); // D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE

        let create_brush: FnCreateSolidColorBrush = std::mem::transmute(*rvtbl.add(8));
        let mut brush: *mut c_void = null_mut();
        if create_brush(rt, &COL_TEXT, null(), &mut brush) < 0 || brush.is_null() {
            com_release(rt);
            com_release(dw_factory);
            com_release(d2d_factory);
            return None;
        }

        let make_fmt = |family: &str, size: f32, weight: u32, h_align: u32, v_align: u32| -> *mut c_void {
            let fam_w = wide(family);
            let loc_w = wide("pt-BR");
            let dvtbl = *(dw_factory as *const *const *const c_void);
            let create_fmt: FnCreateTextFormat = std::mem::transmute(*dvtbl.add(15));
            let mut fmt: *mut c_void = null_mut();
            if create_fmt(
                dw_factory,
                fam_w.as_ptr(),
                null_mut(),
                weight,
                0, // normal style
                5, // normal stretch
                size,
                loc_w.as_ptr(),
                &mut fmt,
            ) >= 0
                && !fmt.is_null()
            {
                let tvtbl = *(fmt as *const *const *const c_void);
                let set_align: FnSetTextAlign = std::mem::transmute(*tvtbl.add(3));
                let set_para: FnSetParaAlign = std::mem::transmute(*tvtbl.add(4));
                let set_wrap: FnSetWordWrap = std::mem::transmute(*tvtbl.add(5));
                set_align(fmt, h_align);
                set_para(fmt, v_align);
                if h_align == 2 {
                    set_wrap(fmt, 1); // NO_WRAP for centered buttons/tabs
                }
            }
            fmt
        };

        let ui_font = "Segoe UI";
        let mono_font = "Consolas";

        Some(Self {
            d2d_factory,
            dw_factory,
            rt,
            brush,
            fmt_brand: make_fmt(ui_font, 15.0, 600, 0, 2),
            fmt_title: make_fmt(ui_font, 20.0, 600, 0, 0),
            fmt_mod_title: make_fmt(ui_font, 15.5, 600, 0, 0),
            fmt_body: make_fmt(ui_font, 13.0, 400, 0, 0),
            fmt_body_bold: make_fmt(ui_font, 13.5, 500, 0, 2),
            fmt_small: make_fmt(ui_font, 12.0, 400, 0, 2),
            fmt_tab: make_fmt(ui_font, 12.5, 500, 2, 2),
            fmt_btn: make_fmt(ui_font, 12.5, 500, 2, 2),
            fmt_mono: make_fmt(mono_font, 11.5, 400, 0, 0),
            fmt_chev: make_fmt(ui_font, 19.0, 400, 2, 2),
        })
    }

    unsafe fn release_target(&mut self) {
        com_release(self.brush);
        self.brush = null_mut();
        com_release(self.rt);
        self.rt = null_mut();
    }

    unsafe fn set_color(&self, col: [f32; 4]) {
        let bvtbl = *(self.brush as *const *const *const c_void);
        let set_c: FnSetBrushColor = std::mem::transmute(*bvtbl.add(8));
        set_c(self.brush, &col);
    }

    unsafe fn fill_rect(&self, rc: [f32; 4], col: [f32; 4]) {
        self.set_color(col);
        let vtbl = *(self.rt as *const *const *const c_void);
        let f: FnFillRect = std::mem::transmute(*vtbl.add(17));
        f(self.rt, &rc, self.brush);
    }

    unsafe fn draw_line(&self, x0: f32, y0: f32, x1: f32, y1: f32, stroke: f32, col: [f32; 4]) {
        self.set_color(col);
        let vtbl = *(self.rt as *const *const *const c_void);
        let f: FnDrawLine = std::mem::transmute(*vtbl.add(15));
        f(self.rt, pack_f32x2(x0, y0), pack_f32x2(x1, y1), self.brush, stroke, null_mut());
    }

    unsafe fn fill_rrect(&self, rc: [f32; 4], r: f32, col: [f32; 4]) {
        self.set_color(col);
        let rr = D2D1RoundedRect {
            left: rc[0],
            top: rc[1],
            right: rc[2],
            bottom: rc[3],
            rx: r,
            ry: r,
        };
        let vtbl = *(self.rt as *const *const *const c_void);
        let f: FnFillRoundedRect = std::mem::transmute(*vtbl.add(19));
        f(self.rt, &rr, self.brush);
    }

    unsafe fn draw_rrect(&self, rc: [f32; 4], r: f32, stroke: f32, col: [f32; 4]) {
        self.set_color(col);
        let rr = D2D1RoundedRect {
            left: rc[0],
            top: rc[1],
            right: rc[2],
            bottom: rc[3],
            rx: r,
            ry: r,
        };
        let vtbl = *(self.rt as *const *const *const c_void);
        let f: FnDrawRoundedRect = std::mem::transmute(*vtbl.add(18));
        f(self.rt, &rr, self.brush, stroke, null_mut());
    }

    unsafe fn fill_circle(&self, cx: f32, cy: f32, r: f32, col: [f32; 4]) {
        self.set_color(col);
        let e = D2D1Ellipse { cx, cy, rx: r, ry: r };
        let vtbl = *(self.rt as *const *const *const c_void);
        let f: FnFillEllipse = std::mem::transmute(*vtbl.add(21));
        f(self.rt, &e, self.brush);
    }

    unsafe fn draw_text(&self, text: &str, fmt: *mut c_void, rc: [f32; 4], col: [f32; 4]) {
        if fmt.is_null() || text.is_empty() {
            return;
        }
        let u16s: Vec<u16> = text.encode_utf16().collect();
        self.set_color(col);
        let vtbl = *(self.rt as *const *const *const c_void);
        let f: FnDrawText = std::mem::transmute(*vtbl.add(27));
        f(self.rt, u16s.as_ptr(), u16s.len() as u32, fmt, &rc, self.brush, 0, 0);
    }

    unsafe fn measure_text(&self, text: &str, fmt: *mut c_void, max_w: f32, max_h: f32) -> (f32, f32) {
        if fmt.is_null() || text.is_empty() {
            return (0.0, 0.0);
        }
        let u16s: Vec<u16> = text.encode_utf16().collect();
        let dvtbl = *(self.dw_factory as *const *const *const c_void);
        let create_layout: FnCreateTextLayout = std::mem::transmute(*dvtbl.add(18));
        let mut layout: *mut c_void = null_mut();
        if create_layout(
            self.dw_factory,
            u16s.as_ptr(),
            u16s.len() as u32,
            fmt,
            max_w.max(1.0),
            max_h.max(1.0),
            &mut layout,
        ) < 0
            || layout.is_null()
        {
            return (0.0, 18.0);
        }
        let lvtbl = *(layout as *const *const *const c_void);
        let get_metrics: FnGetMetrics = std::mem::transmute(*lvtbl.add(60));
        let mut m = DWriteTextMetrics::default();
        let _ = get_metrics(layout, &mut m);
        com_release(layout);
        (m.width, m.height)
    }

    unsafe fn draw_switch(&self, x: f32, y: f32, w: f32, h: f32, on: bool) {
        let r = h * 0.5;
        let track_col = if on { COL_PRIMARY } else { COL_TRACK_OFF };
        self.fill_rrect([x, y, x + w, y + h], r, track_col);
        let pad = 3.0;
        let knob_r = (h - pad * 2.0) * 0.5;
        let cx = if on { x + w - pad - knob_r } else { x + pad + knob_r };
        let cy = y + h * 0.5;
        let knob_col = if on { COL_WHITE } else { COL_MUTED };
        self.fill_circle(cx, cy, knob_r, knob_col);
    }

    unsafe fn draw_logo(&self, x: f32, y: f32, size: f32) {
        self.fill_rrect([x, y, x + size, y + size], 7.0, COL_CARD);
        self.draw_rrect([x + 0.5, y + 0.5, x + size - 0.5, y + size - 0.5], 7.0, 1.0, COL_BORDER);
        // Playhead pentagon + stem
        let cx = x + size * 0.5;
        let top = y + size * 0.22;
        self.fill_rrect([cx - 5.0, top, cx + 5.0, top + 6.5], 1.5, COL_PRIMARY);
        self.fill_rect([cx - 1.1, top + 5.0, cx + 1.1, y + size * 0.82], COL_PRIMARY);
    }
}

impl Drop for D2DRes {
    fn drop(&mut self) {
        unsafe {
            self.release_target();
            com_release(self.fmt_brand);
            com_release(self.fmt_title);
            com_release(self.fmt_mod_title);
            com_release(self.fmt_body);
            com_release(self.fmt_body_bold);
            com_release(self.fmt_small);
            com_release(self.fmt_tab);
            com_release(self.fmt_btn);
            com_release(self.fmt_mono);
            com_release(self.fmt_chev);
            com_release(self.dw_factory);
            com_release(self.d2d_factory);
        }
    }
}

struct AppState {
    hwnd: HWND,
    dir: PathBuf,
    target: String,
    auto_attach: Arc<AtomicBool>,
    dpi: f32,
    tab: Tab,
    active_mod_id: Option<String>,
    show_raw_log: bool,
    scroll_y: f32,
    max_scroll: f32,
    mods: Vec<ModManifest>,
    premiere_pid: u32,
    injected: bool,
    startup: bool,
    raw_log: String,
    events: Vec<LogEvent>,
    toast: Option<(String, bool, Instant)>, // (msg, is_error, expiry)
    hits: Vec<HitRect>,
    mouse_x: f32,
    mouse_y: f32,
    d2d: Option<D2DRes>,
}

thread_local! {
    static APP: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

fn setting_label(key: &str) -> &str {
    match key {
        "smooth_144fps" => "Timeline Suave",
        "middle_mouse_pan" => "Arrastar com Botão do Meio",
        other => other,
    }
}

fn is_true_str(s: &str) -> bool {
    matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on")
}

fn summarize_logs(raw: &str) -> Vec<LogEvent> {
    let mut events = Vec::new();
    for line in raw.lines().rev() {
        if events.len() >= 20 {
            break;
        }
        if line.contains("=== PremiereModManager Runtime") {
            events.push(LogEvent {
                kind: 1,
                text: "Premiere Pro conectado automaticamente".to_string(),
            });
        } else if line.contains("[smooth_timeline] LOADED") {
            events.push(LogEvent {
                kind: 1,
                text: "TimelineTweaks carregado".to_string(),
            });
        } else if line.contains("LOADED (external") {
            let name = line.split("—").nth(1).map(|s| s.trim()).unwrap_or("Mod externo");
            events.push(LogEvent {
                kind: 1,
                text: format!("{name} carregado"),
            });
        } else if line.contains("PostQuitMessage") && line.contains("teardown") {
            events.push(LogEvent {
                kind: 0,
                text: "Premiere Pro fechado com segurança".to_string(),
            });
        } else if line.contains("FAILED") {
            let msg = line.split("FAILED").nth(1).map(|s| s.trim()).unwrap_or("Falha ao carregar mod");
            events.push(LogEvent {
                kind: 2,
                text: format!("Falha: {msg}"),
            });
        }
    }
    events
}

impl AppState {
    fn refresh_status(&mut self) {
        let procs = list_processes(&self.target);
        let pid = procs.first().map(|(p, _)| *p).unwrap_or(0);
        self.premiere_pid = pid;
        self.injected = pid != 0 && is_module_loaded(pid, "pmm_runtime.dll");
        self.startup = is_startup_enabled();
    }

    fn refresh_mods(&mut self) {
        let mut mods = discover_mods(&self.dir.join("mods"));
        let data_dir = pmm_core::resolve_data_dir(&self.dir);
        if data_dir != self.dir {
            for m in &mut mods {
                let ov = data_dir.join("mods").join(&m.id).join("mod.json");
                if ov.is_file() {
                    if let Ok(loaded) = ModManifest::load(&ov) {
                        *m = loaded;
                    }
                }
            }
        }
        self.mods = mods;
    }

    fn load_mod_for_edit(&self, id: &str) -> Result<ModManifest, String> {
        let data_dir = pmm_core::resolve_data_dir(&self.dir);
        let ov = data_dir.join("mods").join(id).join("mod.json");
        if data_dir != self.dir && ov.is_file() {
            return ModManifest::load(&ov);
        }
        let base = self.dir.join("mods").join(id).join("mod.json");
        let mut m = ModManifest::load(&base)?;
        if data_dir != self.dir {
            m.dir = data_dir.join("mods").join(id);
        }
        Ok(m)
    }

    fn refresh_logs(&mut self) {
        let log_path = pmm_core::log_file_path(&self.dir);
        let text = fs::read_to_string(&log_path).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.len().saturating_sub(180);
        self.raw_log = lines[start..].join("\n");
        self.events = summarize_logs(&self.raw_log);
    }

    fn set_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.toast = Some((msg.into(), is_error, Instant::now() + Duration::from_millis(2600)));
        unsafe {
            SetTimer(self.hwnd, TIMER_TOAST_ID, 2650, null());
        }
    }

    fn ensure_d2d(&mut self) -> bool {
        if self.d2d.is_none() {
            self.d2d = unsafe { D2DRes::new(self.hwnd, self.dpi) };
        }
        self.d2d.is_some()
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<HitAction> {
        // Iterate reverse so topmost controls (e.g. toggle switch on top of mod card) win!
        for h in self.hits.iter().rev() {
            if x >= h.rc[0] && x <= h.rc[2] && y >= h.rc[1] && y <= h.rc[3] {
                return Some(h.action.clone());
            }
        }
        None
    }

    fn open_folder(folder: &Path) {
        let _ = fs::create_dir_all(folder);
        let _ = Command::new("explorer.exe").arg(folder).spawn();
    }

    fn handle_action(&mut self, action: HitAction) {
        match action {
            HitAction::SwitchTab(tab) => {
                self.tab = tab;
                self.active_mod_id = None;
                self.scroll_y = 0.0;
                if tab == Tab::Logs {
                    self.refresh_logs();
                } else if tab == Tab::Mods {
                    self.refresh_mods();
                } else {
                    self.refresh_status();
                }
            }
            HitAction::OpenModsFolder => Self::open_folder(&self.dir.join("mods")),
            HitAction::OpenSdkFolder => Self::open_folder(&self.dir.join("sdk")),
            HitAction::OpenModDetail(id) => {
                self.active_mod_id = Some(id);
                self.scroll_y = 0.0;
            }
            HitAction::BackToMods => {
                self.active_mod_id = None;
                self.scroll_y = 0.0;
                self.refresh_mods();
            }
            HitAction::ToggleMod(id) => match self.load_mod_for_edit(&id) {
                Ok(mut m) => {
                    let next = !m.enabled;
                    m.enabled = next;
                    match m.save() {
                        Ok(()) => {
                            self.refresh_mods();
                            self.set_toast(
                                if next {
                                    "Mod ativado — reinicie o Premiere"
                                } else {
                                    "Mod desativado — reinicie o Premiere"
                                },
                                false,
                            );
                        }
                        Err(e) => {
                            self.set_toast(format!("Erro ao salvar mod.json: {e}"), true);
                        }
                    }
                }
                Err(e) => {
                    self.set_toast(format!("Erro ao ler mod.json: {e}"), true);
                }
            },
            HitAction::ToggleModSetting(id, key) => match self.load_mod_for_edit(&id) {
                Ok(mut m) => {
                    let cur = m
                        .settings
                        .get(&key)
                        .map(|v| is_true_str(v))
                        .unwrap_or(false);
                    let next = !cur;
                    m.settings.insert(key.clone(), next.to_string());
                    match m.save() {
                        Ok(()) => {
                            self.refresh_mods();
                            self.set_toast(
                                format!(
                                    "{}: {}",
                                    setting_label(&key),
                                    if next { "ligado" } else { "desligado" }
                                ),
                                false,
                            );
                        }
                        Err(e) => {
                            self.set_toast(format!("Erro ao salvar mod.json: {e}"), true);
                        }
                    }
                }
                Err(e) => {
                    self.set_toast(format!("Erro ao ler mod.json: {e}"), true);
                }
            },
            HitAction::ToggleRawLog => {
                self.show_raw_log = !self.show_raw_log;
                self.scroll_y = 0.0;
                self.refresh_logs();
            }
            HitAction::ToggleAutoAttach => {
                let next = !self.auto_attach.load(Ordering::Relaxed);
                self.auto_attach.store(next, Ordering::Relaxed);
                self.set_toast(
                    if next {
                        "Auto-attach ligado"
                    } else {
                        "Auto-attach desligado"
                    },
                    false,
                );
            }
            HitAction::ToggleStartup => {
                let next = !self.startup;
                match set_startup_enabled(next) {
                    Ok(()) => {
                        self.startup = next;
                        self.set_toast(
                            if next {
                                "Iniciar com Windows ativado"
                            } else {
                                "Iniciar com Windows desativado"
                            },
                            false,
                        );
                    }
                    Err(e) => {
                        self.set_toast(format!("Falha ao configurar inicialização: {e}"), true);
                    }
                }
            }
        }
        unsafe {
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    unsafe fn paint(&mut self) {
        if !self.ensure_d2d() {
            return;
        }
        let mut rc_px = RECT::default();
        if GetClientRect(self.hwnd, &mut rc_px) == 0 {
            return;
        }
        let scale = (self.dpi / 96.0).max(0.5);
        let win_w = (rc_px.right - rc_px.left) as f32 / scale;
        let win_h = (rc_px.bottom - rc_px.top) as f32 / scale;

        self.hits.clear();
        let d2d = self.d2d.as_ref().unwrap();

        let vtbl = *(d2d.rt as *const *const *const c_void);
        let begin_draw: FnBeginDraw = std::mem::transmute(*vtbl.add(48));
        let end_draw: FnEndDraw = std::mem::transmute(*vtbl.add(49));
        let clear: FnClear = std::mem::transmute(*vtbl.add(47));
        let push_clip: FnPushClip = std::mem::transmute(*vtbl.add(45));
        let pop_clip: FnPopClip = std::mem::transmute(*vtbl.add(46));

        begin_draw(d2d.rt);
        clear(d2d.rt, &COL_BG);

        let content_max_w = 780.0f32;
        let side_pad = ((win_w - content_max_w) * 0.5).max(24.0);
        let shell_l = side_pad;
        let shell_r = (win_w - side_pad).max(shell_l + 200.0);
        let shell_w = shell_r - shell_l;
        let header_h = 64.0f32;

        // ===== Header =====
        d2d.draw_logo(shell_l, 18.0, 28.0);
        d2d.draw_text("PremiereMods", d2d.fmt_brand, [shell_l + 38.0, 18.0, shell_l + 150.0, 46.0], COL_TEXT);

        let (dot_col, status_txt) = if self.premiere_pid != 0 && self.injected {
            (COL_OK, "Ativo no Premiere")
        } else if self.premiere_pid != 0 {
            (COL_WARN, "Conectando ao Premiere...")
        } else if !self.auto_attach.load(Ordering::Relaxed) {
            (COL_FAINT, "Auto-attach desligado")
        } else {
            (COL_WARN, "Aguardando Premiere")
        };

        if win_w >= 640.0 {
            let sx = shell_l + 148.0;
            d2d.fill_circle(sx + 3.0, 32.0, 3.0, dot_col);
            d2d.draw_text(status_txt, d2d.fmt_small, [sx + 12.0, 20.0, shell_r - 290.0, 44.0], COL_MUTED);
        }

        // Segmented tabs
        let tab_w_mods = 62.0;
        let tab_w_logs = 80.0;
        let tab_w_set = 112.0;
        let tabs_total_w = tab_w_mods + tab_w_logs + tab_w_set + 10.0;
        let tabs_x = shell_r - tabs_total_w;
        let tabs_y = 17.0;
        let tabs_h = 30.0;
        d2d.fill_rrect([tabs_x, tabs_y, shell_r, tabs_y + tabs_h], 7.0, COL_CARD);
        d2d.draw_rrect([tabs_x + 0.5, tabs_y + 0.5, shell_r - 0.5, tabs_y + tabs_h - 0.5], 7.0, 1.0, COL_BORDER);

        let tabs = [
            (Tab::Mods, "Mods", tab_w_mods),
            (Tab::Logs, "Atividade", tab_w_logs),
            (Tab::Settings, "Configurações", tab_w_set),
        ];
        let mut tx = tabs_x + 3.0;
        for (t, label, tw) in tabs {
            let trc = [tx, tabs_y + 3.0, tx + tw, tabs_y + tabs_h - 3.0];
            let active = self.tab == t;
            let hovered = self.mouse_x >= trc[0] && self.mouse_x <= trc[2] && self.mouse_y >= trc[1] && self.mouse_y <= trc[3];
            if active {
                d2d.fill_rrect(trc, 5.0, COL_TAB_ACTIVE);
            }
            let tc = if active || hovered { COL_TEXT } else { COL_MUTED };
            d2d.draw_text(label, d2d.fmt_tab, trc, tc);
            self.hits.push(HitRect {
                rc: trc,
                action: HitAction::SwitchTab(t),
            });
            tx += tw + 2.0;
        }

        d2d.draw_line(shell_l, header_h, shell_r, header_h, 1.0, COL_BORDER);

        // ===== Scrollable Main Viewport =====
        let vp_top = header_h + 1.0;
        let vp_bot = win_h;
        let vp_h = (vp_bot - vp_top).max(40.0);
        push_clip(d2d.rt, &[0.0, vp_top, win_w, vp_bot], 1);

        let mut y = vp_top + 24.0 - self.scroll_y;
        let start_y = y;

        match self.tab {
            Tab::Mods => {
                if let Some(detail_id) = self.active_mod_id.clone() {
                    if let Some(m) = self.mods.iter().find(|x| x.id == detail_id).cloned() {
                        // Back button
                        let back_rc = [shell_l, y, shell_l + 150.0, y + 24.0];
                        let back_hov = self.mouse_x >= back_rc[0]
                            && self.mouse_x <= back_rc[2]
                            && self.mouse_y >= back_rc[1]
                            && self.mouse_y <= back_rc[3];
                        d2d.draw_text(
                            "← Voltar para Mods",
                            d2d.fmt_small,
                            back_rc,
                            if back_hov { COL_TEXT } else { COL_MUTED },
                        );
                        self.hits.push(HitRect {
                            rc: back_rc,
                            action: HitAction::BackToMods,
                        });
                        y += 38.0;

                        // Detail head
                        let byline = if !m.author.is_empty() {
                            format!("{} · por {}", m.version, m.author)
                        } else {
                            m.version.clone()
                        };
                        let (tw, _) = d2d.measure_text(&m.name, d2d.fmt_title, shell_w - 80.0, 32.0);
                        d2d.draw_text(&m.name, d2d.fmt_title, [shell_l, y, shell_l + tw + 8.0, y + 30.0], COL_TEXT);
                        d2d.draw_text(&byline, d2d.fmt_small, [shell_l + tw + 12.0, y + 4.0, shell_r - 60.0, y + 28.0], COL_MUTED);

                        let sw_x = shell_r - 40.0;
                        let sw_y = y + 4.0;
                        d2d.draw_switch(sw_x, sw_y, 40.0, 22.0, m.enabled);
                        self.hits.push(HitRect {
                            rc: [sw_x - 4.0, sw_y - 4.0, sw_x + 44.0, sw_y + 26.0],
                            action: HitAction::ToggleMod(m.id.clone()),
                        });
                        y += 34.0;

                        if !m.description.is_empty() {
                            let (_, dh) = d2d.measure_text(&m.description, d2d.fmt_body, shell_w - 64.0, 120.0);
                            d2d.draw_text(&m.description, d2d.fmt_body, [shell_l, y, shell_r - 60.0, y + dh + 6.0], COL_MUTED);
                            y += dh + 14.0;
                        }
                        d2d.draw_line(shell_l, y, shell_r, y, 1.0, COL_BORDER);
                        y += 20.0;

                        if m.settings.is_empty() {
                            let card_rc = [shell_l, y, shell_r, y + 58.0];
                            d2d.fill_rrect(card_rc, 12.0, COL_CARD);
                            d2d.draw_rrect([card_rc[0] + 0.5, card_rc[1] + 0.5, card_rc[2] - 0.5, card_rc[3] - 0.5], 12.0, 1.0, COL_BORDER);
                            d2d.draw_text(
                                "Este mod não possui opções individuais.",
                                d2d.fmt_body,
                                [shell_l + 20.0, y + 19.0, shell_r - 20.0, y + 42.0],
                                COL_MUTED,
                            );
                            y += 72.0;
                        } else {
                            let row_h = 52.0f32;
                            let card_h = row_h * m.settings.len() as f32;
                            let card_rc = [shell_l, y, shell_r, y + card_h];
                            d2d.fill_rrect(card_rc, 12.0, COL_CARD);
                            d2d.draw_rrect([card_rc[0] + 0.5, card_rc[1] + 0.5, card_rc[2] - 0.5, card_rc[3] - 0.5], 12.0, 1.0, COL_BORDER);

                            for (i, (k, v)) in m.settings.iter().enumerate() {
                                let ry = y + i as f32 * row_h;
                                if i > 0 {
                                    d2d.draw_line(shell_l, ry, shell_r, ry, 1.0, COL_BORDER);
                                }
                                let lbl_col = if m.enabled { COL_TEXT } else { COL_FAINT };
                                d2d.draw_text(
                                    setting_label(k),
                                    d2d.fmt_body_bold,
                                    [shell_l + 20.0, ry, shell_r - 80.0, ry + row_h],
                                    lbl_col,
                                );
                                let sx = shell_r - 56.0;
                                let sy = ry + (row_h - 20.0) * 0.5;
                                d2d.draw_switch(sx, sy, 36.0, 20.0, is_true_str(v));
                                self.hits.push(HitRect {
                                    rc: [sx - 4.0, sy - 4.0, sx + 40.0, sy + 24.0],
                                    action: HitAction::ToggleModSetting(m.id.clone(), k.clone()),
                                });
                            }
                            y += card_h + 18.0;
                        }
                    } else {
                        self.active_mod_id = None;
                    }
                }

                if self.active_mod_id.is_none() {
                    // Row header
                    d2d.draw_text(
                        "Reinicie o Premiere para aplicar alterações.",
                        d2d.fmt_small,
                        [shell_l, y, shell_r - 150.0, y + 30.0],
                        COL_MUTED,
                    );
                    let btn_rc = [shell_r - 134.0, y, shell_r, y + 30.0];
                    let btn_hov = self.mouse_x >= btn_rc[0]
                        && self.mouse_x <= btn_rc[2]
                        && self.mouse_y >= btn_rc[1]
                        && self.mouse_y <= btn_rc[3];
                    d2d.fill_rrect(btn_rc, 7.0, if btn_hov { COL_CARD_HI } else { COL_CARD });
                    d2d.draw_rrect(
                        [btn_rc[0] + 0.5, btn_rc[1] + 0.5, btn_rc[2] - 0.5, btn_rc[3] - 0.5],
                        7.0,
                        1.0,
                        if btn_hov { COL_PRIMARY } else { COL_BORDER },
                    );
                    d2d.draw_text("+ Adicionar mod", d2d.fmt_btn, btn_rc, COL_TEXT);
                    self.hits.push(HitRect {
                        rc: btn_rc,
                        action: HitAction::OpenModsFolder,
                    });
                    y += 46.0;

                    if self.mods.is_empty() {
                        let card_rc = [shell_l, y, shell_r, y + 72.0];
                        d2d.fill_rrect(card_rc, 12.0, COL_CARD);
                        d2d.draw_rrect([card_rc[0] + 0.5, card_rc[1] + 0.5, card_rc[2] - 0.5, card_rc[3] - 0.5], 12.0, 1.0, COL_BORDER);
                        d2d.draw_text("Nenhum mod instalado ainda.", d2d.fmt_tab, card_rc, COL_MUTED);
                        y += 88.0;
                    } else {
                        for m in self.mods.clone() {
                            let desc_w = (shell_w - 120.0).max(160.0);
                            let (_, dh) = if m.description.is_empty() {
                                (0.0, 0.0)
                            } else {
                                d2d.measure_text(&m.description, d2d.fmt_body, desc_w, 80.0)
                            };
                            let card_h = 60.0 + if dh > 0.0 { dh + 4.0 } else { 0.0 };
                            let card_rc = [shell_l, y, shell_r, y + card_h];
                            let sw_x = shell_r - 82.0;
                            let sw_y = y + (card_h - 22.0) * 0.5;
                            let card_hov = self.mouse_x >= card_rc[0]
                                && self.mouse_x <= card_rc[2]
                                && self.mouse_y >= card_rc[1]
                                && self.mouse_y <= card_rc[3]
                                && self.mouse_y >= vp_top;

                            d2d.fill_rrect(card_rc, 12.0, if card_hov { COL_CARD_HI } else { COL_CARD });
                            d2d.draw_rrect(
                                [card_rc[0] + 0.5, card_rc[1] + 0.5, card_rc[2] - 0.5, card_rc[3] - 0.5],
                                12.0,
                                1.0,
                                COL_BORDER,
                            );

                            let title_col = if m.enabled { COL_TEXT } else { COL_MUTED };
                            let (tw, _) = d2d.measure_text(&m.name, d2d.fmt_mod_title, desc_w, 26.0);
                            d2d.draw_text(
                                &m.name,
                                d2d.fmt_mod_title,
                                [shell_l + 20.0, y + 18.0, shell_l + 20.0 + tw + 8.0, y + 42.0],
                                title_col,
                            );
                            let byline = if !m.author.is_empty() {
                                format!("{} · por {}", m.version, m.author)
                            } else {
                                m.version.clone()
                            };
                            d2d.draw_text(
                                &byline,
                                d2d.fmt_small,
                                [shell_l + 20.0 + tw + 10.0, y + 17.0, sw_x - 14.0, y + 40.0],
                                COL_MUTED,
                            );
                            if !m.description.is_empty() {
                                d2d.draw_text(
                                    &m.description,
                                    d2d.fmt_body,
                                    [shell_l + 20.0, y + 44.0, shell_l + 20.0 + desc_w, y + card_h - 14.0],
                                    if m.enabled { COL_MUTED } else { COL_FAINT },
                                );
                            }

                            d2d.draw_switch(sw_x, sw_y, 40.0, 22.0, m.enabled);
                            d2d.draw_text(
                                "›",
                                d2d.fmt_chev,
                                [shell_r - 34.0, y, shell_r - 12.0, y + card_h - 2.0],
                                if card_hov { COL_TEXT } else { COL_FAINT },
                            );

                            self.hits.push(HitRect {
                                rc: card_rc,
                                action: HitAction::OpenModDetail(m.id.clone()),
                            });
                            self.hits.push(HitRect {
                                rc: [sw_x - 6.0, sw_y - 6.0, sw_x + 46.0, sw_y + 28.0],
                                action: HitAction::ToggleMod(m.id.clone()),
                            });

                            y += card_h + 14.0;
                        }
                    }
                }
            }
            Tab::Logs => {
                d2d.draw_text(
                    "Últimos eventos da sessão.",
                    d2d.fmt_small,
                    [shell_l, y, shell_r - 140.0, y + 30.0],
                    COL_MUTED,
                );
                let btn_label = if self.show_raw_log {
                    "Voltar ao resumo"
                } else {
                    "Ver log técnico"
                };
                let btn_rc = [shell_r - 126.0, y, shell_r, y + 30.0];
                let btn_hov = self.mouse_x >= btn_rc[0]
                    && self.mouse_x <= btn_rc[2]
                    && self.mouse_y >= btn_rc[1]
                    && self.mouse_y <= btn_rc[3];
                d2d.fill_rrect(btn_rc, 7.0, if btn_hov { COL_CARD_HI } else { COL_CARD });
                d2d.draw_rrect(
                    [btn_rc[0] + 0.5, btn_rc[1] + 0.5, btn_rc[2] - 0.5, btn_rc[3] - 0.5],
                    7.0,
                    1.0,
                    if btn_hov { COL_BORDER_HI } else { COL_BORDER },
                );
                d2d.draw_text(
                    btn_label,
                    d2d.fmt_btn,
                    btn_rc,
                    if btn_hov { COL_TEXT } else { COL_MUTED },
                );
                self.hits.push(HitRect {
                    rc: btn_rc,
                    action: HitAction::ToggleRawLog,
                });
                y += 46.0;

                if self.show_raw_log {
                    let text = if self.raw_log.is_empty() {
                        "(sem logs ainda)"
                    } else {
                        &self.raw_log
                    };
                    let (_, th) = d2d.measure_text(text, d2d.fmt_mono, shell_w - 32.0, 20000.0);
                    let box_h = (th + 28.0).max(160.0);
                    let box_rc = [shell_l, y, shell_r, y + box_h];
                    d2d.fill_rrect(box_rc, 12.0, COL_INSET);
                    d2d.draw_rrect(
                        [box_rc[0] + 0.5, box_rc[1] + 0.5, box_rc[2] - 0.5, box_rc[3] - 0.5],
                        12.0,
                        1.0,
                        COL_BORDER,
                    );
                    d2d.draw_text(
                        text,
                        d2d.fmt_mono,
                        [shell_l + 16.0, y + 14.0, shell_r - 16.0, y + box_h - 14.0],
                        COL_MUTED,
                    );
                    y += box_h + 18.0;
                } else if self.events.is_empty() {
                    let card_rc = [shell_l, y, shell_r, y + 52.0];
                    d2d.fill_rrect(card_rc, 12.0, COL_CARD);
                    d2d.draw_rrect([card_rc[0] + 0.5, card_rc[1] + 0.5, card_rc[2] - 0.5, card_rc[3] - 0.5], 12.0, 1.0, COL_BORDER);
                    d2d.draw_text(
                        "Nenhum evento registrado ainda.",
                        d2d.fmt_body,
                        [shell_l + 18.0, y + 16.0, shell_r - 18.0, y + 40.0],
                        COL_MUTED,
                    );
                    y += 66.0;
                } else {
                    let row_h = 44.0f32;
                    let card_h = row_h * self.events.len() as f32;
                    let card_rc = [shell_l, y, shell_r, y + card_h];
                    d2d.fill_rrect(card_rc, 12.0, COL_CARD);
                    d2d.draw_rrect([card_rc[0] + 0.5, card_rc[1] + 0.5, card_rc[2] - 0.5, card_rc[3] - 0.5], 12.0, 1.0, COL_BORDER);
                    for (i, ev) in self.events.iter().enumerate() {
                        let ry = y + i as f32 * row_h;
                        if i > 0 {
                            d2d.draw_line(shell_l, ry, shell_r, ry, 1.0, COL_BORDER);
                        }
                        let dc = match ev.kind {
                            1 => COL_OK,
                            2 => COL_ERR,
                            _ => COL_MUTED,
                        };
                        d2d.fill_circle(shell_l + 21.0, ry + row_h * 0.5, 3.0, dc);
                        d2d.draw_text(
                            &ev.text,
                            d2d.fmt_body,
                            [shell_l + 34.0, ry + 13.0, shell_r - 18.0, ry + row_h - 8.0],
                            COL_TEXT,
                        );
                    }
                    y += card_h + 18.0;
                }
            }
            Tab::Settings => {
                let row_h = 56.0f32;
                let card_h = row_h * 2.0;
                let card_rc = [shell_l, y, shell_r, y + card_h];
                d2d.fill_rrect(card_rc, 12.0, COL_CARD);
                d2d.draw_rrect([card_rc[0] + 0.5, card_rc[1] + 0.5, card_rc[2] - 0.5, card_rc[3] - 0.5], 12.0, 1.0, COL_BORDER);

                // Row 1: Auto-attach
                d2d.draw_text(
                    "Anexar automaticamente ao abrir o Premiere",
                    d2d.fmt_body_bold,
                    [shell_l + 20.0, y, shell_r - 80.0, y + row_h],
                    COL_TEXT,
                );
                let sx = shell_r - 60.0;
                let sy1 = y + (row_h - 22.0) * 0.5;
                d2d.draw_switch(sx, sy1, 40.0, 22.0, self.auto_attach.load(Ordering::Relaxed));
                self.hits.push(HitRect {
                    rc: [sx - 6.0, sy1 - 6.0, sx + 46.0, sy1 + 28.0],
                    action: HitAction::ToggleAutoAttach,
                });

                d2d.draw_line(shell_l, y + row_h, shell_r, y + row_h, 1.0, COL_BORDER);

                // Row 2: Startup
                let ry2 = y + row_h;
                d2d.draw_text(
                    "Iniciar com o Windows",
                    d2d.fmt_body_bold,
                    [shell_l + 20.0, ry2, shell_r - 80.0, ry2 + row_h],
                    COL_TEXT,
                );
                let sy2 = ry2 + (row_h - 22.0) * 0.5;
                d2d.draw_switch(sx, sy2, 40.0, 22.0, self.startup);
                self.hits.push(HitRect {
                    rc: [sx - 6.0, sy2 - 6.0, sx + 46.0, sy2 + 28.0],
                    action: HitAction::ToggleStartup,
                });

                y += card_h + 20.0;

                // SDK row
                d2d.draw_text(
                    "Criar um mod próprio",
                    d2d.fmt_small,
                    [shell_l, y, shell_r - 120.0, y + 30.0],
                    COL_MUTED,
                );
                let sdk_rc = [shell_r - 94.0, y, shell_r, y + 30.0];
                let sdk_hov = self.mouse_x >= sdk_rc[0]
                    && self.mouse_x <= sdk_rc[2]
                    && self.mouse_y >= sdk_rc[1]
                    && self.mouse_y <= sdk_rc[3];
                d2d.fill_rrect(sdk_rc, 7.0, if sdk_hov { COL_CARD_HI } else { COL_CARD });
                d2d.draw_rrect(
                    [sdk_rc[0] + 0.5, sdk_rc[1] + 0.5, sdk_rc[2] - 0.5, sdk_rc[3] - 0.5],
                    7.0,
                    1.0,
                    if sdk_hov { COL_PRIMARY } else { COL_BORDER },
                );
                d2d.draw_text("Abrir SDK", d2d.fmt_btn, sdk_rc, COL_TEXT);
                self.hits.push(HitRect {
                    rc: sdk_rc,
                    action: HitAction::OpenSdkFolder,
                });
                y += 46.0;
            }
        }

        let content_h = (y - start_y) + 48.0;
        self.max_scroll = (content_h - vp_h).max(0.0);
        if self.scroll_y > self.max_scroll {
            self.scroll_y = self.max_scroll;
        }

        pop_clip(d2d.rt);

        // ===== Toast notification =====
        if let Some((msg, is_err, exp)) = &self.toast {
            if Instant::now() < *exp {
                let max_text_w = (win_w - 84.0).max(160.0);
                let (tw, th) = d2d.measure_text(msg, d2d.fmt_body, max_text_w, 96.0);
                let pw = (tw + 34.0).clamp(120.0, (win_w - 40.0).max(120.0));
                let ph = (th + 18.0).max(34.0);
                let radius = (ph * 0.5).min(17.0);
                let px = (win_w - pw) * 0.5;
                let py = win_h - ph - 20.0;
                d2d.fill_rrect([px, py, px + pw, py + ph], radius, COL_TOAST_BG);
                d2d.draw_rrect(
                    [px + 0.5, py + 0.5, px + pw - 0.5, py + ph - 0.5],
                    radius,
                    1.0,
                    if *is_err { COL_ERR } else { COL_BORDER_HI },
                );
                d2d.draw_text(
                    msg,
                    d2d.fmt_body,
                    [px + 17.0, py + (ph - th) * 0.5 - 1.0, px + pw - 17.0, py + ph - 6.0],
                    if *is_err { COL_ERR } else { COL_TEXT },
                );
            } else {
                self.toast = None;
            }
        }

        let hr = end_draw(d2d.rt, null_mut(), null_mut());
        if hr == D2DERR_RECREATE_TARGET {
            self.d2d = None;
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: UINT, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_GETMINMAXINFO => {
            let mmi = lparam as *mut MINMAXINFO;
            if !mmi.is_null() {
                let dpi = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
                (*mmi).ptMinTrackSize.x = (560.0 * dpi) as i32;
                (*mmi).ptMinTrackSize.y = (420.0 * dpi) as i32;
            }
            0
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam & 0xFFFF) as f32;
            let suggested = lparam as *const RECT;
            let _ = APP.try_with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.dpi = new_dpi.max(96.0);
                    if let Some(d2d) = st.d2d.as_ref() {
                        unsafe {
                            let vtbl = *(d2d.rt as *const *const *const c_void);
                            let set_dpi: FnSetDpi = std::mem::transmute(*vtbl.add(51));
                            set_dpi(d2d.rt, st.dpi, st.dpi);
                        }
                    }
                }
            });
            if !suggested.is_null() {
                SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    (*suggested).left,
                    (*suggested).top,
                    (*suggested).right - (*suggested).left,
                    (*suggested).bottom - (*suggested).top,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_SIZE => {
            let pw = (lparam & 0xFFFF) as u32;
            let ph = ((lparam >> 16) & 0xFFFF) as u32;
            let _ = APP.try_with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    if let Some(d2d) = st.d2d.as_ref() {
                        if pw > 0 && ph > 0 {
                            let sz = [pw, ph];
                            let vtbl = *(d2d.rt as *const *const *const c_void);
                            let resize: FnResize = std::mem::transmute(*vtbl.add(58));
                            let _ = resize(d2d.rt, &sz);
                        }
                    }
                }
            });
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_MOUSEMOVE => {
            let _ = APP.try_with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    let scale = (st.dpi / 96.0).max(0.5);
                    st.mouse_x = (lparam & 0xFFFF) as i16 as f32 / scale;
                    st.mouse_y = ((lparam >> 16) & 0xFFFF) as i16 as f32 / scale;
                }
            });
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_SETCURSOR => {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt) != 0 && ScreenToClient(hwnd, &mut pt) != 0 {
                let over_interactive = APP
                    .try_with(|cell| {
                        let g = cell.borrow();
                        let Some(st) = g.as_ref() else { return false };
                        let scale = (st.dpi / 96.0).max(0.5);
                        st.hit_test(pt.x as f32 / scale, pt.y as f32 / scale).is_some()
                    })
                    .unwrap_or(false);
                let cur_id = if over_interactive { IDC_HAND } else { IDC_ARROW };
                let cur = LoadCursorW(null_mut(), cur_id as *const u16);
                if !cur.is_null() {
                    SetCursor(cur);
                    return 1;
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            let action = APP
                .try_with(|cell| {
                    let g = cell.borrow();
                    let st = g.as_ref()?;
                    let scale = (st.dpi / 96.0).max(0.5);
                    let x = (lparam & 0xFFFF) as i16 as f32 / scale;
                    let y = ((lparam >> 16) & 0xFFFF) as i16 as f32 / scale;
                    st.hit_test(x, y)
                })
                .unwrap_or(None);
            if let Some(act) = action {
                let _ = APP.try_with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        st.handle_action(act);
                    }
                });
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) as i16) as f32;
            let _ = APP.try_with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    let next = (st.scroll_y - delta * 0.4).clamp(0.0, st.max_scroll);
                    if (next - st.scroll_y).abs() > 0.5 {
                        st.scroll_y = next;
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
            });
            0
        }
        WM_TIMER => {
            let _ = APP.try_with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    if wparam == TIMER_REFRESH_ID {
                        st.refresh_status();
                        if st.tab == Tab::Logs {
                            st.refresh_logs();
                        }
                        InvalidateRect(hwnd, null(), 0);
                    } else if wparam == TIMER_TOAST_ID {
                        KillTimer(hwnd, TIMER_TOAST_ID);
                        st.toast = None;
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
            });
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            BeginPaint(hwnd, &mut ps);
            let _ = APP.try_with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.paint();
                }
            });
            EndPaint(hwnd, &ps);
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_REFRESH_ID);
            KillTimer(hwnd, TIMER_TOAST_ID);
            let _ = APP.try_with(|cell| {
                *cell.borrow_mut() = None;
            });
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn run_native_hub(dir: PathBuf, target: String, auto_attach: Arc<AtomicBool>) {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let cls_w = wide(CLASS_NAME);
        let existing = FindWindowW(cls_w.as_ptr(), null());
        if !existing.is_null() {
            ShowWindow(existing, SW_RESTORE);
            SetForegroundWindow(existing);
            return;
        }

        let hinst = GetModuleHandleW(null());
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as UINT,
            style: 0x0003, // CS_HREDRAW | CS_VREDRAW
            lpfnWndProc: wnd_proc as *const c_void,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW as *const u16),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: cls_w.as_ptr(),
            hIconSm: null_mut(),
        };
        RegisterClassExW(&wc);

        let title_w = wide("PremiereMods");
        let w = 840i32;
        let h = 600i32;
        let sx = GetSystemMetrics(SM_CXSCREEN);
        let sy = GetSystemMetrics(SM_CYSCREEN);
        let x = ((sx - w) / 2).max(0);
        let y = ((sy - h) / 2).max(0);

        let mut wr = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        let _ = AdjustWindowRectExForDpi(&mut wr, WS_OVERLAPPEDWINDOW, 0, 0, 96);

        let hwnd = CreateWindowExW(
            0,
            cls_w.as_ptr(),
            title_w.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            x,
            y,
            wr.right - wr.left,
            wr.bottom - wr.top,
            null_mut(),
            null_mut(),
            hinst,
            null_mut(),
        );
        if hwnd.is_null() {
            return;
        }

        let dark: i32 = 1;
        let hr_dwm = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const i32 as *const c_void,
            4,
        );
        if hr_dwm < 0 {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE_OLD,
                &dark as *const i32 as *const c_void,
                4,
            );
        }

        let dpi = GetDpiForWindow(hwnd).max(96) as f32;
        let mut st = AppState {
            hwnd,
            dir,
            target,
            auto_attach,
            dpi,
            tab: Tab::Mods,
            active_mod_id: None,
            show_raw_log: false,
            scroll_y: 0.0,
            max_scroll: 0.0,
            mods: Vec::new(),
            premiere_pid: 0,
            injected: false,
            startup: false,
            raw_log: String::new(),
            events: Vec::new(),
            toast: None,
            hits: Vec::new(),
            mouse_x: -1.0,
            mouse_y: -1.0,
            d2d: None,
        };
        st.refresh_status();
        st.refresh_mods();
        st.refresh_logs();

        APP.with(|cell| {
            *cell.borrow_mut() = Some(st);
        });

        SetTimer(hwnd, TIMER_REFRESH_ID, 1500, null());
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
