#![windows_subsystem = "windows"]
//! ChargerWatch: laptop charger/battery telemetry in a taskbar strip.
//! Shows signed charge rate (W), battery %, and temperature when the laptop
//! exposes it; the detail window adds capacities/health, ETA, a power chart,
//! and recent power spikes. Polls once per second.

mod history;
mod settings;
mod spikes;
mod telemetry;

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    COLORREF, ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use history::History;
use settings::Settings;
use spikes::{SpikeDetector, SpikeEvent};
use telemetry::Sample;

const WM_TRAY: u32 = WM_APP + 1;
const TIMER_ID: usize = 1;
const MENU_EXIT_ID: usize = 1001;
const TRAY_ID: u32 = 1;
const STRIP_W: i32 = 300;
const STRIP_H: i32 = 30;
const DETAIL_W: i32 = 540;
const DETAIL_H: i32 = 430;

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((u32::from(r)) | (u32::from(g) << 8) | (u32::from(b) << 16))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

struct App {
    settings: Settings,
    sample: Option<Sample>,
    history: History,
    detector: SpikeDetector,
    spikes: VecDeque<SpikeEvent>,
    peak_charge_mw: i32,
    ticks: u64,
    last_note: Option<Instant>,
    full_notified: bool,
    low_notified: bool,
    // Stored as usize: HWND is not Send in windows 0.62.
    strip: usize,
    detail: usize,
}

fn hwnd(value: usize) -> HWND {
    HWND(value as *mut core::ffi::c_void)
}

static STATE: OnceLock<Mutex<App>> = OnceLock::new();

fn lock() -> std::sync::MutexGuard<'static, App> {
    STATE
        .get()
        .expect("state initialized in main")
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn main() {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
        let _mutex = CreateMutexW(None, false.into(), w!("ChargerWatchSingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }

        let settings = Settings::load();
        let detector = SpikeDetector::new(settings.spike_threshold_w);
        let _ = STATE.set(Mutex::new(App {
            settings,
            sample: None,
            history: History::load(),
            detector,
            spikes: VecDeque::new(),
            peak_charge_mw: 0,
            ticks: 0,
            last_note: None,
            full_notified: false,
            low_notified: false,
            strip: 0,
            detail: 0,
        }));

        let instance = GetModuleHandleW(None).unwrap_or_default();
        let strip_class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(strip_proc),
            hInstance: instance.into(),
            lpszClassName: w!("ChargerWatchStrip"),
            ..Default::default()
        };
        RegisterClassW(&strip_class);
        let detail_class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(detail_proc),
            hInstance: instance.into(),
            lpszClassName: w!("ChargerWatchDetail"),
            ..Default::default()
        };
        RegisterClassW(&detail_class);

        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        let strip = create_window(
            w!("ChargerWatchStrip"),
            "ChargerWatch",
            WS_POPUP | WS_VISIBLE,
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            screen_w - STRIP_W - 8,
            screen_h - STRIP_H - 48,
            STRIP_W,
            STRIP_H,
        );
        let detail = create_window(
            w!("ChargerWatchDetail"),
            "ChargerWatch",
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            WINDOW_EX_STYLE::default(),
            (screen_w - DETAIL_W) / 2,
            80,
            DETAIL_W,
            DETAIL_H,
        );
        {
            let mut app = lock();
            app.strip = strip.0 as usize;
            app.detail = detail.0 as usize;
        }

        let _ = Shell_NotifyIconW(NIM_ADD, &tray_data(strip, "ChargerWatch", None));
        tick(strip);
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            DispatchMessageW(&message);
        }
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
    // Window titles are copied by the system during creation.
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
    state.ticks += 1;
    if state.ticks % 60 == 0 {
        state.history.save();
    }
    state.sample = Some(sample.clone());
    balloon
}

fn tick(strip: HWND) {
    let sample = telemetry::poll_once();
    let balloon = {
        let mut app = lock();
        poll_and_apply(&mut app, &sample)
    };
    unsafe {
        let tip = telemetry::strip_line(&sample);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &tray_data(strip, &tip, None));
        if let Some((title, body)) = &balloon {
            let _ = Shell_NotifyIconW(
                NIM_MODIFY,
                &tray_data(strip, &tip, Some((title, body))),
            );
        }
        let _ = InvalidateRect(Some(strip), None, true.into());
        let detail = hwnd(lock().detail);
        if IsWindowVisible(detail).as_bool() {
            let _ = InvalidateRect(Some(detail), None, true.into());
        }
    }
}

