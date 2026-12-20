//! The overlay: gpu-screen-recorder-ui's full-screen UI (`OverlayUi.cpp`).
//! A transparent, topmost window over the focused monitor, the game dimmed
//! behind it, the top bar, and a stack of pages. It only edits settings and
//! sends commands; capture runs on its own threads, so nothing here can
//! drop a frame.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use runitback_capture::{Controller, Hotkeys, audio, win};
use runitback_core::config::{Config, RecordOptions};
use runitback_core::hotkey::{self, Hotkey};
use runitback_core::{Command, Status};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use parking_lot::{Mutex, RwLock};

use crate::theme::{self, FONT, Scale, rgba8};
use crate::tray::{Tray, TrayAction};
use crate::widgets::{self, Ui};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Replay,
    Record,
    Stream,
}

impl Mode {
    pub fn title(self) -> &'static str {
        match self {
            Mode::Replay => "Instant Replay",
            Mode::Record => "Record",
            Mode::Stream => "Livestream",
        }
    }

    pub fn opts(self, c: &mut Config) -> &mut RecordOptions {
        match self {
            Mode::Replay => &mut c.replay.record_options,
            Mode::Record => &mut c.record.record_options,
            Mode::Stream => &mut c.streaming.record_options,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Mode::Replay => "replay",
            Mode::Record => "record",
            Mode::Stream => "stream",
        }
    }
}

/// Which folder setting the directory chooser edits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DirTarget {
    Replay,
    Record,
    Screenshot,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Page {
    Front,
    Settings(Mode),
    Screenshot,
    Global,
    Chooser { target: DirTarget, path: PathBuf, selected: Option<PathBuf>, back: Box<Page> },
}

/// A hotkey being set on the global settings page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Slot {
    ShowHide,
    ReplayToggle,
    ReplaySave,
    ReplaySave1,
    ReplaySave10,
    RecordToggle,
    RecordPause,
    RecordWindow,
    StreamToggle,
    Screenshot,
    ScreenshotWindow,
}

impl Slot {
    pub const ALL: [(Slot, &'static str, &'static str); 11] = [
        (Slot::ShowHide, "Show/hide UI:", "Show/hide UI"),
        (Slot::ReplayToggle, "Turn replay on/off:", "Turn replay on/off"),
        (Slot::ReplaySave, "Save replay:", "Save replay"),
        (Slot::ReplaySave1, "Save 1 minute replay:", "Save 1 minute replay"),
        (Slot::ReplaySave10, "Save 10 minute replay:", "Save 10 minute replay"),
        (Slot::RecordToggle, "Start/stop recording:", "Start/stop recording"),
        (Slot::RecordPause, "Pause/unpause recording:", "Pause/unpause recording"),
        (Slot::RecordWindow, "Start/stop recording a window:", "Start/stop recording a window"),
        (Slot::StreamToggle, "Start/stop streaming:", "Start/stop streaming"),
        (Slot::Screenshot, "Take a screenshot:", "Take a screenshot"),
        (Slot::ScreenshotWindow, "Take a screenshot of a window:", "Take a screenshot of a window"),
    ];

    pub fn get(self, c: &Config) -> Option<Hotkey> {
        match self {
            Slot::ShowHide => c.main.show_hide_hotkey,
            Slot::ReplayToggle => c.replay.start_stop_hotkey,
            Slot::ReplaySave => c.replay.save_hotkey,
            Slot::ReplaySave1 => c.replay.save_1_min_hotkey,
            Slot::ReplaySave10 => c.replay.save_10_min_hotkey,
            Slot::RecordToggle => c.record.start_stop_hotkey,
            Slot::RecordPause => c.record.pause_unpause_hotkey,
            Slot::RecordWindow => c.record.start_stop_window_hotkey,
            Slot::StreamToggle => c.streaming.start_stop_hotkey,
            Slot::Screenshot => c.screenshot.take_screenshot_hotkey,
            Slot::ScreenshotWindow => c.screenshot.take_screenshot_window_hotkey,
        }
    }

