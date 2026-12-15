#![windows_subsystem = "windows"]
//! ChargerWatch UI, modeled on Wireless Battery: an embedded taskbar strip
//! next to the clock (per-display Left/Right/Off), a dark flyout with metric
//! rows, a Settings cascade page, and Day/Week/Month history charts. The
//! tray icon remains when the strip is hidden. Polls once per second.

mod autostart;
mod history;
mod settings;
mod spikes;
mod telemetry;

use std::collections::VecDeque;
use std::slice;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    COLORREF, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT,
    SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWCP_ROUND, DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use history::{History, Point};
use settings::{Placement, Settings};
use spikes::{SpikeDetector, SpikeEvent};
use telemetry::Sample;

const WM_TRAY: u32 = WM_APP + 1;
const TIMER_ID: usize = 1;
const MENU_EXIT_ID: usize = 1001;
const TRAY_ID: u32 = 1;

const FLY_W: i32 = 384;
const HEADER_H: i32 = 52;
const FOOTER_H: i32 = 48;
const MAIN_ROW_H: i32 = 58;
const SET_ROW_H: i32 = 50;

// Dark palette mirroring Wireless Battery's theme.
fn col(rgb: u32) -> COLORREF {
    COLORREF(rgb)
}
const BG: u32 = 0x00_1a_1a_1a;
const CASCADE_BG: u32 = 0x00_22_22_22;
const HOVER: u32 = 0x00_2c_2c_2c;
const BORDER: u32 = 0x00_3a_3a_3a;
const DIVIDER: u32 = 0x00_2e_2e_2e;
const TEXT: u32 = 0x00_ff_ff_ff;
const SECONDARY: u32 = 0x00_bb_bb_bb;
const MUTED: u32 = 0x00_88_88_88;
const ACCENT: [u8; 3] = [0x77, 0xDD, 0xAA];
const RED: [u8; 3] = [255, 112, 112];
const ORANGE: [u8; 3] = [255, 176, 102];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Metric {
    Power,
    Battery,
    Temperature,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Range {
    Day,
    Week,
    Month,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Main,
    Settings,
    Placement,
    History(Metric),
}

#[derive(Clone, Copy)]
enum Action {
    Pin,
    Back,
    OpenHistory(Metric),
    Refresh,
    ToSettings,
    Exit,
    SetPlacement(Placement),
    ToggleShowStrip,
    ToggleAutostart,
    ToggleNotify,
    CycleThreshold,
    CycleAdapter,
    Tab(Range),
}

struct App {
    settings: Settings,
    autostart: bool,
    sample: Option<Sample>,
    history: History,
    detector: SpikeDetector,
    spikes: VecDeque<SpikeEvent>,
    peak_charge_mw: i32,
    ticks: u64,
    last_note: Option<Instant>,
    full_notified: bool,
    low_notified: bool,
    view: View,
    range: Range,
    pinned: bool,
    strip: usize,
    layered: bool,
    strip_click_suppress: bool,
    flyout: usize,
    strip_parent: usize,
    strip_bounds: Option<(i32, i32, i32, i32)>,
    minute_sum_mw: i64,
    minute_count: u32,
    minute_temp_sum: f64,
    minute_temp_count: u32,
}

static STATE: OnceLock<Mutex<App>> = OnceLock::new();

fn lock() -> std::sync::MutexGuard<'static, App> {
    STATE
        .get()
        .expect("state initialized in main")
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn hwnd(value: usize) -> HWND {
    HWND(value as *mut core::ffi::c_void)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn scaled(value: i32, dpi: i32) -> i32 {
    value * dpi / 96
}

fn dbg_log(message: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::var_os("LOCALAPPDATA").map(|v| {
            std::path::PathBuf::from(v).join("ChargerWatch").join("debug.log")
        }).unwrap_or_else(|| std::path::PathBuf::from("cw-debug.log")))
    {
        use std::io::Write as _;
        let _ = writeln!(file, "{message}");
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
        let _mutex = CreateMutexW(None, false.into(), w!("ChargerWatchSingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }

        let settings = Settings::load();
        let autostart = autostart::enabled();
        let detector = SpikeDetector::new(settings.spike_threshold_w);
        let _ = STATE.set(Mutex::new(App {
            settings,
            autostart,
            sample: None,
            history: History::load(),
            detector,
            spikes: VecDeque::new(),
            peak_charge_mw: 0,
            ticks: 0,
            last_note: None,
            full_notified: false,
            low_notified: false,
            view: View::Main,
            range: Range::Day,
            pinned: false,
            strip: 0,
            layered: false,
            strip_click_suppress: false,
            flyout: 0,
            strip_parent: 0,
            strip_bounds: None,
            minute_sum_mw: 0,
            minute_count: 0,
            minute_temp_sum: 0.0,
            minute_temp_count: 0,
        }));

        let instance = GetModuleHandleW(None).unwrap_or_default();
        let procs: [(windows::core::PCWSTR, unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT); 2] = [
            (w!("ChargerWatchStrip"), strip_proc),
            (w!("ChargerWatchFlyout"), flyout_proc),
        ];
        for (index, (class, proc)) in procs.into_iter().enumerate() {
            let mut window_class = WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: instance.into(),
                lpszClassName: class,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                ..Default::default()
            };
            if index == 0 {
                // Strip class mirrors Wireless Battery's taskbar view class.
                window_class.hbrBackground = HBRUSH(GetStockObject(BLACK_BRUSH).0);
            } else {
                window_class.style = CS_HREDRAW | CS_VREDRAW;
            }
            let atom = RegisterClassW(&window_class);
            dbg_log(&format!("register[{index}] atom={atom}"));
        }

        let flyout = create_window(
            w!("ChargerWatchFlyout"),
            "ChargerWatch",
            WS_POPUP,
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            0,
            0,
            FLY_W,
            fly_height(View::Main),
        );
        lock().flyout = flyout.0 as usize;
        let _ = DwmSetWindowAttribute(
            flyout,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &DWMWCP_ROUND as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&DWMWCP_ROUND) as u32,
        );

        ensure_strip();
        {
            let strip = hwnd(lock().strip);
            if !strip.0.is_null() {
                let _ = Shell_NotifyIconW(NIM_ADD, &tray_data(strip, "ChargerWatch", None));
            }
        }
        tick();

        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            DispatchMessageW(&message);
        }
    }
}

fn fly_height(view: View) -> i32 {
    match view {
        View::Main => HEADER_H + MAIN_ROW_H * 5 + FOOTER_H,
        View::Settings => HEADER_H + SET_ROW_H * 6,
        View::Placement => HEADER_H + 34 + SET_ROW_H * 3,
        View::History(_) => HEADER_H + 36 + scaled(230, 96) + 56,
    }
}

unsafe fn create_window(
    class: windows::core::PCWSTR,
    title: &str,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> HWND {
    let instance = GetModuleHandleW(None).ok();
    let title_wide = wide(title);
    CreateWindowExW(
        ex_style,
        class,
        windows::core::PCWSTR(title_wide.as_ptr()),
        style,
        x,
        y,
        width,
        height,
        None,
        None,
        instance.map(|h| h.into()),
        None,
    )
    .unwrap_or_default()
}

fn copy_wide(dst: &mut [u16], text: &str) {
    let src = wide(text);
    let len = (src.len() - 1).min(dst.len() - 1);
    dst[..len].copy_from_slice(&src[..len]);
    dst[len] = 0;
}

fn tray_data(window: HWND, tip: &str, info: Option<(&str, &str)>) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: TRAY_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        ..Default::default()
    };
    data.hIcon = unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default();
    copy_wide(&mut data.szTip, tip);
    if let Some((title, body)) = info {
        data.uFlags |= NIF_INFO;
        data.dwInfoFlags = NIIF_INFO;
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, body);
    }
    data
}

