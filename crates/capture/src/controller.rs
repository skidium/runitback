//! The capture controller: one thread owning every ffmpeg session. It keeps
//! our engine (WGC → NVENC/AMF/QSV, replay, recording and streaming able to
//! run at once) and carries gpu-screen-recorder-ui's behaviour on top: the
//! RAM replay buffer, save 1/10 minutes, replay autostart (at launch, when a
//! game starts, on AC power only), suspending replay while recording,
//! restart-on-save, window recording, screenshots, naming and foldering
//! saves after the game, clipboard and a command to run on each save.
//! Saves run on worker threads so the next hotkey is never kept waiting.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use runitback_core::config::{Config, RecordOptions};
use runitback_core::{Command, Encoder, Encoders, Notice, Running, Status, paths};
use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Mutex, RwLock};

use crate::audio::{self, Pump, Source};
use crate::ffmpeg::{self, Output, Process, SEGMENT_SECONDS, Target, Track};
use crate::ring::TsRing;
use crate::win;

/// Shows a notice on the overlay, on the given monitor (an HMONITOR).
pub type Notify = Arc<dyn Fn(Notice, isize) + Send + Sync>;

enum Request {
    Do(Command),
    Shutdown(Sender<()>),
}

#[derive(Clone)]
pub struct Controller {
    tx: Sender<Request>,
}

impl Controller {
    pub fn spawn(config: Arc<RwLock<Config>>, status: Arc<Mutex<Status>>, notify: Notify) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        std::thread::Builder::new().name("capture".into()).spawn(move || run(rx, config, status, notify)).expect("spawn capture thread");
        Self { tx }
    }

    pub fn send(&self, c: Command) {
        let _ = self.tx.send(Request::Do(c));
    }

    /// Stops everything and finishes any recording; blocks until done.
    pub fn shutdown(&self) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        if self.tx.send(Request::Shutdown(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(30));
        }
    }
}

/// A running ffmpeg and the audio pumps feeding it.
struct Live {
    proc: Process,
    pumps: Vec<Pump>,
    started: Instant,
}

impl Live {
    fn stop(self) -> bool {
        self.pumps.iter().for_each(Pump::signal);
        let ok = self.proc.stop();
        self.pumps.into_iter().for_each(Pump::stop);
        ok
    }
}

/// Everything needed to (re)start a capture, fixed when it starts.
#[derive(Clone)]
struct Plan {
    opts: RecordOptions,
    exclude_metadata: bool,
    enc: Encoder,
    target: Target,
    monitor: isize,
}

enum Buffer {
    Ram(Arc<Mutex<TsRing>>),
    Disk { dir: PathBuf, wrap: u32 },
}

struct Replay {
    live: Live,
    buffer: Buffer,
    plan: Plan,
    started: Instant,
    seconds: u32,
    /// Started by the user rather than by an autostart rule.
    manual: bool,
    /// The game whose launch started it ("turn on when starting a game").
    game: Option<isize>,
}

struct Recording {
    live: Option<Live>,
    parts: Vec<PathBuf>,
    out: PathBuf,
    plan: Plan,
}

/// Where a save goes and what it's called (GSR's folder/name options).
#[derive(Clone, Default)]
struct Naming {
    folder: Option<String>,
    name: Option<String>,
}

struct Ctl {
    ffmpeg: Option<PathBuf>,
    enc: Encoders,
    cfg: Arc<RwLock<Config>>,
    status: Arc<Mutex<Status>>,
    notify: Notify,
    replay: Option<Replay>,
    recording: Option<Recording>,
    stream: Option<(Live, Plan)>,
    /// Replay was stopped for a recording ("Suspend replay while recording")
    /// and comes back when it ends; whether it had been started by hand.
    suspended: Option<bool>,
    /// Desktop Duplication failed right after starting (a game holding the
    /// screen in true exclusive fullscreen): Windows Graphics Capture until then.
    no_duplication_until: Option<Instant>,
    last_auto_check: Instant,
    /// When to restart the capture of the replay turned on at startup.
    refresh_at: Option<Instant>,
    /// The replay's frame count at the start of the current rate check.
    rate_mark: Option<(Instant, u64)>,
}

fn run(rx: Receiver<Request>, cfg: Arc<RwLock<Config>>, status: Arc<Mutex<Status>>, notify: Notify) {
    let ffmpeg = match ffmpeg::find() {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::error!("{e:#}");
            status.lock().fatal = Some(format!("{e:#}"));
            None
        }
    };
    let enc = ffmpeg.as_deref().map(ffmpeg::probe).unwrap_or_default();
    status.lock().encoders = Some(enc.clone());
    let mut c = Ctl { ffmpeg, enc, cfg, status, notify, replay: None, recording: None, stream: None, suspended: None, no_duplication_until: None, last_auto_check: Instant::now(), refresh_at: None, rate_mark: None };
    // "Turn on replay when this program starts".
    if c.cfg.read().replay.turn_on_replay_automatically_mode == "turn_on_at_system_startup" && c.power_allows() {
        let r = c.start_replay(false, None);
        c.refresh_at = r.is_ok().then(|| Instant::now() + Duration::from_secs(120));
        c.report(r);
    }
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Request::Do(cmd)) => c.handle(cmd),
            Ok(Request::Shutdown(done)) => {
                c.stop_all();
                let _ = done.send(());
                return;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(_) => {
                c.stop_all();
                return;
            }
        }
        c.check_crashed();
        c.refresh_startup_replay();
        c.log_low_rate();
        c.autostart();
        c.publish();
    }
}

impl Ctl {
    fn handle(&mut self, cmd: Command) {
        let r = match cmd {
            Command::ToggleUi | Command::UiBack | Command::UiUp | Command::UiDown | Command::UiLeft | Command::UiRight | Command::UiEnter => Ok(()),
            Command::ToggleReplay if self.replay.is_some() => {
                self.stop_replay(true);
                Ok(())
            }
            Command::ToggleReplay => self.start_replay(true, None),
            Command::SaveReplay => self.save_replay(None),
            Command::SaveReplay1Min => self.save_replay(Some(60)),
            Command::SaveReplay10Min => self.save_replay(Some(600)),
            Command::ToggleRecording | Command::ToggleRecordingWindow if self.recording.is_some() => {
                self.stop_recording(None);
                Ok(())
            }
            Command::ToggleRecording => self.start_recording(false),
            Command::ToggleRecordingWindow => self.start_recording(true),
            Command::TogglePause => self.toggle_pause(),
            Command::ToggleStream if self.stream.is_some() => {
                self.stop_stream();
                Ok(())
            }
            Command::ToggleStream => self.start_stream(),
            Command::TakeScreenshot => self.screenshot(false),
            Command::TakeScreenshotWindow => self.screenshot(true),
        };
        self.report(r);
    }