    pub fn set(self, c: &mut Config, h: Option<Hotkey>) {
        let field = match self {
            Slot::ShowHide => &mut c.main.show_hide_hotkey,
            Slot::ReplayToggle => &mut c.replay.start_stop_hotkey,
            Slot::ReplaySave => &mut c.replay.save_hotkey,
            Slot::ReplaySave1 => &mut c.replay.save_1_min_hotkey,
            Slot::ReplaySave10 => &mut c.replay.save_10_min_hotkey,
            Slot::RecordToggle => &mut c.record.start_stop_hotkey,
            Slot::RecordPause => &mut c.record.pause_unpause_hotkey,
            Slot::RecordWindow => &mut c.record.start_stop_window_hotkey,
            Slot::StreamToggle => &mut c.streaming.start_stop_hotkey,
            Slot::Screenshot => &mut c.screenshot.take_screenshot_hotkey,
            Slot::ScreenshotWindow => &mut c.screenshot.take_screenshot_window_hotkey,
        };
        *field = h;
    }

    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|s| s.0 == self).map(|s| s.2).unwrap_or("")
    }
}

pub type Pick = Rc<dyn Fn(&mut Overlay, String, &mut Window, &mut Context<Overlay>)>;
pub type Apply = Rc<dyn Fn(&mut Config, &str)>;

pub struct Overlay {
    pub cfg: Arc<RwLock<Config>>,
    pub(crate) status: Arc<Mutex<Status>>,
    pub st: Status,
    pub ctl: Controller,
    hotkeys: Arc<Hotkeys>,
    pub page: Page,
    pub open_tile: Option<usize>,
    pub open_combo: Option<SharedString>,
    inputs: HashMap<String, Entity<InputState>>,
    pub editing_hotkey: Option<Slot>,
    pub devices: Vec<(String, String, bool)>,
    pub apps: Vec<String>,
    pub monitors: Vec<win::Monitor>,
    pub scroll: ScrollHandle,
    pub startup_enabled: bool,
    focus: FocusHandle,
    hwnd: isize,
    pub visible: bool,
    /// Shown but still cloaked: uncloaked once GPUI has drawn a frame of
    /// this size (physical pixels), or when the deadline passes.
    reveal: Option<((i32, i32), std::time::Instant)>,
    /// The window to give focus back to on hide (the game), if we took it.
    focus_back: isize,
    /// The menu drawn inside an exclusive-fullscreen game (see `ingame`).
    pub(crate) ingame: Option<crate::ingame_menu::InGame>,
    tray: Option<Tray>,
    /// Settings were changed on a mode's page while that mode was running.
    changed_while_running: bool,
    subs: Vec<Subscription>,
}