fn toggle_detail() {
    let detail = hwnd(lock().detail);
    unsafe {
        if IsWindowVisible(detail).as_bool() {
            let _ = ShowWindow(detail, SW_HIDE);
        } else {
            let _ = ShowWindow(detail, SW_SHOW);
            let _ = SetForegroundWindow(detail);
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
            tick(window);
            LRESULT(0)
        }
        WM_PAINT => {
            paint_strip(window);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_LBUTTONUP => {
            toggle_detail();
            LRESULT(0)
        }
        WM_TRAY => {
            match lparam.0 as u32 {
                WM_LBUTTONUP => toggle_detail(),
                WM_RBUTTONUP => show_exit_menu(window),
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            if wparam.0 & 0xFFFF == MENU_EXIT_ID {
                PostQuitMessage(0);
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

unsafe extern "system" fn detail_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_PAINT => {
            paint_detail(window);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_CLOSE => {
            let _ = ShowWindow(window, SW_HIDE);
            LRESULT(0)
        }
        _ => DefWindowProcW(window, message, wparam, lparam),
    }
}

fn font(weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -16,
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

fn fill(hdc: HDC, rect: &RECT, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(hdc, rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

fn paint_strip(window: HWND) {
    unsafe {
        let mut paint = PAINTSTRUCT::default();
        let hdc = BeginPaint(window, &mut paint);
        let rect = RECT { left: 0, top: 0, right: STRIP_W, bottom: STRIP_H };
        fill(hdc, &rect, rgb(18, 18, 24));

        let sample = lock().sample.clone().unwrap_or_default();
        let charging = sample.charging();
        let color = if sample.percent <= 20 && !sample.ac_online {
            rgb(255, 107, 107)
        } else if charging {
            rgb(80, 220, 140)
        } else {
            rgb(240, 240, 240)
        };
        let text = telemetry::strip_line(&sample);
        let wide_text = wide(&text);
        let font = font(600);
        let old_font = SelectObject(hdc, font.into());
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, color);
        TextOutW(hdc, 10, 7, &wide_text[..wide_text.len() - 1]);
        SelectObject(hdc, old_font);
        let _ = DeleteObject(font.into());
        EndPaint(window, &paint);
    }
}

fn clock_text(t_ms: i64) -> String {
    // Local offset derived from the difference between local and UTC clocks.
    let offset = unsafe {
        let local = GetLocalTime();
        let utc = GetSystemTime();
        let secs = |t: &SYSTEMTIME| i64::from(t.wHour) * 3600 + i64::from(t.wMinute) * 60 + i64::from(t.wSecond);
        let mut diff = secs(&local) - secs(&utc);
        if diff > 43_200 { diff -= 86_400; }
        if diff < -43_200 { diff += 86_400; }
        diff
    };
    let day_secs = (t_ms / 1000 + offset).rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", day_secs / 3600, (day_secs % 3600) / 60, day_secs % 60)
}

fn detail_lines(app: &App) -> Vec<String> {
    let Some(sample) = &app.sample else {
        return vec!["Waiting for first reading…".to_string()];
    };
    let state = if sample.charging() {
        "charging"
    } else if sample.discharging() {
        "discharging"
    } else if sample.ac_online {
        "on AC, idle"
    } else {
        "idle"
    };
    let sign = if sample.charge_mw > 0 { "+" } else if sample.charge_mw < 0 { "-" } else { "" };
    let mut lines = vec![
        format!(
            "Battery: {}% · {} {}{} W",
            sample.percent,
            state,
            sign,
            telemetry::format_watts(sample.charge_mw)
        ),
        match (sample.remaining_mwh, sample.full_mwh, sample.design_mwh) {
            (Some(rem), Some(full), Some(design)) => {
                format!("Remaining {rem} mWh · Full {full} mWh · Design {design} mWh")
            }
            (Some(rem), _, _) => format!("Remaining {rem} mWh"),
            _ => "Capacity data unavailable".to_string(),
        },
    ];
    if let Some(health) = sample.health_percent() {
        lines.push(format!("Battery health: {health:.0}% of design capacity"));
    }
    if let Some(eta) = sample.eta_minutes() {
        let what = if sample.charging() { "to full" } else { "remaining" };
        lines.push(format!("Estimate: {} {what}", telemetry::format_eta(eta)));
    }
    let adapter = if app.settings.adapter_watts > 0 {
        format!("{} W", app.settings.adapter_watts)
    } else if app.peak_charge_mw > 0 {
        format!("~{} W (learned peak)", telemetry::format_watts(app.peak_charge_mw))
    } else {
        "unknown yet — charge once to learn".to_string()
    };
    lines.push(format!("Charger: {} · adapter {adapter}", if sample.ac_online { "plugged in" } else { "unplugged" }));
    lines.push(match sample.temp_c {
        Some(temp) => format!("Temperature: {temp:.1}°C"),
        None => "Temperature: not exposed by this laptop (run LibreHardwareMonitor for sensors)".to_string(),
    });
    lines.push(String::new());
    lines.push("Recent power spikes:".to_string());
    if app.spikes.is_empty() {
        lines.push("  none recorded yet".to_string());
    } else {
        for spike in app.spikes.iter().take(5) {
            lines.push(format!(
                "  {}  {:+.1} W deviation (typical {} W)",
                clock_text(spike.t_ms),
                f64::from(spike.deviation_mw) / 1000.0,
                telemetry::format_watts(spike.median_mw),
            ));
        }
    }
    lines
}

fn paint_detail(window: HWND) {
    unsafe {
        let mut paint = PAINTSTRUCT::default();
        let hdc = BeginPaint(window, &mut paint);
        let (lines, points, spikes) = {
            let app = lock();
            (
                detail_lines(&app),
                app.history.recent(600),
                app.spikes.iter().cloned().collect::<Vec<_>>(),
            )
        };

        let client = RECT { left: 0, top: 0, right: DETAIL_W, bottom: DETAIL_H };
        fill(hdc, &client, rgb(250, 250, 250));

        let font = font(400);
        let old_font = SelectObject(hdc, font.into());
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, rgb(24, 24, 28));
        let mut y = 10;
        for line in &lines {
            let wide_line = wide(line);
            if wide_line.len() > 1 {
                TextOutW(hdc, 12, y, &wide_line[..wide_line.len() - 1]);
            }
            y += 19;
        }

        // Power chart (last 10 minutes of 1 s samples).
        let chart = RECT { left: 12, top: 196, right: DETAIL_W - 24, bottom: DETAIL_H - 36 };
        fill(hdc, &chart, rgb(240, 240, 240));
        let frame_brush = CreateSolidBrush(rgb(120, 120, 120));
        FrameRect(hdc, &chart, frame_brush);
        let _ = DeleteObject(frame_brush.into());
        let chart_h = chart.bottom - chart.top;
        let zero_y = chart.top + chart_h / 2;
        let pen = CreatePen(PS_SOLID, 1, rgb(180, 180, 180));
        let old_pen = SelectObject(hdc, pen.into());
        MoveToEx(hdc, chart.left, zero_y, None);
        LineTo(hdc, chart.right, zero_y);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(pen.into());

        if points.len() >= 2 {
            let max_abs = points
                .iter()
                .map(|p| p.mw.abs())
                .max()
                .unwrap_or(1000)
                .max(1000);
            let width = chart.right - chart.left - 1;
            let bar_brush = CreateSolidBrush(rgb(30, 110, 220));
            for (i, point) in points.iter().enumerate() {
                let x = chart.left + (i as i32 * width) / ((points.len() - 1) as i32);
                let scaled = (i64::from(point.mw) * i64::from(chart_h / 2 - 4)) / i64::from(max_abs);
                let (top, bottom) = if scaled >= 0 {
                    (zero_y - scaled as i32, zero_y)
                } else {
                    (zero_y, zero_y - scaled as i32)
                };
                let rect = RECT { left: x, top: top.min(bottom), right: x + 1, bottom: bottom.max(top).max(top + 1) };
                FillRect(hdc, &rect, bar_brush);
            }
            let _ = DeleteObject(bar_brush.into());

            let spike_brush = CreateSolidBrush(rgb(220, 40, 40));
            let first_t = points.first().map(|p| p.t_ms).unwrap_or(0);
            let last_t = points.last().map(|p| p.t_ms).unwrap_or(1);
            for spike in &spikes {
                if spike.t_ms < first_t || spike.t_ms > last_t {
                    continue;
                }
                let frac = (spike.t_ms - first_t) as f64 / (last_t - first_t).max(1) as f64;
                let x = chart.left + (frac * f64::from(width)) as i32;
                FillRect(
                    hdc,
                    &RECT { left: x, top: chart.top, right: x + 1, bottom: chart.bottom },
                    spike_brush,
                );
            }
            let _ = DeleteObject(spike_brush.into());
        }

        SelectObject(hdc, old_font);
        let _ = DeleteObject(font.into());
        EndPaint(window, &paint);
    }
}
