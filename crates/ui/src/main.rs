//! RunItBack: GPU screen recording and instant replay for Windows, with
//! gpu-screen-recorder-ui's interface. Threads: this UI; the capture
//! controller (owns every ffmpeg); global hotkeys; the notification overlay;
//! one per audio source. The UI only sends commands and reads status, so it
//! can never stall a capture.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod assets;
mod front;
mod global;
mod ingame;
mod ingame_menu;
mod page;
mod screenshot;
mod settings;
mod startup;
mod theme;
mod tray;
mod update;
mod widgets;

use std::sync::{Arc, OnceLock};

use runitback_capture::{Controller, Hotkeys};
use runitback_core::config::Config;
use runitback_core::{Command, Notice, Status, paths};
use futures::StreamExt;
use gpui_kit::*;
use parking_lot::{Mutex, RwLock};
use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, GWL_EXSTYLE, GWLP_WNDPROC, GetWindowLongPtrW, HWND_TOPMOST, MA_NOACTIVATE, SW_HIDE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindowAsync,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_MOUSEACTIVATE, WNDPROC, WS_EX_NOACTIVATE,
};

/// What the UI is asked to do from outside its window.
pub enum UiMsg {
    /// A relaunch: show it.
    Show,
    /// The show/hide hotkey.
    Toggle,
    /// Esc, or the in-game menu's arrows and Enter, while it's open (global
    /// hotkeys: the game keeps the keyboard).
    Key(Command),
}

static NOTIFIER: OnceLock<runitback_overlay::Overlay> = OnceLock::new();
static HOTKEYS: OnceLock<Arc<Hotkeys>> = OnceLock::new();

/// Shows a notification: inside the game when it's one RunItBack draws in
/// (exclusive fullscreen), else on the monitor the user is on.
pub fn notify(n: Notice) {
    if !ingame::notice(&n) {
        notify_outside(n);
    }
}

/// Shows a notification in its own window, on the monitor the user is on.
pub fn notify_outside(n: Notice) {
    if let Some(o) = NOTIFIER.get() {
        o.show(n, runitback_capture::win::focused_monitor());
    }
}

/// Hotkeys another program already owns.
pub fn hotkeys_taken() -> Vec<runitback_core::hotkey::Hotkey> {
    HOTKEYS.get().map(|h| h.failed()).unwrap_or_default()
}

/// Logs to `%APPDATA%\RunItBack\runitback.log` (rewritten each launch).
fn init_logging() {
    let dir = paths::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    // The run before (one that crashed, or the one before a restart) stays readable.
    let _ = std::fs::rename(dir.join("runitback.log"), dir.join("runitback.old.log"));
    let file =std::fs::File::create(dir.join("runitback.log")).ok().map(std::sync::Mutex::new);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,wgpu=warn,naga=warn".into());
    let builder = tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false);
    match file {
        Some(f) => builder.with_writer(f).init(),
        None => builder.init(),
    }
}

/// One RunItBack at a time (two would fight over hotkeys). Launching it
/// again shows the running one's UI, as GSR's launcher does: the second
/// process signals a named event the first waits on.
fn claim_single_instance() -> bool {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, SetEvent};
    unsafe {
        let _mutex = CreateMutexW(None, false, windows::core::w!("Local\\RunItBack.single-instance"));
        // The mutex handle stays open for the life of the process.
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(ev) = CreateEventW(None, false, false, windows::core::w!("Local\\RunItBack.show-ui")) {
                let _ = SetEvent(ev);
            }
            return false;
        }
    }
    true
}

/// Waits for later launches (see `claim_single_instance`) and asks to show the UI.
fn listen_for_relaunch(tx: futures::channel::mpsc::UnboundedSender<UiMsg>) {
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    std::thread::spawn(move || unsafe {
        let Ok(ev) = CreateEventW(None, false, false, windows::core::w!("Local\\RunItBack.show-ui")) else { return };
        while WaitForSingleObject(ev, INFINITE).0 == 0 {
            if tx.unbounded_send(UiMsg::Show).is_err() {
                return;
            }
        }
    });
}

pub fn window_handle(window: &Window) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(w)) => w.hwnd.get(),
        _ => 0,
    }
}

static GPUI_WNDPROC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// GPUI's window procedure, except that clicks don't activate the window
/// (GPUI answers WM_MOUSEACTIVATE with MA_ACTIVATE).
unsafe extern "system" fn overlay_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    unsafe {
        let prev: WNDPROC = std::mem::transmute(GPUI_WNDPROC.load(std::sync::atomic::Ordering::Relaxed));
        CallWindowProcW(prev, hwnd, msg, wp, lp)
    }
}