impl Overlay {
    pub fn new(cfg: Arc<RwLock<Config>>, status: Arc<Mutex<Status>>, ctl: Controller, hotkeys: Arc<Hotkeys>, show: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hwnd = crate::window_handle(window);
        crate::prepare_overlay_window(hwnd);
        // Closed, the menu is cloaked: GPUI draws it at Windows' default size
        // first, and that frame showed as an empty outlined box until it
        // redrew over the whole monitor.
        crate::set_cloak(hwnd, true);
        crate::set_capture_hidden(hwnd, cfg.read().main.hide_ui_from_capture);
        let tray = if cfg.read().main.show_tray_icon {
            Tray::new().map_err(|e| tracing::warn!("no tray icon: {e:#}")).ok()
        } else {
            None
        };
        crate::apply_theme(window, cx);
        // Status poll for timers, the tray and the tiles (GSR polls each frame).
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(250)).await;
                if this.update_in(cx, |this, window, cx| this.tick(window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let mut me = Self {
            cfg,
            status,
            st: Status::default(),
            ctl,
            hotkeys,
            page: Page::Front,
            open_tile: None,
            open_combo: None,
            inputs: HashMap::new(),
            editing_hotkey: None,
            devices: Vec::new(),
            apps: Vec::new(),
            monitors: Vec::new(),
            scroll: ScrollHandle::new(),
            startup_enabled: crate::startup::enabled(),
            focus: cx.focus_handle(),
            hwnd,
            visible: false,
            reveal: None,
            focus_back: 0,
            ingame: None,
            tray,
            changed_while_running: false,
            subs: Vec::new(),
        };
        if show {
            me.show(window, cx);
            // `RUNITBACK_PAGE=replay|record|stream|screenshot|global` opens a page (for screenshots).
            me.page = match std::env::var("RUNITBACK_PAGE").as_deref() {
                Ok("replay") => Page::Settings(Mode::Replay),
                Ok("record") => Page::Settings(Mode::Record),
                Ok("stream") => Page::Settings(Mode::Stream),
                Ok("screenshot") => Page::Screenshot,
                Ok("global") => Page::Global,
                _ => Page::Front,
            };
        } else {
            crate::show_window(hwnd, false);
        }
        me
    }

    // --- Showing and hiding ---------------------------------------------------

    /// Covers the monitor the user is on, over the game, and takes the mouse
    /// and keyboard from it, except over exclusive fullscreen (which a
    /// focus change minimizes).
    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::update::announce(self.cfg.read().main.auto_update);
        // Over an exclusive-fullscreen game a window would minimize it:
        // draw the menu inside the game instead, when allowed.
        if let Some(pid) = crate::ingame::target()
            && crate::ingame::open_menu(pid)
        {
            self.open_ingame(cx);
            return;
        }
        self.monitors = win::monitors();
        let mon = win::focused_monitor();
        let take_focus = !crate::exclusive_fullscreen();
        self.focus_back = if take_focus { crate::foreground() } else { 0 };
        if self.focus_back == self.hwnd {
            self.focus_back = 0;
        }
        if let Some(m) = self.monitors.iter().find(|m| m.handle == mon).or(self.monitors.first()) {
            self.reveal = Some(((m.width, m.height), std::time::Instant::now() + Duration::from_secs(1)));
            crate::cover_monitor(self.hwnd, m.left, m.top, m.width, m.height, take_focus);
        }
        self.refresh_audio(cx);
        self.page = Page::Front;
        self.open_tile = None;
        self.open_combo = None;
        self.visible = true;
        self.apply_hotkeys();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Uncloaks the menu once it's drawn at the size it was shown at (or a
    /// second after it was shown, whatever it has drawn by then).
    fn try_reveal(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some((size, deadline)) = self.reveal else { return };
        let (s, f) = (window.viewport_size(), window.scale_factor());
        let drawn = ((s.width.as_f32() * f).round() as i32, (s.height.as_f32() * f).round() as i32);
        let late = std::time::Instant::now() >= deadline;
        if drawn != size && !late {
            return;
        }
        if drawn != size {
            tracing::warn!("menu drawn at {drawn:?}, not {size:?}; showing it anyway");
        }
        self.reveal = None;
        // After the frame being drawn now is on screen; not if closed since.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(20)).await;
            let _ = this.update(cx, |this, _| {
                if this.visible && this.reveal.is_none() {
                    crate::set_cloak(this.hwnd, false);
                }
            });
        })
        .detach();
    }

    pub fn hide(&mut self, cx: &mut Context<Self>) {
        if self.ingame.is_some() {
            return self.close_ingame(cx);
        }
        self.leave_settings();
        self.editing_hotkey = None;
        self.reveal = None;
        crate::set_cloak(self.hwnd, true);
        crate::show_window(self.hwnd, false);
        crate::give_focus_back(std::mem::take(&mut self.focus_back));
        self.visible = false;
        self.apply_hotkeys();
        cx.notify();
    }

    /// The global hotkeys, plus Esc while the UI is open: the UI doesn't
    /// have the keyboard (the game keeps it), so Esc is caught globally.
    pub(crate) fn apply_hotkeys(&self) {
        let mut keys = self.cfg.read().hotkeys();
        if self.visible {
            keys.push((Hotkey::new(0, 0x1B), Command::UiBack));
        }
        if self.ingame.is_some() {
            // VK_UP, VK_DOWN, VK_LEFT, VK_RIGHT, VK_RETURN.
            keys.extend([(0x26, Command::UiUp), (0x28, Command::UiDown), (0x25, Command::UiLeft), (0x27, Command::UiRight), (0x0D, Command::UiEnter)].map(|(vk, c)| (Hotkey::new(0, vk), c)));
        }
        self.hotkeys.set(keys);
    }

    pub fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible { self.hide(cx) } else { self.show(window, cx) }
    }

    /// Sends a command; the UI stays open (close it yourself). Window
    /// captures skip our own window; whether the menu shows in a monitor
    /// capture is the "Hide this menu from recordings" setting.
    pub fn act(&mut self, cmd: Command, cx: &mut Context<Self>) {
        self.ctl.send(cmd);
        cx.notify();
    }

    /// Re-lists audio devices and apps on a background thread. These are COM
    /// calls; on the UI thread, COM pumps window messages while it waits,
    /// which re-entered GPUI mid-update (a crash when reopening the UI
    /// during a recording).
    pub fn refresh_audio(&mut self, cx: &mut Context<Self>) {
        let task = cx.background_executor().spawn(async {
            let devices = audio::devices();
            let mut apps: Vec<String> = audio::audio_sessions().into_iter().map(|(_, e)| e).collect();
            apps.sort_by_key(|a| a.to_lowercase());
            apps.dedup();
            (devices, apps)
        });
        cx.spawn(async move |this, cx| {
            let (devices, apps) = task.await;
            let _ = this.update(cx, |this, cx| {
                this.devices = devices;
                this.apps = apps;
                cx.notify();
            });
        })
        .detach();
    }

    pub fn go(&mut self, page: Page, cx: &mut Context<Self>) {
        self.leave_settings();
        self.page = page;
        self.open_tile = None;
        self.open_combo = None;
        self.scroll = ScrollHandle::new();
        cx.notify();
    }

    /// GSR's "settings have been modified, you may need to restart" notice.
    fn leave_settings(&mut self) {
        if let Page::Settings(m) = &self.page
            && self.changed_while_running
        {
            let what = match m {
                Mode::Replay => "Replay settings have been modified. You may need to restart replay to apply the changes.",
                Mode::Record => "Recording settings have been modified. You may need to restart recording to apply the changes.",
                Mode::Stream => "Streaming settings have been modified. You may need to restart streaming to apply the changes.",
            };
            crate::notify(runitback_core::Notice::Info(what.into()));
        }
        self.changed_while_running = false;
    }

    // --- Settings -------------------------------------------------------------

    /// Changes settings, saves them, and re-registers hotkeys if they changed.
    pub fn edit(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Config)) {
        let mut c = self.cfg.write();
        let before = c.hotkeys();
        f(&mut c);
        if let Err(e) = c.save() {
            tracing::warn!("saving settings: {e:#}");
        }
        let after = c.hotkeys();
        runitback_overlay::set_speed(&c.main.notification_speed);
        crate::set_capture_hidden(self.hwnd, c.main.hide_ui_from_capture);
        runitback_overlay::set_capture_hidden(c.main.hide_ui_from_capture);
        drop(c);
        if before != after && self.editing_hotkey.is_none() {
            self.apply_hotkeys();
        }
        if let Page::Settings(m) = self.page {
            let running = match m {
                Mode::Replay => self.st.replay.is_some(),
                Mode::Record => self.st.recording.is_some(),
                Mode::Stream => self.st.streaming.is_some(),
            };
            self.changed_while_running |= running;
        }
        cx.notify();
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let actions = self.tray.as_ref().map(|t| t.actions()).unwrap_or_default();
        for a in actions {
            match a {
                TrayAction::ShowHide => self.toggle(window, cx),
                TrayAction::Quit => {
                    self.ctl.shutdown();
                    cx.quit();
                    return;
                }
            }
        }
        self.st = self.status.lock().clone();
        self.try_reveal(window, cx);
        let visible = self.visible;
        // The in-game menu is drawn inside the game: the window stays hidden.
        crate::hide_strays(self.hwnd, visible && self.ingame.is_none());
        if let Some(t) = self.tray.as_mut() {
            t.sync(&self.st, visible);
        }
        if self.ingame.is_some() {
            self.draw_ingame(false);
        }
        if self.visible {
            cx.notify();
        }
    }

    pub fn tint_vendor(&self) -> Option<&'static str> {
        self.st.encoders.as_ref().and_then(|e| e.pick("auto")).map(|e| match e.vendor() {
            "NVIDIA" => "nvidia",
            "Intel" => "intel",
            _ => "amd",
        })
    }

    pub fn ui(&self, window: &Window) -> Ui {
        let c = self.cfg.read();
        let tint = theme::tint_for(&c.main.tint_color, self.tint_vendor());
        Ui { s: Scale::new(window, c.main.rounded_corners), c: theme::colors(tint) }
    }

    // --- Shared widgets with state ----------------------------------------------

    /// A combo box; `pick` gets the chosen id.
    #[allow(clippy::too_many_arguments)]
    pub fn combo(&self, ui: Ui, key: impl Into<SharedString>, opts: Vec<(String, String, bool)>, selected: &str, min_w: Pixels, pick: Pick, cx: &mut Context<Self>) -> AnyElement {
        let key: SharedString = key.into();
        let text = opts.iter().find(|o| o.0 == selected).map(|o| o.1.clone()).unwrap_or_else(|| selected.to_string());
        let open = self.open_combo.as_ref() == Some(&key);
        let k = key.clone();
        let face = widgets::combo_face(ui, ElementId::Name(key.clone()), text, min_w)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_combo = if this.open_combo.as_ref() == Some(&k) { None } else { Some(k.clone()) };
                cx.notify();
            }));
        let mut wrap = div().flex_none().child(face);
        if open {
            let items = opts
                .into_iter()
                .map(|(id, text, enabled)| {
                    let pick = pick.clone();
                    let cb: Box<dyn Fn(&ClickEvent, &mut Window, &mut App)> = Box::new(cx.listener(move |this, _, window, cx| {
                        this.open_combo = None;
                        pick(this, id.clone(), window, cx);
                        cx.notify();
                    }));
                    (SharedString::from(text), enabled, cb)
                })
                .collect();
            let list = widgets::combo_list(ui, min_w, items).on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
            wrap = wrap.child(deferred(anchored().snap_to_window().child(list)).with_priority(2));
        }
        wrap.into_any_element()
    }

    /// A text entry bound to a setting; created once per key.
    #[allow(clippy::too_many_arguments)]
    pub fn entry(&mut self, ui: Ui, key: &str, width: Pixels, init: impl FnOnce(&Config) -> String, masked: bool, apply: Apply, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let input = match self.inputs.get(key) {
            Some(i) => i.clone(),
            None => {
                let value = init(&self.cfg.read());
                let input = cx.new(|cx| InputState::new(window, cx).masked(masked).default_value(value));
                self.subs.push(cx.subscribe_in(&input, window, move |this: &mut Self, input, ev: &InputEvent, _, cx| {
                    if matches!(ev, InputEvent::Change) {
                        let v = input.read(cx).value().to_string();
                        let apply = apply.clone();
                        this.edit(cx, move |c| apply(c, &v));
                    }
                }));
                self.inputs.insert(key.to_string(), input.clone());
                input
            }
        };
        let focused = input.read(cx).focus_handle(cx).is_focused(window);
        use gpui_kit::component::{Sizable as _, Size};
        // Text at GSR's body size; the input brings its own side padding.
        let mut field = Input::new(&input).appearance(false).with_size(Size::Size(ui.s.body() / 0.875));
        if masked {
            field = field.mask_toggle();
        }
        widgets::entry_box(ui, focused, width).on_mouse_down(MouseButton::Left, {
            let hwnd = self.hwnd;
            move |_, _, cx| {
                // Typing needs the keyboard: the one time the UI takes focus.
                crate::activate(hwnd);
                cx.stop_propagation()
            }
        }).child(div().flex_1().child(field)).into_any_element()
    }

    /// Forgets an entry (when its row is removed), so a new one starts fresh.
    pub fn drop_entries(&mut self, prefix: &str) {
        self.inputs.retain(|k, _| !k.starts_with(prefix));
    }

    /// Starts setting a hotkey ("Press a key combination to use for the hotkey").
    pub fn start_hotkey(&mut self, slot: Slot, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_hotkey = Some(slot);
        // Like GSR's keyboard grab: no global hotkey fires while choosing one.
        self.hotkeys.set(Vec::new());
        crate::activate(self.hwnd);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn end_hotkey(&mut self) {
        self.editing_hotkey = None;
        self.apply_hotkeys();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        if let Some(slot) = self.editing_hotkey {
            cx.stop_propagation();
            match k.key.as_str() {
                "escape" => self.end_hotkey(),
                "backspace" => {
                    self.edit(cx, |c| slot.set(c, None));
                    self.end_hotkey();
                }
                name => {
                    if let Some(vk) = hotkey::vk_from_name(name) {
                        let m = &k.modifiers;
                        let mods = (m.alt as u32 * hotkey::MOD_ALT) | (m.control as u32 * hotkey::MOD_CONTROL) | (m.shift as u32 * hotkey::MOD_SHIFT) | (m.platform as u32 * hotkey::MOD_WIN);
                        // GSR: alphanumeric keys need a modifier.
                        let alnum = (0x30..=0x39).contains(&vk) || (0x41..=0x5A).contains(&vk);
                        if !(alnum && mods == 0) {
                            let h = Hotkey::new(mods, vk);
                            self.edit(cx, |c| {
                                // A key can do one thing: take it from any other action.
                                for (s, _, _) in Slot::ALL {
                                    if s != slot && s.get(c) == Some(h) {
                                        s.set(c, None);
                                    }
                                }
                                slot.set(c, Some(h));
                            });
                            self.end_hotkey();
                        }
                    }
                }
            }
            cx.notify();
            return;
        }
        if k.key == "escape" {
            self.back(cx);
        }
        let _ = window;
    }

    /// A key from the global hotkeys while the UI is open.
    pub fn key(&mut self, c: Command, cx: &mut Context<Self>) {
        if c == Command::UiBack { self.back(cx) } else { self.ingame_key(c, cx) }
    }

    /// Esc. GSR: it goes back to the previous page, or closes the UI.
    pub fn back(&mut self, cx: &mut Context<Self>) {
        if !self.visible {
            return;
        }
        if self.ingame.is_some() {
            return self.ingame_key(Command::UiBack, cx);
        }
        if self.editing_hotkey.is_some() {
            self.end_hotkey();
        } else if self.open_combo.take().is_some() || self.open_tile.take().is_some() {
        } else {
            match &self.page {
                Page::Front => self.hide(cx),
                Page::Chooser { back, .. } => {
                    let back = (**back).clone();
                    self.go(back, cx);
                }
                _ => self.go(Page::Front, cx),
            }
        }
        cx.notify();
    }

    // --- Shell --------------------------------------------------------------

    /// The top bar: title and close button (`OverlayUi::create_top_bar`, without the logo).
    fn top_bar(&self, ui: Ui, window: &Window, cx: &mut Context<Self>) -> Div {
        // The reference's bar: 80 px; the title in Segoe UI Bold 31.9 px with
        // its cap top at y 30, centred on x 966; a 16 px cross at (1872, 32).
        use crate::front::{Geo, svg_at, text};
        let g = Geo::new(ui, window);
        let pad = g.l(6.0);
        let close = div()
            .id("close")
            .absolute()
            .left(g.x(1872.0) - pad)
            .top(g.y(32.0) - pad)
            .size(g.l(16.0) + pad * 2.0)
            .border(g.l(2.0))
            .border_color(transparent_black())
            .hover(move |s| s.border_color(ui.c.tint))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| this.hide(cx)));
        div()
            .absolute()
            .top_0()
            .left_0()
            .w_full()
            .h(g.l(80.0))
            .bg(rgba8(0, 0, 0, 235))
            .child(text(g, runitback_core::APP_NAME, 966.0, 30.0, 31.9, true, ui.c.text, true))
            .child(svg_at(g, "menu/close.svg", 1872.0, 32.0, 1887.0, 47.0))
            .child(close)
    }

    /// GSR's hotkey prompt, drawn over the page.
    fn hotkey_prompt(&self, ui: Ui, slot: Slot) -> Div {
        let pad = ui.s.s(0.01);
        let current = slot.get(&self.cfg.read()).map(|h| h.to_string()).unwrap_or_default();
        div().absolute().size_full().flex().items_center().justify_center().child(
            widgets::accent_rect(ui, ui.c.page_bg, ui.s.s(0.004)).min_h(ui.s.s(0.13)).px(pad).py(pad + ui.s.s(0.004)).child(
                v_flex()
                    .items_center()
                    .gap(pad)
                    .child(widgets::title(ui, format!("Press a key combination to use for the hotkey: \"{}\"", slot.name())))
                    .child(h_flex().items_center().gap(ui.s.p(2.0)).child(div().text_size(ui.s.top_bar()).font_weight(FontWeight::BOLD).text_color(ui.c.text).child(current)).child(div().w(ui.s.p((0.002 * ui.s.h).max(2.0))).h(ui.s.top_bar()).bg(theme::white())))
                    .child(
                        v_flex()
                            .items_center()
                            .child(widgets::label(ui, "Alpha-numerical keys can't be used alone in hotkeys, they have to be used one or more of these keys: Alt, Ctrl, Shift and Super."))
                            .child(widgets::label(ui, "Press Esc or click to cancel or Backspace to remove the hotkey.")),
                    ),
            ),
        )
    }
}