    fn report(&self, r: Result<(), String>) {
        if let Err(e) = r {
            tracing::warn!("{e}");
            (self.notify)(Notice::Error(e), win::focused_monitor());
        }
    }

    /// Shows a notice if that mode's "Show … notifications" is on.
    fn tell(&self, n: Notice, monitor: isize) {
        let c = self.cfg.read();
        let on = match n {
            Notice::Error(_) => true,
            Notice::ReplayOn | Notice::ReplayOff | Notice::SavingReplay | Notice::ReplaySaved(_) => c.replay.record_options.show_notifications,
            Notice::StreamStarted | Notice::StreamStopped => c.streaming.record_options.show_notifications,
            Notice::ScreenshotSaved(_) => c.screenshot.show_notifications,
            _ => c.record.record_options.show_notifications,
        };
        drop(c);
        if on {
            (self.notify)(n, monitor);
        }
    }

    /// What `tell` decides, for worker threads that only have a copy.
    fn teller(&self) -> impl Fn(Notice, isize) + Send + 'static {
        let (cfg, notify) = (self.cfg.clone(), self.notify.clone());
        move |n, m| {
            let c = cfg.read();
            let on = match n {
                Notice::Error(_) => true,
                Notice::ReplaySaved(_) => c.replay.record_options.show_notifications,
                Notice::ScreenshotSaved(_) => c.screenshot.show_notifications,
                _ => c.record.record_options.show_notifications,
            };
            drop(c);
            if on {
                notify(n, m);
            }
        }
    }

    fn publish(&self) {
        let mut s = self.status.lock();
        match &self.replay {
            Some(r) => {
                s.replay_time = r.plan_time();
                s.replay_buffer_seconds = match &r.buffer {
                    Buffer::Ram(ring) => ring.lock().seconds(Instant::now()).min(r.plan_time() as u64),
                    Buffer::Disk { .. } => r.started.elapsed().as_secs().min(r.plan_time() as u64),
                };
            }
            None => s.replay_buffer_seconds = 0,
        }
    }

    fn plan(&self, opts: &RecordOptions, window: bool) -> Result<Plan, String> {
        if self.ffmpeg.is_none() {
            return Err(self.status.lock().fatal.clone().unwrap_or_else(|| "ffmpeg is missing".into()));
        }
        // "Auto" with no hardware encoder that works (an old or unsupported
        // GPU, a driver that's too old): encode on the CPU rather than fail.
        let enc = self.enc.pick(&opts.video_codec).or_else(|| {
            let sw = (opts.video_codec == "auto").then(|| self.enc.pick("h264_software")).flatten();
            if sw.is_some() {
                tracing::warn!("no hardware video encoder works here; encoding H264 on the CPU");
            }
            sw
        });
        let enc = enc.ok_or_else(|| {
            if opts.video_codec == "auto" {
                "Capture failed. No video encoder works on this system, not even the CPU one. Reinstall RunItBack and update your graphics driver.".to_string()
            } else {
                "Capture failed. Your system doesn't support the video codec you have chosen. Change video codec and try again.".to_string()
            }
        })?;
        let (target, monitor) = resolve_target(&opts.record_area_option, window)?;
        let mut opts = opts.clone();
        let mode = self.cfg.read().main.performance_mode.clone();
        if mode == "low" || (mode == "auto" && enc.name == "libx264") {
            low_end(&mut opts);
        }
        // A screen's frame size is fixed now, in its shape: a game changing
        // the resolution later is stretched to fill it, not cropped.
        if let Target::Monitor(m) = target
            && let Some(mon) = win::monitors().into_iter().find(|x| x.handle == m)
        {
            let native = (mon.width.max(2) as u32, mon.height.max(2) as u32);
            let bound = if opts.change_video_resolution { (opts.video_width, opts.video_height) } else { native };
            (opts.video_width, opts.video_height) = fit(native, bound);
            opts.change_video_resolution = true;
        }
        let target = self.duplication(target, &opts, &enc);
        Ok(Plan { opts, exclude_metadata: self.cfg.read().main.exclude_metadata, enc, target, monitor })
    }

    /// Starts ffmpeg (and its audio pumps) for a plan.
    fn launch(&self, plan: &Plan, out: Output, cwd: Option<&Path>, stdout: Option<Box<dyn FnOnce(std::process::ChildStdout) + Send>>) -> Result<Live, String> {
        let (tracks, pumps) = audio_tracks(&plan.opts);
        let args = ffmpeg::args(&plan.opts, plan.exclude_metadata, &plan.enc, plan.target, &tracks, &out);
        match Process::spawn(self.ffmpeg.as_ref().unwrap(), &args, cwd, stdout) {
            Ok(proc) => Ok(Live { proc, pumps, started: Instant::now() }),
            Err(e) => {
                pumps.into_iter().for_each(Pump::stop);
                Err(format!("{e:#}"))
            }
        }
    }

    fn power_allows(&self) -> bool {
        !self.cfg.read().replay.only_start_replay_if_power_supply_connected || win::power_connected()
    }

    // --- Replay -----------------------------------------------------------

    fn start_replay(&mut self, manual: bool, game: Option<isize>) -> Result<(), String> {
        let cfg = self.cfg.read().clone();
        let plan = self.plan(&cfg.replay.record_options, false)?;
        let container = container(&plan.opts, &cfg.replay.container);
        let seconds = cfg.replay.replay_time.max(5);
        let (live, buffer) = if cfg.replay.replay_storage == "disk" {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!("runitback-replay-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
            std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to start replay. Failed to create {}: {e}", dir.display()))?;
            // Three spare segments so a save can read the oldest ones before
            // ffmpeg wraps around and rewrites them.
            let wrap = seconds.div_ceil(SEGMENT_SECONDS) + 3;
            let live = self.launch(&plan, Output::Ring { dir: dir.clone(), wrap, container }, Some(&dir), None)?;
            (live, Buffer::Disk { dir, wrap })
        } else {
            let ring = Arc::new(Mutex::new(TsRing::new(seconds)));
            let live = self.launch_into_ring(&plan, container, ring.clone(), 0.0)?;
            (live, Buffer::Ram(ring))
        };
        self.tell(Notice::ReplayOn, plan.monitor);
        self.status.lock().replay = Some(Running::new());
        self.replay = Some(Replay { live, buffer, plan, started: Instant::now(), seconds, manual, game });
        Ok(())
    }

    fn stop_replay(&mut self, announce: bool) {
        if let Some(r) = self.replay.take() {
            r.live.stop();
            if let Buffer::Disk { dir, .. } = &r.buffer {
                let _ = std::fs::remove_dir_all(dir);
            }
            self.status.lock().replay = None;
            if announce {
                self.tell(Notice::ReplayOff, r.plan.monitor);
            }
        }
    }

    /// Saves the last `seconds` (the whole replay length when `None`).
    fn save_replay(&mut self, seconds: Option<u32>) -> Result<(), String> {
        let cfg = self.cfg.read().replay.clone();
        let Some(r) = &self.replay else { return Err("Replay isn't turned on".into()) };
        let full = r.plan_time();
        let seconds = match seconds {
            Some(s) if s > full => return Err(format!("The replay duration is shorter than {} minute{}", s / 60, if s > 60 { "s" } else { "" })),
            Some(s) => s,
            None => full,
        };
        let naming = naming(&cfg.organize_into_folders, &cfg.name_after_captured_application);
        let ext = container(&r.plan.opts, &cfg.container);
        let dir = naming.folder.as_ref().map(|f| cfg.save_directory.join(f)).unwrap_or_else(|| cfg.save_directory.clone());
        let out = paths::reserve_for(&dir, "Replay", naming.name.as_deref(), &ext).map_err(|_| "Failed to save replay, make sure the replay save directory is writable".to_string())?;
        let monitor = r.plan.monitor;
        let mut remux: Vec<String> = vec!["-map".into(), "0".into(), "-c".into(), "copy".into()];
        if ext == "mp4" || ext == "mov" {
            remux.extend(["-movflags".into(), "+faststart".into()]);
        }
        remux.extend(["-f".into(), ffmpeg::muxer(&ext).into(), out.to_string_lossy().into_owned()]);
        // Take what to save now, before anything moves on.
        let job: Box<dyn FnOnce(&Path) -> anyhow::Result<()> + Send> = match &r.buffer {
            Buffer::Ram(ring) => {
                let data = ring.lock().snapshot(seconds, Instant::now()).ok_or("Nothing to save yet")?;
                Box::new(move |ff| {
                    let mut a = vec!["-i".to_string(), "pipe:0".into()];
                    a.extend(remux);
                    ffmpeg::run_stdin(ff, &a.iter().map(String::as_str).collect::<Vec<_>>(), data)
                })
            }
            Buffer::Disk { dir, wrap } => {
                let list = std::fs::read_to_string(dir.join("list.csv")).unwrap_or_default();
                let segs: Vec<String> = pick_segments(&list, *wrap, seconds).into_iter().filter(|s| dir.join(s).exists()).collect();
                if segs.is_empty() {
                    return Err("Nothing to save yet".into());
                }
                let dir = dir.clone();
                Box::new(move |ff| {
                    let mut a = vec!["-sseof".to_string(), format!("-{seconds}"), "-i".into(), format!("concat:{}", segs.join("|"))];
                    a.extend(remux);
                    ffmpeg::run(ff, &a.iter().map(String::as_str).collect::<Vec<_>>(), Some(&dir))
                })
            }
        };
        self.tell(Notice::SavingReplay, monitor);
        let (ff, tell) = (self.ffmpeg.clone().unwrap(), self.teller());
        let (clipboard, script) = (cfg.save_video_to_clipboard, cfg.custom_script.clone());
        std::thread::spawn(move || match job(&ff) {
            Ok(()) => {
                tracing::info!("saved replay {}", out.display());
                after_save(&out, clipboard, &script);
                tell(Notice::ReplaySaved(ffmpeg::thumbnail(&ff, &out)), monitor);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&out);
                tell(Notice::Error(format!("Failed to save replay: {e:#}")), monitor);
            }
        });
        if cfg.restart_replay_on_save {
            self.restart_replay_buffer();
        }
        Ok(())
    }

    /// "Restart replay on save": the next save starts after this one.
    fn restart_replay_buffer(&mut self) {
        let Some(r) = self.replay.as_mut() else { return };
        match &r.buffer {
            Buffer::Ram(ring) => *ring.lock() = TsRing::new(r.plan_time()),
            Buffer::Disk { .. } => {
                let (manual, game) = (r.manual, r.game);
                self.stop_replay(false);
                let r = self.start_replay_quiet(manual, game);
                self.report(r);
            }
        }
    }

    fn start_replay_quiet(&mut self, manual: bool, game: Option<isize>) -> Result<(), String> {
        let shown = std::mem::replace(&mut self.cfg.write().replay.record_options.show_notifications, false);
        let r = self.start_replay(manual, game);
        self.cfg.write().replay.record_options.show_notifications = shown;
        r
    }

    // --- Recording --------------------------------------------------------

    fn start_recording(&mut self, window: bool) -> Result<(), String> {
        let cfg = self.cfg.read().record.clone();
        let plan = self.plan(&cfg.record_options, window)?;
        let naming = naming(&cfg.organize_into_folders, &cfg.name_after_captured_application);
        let ext = container(&plan.opts, &cfg.container);
        let dir = naming.folder.as_ref().map(|f| cfg.save_directory.join(f)).unwrap_or_else(|| cfg.save_directory.clone());
        let out = paths::reserve_for(&dir, "Video", naming.name.as_deref(), &ext).map_err(|e| format!("Failed to start recording. Failed to create {}: {e}", dir.display()))?;
        // GSR's "Suspend replay while recording" (on by default); with it
        // off, replay keeps running beside the recording.
        if self.replay.is_some() && self.cfg.read().replay.suspend_replay_while_recording {
            self.suspended = Some(self.replay.as_ref().is_some_and(|r| r.manual));
            self.stop_replay(false);
        }
        let mut rec = Recording { live: None, parts: Vec::new(), out, plan };
        if let Err(e) = self.record_part(&mut rec) {
            let _ = std::fs::remove_file(&rec.out);
            self.resume_suspended();
            return Err(e);
        }
        self.tell(Notice::RecordingStarted, rec.plan.monitor);
        self.status.lock().recording = Some(Running::new());
        self.recording = Some(rec);
        Ok(())
    }

    /// Starts the next part file (the first, or after a pause). Parts are
    /// Matroska, which stays readable without a trailer: ffmpeg 9 sometimes
    /// crashes while shutting down WGC capture, before an MP4 could be
    /// finished, and a crash or power cut mid-recording must not lose it.
    fn record_part(&self, rec: &mut Recording) -> Result<(), String> {
        let container = rec.out.extension().and_then(|e| e.to_str()).unwrap_or("mp4").to_string();
        let path = rec.out.with_extension(format!("part{}.mkv", rec.parts.len()));
        rec.live = Some(self.launch(&rec.plan, Output::File { path: path.clone(), container }, None, None)?);
        rec.parts.push(path);
        Ok(())
    }

    fn toggle_pause(&mut self) -> Result<(), String> {
        let Some(mut rec) = self.recording.take() else { return Err("Not recording".into()) };
        let monitor = rec.plan.monitor;
        let r = if let Some(live) = rec.live.take() {
            // Pausing ends the current part; unpausing starts a new one.
            live.stop();
            if let Some(s) = self.status.lock().recording.as_mut() {
                s.paused_since = Some(Instant::now());
            }
            self.tell(Notice::RecordingPaused, monitor);
            Ok(())
        } else {
            let r = self.record_part(&mut rec);
            if r.is_ok() {
                if let Some(s) = self.status.lock().recording.as_mut()
                    && let Some(p) = s.paused_since.take()
                {
                    s.paused_total += p.elapsed();
                }
                self.tell(Notice::RecordingResumed, monitor);
            }
            r
        };
        self.recording = Some(rec);
        r
    }

    /// Stops recording and joins the parts into the final file on a worker
    /// thread. `crashed` is ffmpeg's last words if it died on its own.
    fn stop_recording(&mut self, crashed: Option<String>) {
        let Some(mut rec) = self.recording.take() else { return };
        if let Some(live) = rec.live.take() {
            live.stop();
        }
        {
            let mut s = self.status.lock();
            s.recording = None;
            s.saving_recording = true;
        }
        let monitor = rec.plan.monitor;
        if let Some(e) = &crashed {
            (self.notify)(Notice::Error(format!("Failed to start/save recording. Verify if settings are correct ({e})")), monitor);
        }
        self.tell(Notice::SavingRecording, monitor);
        let cfg = self.cfg.read().record.clone();
        let (ff, tell, status) = (self.ffmpeg.clone().unwrap(), self.teller(), self.status.clone());
        std::thread::spawn(move || {
            match finish_parts(&ff, &rec.parts, &rec.out, &cfg.record_options.audio_codec) {
                Ok(()) => {
                    tracing::info!("saved recording {}", rec.out.display());
                    after_save(&rec.out, cfg.save_video_to_clipboard, &cfg.custom_script);
                    tell(Notice::RecordingSaved(ffmpeg::thumbnail(&ff, &rec.out)), monitor);
                }
                Err(e) => tell(Notice::Error(format!("Failed to save video: {e:#}")), monitor),
            }
            status.lock().saving_recording = false;
        });
        self.resume_suspended();
    }

    fn resume_suspended(&mut self) {
        if let Some(manual) = self.suspended.take() {
            let r = self.start_replay_quiet(manual, None);
            self.report(r);
        }
    }

    // --- Streaming ----------------------------------------------------------

    fn start_stream(&mut self) -> Result<(), String> {
        let cfg = self.cfg.read().streaming.clone();
        let plan = self.plan(&cfg.record_options, false)?;
        let (url, format, extra) = stream_target(&cfg)?;
        let live = self.launch(&plan, Output::Stream { url, format, extra }, None, None)?;
        self.tell(Notice::StreamStarted, plan.monitor);
        self.status.lock().streaming = Some(Running::new());
        self.stream = Some((live, plan));
        Ok(())
    }

    fn stop_stream(&mut self) {
        if let Some((live, plan)) = self.stream.take() {
            live.stop();
            self.status.lock().streaming = None;
            self.tell(Notice::StreamStopped, plan.monitor);
        }
    }

    // --- Screenshot -------------------------------------------------------

    fn screenshot(&self, window: bool) -> Result<(), String> {
        let ff = self.ffmpeg.clone().ok_or("ffmpeg is missing")?;
        let cfg = self.cfg.read().screenshot.clone();
        let (target, monitor) = resolve_target(&cfg.record_area_option, window)?;
        let naming = naming(&cfg.organize_into_folders, &cfg.name_after_captured_application);
        let ext = if cfg.image_format == "png" { "png" } else { "jpg" };
        let dir = if cfg.save_screenshot_to_disk {
            naming.folder.as_ref().map(|f| cfg.save_directory.join(f)).unwrap_or_else(|| cfg.save_directory.clone())
        } else {
            std::env::temp_dir().join("runitback-screenshots")
        };
        let out = paths::reserve_for(&dir, "Screenshot", naming.name.as_deref(), ext).map_err(|e| format!("Failed to take a screenshot: {e}"))?;
        let size = cfg.change_image_resolution.then_some((cfg.image_width, cfg.image_height));
        // Windows 10: Desktop Duplication (no yellow frame); Windows
        // Graphics Capture if that can't (a game in exclusive fullscreen).
        let dup = match target {
            Target::Monitor(m) if win::prefer_duplication() => win::dxgi_output(m).map(|(adapter, output)| Target::Duplication { adapter, output, monitor: m }),
            _ => None,
        };
        let first = ffmpeg::screenshot_args(dup.unwrap_or(target), cfg.record_cursor, size, &cfg.image_quality, &out);
        let fallback = dup.map(|_| ffmpeg::screenshot_args(target, cfg.record_cursor, size, &cfg.image_quality, &out));
        let tell = self.teller();
        std::thread::spawn(move || {
            let run = |args: &[String]| {
                let a: Vec<&str> = args.iter().map(String::as_str).skip(4).collect(); // run() adds the first four
                ffmpeg::run(&ff, &a, None)
            };
            let result = match (run(&first), &fallback) {
                (Err(_), Some(f)) => run(f),
                (r, _) => r,
            };
            match result {
                Ok(()) => {
                    after_save(&out, cfg.save_screenshot_to_clipboard, &cfg.custom_script);
                    tell(Notice::ScreenshotSaved(ffmpeg::thumbnail(&ff, &out)), monitor);
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&out);
                    tell(Notice::Error(format!("Failed to take a screenshot. Verify if settings are correct ({e:#})")), monitor);
                }
            }
        });
        Ok(())
    }

    // ---------------------------------------------------------------------

    /// GSR's replay autostart: when a game starts (and stop when it closes),
    /// and only on AC power if asked. Checked once a second.
    fn autostart(&mut self) {
        if self.last_auto_check.elapsed() < Duration::from_secs(1) || self.ffmpeg.is_none() {
            return;
        }
        self.last_auto_check = Instant::now();
        let cfg = self.cfg.read().replay.clone();
        let power = !cfg.only_start_replay_if_power_supply_connected || win::power_connected();
        if let Some(r) = &self.replay
            && !r.manual
        {
            let game_gone = r.game.is_some_and(|g| !win::window_exists(g));
            if game_gone || !power {
                self.stop_replay(true);
            }
            return;
        }
        if self.replay.is_some() || self.recording.is_some() || self.suspended.is_some() || !power {
            return;
        }
        if cfg.turn_on_replay_automatically_mode == "turn_on_at_game_launch"
            && let Some((hwnd, name)) = win::focused_game()
        {
            tracing::info!("game started: {name}");
            let r = self.start_replay(false, Some(hwnd));
            self.report(r);
        }
    }

    /// ffmpeg ending by itself means the capture failed (GPU reset, the
    /// window closed, disk full, a stream dropped): say why and clean up.
    fn check_crashed(&mut self) {
        if self.recover_duplication() {
            return;
        }
        if let Some(r) = self.replay.as_mut()
            && r.live.proc.exited().is_some()
        {
            let e = r.live.proc.last_error();
            let monitor = r.plan.monitor;
            self.stop_replay(false);
            (self.notify)(Notice::Error(format!("Replay stopped because of an error. Verify if settings are correct ({e})")), monitor);
        }
        if let Some(live) = self.recording.as_mut().and_then(|r| r.live.as_mut())
            && live.proc.exited().is_some()
        {
            let e = live.proc.last_error();
            self.stop_recording(Some(e));
        }
        if let Some((live, plan)) = self.stream.as_mut()
            && live.proc.exited().is_some()
        {
            let (e, monitor) = (live.proc.last_error(), plan.monitor);
            self.stop_stream();
            (self.notify)(Notice::Error(format!("Streaming stopped because of an error. Verify if settings are correct ({e})")), monitor);
        }
    }

    fn stop_all(&mut self) {
        self.suspended = None;
        self.stop_replay(false);
        self.stop_stream();
        if let Some(mut rec) = self.recording.take() {
            // Exiting: finish the file here rather than on a thread that
            // would die with the process.
            if let Some(live) = rec.live.take() {
                live.stop();
            }
            if let Some(f) = self.ffmpeg.as_ref()
                && let Err(e) = finish_parts(f, &rec.parts, &rec.out, &self.cfg.read().record.record_options.audio_codec)
            {
                tracing::error!("finishing recording on exit: {e:#}");
            }
        }
    }
}