// ---------- polling ----------

fn poll_and_apply(state: &mut App, sample: &Sample) -> Option<(String, String)> {
    if sample.charge_mw > state.peak_charge_mw {
        state.peak_charge_mw = sample.charge_mw;
    }
    let mut balloon: Option<(String, String)> = None;
    if let Some(spike) = state
        .detector
        .feed(sample.t_ms, sample.charge_mw, sample.ac_online)
    {
        state.spikes.push_front(spike.clone());
        while state.spikes.len() > 50 {
            state.spikes.pop_back();
        }
        let cooled = state
            .last_note
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(60));
        if state.settings.notify_spikes && cooled {
            balloon = Some((
                "Power spike".to_string(),
                format!(
                    "{} W (deviation {:+.1} W from {} W typical)",
                    telemetry::format_watts(spike.mw),
                    f64::from(spike.deviation_mw) / 1000.0,
                    telemetry::format_watts(spike.median_mw),
                ),
            ));
            state.last_note = Some(Instant::now());
        }
    }
    if sample.percent >= 100 && sample.ac_online && !state.full_notified {
        state.full_notified = true;
        balloon.get_or_insert_with(|| {
            (
                "Battery fully charged".to_string(),
                "You can unplug the charger now.".to_string(),
            )
        });
    }
    if sample.percent < 99 {
        state.full_notified = false;
    }
    if sample.percent <= 20 && !sample.ac_online && !state.low_notified {
        state.low_notified = true;
        balloon.get_or_insert_with(|| {
            (
                "Low battery".to_string(),
                format!("{}% remaining.", sample.percent),
            )
        });
    }
    if sample.percent >= 25 {
        state.low_notified = false;
    }
    state.history.push(sample);
    state.minute_sum_mw += i64::from(sample.charge_mw);
    state.minute_count += 1;
    if let Some(temp) = sample.temp_c {
        state.minute_temp_sum += temp;
        state.minute_temp_count += 1;
    }
    state.ticks += 1;
    if state.ticks % 60 == 0 {
        let count = state.minute_count.max(1);
        state.history.push_long(Point {
            t_ms: sample.t_ms,
            mw: (state.minute_sum_mw / i64::from(count)) as i32,
            temp_c: (state.minute_temp_count > 0)
                .then(|| state.minute_temp_sum / f64::from(state.minute_temp_count)),
            percent: sample.percent,
        });
        state.minute_sum_mw = 0;
        state.minute_count = 0;
        state.minute_temp_sum = 0.0;
        state.minute_temp_count = 0;
        state.history.save();
    }
    state.sample = Some(sample.clone());
    balloon
}

fn tick() {
    let sample = telemetry::poll_once();
    let (balloon, strip_hwnd, flyout_hwnd) = {
        let mut app = lock();
        let balloon = poll_and_apply(&mut app, &sample);
        (balloon, hwnd(app.strip), hwnd(app.flyout))
    };
    unsafe {
        if !strip_hwnd.0.is_null() {
            let tip = telemetry::strip_line(&sample);
            let _ = Shell_NotifyIconW(NIM_MODIFY, &tray_data(strip_hwnd, &tip, None));
            if let Some((title, body)) = &balloon {
                let _ =
                    Shell_NotifyIconW(NIM_MODIFY, &tray_data(strip_hwnd, &tip, Some((title, body))));
            }
        }
        ensure_strip();
        if !flyout_hwnd.0.is_null() && IsWindowVisible(flyout_hwnd).as_bool() {
            let _ = InvalidateRect(Some(flyout_hwnd), None, true.into());
        }
    }
}

// ---------- taskbar strip (embedded, layered) ----------

fn find_taskbar() -> Option<HWND> {
    unsafe { FindWindowW(w!("Shell_TrayWnd"), None).ok() }
}

fn measure_text(text: &str, dpi: i32, weight: i32) -> i32 {
    unsafe {
        let screen = GetDC(None);
        let font = make_font(-scaled(13, dpi), weight);
        let old = SelectObject(screen, font.into());
        let value: Vec<u16> = text.encode_utf16().collect();
        let mut extent = SIZE::default();
        let _ = GetTextExtentPoint32W(screen, &value, &mut extent);
        SelectObject(screen, old);
        let _ = DeleteObject(font.into());
        ReleaseDC(None, screen);
        extent.cx
    }
}

fn strip_tint(sample: &Sample, dark_glyphs: bool) -> [u8; 3] {
    if sample.charging() {
        [111, 224, 140]
    } else if sample.percent <= 25 && !sample.ac_online {
        RED
    } else if dark_glyphs {
        [18, 18, 18]
    } else {
        [255, 255, 255]
    }
}

fn dark_glyphs_for(taskbar: HWND, strip_screen: RECT) -> bool {
    unsafe {
        let mut bar = RECT::default();
        if GetWindowRect(taskbar, &mut bar).is_ok() {
            let mid_y = (bar.top + bar.bottom) / 2;
            let pad = ((bar.bottom - bar.top) / 6).max(4);
            let screen = GetDC(None);
            let mut samples = Vec::new();
            for point in [
                POINT { x: strip_screen.left - pad, y: mid_y },
                POINT { x: strip_screen.right + pad, y: mid_y },
                POINT { x: strip_screen.left - pad * 3, y: mid_y },
                POINT { x: strip_screen.right + pad * 3, y: mid_y },
            ] {
                if point.x < bar.left || point.x >= bar.right {
                    continue;
                }
                if point.x >= strip_screen.left && point.x < strip_screen.right {
                    continue;
                }
                let color = GetPixel(screen, point.x, point.y);
                if color.0 == u32::MAX {
                    continue;
                }
                let r = color.0 & 0xff;
                let g = (color.0 >> 8) & 0xff;
                let b = (color.0 >> 16) & 0xff;
                samples.push((299 * r + 587 * g + 114 * b) / 1000);
            }
            ReleaseDC(None, screen);
            if !samples.is_empty() {
                samples.sort_unstable();
                let lum = samples[samples.len() / 2];
                if lum >= 160 {
                    return true;
                }
                if lum <= 96 {
                    return false;
                }
            }
        }
        autostart::reg_get_dword(
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "SystemUsesLightTheme",
        ) == Some(1)
    }
}

fn premultiplied(alpha: u8, [red, green, blue]: [u8; 3]) -> u32 {
    let a = u32::from(alpha);
    let scale = |channel: u8| u32::from(channel) * a / 255;
    (a.max(1) << 24) | (scale(red) << 16) | (scale(green) << 8) | scale(blue)
}

fn render_strip(window: HWND, size: SIZE, dpi: i32, sample: &Sample, dark_glyphs: bool) -> bool {
    unsafe {
        let screen = GetDC(None);
        let memory = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
        let result = if let Ok(bitmap) = CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut data, None, 0) {
            let previous = SelectObject(memory, bitmap.into());
            let _ = PatBlt(memory, 0, 0, size.cx, size.cy, BLACKNESS);
            let font = make_font(-scaled(13, dpi), 600);
            let previous_font = SelectObject(memory, font.into());
            draw_strip_glyphs(memory, size, dpi, sample, COLORREF(0x00ff_ffff));

            let _ = GdiFlush();
            let tint = strip_tint(sample, dark_glyphs);
            let pixels =
                slice::from_raw_parts_mut(data.cast::<u32>(), (size.cx.max(0) * size.cy.max(0)) as usize);
            for pixel in pixels.iter_mut() {
                *pixel = premultiplied((*pixel & 255) as u8, tint);
            }
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let origin = POINT::default();
            let drawn = pixels.iter().any(|pixel| pixel >> 24 > 1);
            let shown = drawn
                && UpdateLayeredWindow(
                    window,
                    Some(screen),
                    None,
                    Some(&size),
                    Some(memory),
                    Some(&origin),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
                .is_ok();
            let _ = SelectObject(memory, previous_font);
            let _ = DeleteObject(font.into());
            let _ = SelectObject(memory, previous);
            let _ = DeleteObject(bitmap.into());
            shown
        } else {
            false
        };
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
        result
    }
}