/// The overlay never takes focus from the game under it: an activated
/// overlay is what minimized fullscreen games. It's on top without focus;
/// clicks and hover still reach it.
pub fn prepare_overlay_window(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let h = HWND(hwnd as _);
    unsafe {
        SetWindowLongPtrW(h, GWL_EXSTYLE, GetWindowLongPtrW(h, GWL_EXSTYLE) | WS_EX_NOACTIVATE.0 as isize);
        let prev = SetWindowLongPtrW(h, GWLP_WNDPROC, overlay_wndproc as *const () as isize);
        GPUI_WNDPROC.store(prev, std::sync::atomic::Ordering::Relaxed);
    }
    no_animation(hwnd);
}

/// Cloaks or uncloaks a window: cloaked, it's never drawn on screen, though
/// Windows and GPUI still treat it as shown (GPUI keeps drawing it).
pub fn set_cloak(hwnd: isize, on: bool) {
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
    let v = windows::core::BOOL(on as i32);
    if hwnd != 0 && let Err(e) = unsafe { DwmSetWindowAttribute(HWND(hwnd as _), DWMWA_CLOAK, &v as *const _ as _, std::mem::size_of_val(&v) as u32) } {
        tracing::warn!("window cloak not set: {e}");
    }
}

/// No open/close animation. A window hidden while it's still animating
/// open can leave its outline drawn on screen (an empty box with a border
/// and shadow, no window behind it) until something redraws over it.
fn no_animation(hwnd: isize) {
    use windows::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
    let off = windows::core::BOOL(1);
    if let Err(e) = unsafe { DwmSetWindowAttribute(HWND(hwnd as _), DWMWA_TRANSITIONS_FORCEDISABLED, &off as *const _ as _, std::mem::size_of_val(&off) as u32) } {
        tracing::warn!("window animations not turned off: {e}");
    }
}

/// Keeps the menu out of recordings and screenshots, or lets it in (the
/// "Hide this menu and notifications from recordings…" setting).
pub fn set_capture_hidden(hwnd: isize, hidden: bool) {
    let affinity = if hidden { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
    if hwnd != 0 && let Err(e) = unsafe { SetWindowDisplayAffinity(HWND(hwnd as _), affinity) } {
        tracing::warn!("UI capture visibility not set: {e}");
    }
}

/// Gives the overlay the keyboard, for typing into a field. Only on a click
/// in it (Windows allows it then). From another thread, as in `cover_monitor`.
/// Note an exclusive-fullscreen game under it may minimize.
pub fn activate(hwnd: isize) {
    if hwnd != 0 {
        std::thread::spawn(move || unsafe {
            let _ = SetForegroundWindow(HWND(hwnd as _));
        });
    }
}

/// Whether a game holds the screen in exclusive fullscreen. Taking focus
/// from one minimizes it, so the menu opens over it without focus there.
pub fn exclusive_fullscreen() -> bool {
    use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN)
}

/// The window that has focus now.
pub fn foreground() -> isize {
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as isize }
}

/// Gives focus back to the game the menu was opened over (it re-captures
/// its mouse then). Allowed: we have the focus until now.
pub fn give_focus_back(hwnd: isize) {
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;
    if hwnd != 0 {
        std::thread::spawn(move || unsafe {
            if IsWindow(Some(HWND(hwnd as _))).as_bool() {
                let _ = SetForegroundWindow(HWND(hwnd as _));
            }
        });
    }
}