impl Replay {
    /// The replay length this buffer was started with.
    fn plan_time(&self) -> u32 {
        self.seconds
    }
}

/// The capture target for an area option ("focused_monitor", "window", a
/// monitor name). `window` forces the focused window.
fn resolve_target(area: &str, window: bool) -> Result<(Target, isize), String> {
    if window || area == "window" {
        let hwnd = win::focused_window().ok_or("No window selected")?;
        return Ok((Target::Window(hwnd), win::monitor_of(hwnd)));
    }
    let mons = win::monitors();
    let m = if area == "focused_monitor" || area.is_empty() {
        let h = win::focused_monitor();
        mons.iter().find(|m| m.handle == h)
    } else {
        mons.iter().find(|m| m.name == area)
    };
    let m = m.or_else(|| mons.iter().find(|m| m.primary)).or(mons.first()).ok_or("Monitor capture failed. The monitor you are trying to capture is invalid. Please validate your capture settings.")?;
    Ok((Target::Monitor(m.handle), m.handle))
}

/// GSR's "Organize … into folders" and "Name the … file after the captured
/// application" (each "no", "yes" or "yes_only_games").
fn naming(folders: &str, name: &str) -> Naming {
    let game = win::focused_game().map(|(_, n)| n).filter(|n| !n.is_empty());
    let app = game.clone().or_else(|| win::focused_window().map(win::application_name).filter(|n| !n.is_empty())).unwrap_or_else(|| "Desktop".into());
    let pick = |opt: &str| match opt {
        "yes" => Some(app.clone()),
        "yes_only_games" => game.clone(),
        _ => None,
    };
    Naming { folder: pick(folders), name: pick(name) }
}