/// Draws the battery glyph + strip text in `ink` on any DC (layered memory
/// DC with white ink, or a plain window DC with the tinted ink).
fn draw_strip_glyphs(hdc: HDC, size: SIZE, dpi: i32, sample: &Sample, ink: COLORREF) {
    unsafe {
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, ink);
        let s = |v: i32| scaled(v, dpi);
        let cy = size.cy / 2;
        let (gx, gw, gh) = (s(3), s(22), s(11));
        let gy = cy - gh / 2;
        let pen = CreatePen(PS_SOLID, 1, ink);
        let old_pen = SelectObject(hdc, pen.into());
        let brush = SelectObject(hdc, GetStockObject(NULL_BRUSH).into());
        let _ = Rectangle(hdc, gx, gy, gx + gw, gy + gh);
        SelectObject(hdc, brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(pen.into());
        let fill_w = (gw - s(4)) * sample.percent.clamp(0, 100) / 100;
        if fill_w > 0 {
            let fill_brush = CreateSolidBrush(ink);
            let old_brush = SelectObject(hdc, fill_brush.into());
            let _ = FillRect(
                hdc,
                &RECT { left: gx + s(2), top: gy + s(2), right: gx + s(2) + fill_w, bottom: gy + gh - s(2) },
                fill_brush,
            );
            SelectObject(hdc, old_brush);
            let _ = DeleteObject(fill_brush.into());
        }
        let nub_brush = CreateSolidBrush(ink);
        let _ = FillRect(
            hdc,
            &RECT { left: gx + gw, top: cy - s(3), right: gx + gw + s(2), bottom: cy + s(3) },
            nub_brush,
        );
        let _ = DeleteObject(nub_brush.into());
        if sample.charging() {
            let bolt_x = gx + gw + s(4);
            let bolt_y = cy - s(5);
            let points = [(3, 0), (0, 5), (3, 5), (1, 10), (7, 4), (4, 4), (6, 0)]
                .map(|(x, y)| POINT { x: bolt_x + s(x), y: bolt_y + s(y) });
            let brush = SelectObject(hdc, GetStockObject(WHITE_BRUSH));
            let pen = SelectObject(hdc, GetStockObject(NULL_PEN));
            let _ = Polygon(hdc, &points);
            let _ = SelectObject(hdc, pen);
            let _ = SelectObject(hdc, brush);
        }
        let value: Vec<u16> = telemetry::strip_line(sample).encode_utf16().collect();
        let _ = TextOutW(hdc, gx + gw + s(10), cy - s(7), &value);
    }
}

fn paint_strip_plain(window: HWND) {
    unsafe {
        let mut paint = PAINTSTRUCT::default();
        let hdc = BeginPaint(window, &mut paint);
        let mut client = RECT::default();
        let _ = GetClientRect(window, &mut client);
        let sample = lock().sample.clone().unwrap_or_default();
        let parent = GetParent(window).unwrap_or_default();
        let bounds = lock().strip_bounds.map(|(x, y, w, h)| RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        });
        let dark = bounds.map_or(false, |b| dark_glyphs_for(parent, b));
        let brush = CreateSolidBrush(if dark { rgb_arr([235, 235, 235]) } else { rgb_arr([24, 24, 24]) });
        FillRect(hdc, &client, brush);
        let _ = DeleteObject(brush.into());
        let dpi = GetDpiForWindow(window) as i32;
        let dpi = if dpi <= 0 { 96 } else { dpi };
        let font = make_font(-scaled(13, dpi), 600);
        let old_font = SelectObject(hdc, font.into());
        draw_strip_glyphs(
            hdc,
            SIZE { cx: client.right - client.left, cy: client.bottom - client.top },
            dpi,
            &sample,
            rgb_arr(strip_tint(&sample, dark)),
        );
        SelectObject(hdc, old_font);
        let _ = DeleteObject(font.into());
        EndPaint(window, &paint);
    }
}

/// Creates/repositions the embedded strip; hides it when placement is Off,
/// the strip is disabled, or the taskbar shape is unsupported (vertical).
fn ensure_strip() {
    unsafe {
        let Some(bar) = find_taskbar() else { return };
        let mut bar_rect = RECT::default();
        if GetWindowRect(bar, &mut bar_rect).is_err() {
            return;
        }
        let bar_w = bar_rect.right - bar_rect.left;
        let bar_h = bar_rect.bottom - bar_rect.top;

        let mut app = lock();
        let needs_create = app.strip == 0 || app.strip_parent != bar.0 as usize;
        if needs_create {
            if app.strip != 0 && !hwnd(app.strip).0.is_null() {
                let _ = DestroyWindow(hwnd(app.strip));
            }
            let instance = GetModuleHandleW(None).ok();
            let created = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("ChargerWatchStrip"),
                None,
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                instance.map(|h| h.into()),
                None,
            );
            let (created, layered) = match created {
                Ok(window) => (Ok(window), true),
                Err(error) => {
                    dbg_log(&format!(
                        "layered strip failed: {error:?} last={:?}",
                        error.code()
                    ));
                    (
                        CreateWindowExW(
                            WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                            w!("ChargerWatchStrip"),
                            None,
                            WS_POPUP,
                            0,
                            0,
                            1,
                            1,
                            None,
                            None,
                            instance.map(|h| h.into()),
                            None,
                        ),
                        false,
                    )
                }
            };
            match created {
                Ok(window) => {
                    dbg_log(&format!(
                        "strip created hwnd={:?} layered={layered}",
                        window.0
                    ));
                    app.strip = window.0 as usize;
                    app.layered = layered;
                    app.strip_parent = bar.0 as usize;
                    app.strip_bounds = None;
                    SetTimer(Some(window), TIMER_ID, 1000, None);
                }
                Err(error) => {
                    dbg_log(&format!("strip create failed: {error:?} code={:?}", error.code()));
                    return;
                }
            }
        }
        let strip = hwnd(app.strip);

        let placement = app.settings.placement;
        let show = app.settings.show_strip && placement != Placement::Off;
        let sample = app.sample.clone().unwrap_or_default();
        drop(app);

        if !show || bar_h > bar_w {
            let _ = ShowWindow(strip, SW_HIDE);
            lock().strip_bounds = None;
            return;
        }

        let dpi = GetDpiForWindow(bar) as i32;
        let dpi = if dpi <= 0 { 96 } else { dpi };
        let text = telemetry::strip_line(&sample);
        let width = scaled(20, dpi) + scaled(22, dpi) + scaled(16, dpi)
            + measure_text(&text, dpi, 600)
            + scaled(4, dpi);

        let x_screen = match placement {
            Placement::Left => bar_rect.left + scaled(52, dpi),
            Placement::Right => {
                let fallback = [w!("TrayNotifyWnd"), w!("ClockButton")]
                    .into_iter()
                    .find_map(|class| {
                        let child = FindWindowExW(Some(bar), None, class, None).ok()?;
                        let mut bounds = RECT::default();
                        GetWindowRect(child, &mut bounds).ok()?;
                        (bounds.left > bar_rect.left && bounds.left < bar_rect.right)
                            .then_some(bounds.left)
                    });
                let edge = fallback.unwrap_or(bar_rect.right - scaled(180, dpi));
                edge - width - scaled(4, dpi)
            }
            Placement::Off => unreachable!(),
        };
        if x_screen <= bar_rect.left + bar_w / 3 && placement == Placement::Right {
            let _ = ShowWindow(strip, SW_HIDE);
            return;
        }
        let bounds = (x_screen, bar_rect.top, width, bar_h);
        let dark = dark_glyphs_for(
            bar,
            RECT { left: x_screen, top: bar_rect.top, right: x_screen + width, bottom: bar_rect.bottom },
        );
        let size = SIZE { cx: width, cy: bar_h };
        let changed = lock().strip_bounds != Some(bounds);
        if changed {
            let _ = SetWindowPos(
                strip,
                Some(HWND_TOPMOST),
                x_screen,
                bar_rect.top,
                width,
                bar_h,
                SWP_NOACTIVATE,
            );
            lock().strip_bounds = Some(bounds);
        }
        let shown = if lock().layered {
            render_strip(strip, size, dpi, &sample, dark)
        } else {
            let _ = InvalidateRect(Some(strip), None, true.into());
            true
        };
        if shown {
            let _ = ShowWindow(strip, SW_SHOWNOACTIVATE);
        }
    }
}