/// Covers a monitor (physical pixels), on top. `take_focus`: then takes the
/// keyboard and mouse from the game (which frees the cursor it had locked).
/// Done from another thread: calling SetWindowPos inside a GPUI update would
/// re-enter GPUI's resize handler, which then drops the resize.
pub fn cover_monitor(hwnd: isize, x: i32, y: i32, w: i32, h: i32, take_focus: bool) {
    if hwnd == 0 {
        return;
    }
    std::thread::spawn(move || unsafe {
        use windows::Win32::Foundation::{POINT, RECT};
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect};
        let h_ = HWND(hwnd as _);
        // The window has an invisible frame around its client area (what GPUI
        // draws). Its size doesn't depend on where the window is, so measure
        // it in place and move once to a rect whose client area is exactly the
        // monitor: moving twice is what made the UI jump sideways on show.
        let (mut wr, mut cr, mut origin) = (RECT::default(), RECT::default(), POINT::default());
        let (mut l, mut t, mut r, mut b) = (0, 0, 0, 0);
        if GetWindowRect(h_, &mut wr).is_ok() && GetClientRect(h_, &mut cr).is_ok() && ClientToScreen(h_, &mut origin).as_bool() {
            l = origin.x - wr.left;
            t = origin.y - wr.top;
            r = (wr.right - wr.left) - l - cr.right;
            b = (wr.bottom - wr.top) - t - cr.bottom;
        }
        // Asynchronous: queued for the UI thread's own message loop. Sent
        // synchronously, it got delivered inside whatever call the UI thread
        // was waiting in (a tray update, a COM call), mid-GPUI-update.
        let _ = SetWindowPos(h_, Some(HWND_TOPMOST), x - l, y - t, w + l + r, h + t + b, SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE);
        if take_focus {
            use windows::Win32::UI::WindowsAndMessaging::{ClipCursor, IsWindowVisible};
            // The move above is queued; focus a window that's on screen.
            for _ in 0..50 {
                if IsWindowVisible(h_).as_bool() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            // Allowed: the hotkey that opened the menu was our input.
            let _ = SetForegroundWindow(h_);
            // Games lock the cursor to their window; let it go.
            let _ = ClipCursor(None);
        }
    });
}

/// Hides RunItBack's windows that are showing when they shouldn't be: the
/// overlay while it's closed (seen at its default size as an empty,
/// see-through rectangle with a border and shadow), and the tray icon's
/// hidden helper window. What shows them is logged.
pub fn hide_strays(overlay: isize, overlay_open: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId, IsWindowVisible};
    let me = std::process::id();
    let mut strays = Vec::new();
    if overlay != 0 && !overlay_open && unsafe { IsWindowVisible(HWND(overlay as _)) }.as_bool() {
        strays.push((overlay, "overlay"));
    }
    let mut after = None;
    while let Ok(h) = unsafe { FindWindowExW(None, after, windows::core::w!("tray_icon_app"), None) } {
        if h.0.is_null() {
            break;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
        if pid == me {
            no_animation(h.0 as isize);
            if unsafe { IsWindowVisible(h) }.as_bool() {
                strays.push((h.0 as isize, "tray helper"));
            }
        }
        after = Some(h);
    }
    for (h, what) in strays {
        tracing::warn!("the {what} window was showing while hidden; hiding it again");
        unsafe {
            let _ = ShowWindowAsync(HWND(h as _), SW_HIDE);
        }
    }
}

/// Hides the UI asynchronously: a synchronous ShowWindow from inside a GPUI
/// event (Esc, a click) re-entered GPUI with the resulting resize.
pub fn show_window(hwnd: isize, show: bool) {
    if hwnd != 0 && !show {
        unsafe {
            let _ = ShowWindowAsync(HWND(hwnd as _), SW_HIDE);
        }
    }
}

/// gpui-component's theme, for its text inputs inside our entries.
pub fn apply_theme(window: &mut Window, cx: &mut App) {
    use gpui_kit::component::{Theme, ThemeMode};
    Theme::change(ThemeMode::Dark, Some(window), cx);
    let t = Theme::global_mut(cx);
    t.font_family = theme::FONT.into();
    t.foreground = gpui_kit::white();
    t.caret = gpui_kit::white();
    t.background = gpui_kit::transparent_black();
    // Root paints this behind everything; the overlay must see through.
    t.tokens.background = gpui_kit::transparent_black().into();
    t.input = gpui_kit::transparent_black();
    t.muted_foreground = rgba(0xffffff80).into();
}