use gpui_kit::base::{h_flex, v_flex};

impl Render for Overlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.try_reveal(window, cx);
        let ui = self.ui(window);
        let page = match self.page.clone() {
            Page::Front => self.front_page(ui, window, cx).into_any_element(),
            Page::Settings(m) => self.settings_page(ui, m, window, cx).into_any_element(),
            Page::Screenshot => self.screenshot_page(ui, window, cx).into_any_element(),
            Page::Global => self.global_page(ui, window, cx).into_any_element(),
            Page::Chooser { target, path, selected, back } => self.chooser_page(ui, target, path, selected, *back, window, cx).into_any_element(),
        };
        let editing = self.editing_hotkey;
        div()
            .id("overlay")
            .size_full()
            .relative()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            // GSR dims what's behind (0,0,0,100); the window itself is transparent.
            // The screen behind is dimmed by half, as in the reference.
            .bg(rgba8(0, 0, 0, 128))
            .font_family(FONT)
            .text_color(ui.c.text)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.editing_hotkey.is_some() {
                        this.end_hotkey();
                    }
                    this.open_tile = None;
                    this.open_combo = None;
                    cx.notify();
                }),
            )
            .child(self.top_bar(ui, window, cx))
            .child(page)
            .when_some(editing, |d, slot| d.child(self.hotkey_prompt(ui, slot)))
    }
}