// ---------- flyout ----------

fn fly_anchor_screen() -> RECT {
    let app = lock();
    if let Some((x, y, w, h)) = app.strip_bounds {
        return RECT { left: x, top: y, right: x + w, bottom: y + h };
    }
    // Fallback: bottom-right of the primary taskbar (tray area).
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    RECT { left: screen_w - 220, top: screen_h - 48, right: screen_w, bottom: screen_h }
}

fn position_flyout() {
    unsafe {
        let (flyout_hwnd, view, placement) = {
            let app = lock();
            (hwnd(app.flyout), app.view, app.settings.placement)
        };
        if flyout_hwnd.0.is_null() {
            return;
        }
        let height = fly_height(view);
        let anchor = fly_anchor_screen();
        let mut work = RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        };
        let monitor = MonitorFromWindow(anchor_monitor_owner(), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(monitor, &mut info.monitorInfo as *mut _).as_bool() {
            work = info.monitorInfo.rcWork;
        }
        let mut x = if placement == Placement::Left {
            anchor.left
        } else {
            anchor.right - FLY_W
        };
        x = x.clamp(work.left, (work.right - FLY_W).max(work.left));
        let bar_at_top = work.top == 0 && anchor.top < work.top + 8;
        let y = if bar_at_top { work.top } else { (work.bottom - height).max(work.top) };
        let _ = SetWindowPos(
            flyout_hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            FLY_W,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

fn anchor_monitor_owner() -> HWND {
    let strip = hwnd(lock().strip);
    if !strip.0.is_null() {
        strip
    } else {
        find_taskbar().unwrap_or_default()
    }
}

fn toggle_flyout() {
    let flyout_hwnd = hwnd(lock().flyout);
    unsafe {
        if flyout_hwnd.0.is_null() {
            dbg_log("toggle_flyout: flyout hwnd null");
            return;
        }
        if IsWindowVisible(flyout_hwnd).as_bool() {
            dbg_log("toggle_flyout: hide");
            let _ = ShowWindow(flyout_hwnd, SW_HIDE);
        } else {
            dbg_log("toggle_flyout: show");
            position_flyout();
            let _ = ShowWindow(flyout_hwnd, SW_SHOWNOACTIVATE);
            let _ = SetForegroundWindow(flyout_hwnd);
            dbg_log(&format!(
                "toggle_flyout: visible now={}",
                IsWindowVisible(flyout_hwnd).as_bool()
            ));
        }
    }
}

fn set_view(view: View) {
    {
        let mut app = lock();
        app.view = view;
    }
    let flyout_hwnd = hwnd(lock().flyout);
    unsafe {
        if !flyout_hwnd.0.is_null() && IsWindowVisible(flyout_hwnd).as_bool() {
            position_flyout();
            let _ = InvalidateRect(Some(flyout_hwnd), None, true.into());
        }
    }
}

fn view_height(view: View) -> i32 {
    fly_height(view)
}

fn handle_action(action: Action) {
    match action {
        Action::Pin => {
            lock().pinned = !lock().pinned;
        }
        Action::Back => {
            let next = match lock().view {
                View::History(_) => View::Main,
                View::Placement => View::Settings,
                _ => View::Main,
            };
            set_view(next);
            return;
        }
        Action::OpenHistory(metric) => set_view(View::History(metric)),
        Action::ToSettings => set_view(View::Settings),
        Action::Refresh => tick(),
        Action::Exit => {
            let (strip, flyout) = {
                let app = lock();
                (hwnd(app.strip), hwnd(app.flyout))
            };
            unsafe {
                if !flyout.0.is_null() {
                    let _ = DestroyWindow(flyout);
                }
                if !strip.0.is_null() {
                    let _ = DestroyWindow(strip);
                } else {
                    PostQuitMessage(0);
                }
            }
            return;
        }
        Action::SetPlacement(placement) => {
            let mut app = lock();
            app.settings.placement = placement;
            app.settings.save();
            drop(app);
            set_view(View::Settings);
            return;
        }
        Action::ToggleShowStrip => {
            let mut app = lock();
            app.settings.show_strip = !app.settings.show_strip;
            app.settings.save();
        }
        Action::ToggleAutostart => {
            let mut app = lock();
            if autostart::set_enabled(!app.autostart) {
                app.autostart = !app.autostart;
            }
        }
        Action::ToggleNotify => {
            let mut app = lock();
            app.settings.notify_spikes = !app.settings.notify_spikes;
            app.settings.save();
        }
        Action::CycleThreshold => {
            let mut app = lock();
            let options = [5.0, 10.0, 15.0, 25.0, 40.0];
            let next = options
                .iter()
                .copied()
                .find(|v| *v > app.settings.spike_threshold_w)
                .unwrap_or(options[0]);
            app.settings.spike_threshold_w = next;
            app.settings.save();
            app.detector = SpikeDetector::new(next);
        }
        Action::CycleAdapter => {
            let mut app = lock();
            let options = [0u32, 65, 90, 100, 120, 180, 240];
            let next = options
                .iter()
                .copied()
                .find(|v| *v > app.settings.adapter_watts)
                .unwrap_or(options[0]);
            app.settings.adapter_watts = next;
            app.settings.save();
        }
        Action::Tab(range) => {
            lock().range = range;
        }
    }
    let flyout_hwnd = hwnd(lock().flyout);
    unsafe {
        if !flyout_hwnd.0.is_null() && IsWindowVisible(flyout_hwnd).as_bool() {
            let _ = InvalidateRect(Some(flyout_hwnd), None, true.into());
        }
    }
}

// Layout rectangles shared by paint and hit-testing.
fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

fn pin_rect() -> RECT {
    rect(FLY_W - 68, 10, 52, 32)
}

fn main_row_rect(index: i32) -> RECT {
    rect(0, HEADER_H + index * MAIN_ROW_H, FLY_W, MAIN_ROW_H)
}

fn footer_rect(index: i32) -> RECT {
    let w = FLY_W / 3;
    rect(index * w, fly_height(View::Main) - FOOTER_H, w, FOOTER_H)
}

fn set_row_rect(index: i32) -> RECT {
    rect(0, HEADER_H + index * SET_ROW_H, FLY_W, SET_ROW_H)
}

fn tab_rect(index: i32) -> RECT {
    let pad = 16;
    let w = (FLY_W - pad * 2) / 3;
    rect(pad + index * w, HEADER_H + 6, w, 30)
}

fn hit_rows(view: View) -> Vec<(RECT, Action)> {
    let mut hits = Vec::new();
    match view {
        View::Main => {
            hits.push((pin_rect(), Action::Pin));
            for metric in [Metric::Power, Metric::Battery, Metric::Temperature] {
                let index = match metric {
                    Metric::Power => 0,
                    Metric::Battery => 1,
                    Metric::Temperature => 2,
                };
                hits.push((main_row_rect(index), Action::OpenHistory(metric)));
            }
            hits.push((main_row_rect(3), Action::OpenHistory(Metric::Power)));
            hits.push((footer_rect(0), Action::Refresh));
            hits.push((footer_rect(1), Action::ToSettings));
            hits.push((footer_rect(2), Action::Exit));
        }
        View::Settings => {
            hits.push((set_row_rect(0), Action::Back)); // placeholder replaced below
            hits.pop();
            hits.push((rect(8, 10, 64, 32), Action::Back));
            hits.push((set_row_rect(0), Action::ToSettings));
            // row 0 reopens placement view via special handling in click (see below)
            hits.push((set_row_rect(1), Action::ToggleShowStrip));
            hits.push((set_row_rect(2), Action::ToggleAutostart));
            hits.push((set_row_rect(3), Action::ToggleNotify));
            hits.push((set_row_rect(4), Action::CycleThreshold));
            hits.push((set_row_rect(5), Action::CycleAdapter));
        }
        View::Placement => {
            hits.push((rect(8, 10, 64, 32), Action::Back));
            for (i, placement) in [Placement::Left, Placement::Right, Placement::Off].into_iter().enumerate() {
                hits.push((set_row_rect(i as i32 + 1), Action::SetPlacement(placement)));
            }
        }
        View::History(_) => {
            hits.push((rect(8, 10, 64, 32), Action::Back));
            for (i, range) in [Range::Day, Range::Week, Range::Month].into_iter().enumerate() {
                hits.push((tab_rect(i as i32), Action::Tab(range)));
            }
        }
    }
    hits
}

fn make_font(height: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    }
}

struct Painter {
    hdc: HDC,
    fonts: Vec<HFONT>,
}

impl Painter {
    fn new(hdc: HDC) -> Self {
        Self { hdc, fonts: Vec::new() }
    }

    fn font(&mut self, px: i32, weight: i32) -> HFONT {
        let font = make_font(-px, weight);
        self.fonts.push(font);
        font
    }

    fn text(&self, x: i32, y: i32, text: &str, color_rgb: [u8; 3], font: HFONT) {
        unsafe {
            let old = SelectObject(self.hdc, font.into());
            SetBkMode(self.hdc, TRANSPARENT);
            SetTextColor(
                self.hdc,
                COLORREF(
                    u32::from(color_rgb[0])
                        | (u32::from(color_rgb[1]) << 8)
                        | (u32::from(color_rgb[2]) << 16),
                ),
            );
            let value: Vec<u16> = text.encode_utf16().collect();
            if !value.is_empty() {
                let _ = TextOutW(self.hdc, x, y, &value);
            }
            SelectObject(self.hdc, old);
        }
    }

    fn text_width(&self, text: &str, font: HFONT) -> i32 {
        unsafe {
            let old = SelectObject(self.hdc, font.into());
            let value: Vec<u16> = text.encode_utf16().collect();
            let mut extent = SIZE::default();
            let _ = GetTextExtentPoint32W(self.hdc, &value, &mut extent);
            SelectObject(self.hdc, old);
            extent.cx
        }
    }

    fn fill(&self, area: &RECT, rgb_value: u32) {
        unsafe {
            let brush = CreateSolidBrush(COLORREF(rgb_value));
            FillRect(self.hdc, area, brush);
            let _ = DeleteObject(brush.into());
        }
    }

    fn divider(&self, y: i32) {
        self.fill(&RECT { left: 0, top: y, right: FLY_W, bottom: y + 1 }, DIVIDER);
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        for font in &self.fonts {
            let _ = unsafe { DeleteObject((*font).into()) };
        }
    }
}

fn clock_text(t_ms: i64) -> String {
    let offset = unsafe {
        let local = GetLocalTime();
        let utc = GetSystemTime();
        let secs = |w: u16, m: u16, s: u16| i64::from(w) * 3600 + i64::from(m) * 60 + i64::from(s);
        let mut diff = secs(local.wHour, local.wMinute, local.wSecond)
            - secs(utc.wHour, utc.wMinute, utc.wSecond);
        if diff > 43_200 {
            diff -= 86_400;
        }
        if diff < -43_200 {
            diff += 86_400;
        }
        diff
    };
    let day_secs = (t_ms / 1000 + offset).rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", day_secs / 3600, (day_secs % 3600) / 60, day_secs % 60)
}

fn paint_header(painter: &Painter, title: &str, pinned: bool, fonts: (HFONT, HFONT)) {
    let (title_font, small_font) = fonts;
    painter.text(16, 14, title, [255, 255, 255], title_font);
    let pin = pin_rect();
    if pinned {
        painter.fill(&pin, CASCADE_BG);
    }
    let label = if pinned { "Unpin" } else { "Pin" };
    let w = painter.text_width(label, small_font);
    painter.text(
        pin.left + (52 - w) / 2,
        pin.top + 8,
        label,
        if pinned { ACCENT } else { [187, 187, 187] },
        small_font,
    );
    painter.divider(HEADER_H);
}

fn paint_footer(painter: &Painter, fonts: (HFONT, HFONT)) {
    let (_, small_font) = fonts;
    painter.divider(fly_height(View::Main) - FOOTER_H);
    for (i, label) in ["Refresh", "Settings", "Exit"].iter().enumerate() {
        let area = footer_rect(i as i32);
        let w = painter.text_width(label, small_font);
        painter.text(
            area.left + (area.right - area.left - w) / 2,
            area.top + 16,
            label,
            if *label == "Settings" { ACCENT } else { [187, 187, 187] },
            small_font,
        );
    }
}

fn paint_main(painter: &Painter, app: &App, fonts: (HFONT, HFONT, HFONT)) {
    let (title_font, value_font, small_font) = fonts;
    paint_header(painter, "ChargerWatch", app.pinned, (title_font, small_font));
    let sample = app.sample.clone().unwrap_or_default();
    let sign = if sample.charge_mw > 0 { "+" } else if sample.charge_mw < 0 { "-" } else { "" };
    let state = if sample.charging() {
        "Charging"
    } else if sample.discharging() {
        "Discharging"
    } else if sample.ac_online {
        "On AC"
    } else {
        "Idle"
    };
    let rows: [(i32, &str, String, String); 5] = [
        (
            0,
            "Power",
            format!("{}{} W", sign, telemetry::format_watts(sample.charge_mw)),
            state.to_string(),
        ),
        (
            1,
            "Battery",
            format!("{}%", sample.percent),
            sample
                .health_percent()
                .map(|h| format!("Health {h:.0}%"))
                .unwrap_or_default(),
        ),
        (
            2,
            "Temperature",
            sample
                .temp_c
                .map(|t| format!("{t:.1}°C"))
                .unwrap_or_else(|| "Not available".to_string()),
            if sample.temp_c.is_none() { "LibreHardwareMonitor".to_string() } else { String::new() },
        ),
        (
            3,
            "Charger",
            if app.settings.adapter_watts > 0 {
                format!("{} W adapter", app.settings.adapter_watts)
            } else if app.peak_charge_mw > 0 {
                format!("~{} W adapter", telemetry::format_watts(app.peak_charge_mw))
            } else {
                "Learning…".to_string()
            },
            if sample.ac_online { "Plugged in".to_string() } else { "Unplugged".to_string() },
        ),
        (
            4,
            "Last spike",
            app.spikes
                .front()
                .map(|s| format!("{:+.1} W", f64::from(s.deviation_mw) / 1000.0))
                .unwrap_or_else(|| "None".to_string()),
            app.spikes
                .front()
                .map(|s| clock_text(s.t_ms))
                .unwrap_or_default(),
        ),
    ];
    for (index, label, value, right) in &rows {
        let area = main_row_rect(*index);
        painter.text(16, area.top + 8, label, [136, 136, 136], small_font);
        painter.text(16, area.top + 28, value, [255, 255, 255], value_font);
        if !right.is_empty() {
            let w = painter.text_width(right, small_font);
            painter.text(
                area.right - 16 - w,
                area.top + 32,
                right,
                [136, 136, 136],
                small_font,
            );
        }
        if *index < 4 {
            painter.divider(area.bottom);
        }
    }
    paint_footer(painter, (title_font, small_font));
}

fn toggle_word(on: bool) -> &'static str {
    if on { "On" } else { "Off" }
}

fn paint_settings(painter: &Painter, app: &App, fonts: (HFONT, HFONT, HFONT)) {
    let (title_font, _value_font, small_font) = fonts;
    // Header with back handled by caller-independent layout: title + pin.
    paint_header(painter, "Settings", app.pinned, (title_font, small_font));
    let rows: [(&str, String); 6] = [
        ("Show widget on", format!("Primary · {}", app.settings.placement.label())),
        ("Show on the taskbar", toggle_word(app.settings.show_strip).to_string()),
        ("Start with Windows", toggle_word(app.autostart).to_string()),
        ("Spike alerts", toggle_word(app.settings.notify_spikes).to_string()),
        ("Spike threshold", format!("{:.0} W", app.settings.spike_threshold_w)),
        (
            "Adapter",
            if app.settings.adapter_watts == 0 {
                "Auto (learned)".to_string()
            } else {
                format!("{} W", app.settings.adapter_watts)
            },
        ),
    ];
    for (i, (label, value)) in rows.iter().enumerate() {
        let area = set_row_rect(i as i32);
        painter.text(16, area.top + 16, label, [255, 255, 255], small_font);
        let w = painter.text_width(value, small_font);
        painter.text(
            area.right - 16 - w,
            area.top + 16,
            value,
            ACCENT,
            small_font,
        );
        if i < 5 {
            painter.divider(area.bottom);
        }
    }
}

fn paint_placement(painter: &Painter, app: &App, fonts: (HFONT, HFONT, HFONT)) {
    let (title_font, _value_font, small_font) = fonts;
    painter.text(16, 14, "Show widget on", [255, 255, 255], title_font);
    painter.text(16, HEADER_H + 6, "Primary display", [136, 136, 136], small_font);
    painter.divider(HEADER_H);
    for (i, placement) in [Placement::Left, Placement::Right, Placement::Off].into_iter().enumerate() {
        let area = set_row_rect(i as i32 + 1);
        let selected = app.settings.placement == placement;
        painter.text(
            16,
            area.top + 16,
            placement.label(),
            if selected { ACCENT } else { [187, 187, 187] },
            small_font,
        );
        if selected {
            painter.text(area.right - 32, area.top + 16, "●", ACCENT, small_font);
        }
        painter.divider(area.bottom);
    }
}

fn metric_values(points: &[Point], metric: Metric) -> Vec<Option<f64>> {
    points
        .iter()
        .map(|p| match metric {
            Metric::Power => Some(f64::from(p.mw) / 1000.0),
            Metric::Battery => Some(f64::from(p.percent)),
            Metric::Temperature => p.temp_c,
        })
        .collect()
}

fn paint_history(painter: &Painter, app: &App, metric: Metric, fonts: (HFONT, HFONT, HFONT)) {
    let (title_font, _value_font, small_font) = fonts;
    let title = match metric {
        Metric::Power => "Power history",
        Metric::Battery => "Battery history",
        Metric::Temperature => "Temperature history",
    };
    painter.text(76, 14, title, [255, 255, 255], title_font);
    painter.text(16, 16, "< Back", [187, 187, 187], small_font);
    painter.divider(HEADER_H);

    for (i, label) in ["Day", "Week", "Month"].iter().enumerate() {
        let area = tab_rect(i as i32);
        let selected = app.range as u8 == i as u8;
        painter.fill(&area, if selected { CASCADE_BG } else { BG });
        let w = painter.text_width(label, small_font);
        painter.text(
            area.left + (area.right - area.left - w) / 2,
            area.top + 8,
            label,
            if selected { ACCENT } else { [136, 136, 136] },
            small_font,
        );
    }

    let now = app.sample.as_ref().map(|s| s.t_ms).unwrap_or(0);
    let points = match app.range {
        Range::Day => app.history.since(now.saturating_sub(24 * 60 * 60 * 1000)),
        Range::Week => app.history.long_since(now.saturating_sub(7 * 24 * 60 * 60 * 1000)),
        Range::Month => app.history.long_since(now.saturating_sub(30 * 24 * 60 * 60 * 1000)),
    };
    let values = metric_values(&points, metric);
    let present: Vec<f64> = values.iter().flatten().copied().collect();

    let chart = rect(16, HEADER_H + 44, FLY_W - 32, 230);
    painter.fill(&chart, BG);
    if present.is_empty() {
        painter.text(
            chart.left + 12,
            chart.top + 12,
            "No data in this range yet.",
            [136, 136, 136],
            small_font,
        );
    } else {
        let min_v = present.iter().copied().fold(f64::INFINITY, f64::min);
        let max_v = present.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let (lo, hi) = range_bounds(metric, min_v, max_v);
        // Grid lines at quartiles.
        for q in 0..=4 {
            let y = chart.top + (chart.bottom - chart.top) * q / 4;
            painter.fill(&RECT { left: chart.left, top: y, right: chart.right, bottom: y + 1 }, DIVIDER);
        }
        let color = match metric {
            Metric::Power => ACCENT,
            Metric::Battery => [119, 170, 255],
            Metric::Temperature => ORANGE,
        };
        unsafe {
            let pen = CreatePen(PS_SOLID, 2, rgb_arr(color));
            let old_pen = SelectObject(painter.hdc, pen.into());
            let mut started = false;
            let n = values.len();
            let step = (n / ((chart.right - chart.left) as usize).max(1)).max(1);
            for (i, value) in values.iter().enumerate().step_by(step) {
                let Some(v) = value else { continue };
                let x = chart.left + (i as i32 * (chart.right - chart.left)) / (n.saturating_sub(1).max(1) as i32);
                let frac = ((v - lo) / (hi - lo).max(f64::EPSILON)).clamp(0.0, 1.0);
                let y = chart.bottom - (frac * f64::from(chart.bottom - chart.top)) as i32;
                if started {
                    LineTo(painter.hdc, x, y);
                } else {
                    MoveToEx(painter.hdc, x, y, None);
                    started = true;
                }
            }
            SelectObject(painter.hdc, old_pen);
            let _ = DeleteObject(pen.into());
        }
        let avg = present.iter().sum::<f64>() / present.len() as f64;
        let (unit, fmt): (&str, fn(f64) -> String) = match metric {
            Metric::Power => ("W", |v| format!("{v:+.1} W")),
            Metric::Battery => ("%", |v| format!("{v:.0}%")),
            Metric::Temperature => ("°C", |v| format!("{v:.1}°C")),
        };
        let _ = unit;
        let current = present.last().copied().unwrap_or(avg);
        let stats = format!(
            "Now {}  ·  Min {}  ·  Avg {}  ·  Max {}",
            fmt(current),
            fmt(min_v),
            fmt(avg),
            fmt(max_v)
        );
        painter.text(chart.left, chart.bottom + 12, &stats, [187, 187, 187], small_font);
    }
}

fn range_bounds(metric: Metric, min_v: f64, max_v: f64) -> (f64, f64) {
    match metric {
        Metric::Battery => (0.0, 100.0),
        _ => {
            let pad = ((max_v - min_v) * 0.15).max(1.0);
            let mut lo = min_v - pad;
            let mut hi = max_v + pad;
            if matches!(metric, Metric::Power) {
                lo = lo.min(-1.0);
                hi = hi.max(1.0);
            }
            if (hi - lo).abs() < f64::EPSILON {
                hi = lo + 1.0;
            }
            (lo, hi)
        }
    }
}

fn rgb_arr([r, g, b]: [u8; 3]) -> COLORREF {
    COLORREF(u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16))
}