/// After a save: copy to the clipboard, run the user's command on the file.
fn after_save(path: &Path, clipboard: bool, script: &str) {
    if clipboard && !win::copy_file_to_clipboard(path) {
        tracing::warn!("couldn't copy {} to the clipboard", path.display());
    }
    if !script.trim().is_empty() {
        use std::os::windows::process::CommandExt;
        let cmd = format!("{} \"{}\"", script.trim(), path.display());
        if let Err(e) = std::process::Command::new("cmd").raw_arg("/C").raw_arg(&cmd).creation_flags(0x0800_0000).spawn() {
            tracing::warn!("running \"{cmd}\": {e}");
        }
    }
}

/// URL, muxer and extra muxer options for the streaming service, as GSR builds them.
fn stream_target(c: &runitback_core::config::StreamingConfig) -> Result<(String, String, Vec<String>), String> {
    let need = |v: &str, what: &str| if v.trim().is_empty() { Err(format!("Failed to start streaming, the {what} is empty. Please set it in settings")) } else { Ok(v.trim().to_string()) };
    Ok(match c.streaming_service.as_str() {
        "youtube" => (format!("rtmp://a.rtmp.youtube.com/live2/{}", need(&c.youtube_key, "stream key")?), "flv".into(), vec![]),
        "rumble" => (format!("rtmp://rtmp.rumble.com/live/{}", need(&c.rumble_key, "stream key")?), "flv".into(), vec![]),
        "kick" => {
            let url = need(&c.kick_url, "stream URL")?;
            (format!("{}/{}", url.trim_end_matches('/'), need(&c.kick_key, "stream key")?), "flv".into(), vec![])
        }
        "whip" => {
            let url = need(&c.whip_url, "WHIP stream URL")?;
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err("Failed to start streaming, the WHIP stream URL should start with http:// or https://".into());
            }
            let extra = if c.whip_bearer_token.trim().is_empty() { vec![] } else { vec!["-authorization".into(), c.whip_bearer_token.trim().into()] };
            (url, "whip".into(), extra)
        }
        "custom" => {
            let mut url = need(&c.custom_url, "stream URL")?;
            if !url.contains("://") {
                url = format!("rtmp://{url}");
            }
            if !c.custom_key.trim().is_empty() {
                url = format!("{}/{}", url.trim_end_matches('/'), c.custom_key.trim());
            }
            (url, c.custom_container.clone(), vec![])
        }
        _ => (format!("rtmp://live.twitch.tv/app/{}", need(&c.twitch_key, "stream key")?), "flv".into(), vec![]),
    })
}

