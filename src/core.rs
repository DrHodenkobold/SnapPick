//! The always-on core process: hidden message window, tray icon, hotkeys, floating button,
//! toast/flash feedback and the screenshot pipeline. It has no dependency on Explorer being
//! alive (the tray icon re-registers itself when the taskbar is recreated) and no dependency
//! on the settings UI, which is a separate process.

use crate::ai;
use crate::capture::{self, WinInfo};
use crate::config::{log, ButtonStyle, Config};
use crate::markdown::{self, Cmd, Measure, RectKind};
use crate::input::{self, WM_ANSWER_TOGGLE, WM_ASK, WM_SHOOT, WM_TOGGLE};
use crate::watchdog;
use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, Ordering};
use std::sync::Mutex;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::ExitProcess;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_RELOAD: u32 = WM_APP + 1;
const WM_FEEDBACK: u32 = WM_APP + 4;
const WM_ANSWER: u32 = WM_APP + 6;
const WM_TRAY: u32 = WM_APP + 10;

const ID_OPEN: usize = 1;
const ID_TOGGLE: usize = 2;
const ID_SHOOT: usize = 3;
const ID_QUIT: usize = 4;
const ID_ASK: usize = 5;
const ID_ANSWER: usize = 6;

const TIMER_HOUSEKEEPING: usize = 1;
const TIMER_TOAST: usize = 3;
const TIMER_FLASH: usize = 4;
const TIMER_ANSWER: usize = 5;
const TIMER_RAISE: usize = 6;
const TIMER_FOLLOW: usize = 7;

/// Core window handle, readable from any thread (the capture thread posts feedback to it).
static CORE_HWND: AtomicIsize = AtomicIsize::new(0);
static BTN_PX: AtomicI32 = AtomicI32::new(36);
static DPI: AtomicU32 = AtomicU32::new(96);
/// True while a request to Claude is in flight (one at a time).
static ASKING: AtomicBool = AtomicBool::new(false);

/// Button diameter in physical pixels (36 dip, scaled for the system DPI).
fn btn_size() -> i32 {
    BTN_PX.load(Ordering::Relaxed)
}

struct Feedback {
    text: String,
    ok: bool,
    rect: Option<RECT>,
    /// No sound, and the toast stays up until the answer replaces it ("Asking Claude...").
    silent: bool,
}
static FEEDBACK: Mutex<Option<Feedback>> = Mutex::new(None);
static ANSWER: Mutex<Option<(String, bool)>> = Mutex::new(None);
/// Most recent real application window that had focus (so a click on SnapPick itself or the
/// tray menu still knows what you were working in).
static LAST_FG: Mutex<Option<WinInfo>> = Mutex::new(None);

#[derive(Default)]
struct State {
    cfg: Config,
    core: HWND,
    button: HWND,
    toast: HWND,
    flash: HWND,
    answer: HWND,
    /// Layered twin of `answer` used for the text-only (no background) look.
    answer_txt: HWND,
    answer_fonts: Vec<HFONT>,
    answer_cmds: Vec<Cmd>,
    /// Untruncated answer, used when the notification is clicked to copy it.
    answer_full: String,
    toast_text: String,
    taskbar_created: u32,
    button_pos: Option<(i32, i32)>,
    drag_origin: POINT,
    drag_win: POINT,
    dragging: bool,
    ticks: u32,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    ST.with(|s| f(&mut s.borrow_mut()))
}