fn paint_flyout(window: HWND) {
    unsafe {
        let mut paint = PAINTSTRUCT::default();
        let hdc = BeginPaint(window, &mut paint);
        let (view, snapshot) = {
            let app = lock();
            let view = app.view;
            let snapshot = (
                app.sample.clone(),
                app.settings.clone(),
                app.autostart,
                app.pinned,
                app.range,
                app.peak_charge_mw,
                app.spikes.iter().cloned().collect::<Vec<_>>(),
            );
            (view, snapshot)
        };
        let (sample, settings, autostart_flag, pinned, range, peak, spikes) = snapshot;
        let client = RECT { left: 0, top: 0, right: FLY_W, bottom: fly_height(view) };
        let mut painter = Painter::new(hdc);
        painter.fill(&client, BG);
        let frame_brush = CreateSolidBrush(COLORREF(BORDER));
        FrameRect(hdc, &client, frame_brush);
        let _ = DeleteObject(frame_brush.into());

        let dpi = GetDpiForWindow(window) as i32;
        let dpi = if dpi <= 0 { 96 } else { dpi };
        let title_font = painter.font(scaled(15, dpi), 600);
        let value_font = painter.font(scaled(17, dpi), 600);
        let small_font = painter.font(scaled(12, dpi), 400);
        let fonts = (title_font, value_font, small_font);

        // Lightweight stand-in App view for paint helpers.
        let stand_in = AppView {
            sample: &sample,
            settings: &settings,
            autostart: autostart_flag,
            pinned,
            range,
            peak_charge_mw: peak,
            spikes: &spikes,
            history: None,
        };
        match view {
            View::Main => paint_main_view(&painter, &stand_in, fonts),
            View::Settings => paint_settings_view(&painter, &stand_in, fonts),
            View::Placement => paint_placement_view(&painter, &stand_in, fonts),
            View::History(metric) => {
                let points = {
                    let app = lock();
                    let now = app.sample.as_ref().map(|s| s.t_ms).unwrap_or(0);
                    match range {
                        Range::Day => app.history.since(now.saturating_sub(24 * 60 * 60 * 1000)),
                        Range::Week => app.history.long_since(now.saturating_sub(7 * 24 * 60 * 60 * 1000)),
                        Range::Month => {
                            app.history.long_since(now.saturating_sub(30 * 24 * 60 * 60 * 1000))
                        }
                    }
                };
                paint_history_view(&painter, &stand_in, metric, &points, fonts);
            }
        }
        drop(painter);
        EndPaint(window, &paint);
    }
}