/// The container to use: VP9 only fits in WebM.
fn container(opts: &RecordOptions, chosen: &str) -> String {
    if opts.video_codec == "vp9" { "webm".into() } else { chosen.into() }
}

/// Joins the parts (one or more) into the final file in its container.
/// The parts are deleted only once that has worked.
fn finish_parts(ffmpeg: &Path, parts: &[PathBuf], out: &Path, audio_codec: &str) -> anyhow::Result<()> {
    let parts: Vec<&PathBuf> = parts.iter().filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 0)).collect();
    if parts.is_empty() {
        let _ = std::fs::remove_file(out);
        anyhow::bail!("ffmpeg wrote nothing");
    }
    let list = out.with_extension("parts.txt");
    // The concat list quotes paths in '…'; a ' inside one is written '\''.
    let text: String = parts
        .iter()
        .map(|p| {
            let mut line = format!("file '{}'\n", p.to_string_lossy().replace('\'', r"'\''"));
            // Cut the audio from before the first frame (both streams then start at 0).
            if let Some(t) = ffmpeg::video_start(ffmpeg, p).filter(|t| *t > 0.02) {
                line += &format!("inpoint {t:.3}\n");
            }
            line
        })
        .collect();
    std::fs::write(&list, text)?;
    let ext = out.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let list_s = list.to_string_lossy().into_owned();
    let mut args = vec!["-f", "concat", "-safe", "0", "-i", &list_s, "-map", "0", "-c", "copy"];
    if parts.len() > 1 {
        // Each part's audio ends a little before its video; MP4 can't hold
        // that gap and would play the next part's audio early. Re-encode
        // the audio (cheap), filling gaps with silence; the video is copied.
        args.extend(["-af", "aresample=async=1:first_pts=0", "-c:a", ffmpeg::audio_encoder(audio_codec, ext), "-b:a", "160k"]);
    }
    if ext == "mp4" || ext == "mov" {
        args.extend(["-movflags", "+faststart"]);
    }
    let out_s = out.to_string_lossy().into_owned();
    args.extend(["-f", ffmpeg::muxer(ext), &out_s]);
    let r = ffmpeg::run(ffmpeg, &args, None);
    let _ = std::fs::remove_file(&list);
    r?;
    for p in parts {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

/// The ring segments to save for the last `seconds`, oldest first: the
/// finished ones from ffmpeg's segment list plus the one being written.
impl Ctl {
    /// A monitor capture through Desktop Duplication on Windows 10, where
    /// Windows Graphics Capture frames the screen in yellow and lags the
    /// mouse. Only when Duplication's GPU (the monitor's) can feed the
    /// encoder: the CPU one, or a GPU encoder on that same GPU that needn't
    /// scale. Not for HDR.
    fn duplication(&self, target: Target, opts: &RecordOptions, enc: &Encoder) -> Target {
        let Target::Monitor(monitor) = target else { return target };
        let hdr = opts.video_codec.contains("10bit") || opts.video_codec.ends_with("_hdr");
        if hdr || !win::prefer_duplication() || self.no_duplication_until.is_some_and(|t| Instant::now() < t) {
            return target;
        }
        // A GPU encoder takes Duplication's frames as they are: only when
        // they're already the frame size (not scaled down, and the screen
        // not switched to a game's resolution).
        let native = win::monitors().into_iter().find(|x| x.handle == monitor).map(|m| ((m.width as u32) & !1, (m.height as u32) & !1));
        let unscaled = !opts.change_video_resolution || native == Some((opts.video_width & !1, opts.video_height & !1));
        match win::dxgi_output(monitor) {
            Some((adapter, output)) if enc.name == "libx264" || (enc.adapter == adapter && unscaled) => Target::Duplication { adapter, output, monitor },
            _ => target,
        }
    }

    /// Desktop Duplication stops when a game takes the screen in exclusive
    /// fullscreen (DXGI_ERROR_ACCESS_LOST), and ffmpeg ends. Start the
    /// capture again without stopping what the user is doing; if it died
    /// right after starting, use Windows Graphics Capture for a while.
    fn recover_duplication(&mut self) -> bool {
        let lost = |live: &mut Live, plan: &Plan| matches!(plan.target, Target::Duplication { .. }) && live.proc.exited().is_some();
        let quick = |live: &Live| live.started.elapsed() < Duration::from_secs(5);
        let mut any = false;
        let mut back_off = false;

        if let Some(rec) = self.recording.as_mut()
            && let Some(live) = rec.live.as_mut()
            && lost(live, &rec.plan)
        {
            back_off |= quick(live);
            any = true;
        }
        if let Some(r) = self.replay.as_mut()
            && lost(&mut r.live, &r.plan)
        {
            back_off |= quick(&r.live);
            any = true;
        }
        if let Some((live, plan)) = self.stream.as_mut()
            && lost(live, plan)
        {
            back_off |= quick(live);
            any = true;
        }
        if !any {
            return false;
        }
        if back_off {
            self.no_duplication_until = Some(Instant::now() + Duration::from_secs(300));
        }
        tracing::info!("desktop duplication lost the screen; restarting capture{}", if back_off { " with Windows Graphics Capture" } else { "" });

        // A recording: the next part (they're joined when it stops).
        if let Some(mut rec) = self.recording.take() {
            if rec.live.as_mut().is_some_and(|l| l.proc.exited().is_some()) {
                rec.live.take();
                rec.plan.target = self.duplication(Target::Monitor(rec.plan.monitor), &rec.plan.opts, &rec.plan.enc);
                if let Err(e) = self.record_part(&mut rec) {
                    self.recording = Some(rec);
                    self.stop_recording(Some(e));
                    return true;
                }
            }
            self.recording = Some(rec);
        }
        // The replay buffer: the same buffer and timeline (in memory), or
        // a fresh one (on disk).
        if let Some(mut r) = self.replay.take() {
            if r.live.proc.exited().is_some() {
                r.plan.target = self.duplication(Target::Monitor(r.plan.monitor), &r.plan.opts, &r.plan.enc);
                let container = container(&r.plan.opts, &self.cfg.read().replay.container);
                match &r.buffer {
                    Buffer::Ram(ring) => {
                        ring.lock().resync();
                        match self.launch_into_ring(&r.plan, container, ring.clone(), r.started.elapsed().as_secs_f64()) {
                            Ok(live) => r.live = live,
                            Err(e) => {
                                self.replay = Some(r);
                                let monitor = self.replay.as_ref().unwrap().plan.monitor;
                                self.stop_replay(false);
                                (self.notify)(Notice::Error(format!("Replay stopped because of an error. Verify if settings are correct ({e})")), monitor);
                                return true;
                            }
                        }
                    }
                    Buffer::Disk { .. } => {
                        let (manual, game) = (r.manual, r.game);
                        self.replay = Some(r);
                        self.stop_replay(false);
                        let res = self.start_replay_quiet(manual, game);
                        self.report(res);
                        return true;
                    }
                }
            }
            self.replay = Some(r);
        }
        // A stream: reconnect.
        if self.stream.as_mut().is_some_and(|(l, _)| l.proc.exited().is_some()) {
            let (_, mut plan) = self.stream.take().unwrap();
            self.status.lock().streaming = None;
            let cfg = self.cfg.read().streaming.clone();
            plan.target = self.duplication(Target::Monitor(plan.monitor), &plan.opts, &plan.enc);
            match stream_target(&cfg).and_then(|(url, format, extra)| self.launch(&plan, Output::Stream { url, format, extra }, None, None)) {
                Ok(live) => {
                    self.status.lock().streaming = Some(Running::new());
                    self.stream = Some((live, plan));
                }
                Err(e) => (self.notify)(Notice::Error(format!("Streaming stopped because of an error. Verify if settings are correct ({e})")), plan.monitor),
            }
        }
        true
    }

    /// Replay turned on as Windows signs in has captured at 3–4 fps for
    /// hours, fixed by turning it off and on. Do that once, two minutes in,
    /// keeping the buffer.
    fn refresh_startup_replay(&mut self) {
        if self.refresh_at.is_none_or(|t| Instant::now() < t) {
            return;
        }
        self.refresh_at = None;
        // Not one the user has restarted since, nor one on disk (shortcut:
        // a disk buffer would restart empty; refresh it too if it shows the same).
        if !self.replay.as_ref().is_some_and(|r| !r.manual && matches!(r.buffer, Buffer::Ram(_))) {
            return;
        }
        let Replay { live, buffer, plan, started, seconds, manual, game } = self.replay.take().unwrap();
        let Buffer::Ram(ring) = &buffer else { unreachable!() };
        tracing::info!("restarting the replay capture started with the program");
        live.stop();
        ring.lock().resync();
        let container = container(&plan.opts, &self.cfg.read().replay.container);
        match self.launch_into_ring(&plan, container, ring.clone(), started.elapsed().as_secs_f64()) {
            Ok(live) => self.replay = Some(Replay { live, buffer, plan, started, seconds, manual, game }),
            Err(e) => {
                self.status.lock().replay = None;
                (self.notify)(Notice::Error(format!("Replay stopped because of an error. Verify if settings are correct ({e})")), plan.monitor);
            }
        }
    }

    /// Logs a replay capturing under 10 fps for 5 minutes, so a slow
    /// capture shows in the log with when it started.
    fn log_low_rate(&mut self) {
        let Some(Replay { buffer: Buffer::Ram(ring), plan, .. }) = &self.replay else {
            self.rate_mark = None;
            return;
        };
        let frames = ring.lock().frames();
        match self.rate_mark {
            Some((at, n)) if at.elapsed() >= Duration::from_secs(300) => {
                let fps = frames.saturating_sub(n) as f64 / at.elapsed().as_secs_f64();
                if fps < 10.0 {
                    tracing::warn!("replay captured {fps:.1} fps over the last 5 minutes (set to {})", plan.opts.fps);
                }
                self.rate_mark = Some((Instant::now(), frames));
            }
            Some(_) => {}
            None => self.rate_mark = Some((Instant::now(), frames)),
        }
    }

    /// ffmpeg writing MPEG-TS into the in-memory replay buffer.
    fn launch_into_ring(&self, plan: &Plan, container: String, ring: Arc<Mutex<TsRing>>, offset: f64) -> Result<Live, String> {
        let reader: Box<dyn FnOnce(std::process::ChildStdout) + Send> = Box::new(move |mut out| {
            use std::io::Read;
            let mut buf = vec![0u8; 188 * 512];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                ring.lock().feed(&buf[..n], Instant::now());
            }
        });
        self.launch(plan, Output::Pipe { container, offset }, None, Some(reader))
    }
}