/// A native crash (access violation…) ends the process silently when
/// Windows Error Reporting is off (some tuned Windows builds): log its code and address.
fn log_native_crashes() {
    use windows::Win32::System::Diagnostics::Debug::{EXCEPTION_POINTERS, SetUnhandledExceptionFilter};
    unsafe extern "system" fn on_crash(info: *const EXCEPTION_POINTERS) -> i32 {
        if let Some(r) = unsafe { info.as_ref().and_then(|i| i.ExceptionRecord.as_ref()) } {
            tracing::error!("native crash: code {:#010x} at {:?}
{}", r.ExceptionCode.0 as u32, r.ExceptionAddress, std::backtrace::Backtrace::force_capture());
        }
        0 // EXCEPTION_CONTINUE_SEARCH: crash as before
    }
    unsafe { SetUnhandledExceptionFilter(Some(on_crash)) };
}

/// `--version` and `--help` print and exit, touching nothing else. A
/// windowed program has no console of its own: print to the terminal it was
/// started from, if any.
fn answer_cli() -> bool {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let version = args.iter().any(|a| a == "--version" || a == "-V");
    let help = args.iter().any(|a| a == "--help" || a == "-h" || a == "/?");
    if !version && !help {
        return false;
    }
    unsafe {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    let name = runitback_core::APP_NAME;
    if version {
        println!("{name} {}", env!("CARGO_PKG_VERSION"));
    } else {
        let usage = [
            "Usage: runitback [--startup]",
            "",
            "  --startup    start in the background (how Windows starts it), ready for its hotkeys",
            "  --version    print the version and exit",
            "  --help       print this and exit",
            "",
            "Alt+Z opens the overlay. Settings are in the overlay.",
        ];
        println!("{name} {}: instant replay, recording, streaming and screenshots for Windows games.\n\n{}", env!("CARGO_PKG_VERSION"), usage.join("\n"));
    }
    true
}

fn main() {
    if answer_cli() {
        return;
    }
    if !claim_single_instance() {
        return;
    }
    init_logging();
    // A windowed app has no console: put panics in the log, with where they happened.
    std::panic::set_hook(Box::new(|info| {
        tracing::error!("panic: {info}
{}", std::backtrace::Backtrace::force_capture());
    }));
    tracing::info!("{} {} starting", runitback_core::APP_NAME, env!("CARGO_PKG_VERSION"));
    log_native_crashes();
    let show = !std::env::args().any(|a| a == "--startup");

    let cfg = Arc::new(RwLock::new(Config::load()));
    runitback_overlay::set_speed(&cfg.read().main.notification_speed);
    runitback_overlay::set_capture_hidden(cfg.read().main.hide_ui_from_capture);
    let status = Arc::new(Mutex::new(Status::default()));
    let notifier = NOTIFIER.get_or_init(runitback_overlay::Overlay::spawn).clone();
    let notify: runitback_capture::Notify = Arc::new(move |n, monitor| {
        if !ingame::notice(&n) {
            notifier.show(n, monitor)
        }
    });
    let ctl = Controller::spawn(cfg.clone(), status.clone(), notify);
    update::start(ctl.clone(), cfg.clone(), !show);
    let (update_ctl, update_status, update_cfg) = (ctl.clone(), status.clone(), cfg.clone());
    // Show/hide goes to the UI at once; everything else straight to capture.
    let (ui_tx, mut ui_rx) = futures::channel::mpsc::unbounded::<UiMsg>();
    listen_for_relaunch(ui_tx.clone());
    let hotkey_ctl = ctl.clone();
    let hotkeys = HOTKEYS
        .get_or_init(|| {
            Arc::new(Hotkeys::spawn(move |c| {
                let _ = match c {
                    Command::ToggleUi => ui_tx.unbounded_send(UiMsg::Toggle),
                    Command::UiBack | Command::UiUp | Command::UiDown | Command::UiLeft | Command::UiRight | Command::UiEnter => ui_tx.unbounded_send(UiMsg::Key(c)),
                    c => {
                        hotkey_ctl.send(c);
                        Ok(())
                    }
                };
            }))
        })
        .clone();
    hotkeys.set(cfg.read().hotkeys());

    gpui_kit::application().with_assets(assets::Assets).run(move |cx| {
        gpui_kit::init(cx);
        let bounds = cx.primary_display().map(|d| d.bounds()).unwrap_or(Bounds { origin: point(px(0.0), px(0.0)), size: size(px(1920.0), px(1080.0)) });
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            kind: WindowKind::PopUp,
            window_background: WindowBackgroundAppearance::Transparent,
            focus: false,
            // Shown by the first `cover_monitor`, already in place.
            show: false,
            is_resizable: false,
            is_movable: false,
            is_minimizable: false,
            app_id: Some(runitback_core::APP_NAME.into()),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            let view = cx.new(|cx| app::Overlay::new(cfg, status, ctl, hotkeys, show, window, cx));
            let weak = view.downgrade();
            window
                .spawn(cx, async move |cx| {
                    while let Some(m) = ui_rx.next().await {
                        let r = weak.update_in(cx, |this, window, cx| match m {
                            // Opened again: a waiting update installs now.
                            UiMsg::Show => {
                                if !update::install_pending(&update_ctl, &update_status, &update_cfg) {
                                    this.show(window, cx)
                                }
                            }
                            UiMsg::Toggle => this.toggle(window, cx),
                            UiMsg::Key(c) => this.key(c, cx),
                        });
                        if r.is_err() {
                            break;
                        }
                    }
                })
                .detach();
            view
        })
        .detach_and_log_err(cx);
    });
}