struct AppView<'a> {
    sample: &'a Option<Sample>,
    settings: &'a Settings,
    autostart: bool,
    pinned: bool,
    range: Range,
    peak_charge_mw: i32,
    spikes: &'a [SpikeEvent],
    history: Option<()>,
}

fn paint_main_view(painter: &Painter, view: &AppView, fonts: (HFONT, HFONT, HFONT)) {
    let (title_font, value_font, small_font) = fonts;
    paint_header(painter, "ChargerWatch", view.pinned, (title_font, small_font));
    let sample = view.sample.clone().unwrap_or_default();
    let sign = if sample.charge_mw > 0 { "+" } else if sample.charge_mw < 0 { "-" } else { "" };
    let state = if sample.charging() {
        "Charging"
    } else if sample.discharging() {
        "Discharging"
    } else if sample.ac_online {
        "On AC"
    } else {
        "Idle"
    };
    let rows: [(&str, String, String); 5] = [
        ("Power", format!("{}{} W", sign, telemetry::format_watts(sample.charge_mw)), state.to_string()),
        (
            "Battery",
            format!("{}%", sample.percent),
            sample.health_percent().map(|h| format!("Health {h:.0}%")).unwrap_or_default(),
        ),
        (
            "Temperature",
            sample.temp_c.map(|t| format!("{t:.1}°C")).unwrap_or_else(|| "Not available".to_string()),
            if sample.temp_c.is_none() { "LibreHardwareMonitor".to_string() } else { String::new() },
        ),
        (
            "Charger",
            if view.settings.adapter_watts > 0 {
                format!("{} W adapter", view.settings.adapter_watts)
            } else if view.peak_charge_mw > 0 {
                format!("~{} W adapter", telemetry::format_watts(view.peak_charge_mw))
            } else {
                "Learning…".to_string()
            },
            if sample.ac_online { "Plugged in".to_string() } else { "Unplugged".to_string() },
        ),
        (
            "Last spike",
            view.spikes.first().map(|s| format!("{:+.1} W", f64::from(s.deviation_mw) / 1000.0)).unwrap_or_else(|| "None".to_string()),
            view.spikes.first().map(|s| clock_text(s.t_ms)).unwrap_or_default(),
        ),
    ];
    for (index, (label, value, right)) in rows.iter().enumerate() {
        let area = main_row_rect(index as i32);
        painter.text(16, area.top + 8, label, [136, 136, 136], small_font);
        painter.text(16, area.top + 28, value, [255, 255, 255], value_font);
        if !right.is_empty() {
            let w = painter.text_width(right, small_font);
            painter.text(area.right - 16 - w, area.top + 32, right, [136, 136, 136], small_font);
        }
        if index < 4 {
            painter.divider(area.bottom);
        }
    }
    paint_footer(painter, (title_font, small_font));
}