/// The largest even size of `native`'s shape inside `bound`, never larger
/// than `native`.
fn fit(native: (u32, u32), bound: (u32, u32)) -> (u32, u32) {
    let (nw, nh) = (native.0 as f64, native.1 as f64);
    let s = (bound.0 as f64 / nw).min(bound.1 as f64 / nh).min(1.0);
    (((nw * s) as u32 & !1).max(2), ((nh * s) as u32 & !1).max(2))
}

/// "Low-end PC": at most 720p (scaled on the GPU, before the CPU sees a
/// pixel) and 30 fps. About a fifth of the CPU of 1080p60 when encoding on
/// the CPU.
fn low_end(opts: &mut RecordOptions) {
    opts.fps = opts.fps.min(30);
    let (w, h) = if opts.change_video_resolution { (opts.video_width, opts.video_height) } else { (u32::MAX, u32::MAX) };
    if w > 1280 || h > 720 {
        opts.change_video_resolution = true;
        opts.video_width = 1280;
        opts.video_height = 720;
    }
}

fn pick_segments(list_csv: &str, wrap: u32, seconds: u32) -> Vec<String> {
    let rows: Vec<(String, f64, f64)> = list_csv
        .lines()
        .filter_map(|l| {
            let mut it = l.split(',');
            Some((it.next()?.to_string(), it.next()?.parse().ok()?, it.next()?.trim().parse().ok()?))
        })
        .collect();
    let current = match rows.last() {
        Some((name, _, _)) => {
            let n: u32 = name.trim_start_matches("seg").trim_end_matches(".ts").parse().unwrap_or(0);
            format!("seg{:04}.ts", (n + 1) % wrap)
        }
        None => "seg0000.ts".into(),
    };
    let end = rows.last().map(|r| r.2).unwrap_or(0.0);
    let mut picked: Vec<String> = rows.iter().rev().take_while(|r| end - r.2 < seconds as f64).map(|r| r.0.clone()).collect();
    picked.reverse();
    // The ring may hold fewer rows than `wrap`; never repeat a name.
    picked.retain(|n| *n != current);
    picked.push(current);
    picked
}