pub fn run(restarted: bool, background: bool) {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        DPI.store(GetDpiForSystem(), Ordering::Relaxed);
        BTN_PX.store(36 * GetDpiForSystem() as i32 / 96, Ordering::Relaxed);

        register(hinst, w!("SnapPickCoreWnd"), Some(core_proc), None);
        register(hinst, w!("SnapPickButton"), Some(button_proc), Some(CreateSolidBrush(COLORREF(0x00_30_30_30))));
        register(hinst, w!("SnapPickToast"), Some(toast_proc), Some(CreateSolidBrush(COLORREF(0x00_26_22_20))));
        register(hinst, w!("SnapPickAnswer"), Some(answer_proc), Some(CreateSolidBrush(COLORREF(0x00_26_22_20))));
        register(hinst, w!("SnapPickAnswerText"), Some(answer_proc), None);
        register(hinst, w!("SnapPickFlash"), Some(flash_proc), Some(CreateSolidBrush(COLORREF(0x00_FF_FF_FF))));

        // Plain top-level (never shown) so it receives the TaskbarCreated broadcast.
        let core = CreateWindowExW(
            WINDOW_EX_STYLE(0), w!("SnapPickCoreWnd"), w!("SnapPickCore"), WS_OVERLAPPED,
            0, 0, 0, 0, None, None, hinst, None,
        ).expect("core window");

        let tool = WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE;
        let button = CreateWindowExW(
            tool, w!("SnapPickButton"), w!("SnapPickButton"), WS_POPUP,
            0, 0, btn_size(), btn_size(), None, None, hinst, None,
        ).expect("button window");
        SetWindowRgn(button, CreateEllipticRgn(0, 0, btn_size() + 1, btn_size() + 1), true);
        let toast = CreateWindowExW(
            tool, w!("SnapPickToast"), w!("SnapPickToast"), WS_POPUP,
            0, 0, 340, 56, None, None, hinst, None,
        ).expect("toast window");
        SetWindowRgn(toast, CreateRoundRectRgn(0, 0, 341, 57, 16, 16), true);
        let flash = CreateWindowExW(
            tool | WS_EX_LAYERED | WS_EX_TRANSPARENT, w!("SnapPickFlash"), w!("SnapPickFlash"), WS_POPUP,
            0, 0, 10, 10, None, None, hinst, None,
        ).expect("flash window");
        let _ = SetLayeredWindowAttributes(flash, COLORREF(0), 110, LWA_ALPHA);
        let answer = CreateWindowExW(
            tool, w!("SnapPickAnswer"), w!("SnapPickAnswer"), WS_POPUP,
            0, 0, 10, 10, None, None, hinst, None,
        ).expect("answer window");
        let answer_txt = CreateWindowExW(
            tool | WS_EX_LAYERED, w!("SnapPickAnswerText"), w!("SnapPickAnswerText"), WS_POPUP,
            0, 0, 10, 10, None, None, hinst, None,
        ).expect("answer text window");

        CORE_HWND.store(core.0 as isize, Ordering::Relaxed);
        let cfg = Config::load();
        with(|s| {
            s.core = core;
            s.button = button;
            s.toast = toast;
            s.flash = flash;
            s.answer = answer;
            s.answer_txt = answer_txt;
            s.taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
            s.cfg = cfg;
        });

        log(&format!("core: started pid={} restarted={restarted}", std::process::id()));
        tray_add(core);
        apply_config();
        SetTimer(core, TIMER_HOUSEKEEPING, 2000, None);

        if restarted {
            post_feedback("SnapPick recovered and restarted", true, None);
        } else if !background {
            open_ui();
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe fn register(hinst: HINSTANCE, name: PCWSTR, proc: WNDPROC, bg: Option<HBRUSH>) {
    let wc = WNDCLASSW {
        lpfnWndProc: proc,
        hInstance: hinst,
        lpszClassName: name,
        hbrBackground: bg.unwrap_or_default(),
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        ..Default::default()
    };
    RegisterClassW(&wc);
}

// ---------------------------------------------------------------- config / lifecycle

/// Scale a 96-dpi pixel value to the system DPI.
fn scale(v: i32) -> i32 {
    v * DPI.load(Ordering::Relaxed) as i32 / 96
}

fn reload_config() {
    let cfg = Config::load();
    with(|s| s.cfg = cfg);
    apply_config();
}

fn apply_config() {
    let (cfg, core) = with(|s| (s.cfg.clone(), s.core));
    let binds = [cfg.toggle_bind, cfg.shoot_bind, cfg.ai_bind, cfg.answer_bind];
    input::set_bindings(&binds);
    if cfg.safe_mode {
        input::stop_hook();
        input::register_hotkeys(core, &binds);
    } else {
        input::unregister_hotkeys(core);
        input::start_hook(core);
    }
    unsafe {
        if cfg.follow_active {
            SetTimer(core, TIMER_FOLLOW, 300, None);
        } else {
            let _ = KillTimer(core, TIMER_FOLLOW);
        }
    }
    set_autostart(cfg.autostart);
    watchdog::sync(&cfg);
    if !cfg.floating_button {
        hide_button();
    }
    unsafe {
        let _ = InvalidateRect(with(|s| s.button), None, true); // pick up a changed button style
    }
}

fn set_autostart(on: bool) {
    use winreg::{enums::*, RegKey};
    let run = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags("Software\\Microsoft\\Windows\\CurrentVersion\\Run", KEY_SET_VALUE);
    if let Ok(run) = run {
        if on {
            if let Ok(exe) = std::env::current_exe() {
                let _ = run.set_value("SnapPick", &format!("\"{}\" --background", exe.display()));
            }
        } else {
            let _ = run.delete_value("SnapPick");
        }
    }
}

fn quit() -> ! {
    unsafe {
        let core = with(|s| s.core);
        tray_remove(core);
        watchdog::stop_watchdog();
        ExitProcess(0)
    }
}

pub fn open_ui() {
    unsafe {
        if let Ok(h) = FindWindowW(None, w!("SnapPick")) {
            if !h.is_invalid() {
                let _ = ShowWindow(h, SW_RESTORE);
                let _ = SetForegroundWindow(h);
                return;
            }
        }
    }
    watchdog::spawn_self(&["--ui"]);
}

// ---------------------------------------------------------------- tray

unsafe fn tray_data(core: HWND) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: core,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: make_icon(),
        ..Default::default()
    };
    for (i, c) in "SnapPick".encode_utf16().enumerate() {
        nid.szTip[i] = c;
    }
    nid
}

unsafe fn tray_add(core: HWND) {
    let nid = tray_data(core);
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
        log("tray: NIM_ADD failed (explorer not running?); will retry on TaskbarCreated");
    }
}