fn paint_settings_view(painter: &Painter, view: &AppView, fonts: (HFONT, HFONT, HFONT)) {
    let (title_font, _value_font, small_font) = fonts;
    painter.text(76, 16, "Settings", [255, 255, 255], title_font);
    painter.text(16, 16, "< Back", [187, 187, 187], small_font);
    painter.divider(HEADER_H);
    let rows: [(&str, String); 6] = [
        ("Show widget on", format!("Primary · {}", view.settings.placement.label())),
        ("Show on the taskbar", toggle_word(view.settings.show_strip).to_string()),
        ("Start with Windows", toggle_word(view.autostart).to_string()),
        ("Spike alerts", toggle_word(view.settings.notify_spikes).to_string()),
        ("Spike threshold", format!("{:.0} W", view.settings.spike_threshold_w)),
        (
            "Adapter",
            if view.settings.adapter_watts == 0 {
                "Auto (learned)".to_string()
            } else {
                format!("{} W", view.settings.adapter_watts)
            },
        ),
    ];
    for (i, (label, value)) in rows.iter().enumerate() {
        let area = set_row_rect(i as i32);
        painter.text(16, area.top + 16, label, [255, 255, 255], small_font);
        let w = painter.text_width(value, small_font);
        painter.text(area.right - 16 - w, area.top + 16, value, ACCENT, small_font);
        if i < 5 {
            painter.divider(area.bottom);
        }
    }
}