/// Audio tracks → named-pipe pumps: each track mixes its inputs.
fn audio_tracks(opts: &RecordOptions) -> (Vec<Track>, Vec<Pump>) {
    let wants_apps = opts.audio_tracks_list.iter().any(|t| t.audio_inputs.iter().any(|i| i.starts_with("app:")));
    let sessions = if wants_apps { audio::audio_sessions() } else { Vec::new() };
    let pids = |exe: &str| -> Vec<u32> { sessions.iter().filter(|(_, e)| e.eq_ignore_ascii_case(exe)).map(|(p, _)| *p).collect() };
    let mut pumps = Vec::new();
    let mut tracks = Vec::new();
    for (i, t) in opts.audio_tracks_list.iter().enumerate() {
        let mut srcs = Vec::new();
        let mut excluded = false;
        for input in &t.audio_inputs {
            match input.strip_prefix("app:") {
                // shortcut: Windows process loopback excludes one process tree, so
                // "all applications except" uses the first selected app only.
                Some(exe) if t.application_audio_invert => {
                    if !excluded && let Some(&pid) = pids(exe).first() {
                        srcs.push(Source::Process { pid, include: false });
                        excluded = true;
                    }
                }
                Some(exe) => {
                    let found = pids(exe);
                    if found.is_empty() {
                        tracing::warn!("{exe} has no audio session right now; skipping it");
                    }
                    srcs.extend(found.into_iter().map(|pid| Source::Process { pid, include: true }));
                }
                None => srcs.push(audio::device_source(input)),
            }
        }
        let pipes: Vec<String> = srcs
            .into_iter()
            .filter_map(|s| match Pump::start(s) {
                Ok(p) => {
                    let path = p.path.clone();
                    pumps.push(p);
                    Some(path)
                }
                Err(e) => {
                    tracing::warn!("audio source skipped: {e:#}");
                    None
                }
            })
            .collect();
        if !pipes.is_empty() {
            let title = if t.name.trim().is_empty() { format!("Audio track #{}", i + 1) } else { t.name.clone() };
            tracks.push(Track { title, pipes });
        }
    }
    (tracks, pumps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_cover_the_requested_seconds_plus_the_live_one() {
        let list = "seg0005.ts,10.0,12.0\nseg0006.ts,12.0,14.0\nseg0007.ts,14.0,16.0\nseg0000.ts,16.0,18.0\n";
        assert_eq!(pick_segments(list, 8, 5), ["seg0006.ts", "seg0007.ts", "seg0000.ts", "seg0001.ts"]);
        assert_eq!(pick_segments(list, 8, 60), ["seg0005.ts", "seg0006.ts", "seg0007.ts", "seg0000.ts", "seg0001.ts"]);
        assert_eq!(pick_segments("", 8, 30), ["seg0000.ts"]);
        assert_eq!(pick_segments("seg0007.ts,0,2\n", 8, 30), ["seg0007.ts", "seg0000.ts"]);
    }

    #[test]
    fn frames_keep_the_screens_shape() {
        assert_eq!(fit((1920, 1080), (1920, 1080)), (1920, 1080));
        assert_eq!(fit((1920, 1080), (1280, 720)), (1280, 720));
        assert_eq!(fit((1920, 1200), (1280, 720)), (1152, 720), "16:10 inside a 720p cap");
        assert_eq!(fit((2560, 1080), (1280, 720)), (1280, 540));
        assert_eq!(fit((1280, 720), (1920, 1080)), (1280, 720), "never scaled up");
        assert_eq!(fit((1366, 768), (1366, 768)), (1366, 768));
        assert_eq!(fit((1367, 769), (4000, 4000)), (1366, 768), "even");
    }

    #[test]
    fn low_end_caps_size_and_rate() {
        let mut o = RecordOptions::default();
        o.fps = 60;
        low_end(&mut o);
        assert_eq!((o.fps, o.change_video_resolution, o.video_width, o.video_height), (30, true, 1280, 720));
        // Already smaller: kept.
        let mut o = RecordOptions { fps: 24, change_video_resolution: true, video_width: 960, video_height: 540, ..RecordOptions::default() };
        low_end(&mut o);
        assert_eq!((o.fps, o.video_width, o.video_height), (24, 960, 540));
    }

    #[test]
    fn nothing_recorded_is_an_error() {
        let dir = std::env::temp_dir().join(format!("runitback-parts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("o.mp4");
        std::fs::write(&out, b"").unwrap();
        assert!(finish_parts(Path::new("x"), &[dir.join("missing.mkv")], &out, "opus").is_err());
        assert!(!out.exists(), "the reserved empty file is removed");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stream_urls_follow_gsr() {
        let mut c = runitback_core::config::StreamingConfig::default();
        assert!(stream_target(&c).is_err(), "empty key");
        c.twitch_key = "k".into();
        assert_eq!(stream_target(&c).unwrap().0, "rtmp://live.twitch.tv/app/k");
        c.streaming_service = "kick".into();
        c.kick_url = "rtmps://fa723fc1b171.global-contribute.live-video.net/app/".into();
        c.kick_key = "sk".into();
        assert_eq!(stream_target(&c).unwrap().0, "rtmps://fa723fc1b171.global-contribute.live-video.net/app/sk");
        c.streaming_service = "whip".into();
        c.whip_url = "rtmp://x".into();
        assert!(stream_target(&c).is_err(), "WHIP needs http(s)");
        c.whip_url = "https://w/x".into();
        c.whip_bearer_token = "t".into();
        assert_eq!(stream_target(&c).unwrap(), ("https://w/x".into(), "whip".into(), vec!["-authorization".to_string(), "t".to_string()]));
        c.streaming_service = "custom".into();
        c.custom_url = "example.com/live".into();
        c.custom_key = "abc".into();
        assert_eq!(stream_target(&c).unwrap().0, "rtmp://example.com/live/abc");
    }
}