unsafe fn tray_remove(core: HWND) {
    let nid = tray_data(core);
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

/// Red record-dot icon, drawn procedurally so no resource file is needed.
unsafe fn make_icon() -> HICON {
    const N: i32 = 32;
    let mut px = vec![0u8; (N * N * 4) as usize];
    for y in 0..N {
        for x in 0..N {
            let (dx, dy) = (x as f32 - 15.5, y as f32 - 15.5);
            let d = (dx * dx + dy * dy).sqrt();
            let (r, g, b, a) = if d <= 7.0 {
                (229, 72, 77, 255)
            } else if d <= 10.0 {
                (255, 255, 255, 255)
            } else if d <= 15.0 {
                (40, 40, 44, 255)
            } else {
                (0, 0, 0, 0)
            };
            let i = ((y * N + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&[b, g, r, a]);
        }
    }
    let color = CreateBitmap(N, N, 1, 32, Some(px.as_ptr() as *const _));
    let mask = CreateBitmap(N, N, 1, 1, None);
    let ii = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
    let icon = CreateIconIndirect(&ii).unwrap_or_default();
    let _ = DeleteObject(color);
    let _ = DeleteObject(mask);
    icon
}

unsafe fn show_tray_menu(core: HWND) {
    let Ok(menu) = CreatePopupMenu() else { return };
    let visible = with(|s| s.button_pos.is_some() && IsWindowVisible(s.button).as_bool());
    let _ = AppendMenuW(menu, MF_STRING, ID_OPEN, &HSTRING::from("Open SnapPick"));
    let _ = AppendMenuW(
        menu, MF_STRING, ID_TOGGLE,
        &HSTRING::from(if visible { "Hide screenshot button" } else { "Show screenshot button" }),
    );
    let _ = AppendMenuW(menu, MF_STRING, ID_SHOOT, &HSTRING::from("Take screenshot now"));
    let _ = AppendMenuW(menu, MF_STRING, ID_ASK, &HSTRING::from("Screenshot + ask Claude"));
    let _ = AppendMenuW(menu, MF_STRING, ID_ANSWER, &HSTRING::from("Show / hide last answer"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, &HSTRING::from("Quit SnapPick"));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(core); // required or the menu never dismisses
    let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, core, None);
    let _ = PostMessageW(core, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

// ---------------------------------------------------------------- window procs

unsafe extern "system" fn core_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match catch_unwind(AssertUnwindSafe(|| core_proc_inner(hwnd, msg, wp, lp))) {
        Ok(r) => r,
        Err(_) => {
            log("panic in core_proc (recovered)");
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }
}

unsafe fn core_proc_inner(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg != 0 && msg == with(|s| s.taskbar_created) {
        tray_add(hwnd);
        return LRESULT(0);
    }
    match msg {
        WM_TRAY => {
            match (lp.0 as u32) & 0xFFFF {
                WM_RBUTTONUP | WM_CONTEXTMENU => show_tray_menu(hwnd),
                WM_LBUTTONUP => open_ui(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            match wp.0 & 0xFFFF {
                ID_OPEN => open_ui(),
                ID_TOGGLE => toggle_button(),
                ID_SHOOT => shoot(),
                ID_ASK => ask(),
                ID_ANSWER => toggle_answer(),
                ID_QUIT => quit(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            match wp.0 {
                1 => toggle_button(),
                3 => ask(),
                4 => toggle_answer(),
                _ => shoot(),
            }
            LRESULT(0)
        }
        WM_TOGGLE => { toggle_button(); LRESULT(0) }
        WM_SHOOT => { shoot(); LRESULT(0) }
        WM_ASK => { ask(); LRESULT(0) }
        WM_ANSWER_TOGGLE => { toggle_answer(); LRESULT(0) }
        WM_ANSWER => { show_answer(); LRESULT(0) }
        WM_RELOAD => { reload_config(); LRESULT(0) }
        WM_FEEDBACK => { show_feedback(); LRESULT(0) }
        WM_TIMER if wp.0 == TIMER_HOUSEKEEPING => { housekeeping(); LRESULT(0) }
        WM_TIMER if wp.0 == TIMER_RAISE => { raise_overlays(); LRESULT(0) }
        WM_TIMER if wp.0 == TIMER_FOLLOW => {
            if let Some(w) = capture::foreground_window() {
                *LAST_FG.lock().unwrap_or_else(|e| e.into_inner()) = Some(w);
            }
            LRESULT(0)
        }
        WM_ENDSESSION => {
            if wp.0 != 0 { ExitProcess(0) }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// The taskbar, docks and other topmost bars re-raise themselves whenever they are clicked or hover,
/// which pushes our overlays underneath them. Within the topmost band the most recently raised
/// window wins, so while anything of ours is visible we keep re-raising it a few times a second.
fn start_raise() {
    unsafe {
        let core = with(|s| s.core);
        SetTimer(core, TIMER_RAISE, 60, None);
    }
}

unsafe fn is_topmost(w: HWND) -> bool {
    GetWindowLongW(w, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0
}

unsafe fn raise_overlays() {
    let (core, wins) = with(|s| (s.core, [s.button, s.flash, s.toast, s.answer_txt, s.answer]));
    let mut any = false;
    for w in wins {
        if IsWindowVisible(w).as_bool() {
            any = true;
            // Already on top (or only our own overlays above it)? Then there's nothing to fix.
            let above = GetWindow(w, GW_HWNDPREV).ok().filter(|h| !h.is_invalid());
            if above.map_or(false, |h| !wins.contains(&h)) || above.is_none() && !is_topmost(w) {
                let _ = SetWindowPos(w, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
            }
        }
    }
    if !any {
        let _ = KillTimer(core, TIMER_RAISE);
    }
}

/// Self-healing: respawn a missing watchdog, keep the hook alive, keep the button on top.
unsafe fn housekeeping() {
    let (cfg, core, button) = with(|s| {
        s.ticks += 1;
        (s.cfg.clone(), s.core, s.button)
    });
    watchdog::sync(&cfg);
    if !cfg.safe_mode {
        // Windows silently drops a low-level hook that ever times out; re-arm it every ~60 s.
        if with(|s| s.ticks % 30 == 0) {
            input::stop_hook();
        }
        input::start_hook(core);
    }
    if IsWindowVisible(button).as_bool() {
        let _ = SetWindowPos(button, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

// ---------------------------------------------------------------- floating button

fn toggle_button() {
    unsafe {
        let (cfg, button) = with(|s| (s.cfg.clone(), s.button));
        if !cfg.floating_button {
            post_feedback("Floating button is disabled in settings", false, None);
            return;
        }
        if IsWindowVisible(button).as_bool() {
            hide_button();
        } else {
            let (x, y) = with(|s| s.button_pos).unwrap_or_else(|| {
                let mut wa = RECT::default();
                let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut wa as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
                (wa.right - btn_size() - 40, wa.top + 120)
            });
            with(|s| s.button_pos = Some((x, y)));
            let _ = SetWindowPos(button, HWND_TOPMOST, x, y, btn_size(), btn_size(), SWP_NOACTIVATE | SWP_SHOWWINDOW);
            start_raise();
        }
    }
}

fn hide_button() {
    unsafe {
        let b = with(|s| s.button);
        let _ = ShowWindow(b, SW_HIDE);
    }
}

unsafe extern "system" fn button_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match catch_unwind(AssertUnwindSafe(|| button_proc_inner(hwnd, msg, wp, lp))) {
        Ok(r) => r,
        Err(_) => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn button_proc_inner(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            // COLORREF is 0x00BBGGRR. (background, glyph, border)
            let (bg, fg, edge) = match with(|s| s.cfg.button_style) {
                ButtonStyle::Light => (0x00FF_FFFF, 0x0030_2D2B, 0x00D0_CDCA),
                ButtonStyle::Dark => (0x0031_2D2B, 0x00FF_FFFF, 0x0055_5150),
            };
            let n = btn_size();
            let u = n as f32 / 36.0; // all glyph coordinates are authored on a 36 px grid
            let p = |v: f32| (v * u).round() as i32;

            let (bg_b, fg_b) = (CreateSolidBrush(COLORREF(bg)), CreateSolidBrush(COLORREF(fg)));
            let edge_pen = CreatePen(PS_SOLID, ((u).round() as i32).max(1), COLORREF(edge));
            let old_pen = SelectObject(dc, edge_pen);
            let old_brush = SelectObject(dc, bg_b);
            let _ = Ellipse(dc, 0, 0, n, n);

            // Camera: body, viewfinder bump, and a lens cut out in the background colour.
            SelectObject(dc, GetStockObject(NULL_PEN));
            SelectObject(dc, fg_b);
            let _ = RoundRect(dc, p(14.0), p(10.0), p(22.0), p(14.0), p(2.0), p(2.0));
            let _ = RoundRect(dc, p(8.0), p(12.0), p(28.0), p(26.0), p(4.0), p(4.0));
            SelectObject(dc, bg_b);
            let _ = Ellipse(dc, p(13.5), p(15.0), p(22.5), p(24.0));
            SelectObject(dc, fg_b);
            let _ = Ellipse(dc, p(15.5), p(17.0), p(20.5), p(22.0));

            SelectObject(dc, old_brush);
            SelectObject(dc, old_pen);
            let _ = DeleteObject(edge_pen);
            let _ = DeleteObject(bg_b);
            let _ = DeleteObject(fg_b);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let mut p = POINT::default();
            let mut r = RECT::default();
            let _ = GetCursorPos(&mut p);
            let _ = GetWindowRect(hwnd, &mut r);
            with(|s| {
                s.drag_origin = p;
                s.drag_win = POINT { x: r.left, y: r.top };
                s.dragging = false;
            });
            SetCapture(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE if wp.0 & 1 != 0 => {
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            let (o, w0, was) = with(|s| (s.drag_origin, s.drag_win, s.dragging));
            let (dx, dy) = (p.x - o.x, p.y - o.y);
            if was || dx.abs() > 5 || dy.abs() > 5 {
                with(|s| s.dragging = true);
                let _ = SetWindowPos(hwnd, None, w0.x + dx, w0.y + dy, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            if with(|s| s.dragging) {
                let mut r = RECT::default();
                let _ = GetWindowRect(hwnd, &mut r);
                with(|s| s.button_pos = Some((r.left, r.top)));
            } else if windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) < 0 {
                ask(); // Ctrl+click = screenshot + ask Claude
            } else {
                shoot();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            hide_button();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------------------------------------------------------------- toast / flash

fn post_feedback(text: &str, ok: bool, rect: Option<RECT>) {
    post_feedback_ex(text, ok, rect, false);
}

fn post_feedback_ex(text: &str, ok: bool, rect: Option<RECT>, silent: bool) {
    *FEEDBACK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Feedback { text: text.into(), ok, rect, silent });
    // Called from the capture thread too, so it must not touch the main thread's thread_local state.
    unsafe {
        let core = HWND(CORE_HWND.load(Ordering::Relaxed) as *mut _);
        let _ = PostMessageW(core, WM_FEEDBACK, WPARAM(0), LPARAM(0));
    }
}

unsafe fn show_feedback() {
    let Some(fb) = FEEDBACK.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    let (cfg, toast, flash) = with(|s| (s.cfg.clone(), s.toast, s.flash));

    if cfg.sound && !fb.silent {
        let _ = MessageBeep(if fb.ok { MB_ICONASTERISK } else { MB_ICONHAND });
    }
    if cfg.flash && fb.ok {
        if let Some(r) = fb.rect {
            let _ = SetWindowPos(flash, HWND_TOPMOST, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            SetTimer(flash, TIMER_FLASH, 110, None);
            start_raise();
        }
    }
    // Errors always get a toast; a silent failure would be worse than ignoring the toggle.
    if cfg.toast || !fb.ok {
        with(|s| s.toast_text = fb.text.clone());
        let mut wa = RECT::default();
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut wa as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        let _ = SetWindowPos(toast, HWND_TOPMOST, wa.right - 340 - 20, wa.bottom - 56 - 20 - scale(with(|s| s.cfg.overlay_lift.min(2000) as i32)), 340, 56, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = InvalidateRect(toast, None, true);
        SetTimer(toast, TIMER_TOAST, if fb.silent { 90_000 } else { 2200 }, None);
        start_raise();
    }
}

unsafe extern "system" fn toast_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let text = with(|s| s.toast_text.clone());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, COLORREF(0x00_FF_FF_FF));
            SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
            let mut r = RECT { left: 16, top: 0, right: 324, bottom: 56 };
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            DrawTextW(dc, &mut wide, &mut r, DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_TOAST => {
            let _ = KillTimer(hwnd, TIMER_TOAST);
            let _ = ShowWindow(hwnd, SW_HIDE);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn flash_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if wp.0 == TIMER_FLASH => {
            let _ = KillTimer(hwnd, TIMER_FLASH);
            let _ = ShowWindow(hwnd, SW_HIDE);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------------------------------------------------------------- screenshot pipeline

/// With "follow active window" on, retarget `cfg` (and the saved selection) to whatever is active now.
fn follow_target(cfg: &mut Config) -> Result<(), String> {
    if !cfg.follow_active {
        return Ok(());
    }
    let fresh = capture::foreground_window();
    if let Some(w) = &fresh {
        *LAST_FG.lock().unwrap_or_else(|e| e.into_inner()) = Some(w.clone());
    }
    let w = fresh
        .or_else(|| LAST_FG.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .ok_or("No active window to capture")?;
    let t = crate::config::Target { hwnd: w.hwnd, title: w.title, exe: w.exe };
    if cfg.target.as_ref() != Some(&t) {
        cfg.target = Some(t.clone());
        // Persist it so the picker shows it as the selected window.
        let mut saved = Config::load();
        saved.target = Some(t.clone());
        saved.save();
        with(|s| s.cfg.target = Some(t));
    }
    Ok(())
}

fn shoot() {
    let mut cfg = with(|s| s.cfg.clone());
    if let Err(e) = follow_target(&mut cfg) {
        post_feedback(&e, false, None);
        return;
    }
    std::thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| do_shoot(&cfg)))
            .unwrap_or_else(|_| Err("Internal error while capturing".into()));
        match result {
            Ok((text, rect)) => {
                log(&format!("shot ok: {text}"));
                post_feedback(&text, true, rect)
            }
            Err(e) => {
                log(&format!("shot failed: {e}"));
                post_feedback(&e, false, None)
            }
        }
    });
}

fn resolve(t: &crate::config::Target) -> Result<WinInfo, String> {
    let all = capture::list_windows();
    let found = all
        .iter()
        .find(|w| w.hwnd == t.hwnd && w.exe == t.exe)
        .or_else(|| all.iter().find(|w| w.exe == t.exe && w.title == t.title))
        .or_else(|| all.iter().find(|w| !t.exe.is_empty() && w.exe == t.exe))
        .ok_or_else(|| format!("\"{}\" is not open any more", t.title))?;
    Ok(found.clone())
}

/// Capture the selected window; shared by the plain screenshot and the ask-Claude pipeline.
fn grab(cfg: &Config) -> Result<(image::RgbaImage, Option<RECT>), String> {
    let t = cfg.target.as_ref().ok_or("No window selected - open SnapPick and pick one")?;
    let win = resolve(t)?;
    if win.minimized {
        return Err(format!("\"{}\" is minimized - restore it first", win.title));
    }
    let rect = capture::frame_rect(win.hwnd);
    Ok((capture::capture(win.hwnd)?, rect))
}

fn do_shoot(cfg: &Config) -> Result<(String, Option<RECT>), String> {
    let (img, rect) = grab(cfg)?;

    let mut last_err = String::new();
    let mut copied = false;
    for _ in 0..6 {
        let data = arboard::ImageData {
            width: img.width() as usize,
            height: img.height() as usize,
            bytes: std::borrow::Cow::Borrowed(img.as_raw()),
        };
        match arboard::Clipboard::new().and_then(|mut c| c.set_image(data)) {
            Ok(()) => { copied = true; break; }
            Err(e) => { last_err = e.to_string(); std::thread::sleep(std::time::Duration::from_millis(80)); }
        }
    }
    if !copied {
        return Err(format!("Clipboard busy: {last_err}"));
    }

    let mut msg = String::from("Screenshot copied to clipboard");
    if cfg.save_to_folder {
        let dir = std::path::PathBuf::from(&cfg.save_folder);
        let t = unsafe { GetLocalTime() };
        let name = format!(
            "SnapPick_{:04}{:02}{:02}_{:02}{:02}{:02}_{:03}.png",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
        );
        let saved = std::fs::create_dir_all(&dir)
            .map_err(|e| e.to_string())
            .and_then(|_| img.save(dir.join(&name)).map_err(|e| e.to_string()));
        msg = match saved {
            Ok(()) => format!("Copied and saved to {}", dir.display()),
            Err(e) => {
                log(&format!("save to {} failed: {e}", dir.display()));
                format!("Copied, but saving to {} failed", dir.display())
            }
        };
    }
    Ok((msg, rect))
}

// ---------------------------------------------------------------- ask Claude

fn ask() {
    let cfg = with(|s| s.cfg.clone());
    if !cfg.ai_enabled {
        post_feedback("Ask Claude is off - turn it on in Settings", false, None);
        return;
    }
    let mut cfg = cfg;
    if let Err(e) = follow_target(&mut cfg) {
        post_feedback(&e, false, None);
        return;
    }
    if ASKING.swap(true, Ordering::SeqCst) {
        post_feedback("Still waiting for the previous answer", false, None);
        return;
    }
    std::thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| do_ask(&cfg)))
            .unwrap_or_else(|_| Err("Internal error while asking Claude".into()));
        ASKING.store(false, Ordering::SeqCst);
        match result {
            Ok(text) => {
                log(&format!("ask ok ({} chars)", text.chars().count()));
                post_answer(text, true)
            }
            Err(e) => {
                log(&format!("ask failed: {e}"));
                post_answer(e, false)
            }
        }
    });
}

fn do_ask(cfg: &Config) -> Result<String, String> {
    let (img, rect) = grab(cfg)?;
    post_feedback_ex("Asking Claude...", true, rect, true);
    let text = ai::ask(cfg, &img)?;
    if cfg.ai_copy_answer {
        copy_text(&text);
    }
    Ok(text)
}

fn copy_text(text: &str) {
    for _ in 0..6 {
        if arboard::Clipboard::new().and_then(|mut c| c.set_text(text.to_string())).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
}

fn post_answer(text: String, ok: bool) {
    *ANSWER.lock().unwrap_or_else(|e| e.into_inner()) = Some((text, ok));
    unsafe {
        let core = HWND(CORE_HWND.load(Ordering::Relaxed) as *mut _);
        let _ = PostMessageW(core, WM_ANSWER, WPARAM(0), LPARAM(0));
    }
}

fn rgb(c: [u8; 3]) -> COLORREF {
    COLORREF(c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16)
}

unsafe fn hide_answer() {
    let (a, t) = with(|s| (s.answer, s.answer_txt));
    for h in [a, t] {
        let _ = KillTimer(h, TIMER_ANSWER);
        let _ = ShowWindow(h, SW_HIDE);
    }
}

unsafe fn answer_visible() -> bool {
    let (a, t) = with(|s| (s.answer, s.answer_txt));
    IsWindowVisible(a).as_bool() || IsWindowVisible(t).as_bool()
}

/// Hotkey: hide the answer if it's showing, otherwise bring the last one back (and keep it up).
unsafe fn toggle_answer() {
    if answer_visible() {
        hide_answer();
        return;
    }
    let last = with(|s| s.answer_full.clone());
    if last.is_empty() {
        post_feedback("No answer yet", false, None);
        return;
    }
    present(last, true);
}

unsafe fn show_answer() {
    let Some((text, ok)) = ANSWER.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    let (cfg, toast) = with(|s| (s.cfg.clone(), s.toast));
    let _ = KillTimer(toast, TIMER_TOAST);
    let _ = ShowWindow(toast, SW_HIDE); // drop the "Asking Claude..." toast

    if !ok {
        // Errors reuse the small toast so they look like every other failure.
        *FEEDBACK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Feedback { text, ok: false, rect: None, silent: false });
        show_feedback();
        return;
    }
    if cfg.sound {
        let _ = MessageBeep(MB_ICONASTERISK);
    }
    present(text, cfg.ai_keep_answer);
}

/// Measures text with the answer fonts selected into a DC.
struct GdiMeasure {
    dc: HDC,
    fonts: Vec<HFONT>,
    heights: Vec<i32>,
}

impl GdiMeasure {
    unsafe fn new(dc: HDC, fonts: &[HFONT]) -> Self {
        let heights = fonts
            .iter()
            .map(|f| {
                let old = SelectObject(dc, *f);
                let mut tm = TEXTMETRICW::default();
                let _ = GetTextMetricsW(dc, &mut tm);
                SelectObject(dc, old);
                tm.tmHeight
            })
            .collect();
        GdiMeasure { dc, fonts: fonts.to_vec(), heights }
    }
}

impl Measure for GdiMeasure {
    fn width(&mut self, font: usize, s: &[u16]) -> i32 {
        unsafe {
            let old = SelectObject(self.dc, self.fonts[font]);
            let mut size = SIZE::default();
            let _ = GetTextExtentPoint32W(self.dc, s, &mut size);
            SelectObject(self.dc, old);
            size.cx
        }
    }
    fn height(&mut self, font: usize) -> i32 {
        self.heights[font]
    }
}

/// Body, bold, italic, bold-italic, code, then three heading sizes (kept close to body size).
unsafe fn make_fonts(size: i32, quality: u32) -> Vec<HFONT> {
    let mk = |face: PCWSTR, h: i32, weight: i32, italic: bool| {
        CreateFontW(
            -h, 0, 0, 0, weight, italic as u32, 0, 0, DEFAULT_CHARSET.0 as u32, OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32, quality, 0, face,
        )
    };
    let ui = w!("Segoe UI");
    vec![
        mk(ui, size, 400, false),
        mk(ui, size, 700, false),
        mk(ui, size, 400, true),
        mk(ui, size, 700, true),
        mk(w!("Consolas"), size * 92 / 100, 400, false),
        mk(ui, size * 118 / 100, 700, false),
        mk(ui, size * 110 / 100, 700, false),
        mk(ui, size * 104 / 100, 700, false),
    ]
}

/// Lay out and show an answer, replacing whatever is currently on screen. With `keep` there is no
/// auto-hide timer: it stays until dismissed or toggled away.
unsafe fn present(text: String, keep: bool) {
    let (cfg, answer, answer_txt) = with(|s| (s.cfg.clone(), s.answer, s.answer_txt));
    let text_only = cfg.ai_text_only;
    let (host, other) = if text_only { (answer_txt, answer) } else { (answer, answer_txt) };

    // Fresh fonts so size/quality changes in settings apply to the next answer.
    // Text-only is rendered into an alpha bitmap, so it needs grayscale (not ClearType) smoothing.
    let quality = if text_only { ANTIALIASED_QUALITY.0 } else { CLEARTYPE_QUALITY.0 } as u32;
    let fonts = make_fonts(scale(cfg.ai_font_size.clamp(8, 60) as i32), quality);

    let (width, pad) = (scale(440), if text_only { scale(6) } else { scale(16) });
    let dc = GetDC(host);
    let mut gm = GdiMeasure::new(dc, &fonts);
    let base_h = gm.height(markdown::F_REG);
    let max_h = base_h * cfg.ai_max_lines.clamp(2, 30) as i32;
    let lay = markdown::layout(&text, cfg.ai_markdown, width - 2 * pad, max_h, &mut gm, DPI.load(Ordering::Relaxed) as i32 * 100 / 96);
    ReleaseDC(host, dc);
    let height = lay.height.max(base_h) + 2 * pad;

    with(|s| {
        for f in s.answer_fonts.drain(..) {
            let _ = DeleteObject(f);
        }
        s.answer_fonts = fonts.clone();
        s.answer_cmds = lay.cmds.clone();
        s.answer_full = text;
    });

    let _ = KillTimer(other, TIMER_ANSWER);
    let _ = ShowWindow(other, SW_HIDE);
    let mut wa = RECT::default();
    let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut wa as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    let (x, y) = (wa.right - width - scale(20), wa.bottom - height - scale(20) - scale(cfg.overlay_lift.min(2000) as i32));

    if text_only {
        let _ = SetWindowPos(host, HWND_TOPMOST, x, y, width, height, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        render_text_only(host, &lay.cmds, &fonts, (x, y), (width, height), pad, cfg.ai_fg, cfg.ai_text_shadow);
    } else {
        SetWindowRgn(host, CreateRoundRectRgn(0, 0, width + 1, height + 1, scale(16), scale(16)), true);
        let _ = SetWindowPos(host, HWND_TOPMOST, x, y, width, height, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = InvalidateRect(host, None, true);
    }
    start_raise();
    let _ = KillTimer(host, TIMER_ANSWER);
    if !keep {
        SetTimer(host, TIMER_ANSWER, cfg.ai_toast_secs.clamp(2, 120) * 1000, None);
    }
}

fn mix(a: [u8; 3], b: [u8; 3], t_a: u32) -> [u8; 3] {
    let m = |x: u8, y: u8| ((x as u32 * t_a + y as u32 * (100 - t_a)) / 100) as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2])]
}

/// Draw laid-out Markdown at (ox, oy). In text-only mode everything is drawn white (it becomes the
/// alpha mask) and the code-block background is skipped.
unsafe fn draw_cmds(dc: HDC, cmds: &[Cmd], fonts: &[HFONT], ox: i32, oy: i32, cfg: &Config, text_only: bool) {
    SetBkMode(dc, TRANSPARENT);
    SetTextColor(dc, if text_only { COLORREF(0x00FF_FFFF) } else { rgb(cfg.ai_fg) });
    for c in cmds {
        match c {
            Cmd::Text { x, y, s, font } => {
                let old = SelectObject(dc, fonts[*font]);
                let _ = TextOutW(dc, ox + x, oy + y, s);
                SelectObject(dc, old);
            }
            Cmd::Rect { x, y, w, h, kind } => {
                let col = match (kind, text_only) {
                    (RectKind::Code, true) => continue,
                    (_, true) => COLORREF(0x00FF_FFFF),
                    (RectKind::Code, false) => rgb(mix(cfg.ai_bg, [255, 255, 255], 90)),
                    (_, false) => rgb(mix(cfg.ai_fg, cfg.ai_bg, 45)),
                };
                let brush = CreateSolidBrush(col);
                let r = RECT { left: ox + x, top: oy + y, right: ox + x + w, bottom: oy + y + h };
                FillRect(dc, &r, brush);
                let _ = DeleteObject(brush);
            }
        }
    }
}

/// Paint text with no background: draw white-on-black into a 32-bit bitmap, then turn the
/// coverage into per-pixel alpha so the desktop shows through everywhere except the glyphs.
unsafe fn render_text_only(
    hwnd: HWND, cmds: &[Cmd], fonts: &[HFONT], pos: (i32, i32), size: (i32, i32), pad: i32, fg: [u8; 3], shadow: bool,
) {
    let (w, h) = size;
    let screen = GetDC(None);
    let mem = CreateCompatibleDC(screen);
    let bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let Ok(bmp) = CreateDIBSection(mem, &bi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0) else {
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        return;
    };
    let old_bmp = SelectObject(mem, bmp);
    let cfg = Config { ai_fg: fg, ..with(|s| s.cfg.clone()) };
    draw_cmds(mem, cmds, fonts, pad, pad, &cfg, true);

    let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
    let cover: Vec<u32> = px.iter().map(|p| p & 0xFF).collect(); // white text => any channel is coverage
    let (fr, fgc, fb) = (fg[0] as u32, fg[1] as u32, fg[2] as u32);
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) as usize;
            let a = cover[i];
            // Soft dark shadow, offset down-right, only where the glyph itself doesn't cover.
            let sa = if shadow && x >= 2 && y >= 2 { cover[((y - 2) * w + (x - 2)) as usize] * 170 / 255 } else { 0 };
            let sh = sa * (255 - a) / 255;
            let alpha = a + sh;
            // Premultiplied colour: text colour weighted by glyph coverage; shadow adds only alpha (black).
            px[i] = alpha << 24 | (fr * a / 255) << 16 | (fgc * a / 255) << 8 | (fb * a / 255);
        }
    }

    let (dst, sz, src) = (POINT { x: pos.0, y: pos.1 }, SIZE { cx: w, cy: h }, POINT { x: 0, y: 0 });
    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
    let _ = UpdateLayeredWindow(hwnd, screen, Some(&dst), Some(&sz), mem, Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);

    SelectObject(mem, old_bmp);
    let _ = DeleteObject(bmp);
    let _ = DeleteDC(mem);
    ReleaseDC(None, screen);
}

unsafe extern "system" fn answer_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match catch_unwind(AssertUnwindSafe(|| answer_proc_inner(hwnd, msg, wp, lp))) {
        Ok(r) => r,
        Err(_) => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn answer_proc_inner(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            // Only the boxed look paints here; the text-only window is updated via UpdateLayeredWindow.
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let (cmds, fonts, cfg) = with(|s| (s.answer_cmds.clone(), s.answer_fonts.clone(), s.cfg.clone()));
            let mut client = RECT::default();
            let _ = GetClientRect(hwnd, &mut client);
            let bg = CreateSolidBrush(rgb(cfg.ai_bg));
            FillRect(dc, &client, bg);
            let _ = DeleteObject(bg);
            let pad = scale(16);
            draw_cmds(dc, &cmds, &fonts, pad, pad, &cfg, false);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (copy, keep, text) = with(|s| (s.cfg.ai_click_copies, s.cfg.ai_keep_answer, s.answer_full.clone()));
            if !keep {
                hide_answer(); // a pinned answer stays up after a click; right-click or the hotkey hides it
            }
            if copy {
                std::thread::spawn(move || {
                    copy_text(&text);
                    post_feedback("Answer copied to clipboard", true, None);
                });
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            hide_answer();
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_ANSWER => {
            hide_answer();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