fn paint_placement_view(painter: &Painter, view: &AppView, fonts: (HFONT, HFONT, HFONT)) {
    let (title_font, _value_font, small_font) = fonts;
    painter.text(76, 14, "Show widget on", [255, 255, 255], title_font);
    painter.text(16, 16, "< Back", [187, 187, 187], small_font);
    painter.text(16, HEADER_H + 8, "Primary display", [136, 136, 136], small_font);
    painter.divider(HEADER_H);
    for (i, placement) in [Placement::Left, Placement::Right, Placement::Off].into_iter().enumerate() {
        let area = set_row_rect(i as i32 + 1);
        let selected = view.settings.placement == placement;
        painter.text(
            16,
            area.top + 16,
            placement.label(),
            if selected { ACCENT } else { [187, 187, 187] },
            small_font,
        );
        if selected {
            painter.text(area.right - 32, area.top + 16, "●", ACCENT, small_font);
        }
        painter.divider(area.bottom);
    }
}

fn paint_history_view(
    painter: &Painter,
    view: &AppView,
    metric: Metric,
    points: &[Point],
    fonts: (HFONT, HFONT, HFONT),
) {
    let (title_font, _value_font, small_font) = fonts;
    let title = match metric {
        Metric::Power => "Power history",
        Metric::Battery => "Battery history",
        Metric::Temperature => "Temperature history",
    };
    painter.text(76, 14, title, [255, 255, 255], title_font);
    painter.text(16, 16, "< Back", [187, 187, 187], small_font);
    painter.divider(HEADER_H);
    for (i, label) in ["Day", "Week", "Month"].iter().enumerate() {
        let area = tab_rect(i as i32);
        let selected = view.range as u8 == i as u8;
        painter.fill(&area, if selected { CASCADE_BG } else { BG });
        let w = painter.text_width(label, small_font);
        painter.text(
            area.left + (area.right - area.left - w) / 2,
            area.top + 8,
            label,
            if selected { ACCENT } else { [136, 136, 136] },
            small_font,
        );
    }
    let values = metric_values(points, metric);
    let present: Vec<f64> = values.iter().flatten().copied().collect();
    let chart = rect(16, HEADER_H + 44, FLY_W - 32, 230);
    painter.fill(&chart, BG);
    if present.is_empty() {
        painter.text(
            chart.left + 12,
            chart.top + 12,
            "No data in this range yet.",
            [136, 136, 136],
            small_font,
        );
        return;
    }
    let min_v = present.iter().copied().fold(f64::INFINITY, f64::min);
    let max_v = present.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let (lo, hi) = range_bounds(metric, min_v, max_v);
    for q in 0..=4 {
        let y = chart.top + (chart.bottom - chart.top) * q / 4;
        painter.fill(&RECT { left: chart.left, top: y, right: chart.right, bottom: y + 1 }, DIVIDER);
    }
    let color = match metric {
        Metric::Power => ACCENT,
        Metric::Battery => [119, 170, 255],
        Metric::Temperature => ORANGE,
    };
    unsafe {
        let pen = CreatePen(PS_SOLID, 2, rgb_arr(color));
        let old_pen = SelectObject(painter.hdc, pen.into());
        let mut started = false;
        let n = values.len();
        let step = (n / ((chart.right - chart.left) as usize).max(1)).max(1);
        for (i, value) in values.iter().enumerate().step_by(step) {
            let Some(v) = value else { continue };
            let x = chart.left + (i as i32 * (chart.right - chart.left)) / (n.saturating_sub(1).max(1) as i32);
            let frac = ((v - lo) / (hi - lo).max(f64::EPSILON)).clamp(0.0, 1.0);
            let y = chart.bottom - (frac * f64::from(chart.bottom - chart.top)) as i32;
            if started {
                LineTo(painter.hdc, x, y);
            } else {
                MoveToEx(painter.hdc, x, y, None);
                started = true;
            }
        }
        SelectObject(painter.hdc, old_pen);
        let _ = DeleteObject(pen.into());
    }
    let avg = present.iter().sum::<f64>() / present.len() as f64;
    let fmt = |v: f64| match metric {
        Metric::Power => format!("{v:+.1} W"),
        Metric::Battery => format!("{v:.0}%"),
        Metric::Temperature => format!("{v:.1}°C"),
    };
    let current = present.last().copied().unwrap_or(avg);
    let stats = format!(
        "Now {}  ·  Min {}  ·  Avg {}  ·  Max {}",
        fmt(current),
        fmt(min_v),
        fmt(avg),
        fmt(max_v)
    );
    painter.text(chart.left, chart.bottom + 12, &stats, [187, 187, 187], small_font);
}

// ---------- window procs ----------

unsafe extern "system" fn strip_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CREATE => {
            SetTimer(Some(window), TIMER_ID, 1000, None);
            LRESULT(0)
        }
        WM_TIMER => {
            tick();
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            if lock().layered {
                let mut paint = PAINTSTRUCT::default();
                let _hdc = BeginPaint(window, &mut paint);
                EndPaint(window, &paint);
            } else {
                paint_strip_plain(window);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            dbg_log("strip LBUTTONDOWN");
            toggle_flyout();
            lock().strip_click_suppress = true;
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // The down already toggled; ignore the matching up.
            if lock().strip_click_suppress {
                lock().strip_click_suppress = false;
                return LRESULT(0);
            }
            toggle_flyout();
            LRESULT(0)
        }
        WM_TRAY => {
            match lparam.0 as u32 {
                WM_LBUTTONUP => toggle_flyout(),
                WM_RBUTTONUP => show_exit_menu(window),
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            if wparam.0 & 0xFFFF == MENU_EXIT_ID {
                exit_app();
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            KillTimer(Some(window), TIMER_ID);
            let data = tray_data(window, "ChargerWatch", None);
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            lock().history.save();
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(window, message, wparam, lparam),
    }
}

unsafe extern "system" fn flyout_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_PAINT => {
            paint_flyout(window);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i32;
            let view = lock().view;
            for (area, action) in hit_rows(view) {
                if x >= area.left && x < area.right && y >= area.top && y < area.bottom {
                    if matches!(view, View::Settings) && area == set_row_rect(0) {
                        set_view(View::Placement);
                    } else {
                        handle_action(action);
                    }
                    break;
                }
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            dbg_log(&format!("flyout WM_ACTIVATE wparam={}", wparam.0 & 0xFFFF));
            if wparam.0 & 0xFFFF == WA_INACTIVE as usize && !lock().pinned {
                let _ = ShowWindow(window, SW_HIDE);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = ShowWindow(window, SW_HIDE);
            LRESULT(0)
        }
        _ => DefWindowProcW(window, message, wparam, lparam),
    }
}

fn exit_app() {
    let (strip, flyout) = {
        let app = lock();
        (hwnd(app.strip), hwnd(app.flyout))
    };
    unsafe {
        if !flyout.0.is_null() {
            let _ = DestroyWindow(flyout);
        }
        if !strip.0.is_null() {
            let _ = DestroyWindow(strip);
        } else {
            PostQuitMessage(0);
        }
    }
}

fn show_exit_menu(strip: HWND) {
    unsafe {
        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        if let Ok(menu) = CreatePopupMenu() {
            let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT_ID, w!("Exit"));
            let _ = SetForegroundWindow(strip);
            let _ = TrackPopupMenu(
                menu,
                TPM_BOTTOMALIGN | TPM_LEFTBUTTON,
                point.x,
                point.y,
                None,
                strip,
                None,
            );
            let _ = DestroyMenu(menu);
        }
    }
}
