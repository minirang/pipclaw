//! PIP window: always-on-top input bar that runs `claude -p` and shows its progress.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use std::path::PathBuf;

use eframe::egui::{self, Color32, CornerRadius, Stroke, ViewportCommand};
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use crate::approval::{ApprovalQueue, GuiMsg, Waker, allow_activation_from_input, ipc_handler};
use crate::claude::{self, RunEvent, RunHandle};
use crate::timeline::{self, Entry, exit_message, notify_entry};
use crate::ui::{self, ChipLead, Icon};
use crate::config::{Config, State};
use crate::ipc::{self, Decision};

/// Inner margin of the window frame.
const PAD: f32 = 8.0;
const BAR: f32 = 46.0;
const STATUS: f32 = 34.0;
/// Limits for resizing by the corner grip: not too small to use, not so big
/// that the PIP window stops being a small window.
const MIN_WIDTH: f32 = 360.0;
const MAX_WIDTH: f32 = 760.0;
const MIN_LOG: f32 = 140.0;
const MAX_LOG_H: f32 = 560.0;
/// Size of the resize grip in the bottom-right corner.
const GRIP: f32 = 14.0;
/// A size change this soon after our own resize command is that command.
const RESIZE_SETTLE: Duration = Duration::from_millis(400);
/// Time an interrupted turn has to end before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(3);
const APPROVAL: f32 = 206.0;
/// Tallest and shortest the settings panel may make the window grow.
const SETTINGS: f32 = 474.0;
const MIN_SETTINGS: f32 = 160.0;
/// Most entries kept in the window during a long run.
const MAX_LOG: usize = 1500;
/// How long an idle claude is kept running for the next prompt.
const KEEP_WARM: Duration = Duration::from_secs(10 * 60);

/// How claude would be launched: its arguments (resuming the current
/// session), what identifies the launch apart from the session, and where.
struct Launch {
    args: Vec<String>,
    key: String,
    cwd: PathBuf,
}
/// Bytes of claude's stderr kept for error recognition.
const STDERR_KEEP: usize = 32 * 1024;
/// Max summary lines shown in the approval panel.
const APPROVAL_LINES: usize = 6;
/// Extra wait in the GUI past the hook's own timeout, so the hook always gives up first.
const APPROVAL_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Idle,
    Running,
    Done,
}

/// Window height: the bar, then (settings | status + log) when expanded,
/// plus the approval card while one is pending.
pub fn target_height(expanded: bool, approval: bool, settings: Option<f32>, log: f32) -> f32 {
    let mut h = BAR + 2.0 * PAD;
    if let Some(panel) = settings {
        h += panel.clamp(MIN_SETTINGS, SETTINGS);
    } else if expanded {
        h += STATUS + log.clamp(MIN_LOG, MAX_LOG_H);
    }
    if approval {
        h += APPROVAL;
    }
    h
}

pub struct App {
    pub mode: Mode,
    pub input: String,
    pub log: Vec<Entry>,
    /// Older entries of the conversation not in `log` (oldest first), shown
    /// a page at a time with "Show earlier".
    pub earlier: Vec<Entry>,
    /// The claude process: working on a turn while `mode` is Running, else
    /// idle and waiting for the next prompt (or warmed up ahead of it).
    pub run: Option<RunHandle>,
    /// What `run` was launched with (see `Launch::key`) and the session it serves.
    run_key: String,
    run_session: Option<String>,
    /// When `run` last went idle; it is let go after `KEEP_WARM`.
    idle_since: Option<Instant>,
    /// Launch that ended on its own while idle: not warmed up again for it.
    warm_failed: Option<String>,
    /// Warm claude up while the user types (off for window previews).
    warm: bool,
    pub state: State,
    pub config: Config,
    pub visible: Arc<AtomicBool>,
    focus_input: Arc<AtomicBool>,
    gui_rx: Receiver<GuiMsg>,
    pub(crate) approvals: ApprovalQueue,
    stderr_buf: String,
    /// Prompt of the current run (a new session's title) and where it runs.
    run_prompt: String,
    run_cwd: PathBuf,
    /// Whether this run's session was recorded in the session list yet.
    run_remembered: bool,
    /// Whether the current run produced a `result` line.
    saw_result: bool,
    resumed: bool,
    /// When the current/last run started, and how long it took once over.
    run_started: Option<Instant>,
    run_took: Option<Duration>,
    pub(crate) show_settings: bool,
    /// Settings being edited (saved with [Save]); `None` while the panel is closed.
    draft: Option<Config>,
    /// `claude_path` last checked for the settings panel, and the result.
    draft_check: Option<(String, Result<PathBuf, String>)>,
    /// Result of the last [Save]: (ok, message).
    settings_msg: Option<(bool, String)>,
    /// What launching claude would run, or why it can't.
    pub(crate) claude_check: Result<PathBuf, String>,
    pub(crate) stt: Option<SttRun>,
    /// Parsed markdown of answers, reused across frames.
    md_cache: egui_commonmark::CommonMarkCache,
    /// Entry heights, so only the visible part of the log is drawn.
    view: timeline::View,
    /// Speech for an answer, killed when a new run starts or on stop.
    speaker: Option<std::process::Child>,
    /// Log entry being read aloud.
    speaking: Option<usize>,
    /// Whether the window had the keyboard last frame.
    was_focused: bool,
    /// A usage-limit check running in the background.
    limit_check: Option<Receiver<anyhow::Result<Vec<crate::limits::Window>>>>,
    /// When Stop asked claude to end the turn; it is killed if it doesn't.
    stopping: Option<Instant>,
    last_height: f32,
    /// When we last resized the window ourselves (later changes are the user's).
    last_resize_cmd: Instant,
    /// Size the user dragged to, saved once it has settled.
    size_dirty: Option<Instant>,
    /// Height the settings panel took last frame.
    settings_h: f32,
    /// Height limits last given to the system for resizing (min, max).
    size_limits: (f32, f32),
    ctx: egui::Context,
    /// Kept alive for the lifetime of the app; dropping the manager unregisters the hotkeys.
    keys: Option<GlobalHotKeyManager>,
    /// Show/hide hotkey, if it could be registered.
    toggle_key: Option<HotKey>,
    /// Tray icon; removed when dropped.
    #[cfg(windows)]
    _tray: Option<crate::tray::Tray>,
    /// Emergency-stop hotkey, registered on the same manager.
    stop_key: Option<HotKey>,
    /// Set by the emergency-stop hotkey; the UI stops the run on its next frame.
    stop_req: Arc<AtomicBool>,
    /// Window to give focus back to after the last approval is answered.
    prev_foreground: Arc<std::sync::atomic::AtomicIsize>,
    menu_action: Option<MenuAction>,
    pos: PosTracker,
    last_outer: Option<[f32; 2]>,
    #[cfg(feature = "shot")]
    pub(crate) shot: Option<crate::shot::Shot>,
}

/// A recording started from the mic button.
pub(crate) struct SttRun {
    pub(crate) started: Instant,
    pub(crate) secs: u32,
    rx: Receiver<anyhow::Result<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MenuAction {
    OpenFile,
    Export,
    Import,
    PickWorkdir,
    PickClaude,
    SwitchSession(Option<String>),
    ForgetSession(String),
    SetModel(String),
    SetTheme(bool),
    Quit,
}

fn check_claude(cfg: &Config) -> Result<PathBuf, String> {
    claude::locate_claude(&cfg.claude_path).map_err(|e| e.to_string())
}

/// How long the window must sit still before its position is saved.
const POS_SETTLE: Duration = Duration::from_millis(500);

/// Debounces window moves: reports a position once it has stopped changing
/// (i.e. a drag ended) and differs from what was last saved.
#[derive(Debug)]
struct PosTracker {
    saved: Option<[f32; 2]>,
    pending: Option<([f32; 2], Instant)>,
}

fn same_pos(a: [f32; 2], b: [f32; 2]) -> bool {
    (a[0] - b[0]).abs() < 0.5 && (a[1] - b[1]).abs() < 0.5
}

impl PosTracker {
    fn new(saved: Option<[f32; 2]>) -> Self {
        PosTracker { saved, pending: None }
    }

    /// Feed the current outer position; returns a position to persist, if any.
    fn update(&mut self, cur: [f32; 2], now: Instant) -> Option<[f32; 2]> {
        // Hidden/minimized windows report far off-screen coordinates.
        if cur[0] <= -10000.0 || cur[1] <= -10000.0 {
            return None;
        }
        if self.saved.is_some_and(|s| same_pos(s, cur)) {
            self.pending = None;
            return None;
        }
        match self.pending {
            Some((p, since)) if same_pos(p, cur) => {
                if now.duration_since(since) >= POS_SETTLE {
                    self.pending = None;
                    self.saved = Some(cur);
                    return Some(cur);
                }
            }
            _ => self.pending = Some((cur, now)),
        }
        None
    }

    fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
}

/// Answer text for reading aloud: markdown marks and link targets removed.
fn speakable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("```") || t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')) && !t.is_empty() {
            continue; // code fences and table rules
        }
        let t = t.trim_start_matches(['#', '>', ' ']).trim_start_matches("- ").trim_start_matches("* ");
        let mut rest = t;
        // [label](url) -> label
        while let Some(open) = rest.find('[') {
            match (rest[open..].find("]("), rest[open..].find(')')) {
                (Some(mid), Some(close)) if mid < close => {
                    out.push_str(&rest[..open]);
                    out.push_str(&rest[open + 1..open + mid]);
                    rest = &rest[open + close + 1..];
                }
                _ => break,
            }
        }
        out.push_str(rest);
        out.push('\n');
    }
    out.chars().filter(|c| !matches!(c, '*' | '`' | '_' | '|' | '~')).collect::<String>().trim().to_string()
}

/// Window fill with the configured opacity applied to its alpha.
fn panel_fill(base: Color32, opacity: f32) -> Color32 {
    base.gamma_multiply(opacity.clamp(0.0, 1.0))
}

impl App {
    /// `notes` are shown in the log at start (welcome, settings problems).
    fn new(cc: &eframe::CreationContext<'_>, config: Config, waker: Waker, gui_rx: Receiver<GuiMsg>, notes: Vec<Entry>) -> Self {
        ui::install_fonts(&cc.egui_ctx);
        // Pictures in answers (files on this PC and on the web).
        egui_extras::install_image_loaders(&cc.egui_ctx);
        ui::set_theme(&cc.egui_ctx, config.ui.theme == "light");
        let _ = waker.ctx.set(cc.egui_ctx.clone());
        let visible = waker.visible.clone();
        #[cfg(feature = "shot")]
        let focus_input = Arc::new(AtomicBool::new(std::env::var_os("PIPCLAW_SHOT").is_none()));
        #[cfg(not(feature = "shot"))]
        let focus_input = Arc::new(AtomicBool::new(true));
        let mut log = Vec::new();
        #[cfg(feature = "shot")]
        let shot = crate::shot::Shot::from_env();
        #[cfg(feature = "shot")]
        let quiet = shot.is_some();
        #[cfg(not(feature = "shot"))]
        let quiet = false;
        let stop_req = Arc::new(AtomicBool::new(false));
        let flags = KeyFlags {
            ctx: cc.egui_ctx.clone(),
            visible: visible.clone(),
            focus: focus_input.clone(),
            stop_req: stop_req.clone(),
        };
        // The two hotkeys are independent: one being taken must not cost the other.
        let (keys, toggle_key, stop_key) = match (quiet, GlobalHotKeyManager::new()) {
            (true, _) => (None, None, None),
            (false, Err(e)) => {
                log.push(Entry::Error(format!("Global hotkeys are unavailable: {e}")));
                (None, None, None)
            }
            (false, Ok(manager)) => {
                let toggle = register_key(&manager, &config.ui.hotkey)
                    .map_err(|e| log.push(Entry::Error(format!("Show/hide key not set: {e}"))))
                    .ok()
                    .flatten();
                let stop = register_key(&manager, &config.ui.stop_hotkey)
                    .map_err(|e| log.push(Entry::Error(format!("Emergency stop key not set: {e}"))))
                    .ok()
                    .flatten();
                install_handler(toggle, stop, &flags);
                (Some(manager), toggle, stop)
            }
        };
        #[cfg(windows)]
        let tray = if quiet {
            None
        } else {
            install_tray(&flags, &config.ui.hotkey)
                .map_err(|e| log.push(Entry::Error(format!("Could not create the tray icon: {e:#}"))))
                .ok()
        };
        // On the UI thread: winit pumps its messages, which the low-level hooks need.
        if !quiet && let Err(e) = crate::platform::input_guard_install() {
            log.push(Entry::Error(format!("{e:#}")));
        }
        if config.migrated {
            log.push(Entry::Info("Settings file updated to the new version (default security rules applied)".into()));
        }
        let config_pos = config.ui.position;
        let mode = if log.is_empty() { Mode::Idle } else { Mode::Done };
        let claude_check = check_claude(&config);
        #[allow(unused_mut)]
        let mut app = App {
            mode,
            input: String::new(),
            log,
            earlier: Vec::new(),
            run: None,
            run_key: String::new(),
            run_session: None,
            idle_since: None,
            warm_failed: None,
            warm: !quiet,
            state: State::load(),
            config,
            visible,
            focus_input,
            gui_rx,
            approvals: ApprovalQueue::default(),
            stderr_buf: String::new(),
            run_prompt: String::new(),
            run_cwd: PathBuf::new(),
            run_remembered: false,
            saw_result: false,
            resumed: false,
            run_started: None,
            run_took: None,
            show_settings: false,
            draft: None,
            draft_check: None,
            settings_msg: None,
            claude_check,
            stt: None,
            md_cache: Default::default(),
            view: timeline::View::default(),
            speaker: None,
            speaking: None,
            was_focused: false,
            limit_check: None,
            stopping: None,
            last_height: -1.0,
            last_resize_cmd: Instant::now(),
            size_dirty: None,
            size_limits: (0.0, 0.0),
            settings_h: 300.0,
            ctx: cc.egui_ctx.clone(),
            keys,
            toggle_key,
            stop_key,
            stop_req,
            #[cfg(windows)]
            _tray: tray,
            prev_foreground: waker.prev_foreground.clone(),
            menu_action: None,
            pos: PosTracker::new(config_pos),
            last_outer: None,
            #[cfg(feature = "shot")]
            shot,
        };
        if app.tracks_position() {
            // What was typed but not sent when pipclaw was last closed.
            app.input = app.state.take_draft();
            // Still on file until it is sent, in case pipclaw ends abruptly.
            app.state.keep_draft(&app.input);
        }
        if app.state.session_id.is_some() {
            // Startup warnings (e.g. a hotkey in use) go after the past
            // conversation instead of keeping it from loading.
            let startup = std::mem::take(&mut app.log);
            app.load_history();
            for e in startup {
                app.push(e);
            }
            // Reopened after a finished task: show where the conversation ended.
            if !app.log.is_empty() {
                app.mode = Mode::Done;
            }
        }
        if !notes.is_empty() {
            for n in notes {
                app.push(n);
            }
            app.mode = Mode::Done;
        }
        #[cfg(feature = "shot")]
        crate::shot::prepare(&mut app);
        app
    }

    /// Fill the log with the current session's past messages (empty for a
    /// new conversation).
    fn load_history(&mut self) {
        self.clear_log();
        let Some(id) = self.state.session_id.clone() else { return };
        match crate::history::load(&id) {
            Some(entries) if !entries.is_empty() => {
                // The recent part; the rest waits behind "Show earlier".
                (self.earlier, self.log) = crate::history::split_recent(entries, crate::history::PAGE);
            }
            _ => {
                let title = self.state.current().map(|s| s.title.clone()).unwrap_or_default();
                self.push(Entry::Info(format!(
                    "Continuing '{}' (its earlier messages could not be found)",
                    claude::truncate_chars(&title, 40)
                )));
            }
        }
    }

    fn push(&mut self, e: Entry) {
        self.log.push(e);
        // Long runs: the window shows the recent part; drop the oldest entries.
        if self.log.len() > MAX_LOG {
            let n = self.log.len() - MAX_LOG;
            self.earlier.extend(self.log.drain(..n));
            self.view.drop_front(n);
            self.speaking = self.speaking.and_then(|i| i.checked_sub(n));
        }
    }

    /// Bring back up to a page of the entries before the log's first one.
    fn show_earlier(&mut self) {
        let n = crate::history::PAGE.min(self.earlier.len());
        let more = self.earlier.split_off(self.earlier.len() - n);
        self.log.splice(0..0, more);
        self.view.add_front(n);
        self.speaking = self.speaking.map(|i| i + n);
    }

    /// Empty the log (a new conversation).
    fn clear_log(&mut self) {
        self.log.clear();
        self.earlier.clear();
        self.view.reset();
        self.speaking = None;
    }

    /// Show the latest screenshot Claude took; older ones drop their texture
    /// so a long run doesn't pile up images.
    pub(crate) fn push_screenshot(&mut self, png: &[u8]) {
        let Ok((w, h, rgba)) = crate::screen::decode_png(png) else { return };
        let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
        let tex = self.ctx.load_texture("claude-screenshot", img, egui::TextureOptions::LINEAR);
        for e in &mut self.log {
            if let Entry::Screenshot(t) = e {
                *t = None;
            }
        }
        self.push(Entry::Screenshot(Some(crate::timeline::Thumb(tex))));
    }

    /// Open a file or folder Claude made or mentioned (or show it in its
    /// folder, which is also what a program gets: a link must not run it).
    fn open_local(&mut self, path: &std::path::Path, in_folder: bool) {
        if !path.exists() {
            self.show_error(format!("It is no longer there: {}", path.display()));
            return;
        }
        let in_folder = in_folder || (path.is_file() && timeline::is_program(path));
        let done = if in_folder { crate::platform::show_in_folder(path) } else { crate::platform::open_path(path) };
        if let Err(e) = done {
            self.show_error(format!("Could not open {}: {e}", path.display()));
        }
    }

    /// Show an error where the user can see it (an idle bar hides the log).
    fn show_error(&mut self, text: impl Into<String>) {
        self.push(Entry::Error(text.into()));
        self.expand();
    }

    fn expand(&mut self) {
        if self.mode == Mode::Idle {
            self.mode = Mode::Done;
        }
        self.show_settings = false;
    }

    /// Validate `new`, swap the hotkey, write it to `Config::path()` and adopt it.
    /// On any failure nothing changes (old hotkey stays registered, file untouched).
    fn apply_config(&mut self, new: Config) -> anyhow::Result<()> {
        new.validate()?;
        for spec in [&new.ui.hotkey, &new.ui.stop_hotkey] {
            if !spec.trim().is_empty() {
                spec.parse::<HotKey>().map_err(|e| anyhow::anyhow!("{spec}: {e}"))?;
            }
        }
        // Unchanged keys stay as they are, so a taken hotkey never blocks other settings.
        if new.ui.hotkey == self.config.ui.hotkey && new.ui.stop_hotkey == self.config.ui.stop_hotkey {
            new.save_to(&Config::path())?;
            self.adopt(new);
            return Ok(());
        }
        if self.keys.is_none() {
            self.keys = Some(GlobalHotKeyManager::new().map_err(|e| anyhow::anyhow!("global hotkeys are unavailable: {e}"))?);
        }
        let manager = self.keys.as_ref().expect("set above");
        let (old_toggle, old_stop) = (self.toggle_key.take(), self.stop_key.take());
        for k in [old_toggle, old_stop].into_iter().flatten() {
            let _ = manager.unregister(k);
        }
        let restore = |manager: &GlobalHotKeyManager| {
            let back = |k: Option<HotKey>| k.filter(|k| manager.register(*k).is_ok());
            (back(old_toggle), back(old_stop))
        };
        // A taken show/hide key rejects the whole save, so the user notices and picks another.
        let toggle = match register_key(manager, &new.ui.hotkey) {
            Ok(k) => k,
            Err(e) => {
                (self.toggle_key, self.stop_key) = restore(manager);
                return Err(e);
            }
        };
        if let Err(e) = new.save_to(&Config::path()) {
            if let Some(k) = toggle {
                let _ = manager.unregister(k);
            }
            (self.toggle_key, self.stop_key) = restore(manager);
            return Err(e);
        }
        let stop = match register_key(manager, &new.ui.stop_hotkey) {
            Ok(k) => k,
            Err(e) => {
                self.log.push(Entry::Error(format!("Emergency stop key not set: {e}")));
                None
            }
        };
        (self.toggle_key, self.stop_key) = (toggle, stop);
        install_handler(toggle, stop, &self.key_flags());
        self.adopt(new);
        Ok(())
    }

    /// Take a saved config into use.
    fn adopt(&mut self, new: Config) {
        self.claude_check = check_claude(&new);
        ui::set_theme(&self.ctx, new.ui.theme == "light");
        self.config = new;
        self.last_height = -1.0; // force a resize for the new width
        self.ctx.request_repaint();
    }

    fn run_menu_action(&mut self, action: MenuAction) {
        match action {
            MenuAction::OpenFile => {
                let path = Config::path();
                if !path.exists()
                    && let Err(e) = self.config.save_to(&path)
                {
                    self.show_error(format!("Could not create the settings file: {e:#}"));
                    return;
                }
                if let Err(e) = crate::platform::open_path(&path) {
                    self.show_error(format!("Could not open the settings file: {e}"));
                }
            }
            MenuAction::Export => {
                let Some(dest) = rfd::FileDialog::new()
                    .set_title("Export settings")
                    .set_file_name("config.toml")
                    .add_filter("TOML", &["toml"])
                    .save_file()
                else {
                    return;
                };
                match self.config.save_to(&dest) {
                    Ok(()) => {
                        self.push(Entry::Info(format!("Settings exported: {}", dest.display())));
                        self.expand();
                    }
                    Err(e) => self.show_error(format!("Export failed: {e:#}")),
                }
            }
            MenuAction::Import => {
                let Some(src) = rfd::FileDialog::new()
                    .set_title("Import settings")
                    .add_filter("TOML", &["toml"])
                    .pick_file()
                else {
                    return;
                };
                match Config::import(&src).and_then(|c| self.apply_config(c)) {
                    Ok(()) => {
                        self.push(Entry::Info("Settings imported".into()));
                        self.expand();
                    }
                    Err(e) => self.show_error(format!("Import failed (settings unchanged): {e:#}")),
                }
            }
            MenuAction::PickWorkdir => {
                let Some(dir) = rfd::FileDialog::new()
                    .set_title("Choose the working folder")
                    .set_directory(self.config.workdir_path())
                    .pick_folder()
                else {
                    return;
                };
                if let Some(d) = self.draft.as_mut() {
                    d.workdir = dir.display().to_string();
                    return;
                }
                let mut new = self.config.clone();
                new.workdir = dir.display().to_string();
                if let Err(e) = self.apply_config(new) {
                    self.show_error(format!("Could not change the working folder: {e:#}"));
                }
            }
            MenuAction::PickClaude => {
                let mut dlg = rfd::FileDialog::new().set_title("Choose the claude executable");
                if cfg!(windows) {
                    dlg = dlg.add_filter("claude.exe", &["exe"]);
                }
                if let (Some(f), Some(d)) = (dlg.pick_file(), self.draft.as_mut()) {
                    d.claude_path = f.display().to_string();
                }
            }
            MenuAction::SwitchSession(id) => {
                if self.mode == Mode::Running {
                    return;
                }
                self.state.session_id = id;
                if let Err(e) = self.state.save() {
                    self.show_error(format!("Could not save the session list: {e}"));
                    return;
                }
                self.run_took = None;
                self.load_history();
                self.mode = if self.state.session_id.is_some() { Mode::Done } else { Mode::Idle };
                self.focus_input.store(true, Ordering::Relaxed);
            }
            MenuAction::ForgetSession(id) => {
                let was_current = self.state.session_id.as_deref() == Some(&id);
                self.state.forget(&id);
                if was_current {
                    // Its conversation is gone from the list: start fresh.
                    self.new_session();
                } else if let Err(e) = self.state.save() {
                    self.show_error(format!("Could not save the session list: {e}"));
                }
            }
            MenuAction::SetTheme(light) => {
                let mut new = self.config.clone();
                new.ui.theme = if light { "light" } else { "dark" }.into();
                if let Err(e) = self.apply_config(new) {
                    self.show_error(format!("Could not change the theme: {e:#}"));
                } else if let Some(d) = self.draft.as_mut() {
                    d.ui.theme = self.config.ui.theme.clone();
                }
            }
            MenuAction::SetModel(m) => {
                let mut new = self.config.clone();
                new.model = m;
                if let Err(e) = self.apply_config(new) {
                    self.show_error(format!("Could not change the model: {e:#}"));
                }
            }
            // `on_exit` kills a running claude.
            MenuAction::Quit => self.ctx.send_viewport_cmd(ViewportCommand::Close),
        }
    }

    /// Whether this is the window preview of `demo` (feature `shot`).
    fn preview_is(&self, _demo: &str) -> bool {
        #[cfg(feature = "shot")]
        return crate::shot::is(self, _demo);
        #[cfg(not(feature = "shot"))]
        false
    }

    /// Height of the settings panel while it is shown.
    fn settings_shown(&self) -> Option<f32> {
        self.show_settings.then_some(self.settings_h)
    }

    /// Corner grip that resizes the window (it has no frame to drag).
    fn resize_grip(&mut self, ui: &mut egui::Ui) {
        let r = ui.ctx().content_rect();
        let rect = egui::Rect::from_min_max(r.max - egui::vec2(GRIP, GRIP), r.max);
        let resp = ui.interact(rect, egui::Id::unique("resize-grip"), egui::Sense::drag());
        let color = if resp.hovered() || resp.dragged() { ui::pal().text } else { ui::pal().faint };
        let p = ui.painter();
        for k in [4.0, 8.0] {
            p.line_segment(
                [egui::pos2(r.max.x - 3.0, r.max.y - 3.0 - k), egui::pos2(r.max.x - 3.0 - k, r.max.y - 3.0)],
                Stroke::new(1.2, color),
            );
        }
        let resp = resp.on_hover_cursor(egui::CursorIcon::ResizeSouthEast).on_hover_text("Drag to resize");
        if resp.drag_started() {
            ui.ctx().send_viewport_cmd(ViewportCommand::BeginResize(egui::ResizeDirection::SouthEast));
        }
    }

    /// Take over a size the user dragged the window to (width, and the log
    /// height when the log is what is showing), within limits, and save it
    /// once it has settled.
    fn follow_user_resize(&mut self, ctx: &egui::Context, expanded: bool) {
        let Some(inner) = ctx.input(|i| i.viewport().inner_rect) else { return };
        let size = inner.size();
        if self.last_resize_cmd.elapsed() > RESIZE_SETTLE && self.last_height > 0.0 {
            let width = size.x.clamp(MIN_WIDTH, MAX_WIDTH);
            let log_shown = expanded && !self.show_settings;
            let approval = if self.approvals.is_empty() { 0.0 } else { APPROVAL };
            let log = size.y - (BAR + 2.0 * PAD + STATUS + approval);
            let mut changed = false;
            if (width - self.config.ui.width).abs() > 1.0 {
                self.config.ui.width = width;
                changed = true;
            }
            if log_shown && (size.y - self.last_height).abs() > 1.0 {
                self.config.ui.log_height = log.clamp(MIN_LOG, MAX_LOG_H);
                changed = true;
            }
            if changed {
                self.size_dirty = Some(Instant::now());
            }
            // Follow the drag; the system keeps it within the limits set in
            // `ui`. Only if it still ended up off (limits applied late) is
            // the size put back, once the drag has stopped.
            let target = target_height(expanded, !self.approvals.is_empty(), self.settings_shown(), self.config.ui.log_height);
            let off = (target - size.y).abs() > 1.0 || (width - size.x).abs() > 1.0;
            let dragging = ctx.input(|i| i.pointer.any_down());
            if off && !dragging && !changed {
                self.last_height = -1.0;
            } else if !off {
                self.last_height = target;
            }
        } else {
            ctx.request_repaint_after(RESIZE_SETTLE);
        }
        if let Some(t) = self.size_dirty {
            if t.elapsed() >= Duration::from_millis(800) {
                self.size_dirty = None;
                if self.tracks_position()
                    && let Err(e) = Config::save_size(self.config.ui.width, self.config.ui.log_height)
                {
                    eprintln!("could not save the window size: {e:#}");
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(850));
            }
        }
    }

    fn save_position(&mut self, pos: [f32; 2]) {
        if let Err(e) = Config::save_position(pos) {
            eprintln!("could not save the window position: {e:#}");
        } else {
            self.config.ui.position = Some(pos);
        }
    }

    /// Everything claude would be launched with now, without a prompt.
    fn launch(&self) -> anyhow::Result<Launch> {
        // Every run gets our PreToolUse hook; without it there is no policy, so don't run.
        let exe = std::env::current_exe()
            .map_err(|e| anyhow::anyhow!("Cannot attach the security hook: the program path is unknown ({e})"))?;
        let settings = claude::hook_settings_json(&exe);
        let agent_prompt = crate::prompt::agent_prompt(&exe);
        // A session resumes only from the folder it started in.
        let cwd = self
            .state
            .current()
            .map(|s| PathBuf::from(&s.cwd))
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| self.config.workdir_path());
        let mut mcp_configs = vec![crate::mcp::mcp_config_json(&exe)];
        mcp_configs.extend(self.config.mcp_configs.iter().filter(|c| !c.trim().is_empty()).cloned());
        let mut args = claude::RunArgs {
            prompt: None,
            model: Some(self.config.model.as_str()),
            resume: None,
            settings: Some(&settings),
            mcp_configs,
            system_prompt: Some(&agent_prompt),
            extra: &self.config.extra_args,
        };
        let key = format!("{}\n{}\n{}", self.config.claude_path, cwd.display(), claude::build_args(&args).join("\n"));
        args.resume = self.state.session_id.as_deref();
        Ok(Launch { args: claude::build_args(&args), key, cwd })
    }

    /// Whether the claude we have can take the next prompt as launched now.
    fn reusable(&self, key: &str) -> bool {
        self.run.as_ref().is_some_and(|h| !h.exited())
            && self.run_key == key
            && self.run_session == self.state.session_id
    }

    /// Start claude for `launch`, idle until it gets a prompt. Any other
    /// claude we had is let go first.
    fn spawn_claude(&mut self, launch: Launch) -> anyhow::Result<()> {
        self.let_go_claude();
        let ctx = self.ctx.clone();
        let h = claude::spawn(&self.config.claude_path, &launch.cwd, launch.args, move || ctx.request_repaint())?;
        self.run = Some(h);
        self.run_key = launch.key;
        self.run_session = self.state.session_id.clone();
        self.idle_since = Some(Instant::now());
        Ok(())
    }

    /// Release an idle claude; it exits by itself, and apps it opened stay.
    fn let_go_claude(&mut self) {
        if let Some(h) = self.run.take() {
            h.let_go();
        }
        self.idle_since = None;
    }

    /// While the user types, start claude so it is ready when they press
    /// Enter (startup takes a few seconds).
    fn warm_up(&mut self) {
        if !self.warm || self.mode == Mode::Running || self.input.trim().is_empty() || self.claude_check.is_err() {
            return;
        }
        let Ok(launch) = self.launch() else { return };
        if self.reusable(&launch.key) || self.warm_failed.as_deref() == Some(&launch.key) {
            return;
        }
        let key = launch.key.clone();
        if self.spawn_claude(launch).is_err() {
            self.warm_failed = Some(key);
        }
    }

    fn start_run(&mut self, prompt: String) {
        self.hush();
        // A new conversation starts with an empty log; continuing one keeps it.
        if self.state.session_id.is_none() {
            self.clear_log();
        }
        self.stopping = None;
        self.stderr_buf.clear();
        self.saw_result = false;
        self.show_settings = false;
        self.push(Entry::User(prompt.clone()));
        self.resumed = self.state.session_id.is_some();
        self.run_took = None;
        let launch = match self.launch() {
            Ok(l) => l,
            Err(e) => {
                self.push(Entry::Error(e.to_string()));
                self.mode = Mode::Done;
                return;
            }
        };
        self.run_cwd = launch.cwd.clone();
        self.run_prompt = prompt.clone();
        self.run_remembered = false;
        self.state.draft = None;
        // Reuse the claude that is already up (warm, or idle after the last
        // turn); otherwise start one. A dead pipe means it went away meanwhile:
        // start a fresh one once.
        let reused = self.reusable(&launch.key);
        let mut sent = if reused {
            self.run.as_ref().map_or(Err(anyhow::anyhow!("no claude")), |h| h.send(&prompt))
        } else {
            Err(anyhow::anyhow!("not started"))
        };
        if sent.is_err() {
            sent = self.spawn_claude(launch).and_then(|_| {
                self.run.as_ref().map_or(Err(anyhow::anyhow!("no claude")), |h| h.send(&prompt))
            });
        }
        match sent {
            Ok(()) => {
                self.idle_since = None;
                self.run_started = Some(Instant::now());
                self.mode = Mode::Running;
            }
            Err(e) => {
                if let Some(h) = self.run.take() {
                    h.kill();
                }
                self.push(Entry::Error(e.to_string()));
                self.mode = Mode::Done;
            }
        }
    }

    /// Read log entry `index` aloud, replacing anything still being read.
    fn say(&mut self, index: usize, text: &str) {
        self.hush();
        match crate::voice::speak(&speakable(text)) {
            Ok(child) => {
                self.speaker = Some(child);
                self.speaking = Some(index);
            }
            Err(e) => self.show_error(format!("Speech output failed: {e:#}")),
        }
    }

    fn hush(&mut self) {
        if let Some(mut c) = self.speaker.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.speaking = None;
    }

    /// A fresh usage report: shown at once, saved when it says something new.
    fn set_limits(&mut self, windows: Vec<crate::limits::Window>) {
        let changed = self.state.limits.as_ref().is_none_or(|l| l.windows != windows);
        self.state.limits = Some(crate::limits::Limits { windows, at: crate::config::now_secs() });
        if changed && let Err(e) = self.state.save() {
            self.show_error(format!("Could not save the session list: {e}"));
        }
    }

    /// Ask for a fresh usage report in the background.
    fn check_limits(&mut self) {
        if self.limit_check.is_some() {
            return;
        }
        let claude = match check_claude(&self.config) {
            Ok(p) => p,
            Err(e) => return self.show_error(e),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::limits::check(&claude));
            ctx.request_repaint();
        });
        self.limit_check = Some(rx);
    }

    fn poll_limit_check(&mut self) {
        let Some(rx) = &self.limit_check else { return };
        match rx.try_recv() {
            Ok(Ok(w)) => {
                self.limit_check = None;
                self.set_limits(w);
            }
            Ok(Err(e)) => {
                self.limit_check = None;
                self.show_error(format!("Could not check the usage limits: {e:#}"));
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.limit_check = None,
        }
    }

    /// Notice when reading aloud has finished by itself.
    fn poll_speech(&mut self) {
        let Some(c) = self.speaker.as_mut() else { return };
        match c.try_wait() {
            Ok(None) => self.ctx.request_repaint_after(Duration::from_millis(300)),
            _ => {
                self.speaker = None;
                self.speaking = None;
            }
        }
    }

    fn on_answer_action(&mut self, action: timeline::Action) {
        let text = |log: &[Entry], i: usize| match log.get(i) {
            Some(Entry::Result { text, .. }) | Some(Entry::User(text)) => Some(text.clone()),
            _ => None,
        };
        match action {
            timeline::Action::Copy(i) => {
                if let Some(t) = text(&self.log, i) {
                    self.ctx.copy_text(t);
                    self.view.copied(i);
                }
            }
            timeline::Action::Speak(i) => {
                if let Some(t) = text(&self.log, i) {
                    self.say(i, &t);
                }
            }
            timeline::Action::StopSpeaking => self.hush(),
            timeline::Action::ShowEarlier => self.show_earlier(),
            timeline::Action::OpenFile(i) | timeline::Action::ShowInFolder(i) => {
                let Some(Entry::File { path, .. }) = self.log.get(i) else { return };
                let path = std::path::PathBuf::from(path);
                self.open_local(&path, matches!(action, timeline::Action::ShowInFolder(_)));
            }
        }
    }

    /// The turn is over; claude (if still up) waits for the next prompt.
    fn end_turn(&mut self) {
        self.run_took = self.run_started.map(|t| t.elapsed());
        self.mode = Mode::Done;
        self.idle_since = Some(Instant::now());
    }

    /// Stop button: ask claude to end the turn (it stays up, the
    /// conversation goes on, and apps it opened stay). If it doesn't within
    /// `STOP_GRACE`, or can't be asked, it is killed.
    fn stop(&mut self) {
        self.hush();
        self.approvals.deny_all(Instant::now());
        if self.stopping.is_some() {
            return;
        }
        match self.run.as_ref().map(|h| h.interrupt()) {
            Some(Ok(())) => {
                self.stopping = Some(Instant::now());
                self.push(Entry::Info("Stopping…".into()));
            }
            _ => self.kill_run(),
        }
    }

    /// Kill the running claude and its whole process tree; doesn't wait for `Exited`.
    fn kill_run(&mut self) {
        self.hush();
        self.approvals.deny_all(Instant::now());
        self.stopping = None;
        if let Some(h) = self.run.take() {
            h.kill();
        }
        self.stopped_entry();
        self.end_turn();
    }

    /// "Stopped" in the log, in place of a "Stopping…" left by `stop`.
    fn stopped_entry(&mut self) {
        self.drop_stopping_entry();
        self.push(Entry::Info("Stopped".into()));
    }

    fn drop_stopping_entry(&mut self) {
        // Text may have streamed in after it, so look back a little.
        let tail = self.log.len().saturating_sub(50);
        if let Some(i) = self.log[tail..].iter().rposition(|e| matches!(e, Entry::Info(t) if t == "Stopping…")) {
            self.log.remove(tail + i);
            self.view.reset();
        }
    }

    /// Save an unsent message when the user turns to another window (never
    /// while typing), so it survives Windows shutting down or a crash.
    fn save_draft_on_blur(&mut self, focused: bool) {
        let left = std::mem::replace(&mut self.was_focused, focused) && !focused;
        if !left || !self.tracks_position() {
            return;
        }
        let before = self.state.draft.clone();
        self.state.keep_draft(&self.input);
        if self.state.draft != before {
            let _ = self.state.save();
        }
    }

    fn new_session(&mut self) {
        self.hush();
        self.state.session_id = None;
        self.clear_log();
        self.run_took = None;
        self.show_settings = false;
        self.mode = Mode::Idle;
        if let Err(e) = self.state.save() {
            self.show_error(format!("Could not save the session list: {e}"));
        }
        self.focus_input.store(true, Ordering::Relaxed);
    }

    fn start_stt(&mut self) {
        let cfg = self.config.stt.clone();
        if cfg.whisper_cmd.trim().is_empty() {
            self.show_error("To use voice input, set a speech-to-text command first (Settings → Voice command)");
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::stt::transcribe_with(&cfg, None, false));
            ctx.request_repaint();
        });
        self.stt = Some(SttRun { started: Instant::now(), secs: self.config.stt.record_seconds.max(1), rx });
    }

    fn poll_stt(&mut self) {
        let Some(run) = &self.stt else { return };
        match run.rx.try_recv() {
            Ok(Ok(text)) => {
                self.stt = None;
                if text.trim().is_empty() {
                    self.push(Entry::Info("No speech recognized".into()));
                    self.expand();
                } else {
                    if !self.input.is_empty() {
                        self.input.push(' ');
                    }
                    self.input.push_str(text.trim());
                    self.focus_input.store(true, Ordering::Relaxed);
                }
            }
            Ok(Err(e)) => {
                self.stt = None;
                self.show_error(format!("Voice input failed: {e:#}"));
            }
            Err(mpsc::TryRecvError::Disconnected) => self.stt = None,
            Err(mpsc::TryRecvError::Empty) => self.ctx.request_repaint_after(Duration::from_millis(250)),
        }
    }

    /// The conversation to continue no longer exists: drop it, so the next
    /// message starts a new one, and give the message back to send again.
    fn recover_stale_session(&mut self) {
        if !self.resumed || !claude::is_stale_session_error(&self.stderr_buf) {
            return;
        }
        self.resumed = false;
        self.warm_failed = None;
        if let Some(id) = self.state.session_id.clone() {
            self.state.forget(&id);
        }
        if let Err(e) = self.state.save() {
            self.push(Entry::Error(format!("Could not save the session list: {e}")));
        }
        self.push(Entry::Notice("The previous session could not be found, so the next message starts a new one. Your message is back in the box; press Enter to send it.".into()));
        if self.input.trim().is_empty() {
            self.input = self.run_prompt.clone();
            self.focus_input.store(true, Ordering::Relaxed);
        }
    }

    fn drain_events(&mut self) {
        let mut events = Vec::new();
        if let Some(h) = &self.run {
            while let Ok(ev) = h.rx.try_recv() {
                events.push(ev);
            }
        }
        let mut running = self.mode == Mode::Running;
        for ev in events {
            if !running {
                // An idle claude has nothing to report; if it ended, it is gone
                // and the next prompt starts a new one.
                match ev {
                    RunEvent::Exited(_) => {
                        self.warm_failed = Some(self.run_key.clone());
                        self.run = None;
                        self.idle_since = None;
                        // A session that is gone ends with an error result
                        // first, so the turn is over by the time it exits.
                        self.recover_stale_session();
                    }
                    RunEvent::Stderr(e) if self.resumed && claude::is_stale_session_error(&e) => self.stderr_buf.push_str(&e),
                    _ => {}
                }
                continue;
            }
            match ev {
                RunEvent::Line(info) => {
                    if let Some(sid) = &info.session_id {
                        self.run_session = Some(sid.clone());
                    }
                    if let Some(sid) = info.session_id
                        && (!self.run_remembered || self.state.session_id.as_deref() != Some(&sid))
                    {
                        self.run_remembered = true;
                        let cwd = self.run_cwd.display().to_string();
                        self.state.remember(&sid, &self.run_prompt, &cwd, crate::config::now_secs());
                        if let Err(e) = self.state.save() {
                            self.push(Entry::Error(format!("Could not save the session list: {e}")));
                        }
                    }
                    self.saw_result |= info.is_result;
                    if let Some(w) = info.limits {
                        self.set_limits(w);
                    }
                    for item in info.items {
                        match item {
                            claude::Item::Screenshot(png) => self.push_screenshot(&png),
                            claude::Item::Result { text, meta, is_error } => {
                                // An interrupted turn ends with an error result: that was the user.
                                if self.stopping.take().is_some() {
                                    if is_error {
                                        self.stopped_entry();
                                        continue;
                                    }
                                    // It finished just before the stop reached it.
                                    self.drop_stopping_entry();
                                }
                                // An answer means the session exists.
                                self.resumed &= is_error;
                                // The result repeats the last assistant text; show it once.
                                if let Some(Entry::Text(t)) = self.log.last()
                                    && t.trim() == text.trim()
                                {
                                    self.log.pop();
                                }
                                let problem = is_error
                                    .then(|| claude::diagnose(&text, crate::config::now_secs()))
                                    .flatten();
                                let speak = (self.config.ui.speak_results && !is_error).then(|| text.clone());
                                self.push(Entry::from(claude::Item::Result { text, meta, is_error }));
                                if let Some(t) = speak {
                                    self.say(self.log.len() - 1, &t);
                                }
                                if let Some(p) = problem {
                                    self.push(Entry::Notice(p.message()));
                                }
                            }
                            claude::Item::Status(s) => {
                                // "Compacting…" turns into "compacted" when done, or a repeat shows once.
                                if let Some(Entry::Info(t)) = self.log.last()
                                    && (t == claude::COMPACTING || *t == s)
                                {
                                    self.log.pop();
                                }
                                self.push(Entry::Info(s));
                            }
                            other => self.push(Entry::from(other)),
                        }
                    }
                    if info.is_result {
                        self.warm_failed = None;
                        self.end_turn();
                        // What comes after the result belongs to no turn.
                        running = false;
                    }
                }
                RunEvent::Stderr(s) => {
                    self.stderr_buf.push_str(&s);
                    self.stderr_buf.push('\n');
                    // Long runs: keep only the tail (enough to recognize errors).
                    if self.stderr_buf.len() > STDERR_KEEP * 2 {
                        let cut = self.stderr_buf.len() - STDERR_KEEP;
                        let cut = (cut..self.stderr_buf.len()).find(|&i| self.stderr_buf.is_char_boundary(i)).unwrap_or(0);
                        self.stderr_buf.drain(..cut);
                    }
                    self.push(Entry::Stderr(s));
                }
                RunEvent::Exited(code) => {
                    if self.stopping.take().is_some() {
                        self.drop_stopping_entry();
                    }
                    if let Some(m) = exit_message(code, self.saw_result) {
                        self.push(Entry::Error(m));
                        if let Some(p) = claude::diagnose(&self.stderr_buf, crate::config::now_secs()) {
                            self.push(Entry::Notice(p.message()));
                        }
                    }
                    self.recover_stale_session();
                    self.run = None;
                    self.end_turn();
                    self.idle_since = None;
                }
            }
        }
    }

    fn drain_gui(&mut self) {
        while let Ok(msg) = self.gui_rx.try_recv() {
            match msg {
                GuiMsg::Approval(p) => self.approvals.push(p, Instant::now()),
                GuiMsg::Notify(text) => {
                    self.push(notify_entry(text));
                    self.expand();
                }
            }
        }
        self.approvals.prune_expired(Instant::now());
        if !self.approvals.is_empty() {
            // The countdown and the [Allow] delay need ticking.
            self.ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    /// Apply a click to item `seq` (the item that was rendered). Stale,
    /// too-early or injected (`SendInput`) `[Allow]` clicks are ignored by the queue.
    fn answer(&mut self, seq: u64, decision: Decision) {
        let synthetic = crate::platform::last_input_was_synthetic();
        if let Some(a) = self.approvals.answer(seq, decision, Instant::now(), synthetic) {
            if self.approvals.is_empty() {
                // Hand the keyboard back to the app Claude was working in.
                let fg = self.prev_foreground.swap(0, Ordering::SeqCst);
                if fg != 0 {
                    crate::platform::set_foreground(fg);
                }
            }
            let line = format!("{}: {} — {}", if decision == Decision::Allow { "Allowed" } else { "Blocked" }, a.tool_name, claude::truncate_chars(&a.summary, 60));
            self.push(if decision == Decision::Allow { Entry::Info(line) } else { Entry::Notice(line) });
        }
    }

    // ---------- drawing ----------

    fn orb_state(&self) -> (Color32, bool, &'static str) {
        if !self.approvals.is_empty() {
            (ui::pal().amber, true, "Waiting for your approval")
        } else if self.stt.is_some() {
            (ui::pal().red, true, "Recording")
        } else if self.mode == Mode::Running {
            (ui::pal().accent, true, "Working")
        } else if self.claude_check.is_err() {
            (ui::pal().amber, false, "claude CLI not found (see Settings)")
        } else {
            (ui::pal().accent, false, "Ready · click to show or hide the log")
        }
    }

    fn placeholder(&self) -> String {
        if let Some(r) = &self.stt {
            let left = (r.secs as u64).saturating_sub(r.started.elapsed().as_secs());
            return if left > 0 { format!("Listening… {left}s") } else { "Transcribing…".into() };
        }
        if self.mode == Mode::Running {
            return "Working…".into();
        }
        if self.claude_check.is_err() {
            return "claude CLI not found — see Settings".into();
        }
        if self.state.session_id.is_some() {
            return "Continue the conversation…".into();
        }
        "What should I do?".into()
    }

    fn input_bar(&mut self, ui: &mut egui::Ui) {
        let running = self.mode == Mode::Running;
        let bar = ui.max_rect();
        // Empty space in the bar drags the window; widgets on top take their own clicks.
        let bg = ui.interact(bar, egui::Id::unique("bar-drag"), egui::Sense::click_and_drag());
        if bg.drag_started() {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let (color, busy, label) = self.orb_state();
            let orb = ui::orb(ui, color, busy).on_hover_text(label);
            if orb.drag_started() {
                ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
            }
            if orb.clicked() {
                self.mode = match self.mode {
                    Mode::Done => Mode::Idle,
                    Mode::Idle => Mode::Done,
                    m => m,
                };
            }
            ui.add_space(2.0);
            let buttons = 4.0 * 32.0;
            let hint = egui::RichText::new(self.placeholder()).color(ui::pal().faint);
            // Long input scrolls sideways with a thin bar instead of hiding off the edge.
            let field_w = (ui.available_width() - buttons).max(60.0);
            let enabled = !running && self.stt.is_none();
            let edit = egui::ScrollArea::horizontal()
                .id_salt("input-scroll")
                .max_width(field_w)
                .auto_shrink([false, true])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                .show(ui, |ui| {
                    ui.add_enabled(
                        enabled,
                        egui::TextEdit::singleline(&mut self.input)
                            .frame(egui::Frame::NONE)
                            .font(ui::font(15.0))
                            .text_color(ui::pal().text)
                            .clip_text(false)
                            .desired_width(field_w)
                            .hint_text(hint),
                    )
                })
                .inner;
            // Hotkey/startup focus request: with an approval pending, [Block] gets it, not the input.
            if self.focus_input.swap(false, Ordering::Relaxed) {
                if !self.approvals.is_empty() {
                    self.approvals.focus_deny = true;
                } else if !running {
                    edit.request_focus();
                }
            }
            let submit_key = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let mut submit = false;
            if running {
                if ui::icon_button(ui, Icon::Stop, "Stop (ends Claude and everything it started)", Some(ui::pal().red)).clicked() {
                    self.stop();
                }
            } else if !self.input.trim().is_empty() {
                submit = ui::icon_button(ui, Icon::Send, "Send (Enter)", Some(ui::pal().accent)).clicked();
            } else {
                let rec = self.stt.is_some();
                let tip = if rec { "Recording…" } else { "Voice input (local speech-to-text)" };
                if ui::icon_button(ui, Icon::Mic, tip, rec.then_some(ui::pal().red)).clicked() && !rec {
                    self.start_stt();
                }
            }
            if ui::icon_button(ui, Icon::Plus, "New conversation", None).clicked() && !running {
                self.new_session();
            }
            let gear_tint = self.show_settings.then_some(ui::pal().accent);
            if ui::icon_button(ui, Icon::Gear, "Settings", gear_tint).clicked() {
                self.show_settings = !self.show_settings;
            }
            let tip = format!("Hide (show again with {} or the tray icon)", self.config.ui.hotkey);
            if ui::icon_button(ui, Icon::Minus, &tip, None).clicked() {
                self.key_flags().set_visible(false);
            }
            if (submit || submit_key) && !running {
                let prompt = self.input.trim().to_string();
                if !prompt.is_empty() {
                    self.input.clear();
                    self.start_run(prompt);
                }
                edit.request_focus();
            }
        });
    }

    fn status_row(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            // Everything here shrinks to the window: a row wider than the
            // window would widen the whole layout and push the log off screen.
            // The right end: elapsed time, then the usage limits.
            let now = crate::config::now_secs();
            let limits_text = match (&self.limit_check, &self.state.limits) {
                (Some(_), _) => "Checking…".to_string(),
                (None, Some(l)) => l.summary(now),
                (None, None) => "Limits".to_string(),
            };
            let limits_w = (ui::chip_text_width(ui, &limits_text) + 18.0).min(150.0);
            let time_w = 46.0 + limits_w + 10.0;
            let room = (ui.available_width() - time_w).max(80.0);
            let (label, color) = match self.state.current() {
                Some(s) => (s.title.trim().to_string(), ui::pal().accent),
                None if self.state.session_id.is_some() => ("Ongoing conversation".to_string(), ui::pal().accent),
                None => ("New conversation".to_string(), ui::pal().faint),
            };
            let session_w = (room * 0.5).clamp(70.0, 220.0);
            let resp = ui::chip_fit(ui, ChipLead::Dot, &label, color, &format!("Conversations\n{label}"), session_w);
            self.session_menu(&resp);
            let model = if self.config.model.trim().is_empty() { "Default model".to_string() } else { self.config.model.clone() };
            let left = ui.available_width() - time_w;
            let resp = ui::chip_fit(ui, ChipLead::Icon(Icon::Chevron), &model, ui::pal().dim, "Choose the model", left.clamp(50.0, 130.0));
            self.model_menu(&resp);
            // The folder only when there is room for it to say something.
            let left = ui.available_width() - time_w - 10.0;
            if left >= 60.0 {
                let wd = self.config.workdir_path();
                let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
                let wd_label = ui::short_dir(&wd, home.as_deref());
                let tip = format!("Working folder: {}\nClick to change", wd.display());
                if ui::chip_fit(ui, ChipLead::Icon(Icon::Folder), &wd_label, ui::pal().dim, &tip, left.min(160.0)).clicked() {
                    self.menu_action = Some(MenuAction::PickWorkdir);
                }
            }
            // Only worth a word when nothing is guarded.
            let left = ui.available_width() - time_w - 10.0;
            if self.config.security.block.is_empty() && self.config.security.ask.is_empty() && left >= 60.0 {
                let tip = "There are no security rules, so every action is allowed. Check the settings";
                if ui::chip_fit(ui, ChipLead::Icon(Icon::Shield), "No security rules", ui::pal().amber, tip, left).clicked() {
                    self.show_settings = true;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let t = match (self.mode, self.run_started, self.run_took) {
                    (Mode::Running, Some(s), _) => format!("{}s", s.elapsed().as_secs()),
                    (_, _, Some(d)) => format!("{:.1}s", d.as_secs_f32()),
                    _ => String::new(),
                };
                let (color, tip) = match &self.state.limits {
                    Some(l) => {
                        let high = l.highest(now);
                        let color = if high >= 0.95 { ui::pal().red } else if high >= 0.8 { ui::pal().amber } else { ui::pal().dim };
                        (color, format!("Plan usage\n{}\nClick to check now (a tiny request)", l.details(now)))
                    }
                    None => (ui::pal().faint, "Plan usage limits show up after Claude works here.\nClick to check now (a tiny request)".to_string()),
                };
                if ui::chip_fit(ui, ChipLead::Icon(Icon::Gauge), &limits_text, color, &tip, limits_w).clicked() {
                    self.check_limits();
                }
                if !t.is_empty() {
                    ui.label(egui::RichText::new(t).font(ui::mono(11.5)).color(ui::pal().faint));
                }
            });
        });
    }

    /// Popup under the session label: start a new conversation or go back to
    /// a recent one.
    fn session_menu(&mut self, anchor: &egui::Response) {
        let running = self.mode == Mode::Running;
        let now = crate::config::now_secs();
        let current = self.state.session_id.clone();
        let sessions = self.state.sessions.clone();
        let mut action = None;
        #[cfg(feature = "shot")]
        if crate::shot::is(self, "sessions") {
            egui::Popup::open_id(&self.ctx, egui::Popup::default_response_id(anchor));
        }
        egui::Popup::menu(anchor).width(300.0).show(|ui| {
            ui.set_min_width(280.0);
            if running {
                ui.label(egui::RichText::new("Conversations can't be switched while working").font(ui::font(11.5)).color(ui::pal().faint));
                return;
            }
            if ui.button("Start a new conversation").clicked() {
                action = Some(MenuAction::SwitchSession(None));
            }
            if sessions.is_empty() {
                ui.label(egui::RichText::new("No earlier conversations").font(ui::font(11.5)).color(ui::pal().faint));
                return;
            }
            ui.separator();
            // Tall enough for up to ten rows, then it scrolls.
            let row_h = 24.0;
            // At most ten rows, and never past the bottom of the window.
            let room = (ui.ctx().content_rect().bottom() - ui.cursor().top() - 16.0).max(row_h * 2.0);
            let rows_h = ((sessions.len().min(10) as f32) * (row_h + ui.spacing().item_spacing.y)).min(room);
            egui::ScrollArea::vertical().max_height(rows_h).min_scrolled_height(rows_h).show(ui, |ui| {
                for s in &sessions {
                    // Fixed columns: the title gets what the time and the
                    // delete button leave, and is cut short to fit.
                    let (row, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), row_h), egui::Sense::hover());
                    let right_w = 112.0;
                    let title_rect = egui::Rect::from_min_max(row.min, egui::pos2(row.max.x - right_w - 6.0, row.max.y));
                    let right_rect = egui::Rect::from_min_max(egui::pos2(row.max.x - right_w, row.min.y), row.max);
                    let is_current = current.as_deref() == Some(&s.id);
                    let color = if is_current { ui::pal().accent } else { ui::pal().text };
                    let left = egui::UiBuilder::new().max_rect(title_rect).layout(egui::Layout::left_to_right(egui::Align::Center));
                    ui.scope_builder(left, |ui| {
                        let label = egui::Label::new(egui::RichText::new(s.title.trim()).color(color)).truncate().show_tooltip_when_elided(false).sense(egui::Sense::click());
                        let r = ui.add(label).on_hover_text(format!("{}\n{}", s.title.trim(), s.cwd));
                        if r.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if r.clicked() {
                            action = Some(MenuAction::SwitchSession(Some(s.id.clone())));
                        }
                    });
                    let right = egui::UiBuilder::new().max_rect(right_rect).layout(egui::Layout::right_to_left(egui::Align::Center));
                    ui.scope_builder(right, |ui| {
                        let del = egui::Button::new(egui::RichText::new("Delete").font(ui::font(11.0)).color(ui::pal().faint)).frame(false);
                        if ui.add(del).on_hover_text("Remove from this list").clicked() {
                            action = Some(MenuAction::ForgetSession(s.id.clone()));
                        }
                        ui.label(egui::RichText::new(ui::ago(now.saturating_sub(s.updated))).font(ui::font(11.0)).color(ui::pal().faint));
                    });
                }
            });
        });
        if action.is_some() {
            self.menu_action = action;
        }
    }

    /// Popup under the model label.
    fn model_menu(&mut self, anchor: &egui::Response) {
        let current = self.config.model.trim().to_string();
        let mut pick = None;
        egui::Popup::menu(anchor).show(|ui| {
            ui.set_min_width(160.0);
            for (id, label) in [("", "Default model"), ("opus", "Opus"), ("sonnet", "Sonnet"), ("haiku", "Haiku")] {
                if ui.selectable_label(current == id, label).clicked() {
                    pick = Some(id.to_string());
                }
            }
            if !["", "opus", "sonnet", "haiku"].contains(&current.as_str()) {
                let _ = ui.selectable_label(true, &current);
            }
            ui.label(egui::RichText::new("Other model ids: Settings").font(ui::font(11.0)).color(ui::pal().faint));
        });
        if let Some(m) = pick.filter(|m| *m != current) {
            self.menu_action = Some(MenuAction::SetModel(m));
        }
    }

    fn approval_card(&mut self, ui: &mut egui::Ui) {
        let (Some(seq), Some(a)) = (self.approvals.front_seq(), self.approvals.front()) else { return };
        let more = self.approvals.len() - 1;
        let timeout = crate::hook::approval_timeout(&self.config.security);
        let left = timeout.saturating_sub(a.received_at.elapsed()).as_secs();
        let tool = a.tool_name.clone();
        let rule = a.matched_rule.clone();
        let purpose = a.purpose.clone();
        let mut lines: Vec<&str> = a.summary.lines().take(APPROVAL_LINES).collect();
        if a.summary.lines().count() > APPROVAL_LINES {
            lines.push("…");
        }
        let summary = lines.join("\n");
        let allow_ready = self.approvals.allow_ready(Instant::now());
        let mut decision = None;
        egui::Frame::new()
            .fill(ui::pal().surface)
            .stroke(Stroke::new(1.0, ui::pal().amber.gamma_multiply(0.7)))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .outer_margin(egui::Margin { left: 0, right: 0, top: 2, bottom: 6 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(egui::vec2(16.0, 18.0), egui::Sense::hover());
                    ui::paint_icon(ui.painter(), r, Icon::Shield, ui::pal().amber);
                    ui.label(egui::RichText::new("Approval needed").font(ui::bold_font(13.5)).color(ui::pal().amber));
                    ui.label(egui::RichText::new(&tool).font(ui::bold_font(13.5)).color(ui::pal().text));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(ui::mmss(left)).font(ui::mono(12.0)).color(ui::pal().faint))
                            .on_hover_text("Blocked automatically when time runs out");
                        if more > 0 {
                            ui.label(egui::RichText::new(format!("+{more} waiting")).font(ui::font(11.5)).color(ui::pal().dim));
                        }
                    });
                });
                egui::Frame::new()
                    .fill(ui::pal().bg)
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical().max_height(62.0).show(ui, |ui| {
                            ui.add(egui::Label::new(egui::RichText::new(summary).font(ui::mono(12.0)).color(ui::pal().text)).wrap());
                        });
                    });
                // What it is for, in Claude's words; the matched rule stays on hover.
                if purpose.is_empty() {
                    ui.add(
                        egui::Label::new(egui::RichText::new(format!("Rule  {rule}")).font(ui::mono(10.5)).color(ui::pal().faint))
                            .truncate(),
                    );
                } else {
                    ui.add(egui::Label::new(egui::RichText::new(&purpose).font(ui::font(12.0)).color(ui::pal().dim)).truncate().show_tooltip_when_elided(false))
                        .on_hover_text(format!("{purpose}\nRule: {rule}"));
                }
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let deny = ui::action_button(ui, "Block", ui::pal().red, true, true);
                    if std::mem::take(&mut self.approvals.focus_deny) {
                        deny.request_focus();
                    }
                    if deny.clicked() {
                        decision = Some(Decision::Deny);
                    }
                    let allow = ui::action_button(ui, "Allow", ui::pal().text, false, allow_ready);
                    // `clicked()` is also set by AccessKit (UI Automation Invoke), which
                    // sends no input event; only real pointer/key activations count.
                    // Read the response state outside `ui.input`: `has_focus`/`clicked_by`
                    // lock the context again, and nesting that lock deadlocks the UI.
                    let pointer = allow.clicked_by(egui::PointerButton::Primary);
                    let focused = allow.has_focus();
                    let (key, accesskit) = ui.input(|i| {
                        (
                            i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space),
                            i.has_accesskit_action_request(allow.id, egui::accesskit::Action::Click),
                        )
                    });
                    let real = allow_activation_from_input(pointer, focused && key, accesskit);
                    if allow.clicked() && real {
                        decision = Some(Decision::Allow);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new("Enter = Block").font(ui::font(11.0)).color(ui::pal().faint));
                    });
                });
            });
        if let Some(d) = decision {
            self.answer(seq, d);
        }
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        fn label(ui: &mut egui::Ui, text: &str) {
            ui.label(egui::RichText::new(text).font(ui::font(12.0)).color(ui::pal().faint));
        }
        fn field(ui: &mut egui::Ui, text: &mut String, hint: &str, width: f32) -> egui::Response {
            ui.add(
                egui::TextEdit::singleline(text)
                    .font(ui::font(12.5))
                    .hint_text(egui::RichText::new(hint).color(ui::pal().faint))
                    .desired_width(width),
            )
        }
        fn small_btn(ui: &mut egui::Ui, text: &str) -> egui::Response {
            ui.add(egui::Button::new(egui::RichText::new(text).font(ui::font(11.5))).min_size(egui::vec2(0.0, 22.0)))
        }
        let mut d = self.draft.take().unwrap_or_else(|| self.config.clone());
        if self.draft_check.as_ref().is_none_or(|(p, _)| *p != d.claude_path) {
            let r = claude::locate_claude(&d.claude_path).map_err(|e| e.to_string());
            self.draft_check = Some((d.claude_path.clone(), r));
        }
        // Second-column width: fields fit the window at any size.
        let wide = (ui.available_width() - 118.0).max(110.0);
        let mut save = false;
        egui::ScrollArea::vertical().max_height(SETTINGS - 56.0).auto_shrink([false, true]).show(ui, |ui| {
            ui.add_space(4.0);
            // Everyday settings first; the rest is folded away below.
            egui::Grid::new("settings-grid").num_columns(2).spacing([12.0, 8.0]).min_col_width(92.0).show(ui, |ui| {
                label(ui, "Claude");
                match self.draft_check.as_ref().map(|(_, r)| r) {
                    Some(Ok(p)) => {
                        let how = if claude::is_auto_path(&d.claude_path) { "Ready (found automatically)" } else { "Ready" };
                        ui.add(egui::Label::new(egui::RichText::new(how).font(ui::font(12.5)).color(ui::pal().green)))
                            .on_hover_text(p.display().to_string());
                    }
                    Some(Err(e)) => {
                        ui.vertical(|ui| {
                            ui.add(egui::Label::new(egui::RichText::new(e).font(ui::font(11.5)).color(ui::pal().red)).wrap());
                            if small_btn(ui, "Choose claude.exe…").clicked() {
                                self.menu_action = Some(MenuAction::PickClaude);
                            }
                        });
                    }
                    None => {
                        ui.label("");
                    }
                }
                ui.end_row();

                label(ui, "Plan usage");
                ui.horizontal(|ui| {
                    let now = crate::config::now_secs();
                    match &self.state.limits {
                        Some(l) => {
                            ui.add(egui::Label::new(egui::RichText::new(l.summary(now)).font(ui::font(12.5)).color(ui::pal().text)))
                                .on_hover_text(l.details(now));
                        }
                        None => {
                            ui.label(egui::RichText::new("Not known yet").font(ui::font(12.0)).color(ui::pal().faint));
                        }
                    }
                    let checking = self.limit_check.is_some();
                    if small_btn(ui, if checking { "Checking…" } else { "Check now" })
                        .on_hover_text("Ask Claude for the current 5-hour and weekly usage (a tiny request)")
                        .clicked()
                        && !checking
                    {
                        self.check_limits();
                    }
                });
                ui.end_row();

                label(ui, "Working folder");
                ui.horizontal(|ui| {
                    field(ui, &mut d.workdir, "Your home folder", (wide - 70.0).max(60.0))
                        .on_hover_text("Where Claude starts working. Empty means your home folder");
                    if small_btn(ui, "Browse…").clicked() {
                        self.menu_action = Some(MenuAction::PickWorkdir);
                    }
                });
                ui.end_row();

                let key_w = wide.min(160.0);
                label(ui, "Show/hide key");
                field(ui, &mut d.ui.hotkey, "Alt+Space", key_w).on_hover_text("Show or hide this window from any app, e.g. Alt+Space or Ctrl+Shift+Space");
                ui.end_row();

                label(ui, "Stop key");
                field(ui, &mut d.ui.stop_hotkey, "Off", key_w)
                    .on_hover_text("Stops the running task and everything it started, even while another app has focus. Empty turns it off");
                ui.end_row();

                label(ui, "Look");
                ui.horizontal(|ui| {
                    let light = self.config.ui.theme == "light";
                    if ui.selectable_label(!light, "Dark").clicked() && light {
                        self.menu_action = Some(MenuAction::SetTheme(false));
                    }
                    if ui.selectable_label(light, "Light").clicked() && !light {
                        self.menu_action = Some(MenuAction::SetTheme(true));
                    }
                    ui.add_space(6.0);
                    ui.spacing_mut().slider_width = (ui.available_width() - 44.0).clamp(40.0, 140.0);
                    ui.add(egui::Slider::new(&mut d.ui.opacity, 0.6..=1.0).show_value(false)).on_hover_text("Opacity");
                    ui.label(egui::RichText::new(format!("{:.0}%", d.ui.opacity * 100.0)).font(ui::font(11.5)).color(ui::pal().faint));
                });
                ui.end_row();

                label(ui, "Answers");
                ui.checkbox(&mut d.ui.speak_results, "Read finished answers aloud");
                ui.end_row();
            });
            ui.add_space(6.0);
            egui::CollapsingHeader::new(egui::RichText::new("More settings").font(ui::font(12.0)).color(ui::pal().dim))
                .id_salt("more-settings")
                .default_open(self.preview_is("settings-more"))
                .show(ui, |ui| {
                    egui::Grid::new("settings-more").num_columns(2).spacing([12.0, 8.0]).min_col_width(80.0).show(ui, |ui| {
                        label(ui, "Claude CLI");
                        ui.horizontal(|ui| {
                            field(ui, &mut d.claude_path, "Empty: find automatically", (wide - 86.0).max(60.0))
                                .on_hover_text("Leave empty unless claude.exe is somewhere pipclaw cannot find");
                            if small_btn(ui, "Browse…").clicked() {
                                self.menu_action = Some(MenuAction::PickClaude);
                            }
                        });
                        ui.end_row();

                        label(ui, "Model id");
                        field(ui, &mut d.model, "Empty: default (or pick one in the status line)", wide - 18.0)
                            .on_hover_text("Any model id Claude Code accepts. The status line offers Opus, Sonnet and Haiku");
                        ui.end_row();

                        label(ui, "Voice input");
                        field(ui, &mut d.stt.whisper_cmd, "e.g. C:/whisper/whisper-cli.exe -m {model} -f {wav} -nt", wide - 18.0)
                            .on_hover_text("A local speech-to-text command such as whisper.cpp. {model} and {wav} are filled in. Empty turns voice input off");
                        ui.end_row();

                        label(ui, "Voice model");
                        ui.horizontal(|ui| {
                            field(ui, &mut d.stt.model, "Model file path", (wide - 124.0).max(60.0));
                            ui.add(egui::DragValue::new(&mut d.stt.record_seconds).range(1..=60).suffix("s recording"));
                        });
                        ui.end_row();

                        label(ui, "Security rules");
                        ui.horizontal(|ui| {
                            let s = &d.security;
                            let color = if s.block.is_empty() && s.ask.is_empty() { ui::pal().amber } else { ui::pal().text };
                            ui.label(
                                egui::RichText::new(format!("Block {} · Ask first {}", s.block.len(), s.ask.len()))
                                    .font(ui::font(12.5))
                                    .color(color),
                            )
                            .on_hover_text("Every tool call (commands, files, screen control) is checked");
                            if small_btn(ui, "Edit rules").on_hover_text("The [security] block/ask lists in config.toml").clicked() {
                                self.menu_action = Some(MenuAction::OpenFile);
                            }
                        });
                        ui.end_row();

                        label(ui, "Settings file");
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let path = Config::path();
                            let where_ = if crate::platform::is_portable() { "Portable, next to the program" } else { "Settings file" };
                            if small_btn(ui, "Open").on_hover_text(format!("{where_}: {}", path.display())).clicked() {
                                self.menu_action = Some(MenuAction::OpenFile);
                            }
                            if small_btn(ui, "Import…").clicked() {
                                self.menu_action = Some(MenuAction::Import);
                            }
                            if small_btn(ui, "Export…").clicked() {
                                self.menu_action = Some(MenuAction::Export);
                            }
                        });
                        ui.end_row();
                    });
                });
        });
        ui.add_space(6.0);
        let dirty = d != self.config;
        ui.horizontal(|ui| {
            if ui::action_button(ui, "Save", ui::pal().accent, true, dirty).clicked() {
                save = true;
            }
            if ui.add_enabled(dirty, egui::Button::new("Revert")).clicked() {
                d = self.config.clone();
                self.settings_msg = None;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if small_btn(ui, "Quit pipclaw").on_hover_text("Quit pipclaw (stops a running task too)").clicked() {
                    self.menu_action = Some(MenuAction::Quit);
                }
                if let Some((ok, msg)) = &self.settings_msg {
                    let c = if *ok { ui::pal().accent } else { ui::pal().red };
                    ui.add(egui::Label::new(egui::RichText::new(msg).font(ui::font(11.5)).color(c)).truncate());
                }
            });
        });

        if save {
            match self.apply_config(d.clone()) {
                Ok(()) => {
                    self.settings_msg = Some((true, "Saved".into()));
                    d = self.config.clone();
                }
                Err(e) => self.settings_msg = Some((false, format!("{e:#}"))),
            }
        }
        self.draft = Some(d);
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_events();
        self.drain_gui();
        self.poll_stt();
        self.poll_speech();
        self.poll_limit_check();
        self.warm_up();
        self.save_draft_on_blur(ui.input(|i| i.focused));
        // An interrupted turn that does not end in time is killed.
        if let Some(t) = self.stopping {
            if self.mode != Mode::Running {
                self.stopping = None;
            } else if t.elapsed() >= STOP_GRACE {
                self.kill_run();
            } else {
                ui.ctx().request_repaint_after(STOP_GRACE.saturating_sub(t.elapsed()));
            }
        }
        if self.mode != Mode::Running
            && let Some(t) = self.idle_since
        {
            let left = KEEP_WARM.saturating_sub(t.elapsed());
            if left.is_zero() {
                self.let_go_claude();
            } else {
                ui.ctx().request_repaint_after(left + Duration::from_millis(100));
            }
        }
        if self.stop_req.swap(false, Ordering::SeqCst) && self.mode == Mode::Running {
            // The emergency stop ends everything at once.
            self.kill_run();
            self.push(Entry::Notice(format!("Stopped with the emergency stop key ({})", self.config.ui.stop_hotkey)));
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.show_settings {
                self.show_settings = false;
            } else if self.mode == Mode::Done {
                self.mode = Mode::Idle;
            }
        }
        if !self.show_settings {
            self.draft = None;
            self.settings_msg = None;
        }
        let expanded = self.mode != Mode::Idle;
        // Let the system keep a drag within what this mode allows: only the
        // log can grow or shrink, and only so far. Correcting the size during
        // a drag instead would make the window jump.
        let approval = !self.approvals.is_empty();
        let limits = if expanded && !self.show_settings {
            (
                target_height(true, approval, None, MIN_LOG),
                target_height(true, approval, None, MAX_LOG_H),
            )
        } else {
            let fixed = target_height(expanded, approval, self.settings_shown(), self.config.ui.log_height);
            (fixed, fixed)
        };
        if limits != self.size_limits {
            self.size_limits = limits;
            ui.ctx().send_viewport_cmd(ViewportCommand::MinInnerSize(egui::vec2(MIN_WIDTH, limits.0)));
            ui.ctx().send_viewport_cmd(ViewportCommand::MaxInnerSize(egui::vec2(MAX_WIDTH, limits.1)));
        }
        self.follow_user_resize(ui.ctx(), expanded);
        let h = target_height(expanded, !self.approvals.is_empty(), self.settings_shown(), self.config.ui.log_height);
        if (h - self.last_height).abs() > f32::EPSILON {
            self.last_height = h;
            self.last_resize_cmd = Instant::now();
            ui.ctx().send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(self.config.ui.width, h)));
        }
        let frame = egui::Frame::new()
            .fill(panel_fill(ui::pal().bg, self.config.ui.opacity))
            .stroke(Stroke::new(1.0, ui::pal().border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(10, PAD as i8));
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            ui.vertical(|ui| {
                ui.allocate_ui(egui::vec2(ui.available_width(), BAR), |ui| {
                    ui.set_min_height(BAR);
                    self.input_bar(ui)
                });
                if self.show_settings || expanded || !self.approvals.is_empty() {
                    let y = ui.cursor().min.y;
                    let r = ui.max_rect();
                    ui.painter().hline(r.x_range(), y, Stroke::new(1.0, ui::pal().border));
                    ui.add_space(8.0);
                }
                self.approval_card(ui);
                if self.show_settings {
                    let top = ui.cursor().top();
                    self.settings_panel(ui);
                    // The window fits the panel (folded or not) on the next frame.
                    let used = ui.cursor().top() - top + 10.0;
                    if (used - self.settings_h).abs() > 1.0 {
                        self.settings_h = used;
                        ui.ctx().request_repaint();
                    }
                } else if expanded {
                    self.status_row(ui);
                    ui.add_space(4.0);
                    let look = timeline::Look {
                        running: self.mode == Mode::Running,
                        speaking: self.speaking,
                        earlier: self.earlier.len(),
                        cache: &mut self.md_cache,
                        view: &mut self.view,
                    };
                    let log = &self.log;
                    let action = egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .auto_shrink(false)
                        .show_viewport(ui, |ui, visible| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            timeline::show(ui, visible, log, look)
                        })
                        .inner;
                    if let Some(a) = action {
                        self.on_answer_action(a);
                    }
                    // A clicked file link in an answer opens in its app, not the browser.
                    let files: Vec<std::path::PathBuf> = ui.ctx().output_mut(|o| {
                        let mut files = Vec::new();
                        o.commands.retain(|c| match c {
                            egui::OutputCommand::OpenUrl(u) => match timeline::local_path(&u.url) {
                                Some(p) => {
                                    files.push(p);
                                    false
                                }
                                None => true,
                            },
                            _ => true,
                        });
                        files
                    });
                    for f in files {
                        self.open_local(&f, false);
                    }
                }
            });
        });
        self.resize_grip(ui);
        // Dialogs block the UI thread; run them outside any layout closure.
        if let Some(action) = self.menu_action.take() {
            self.run_menu_action(action);
        }
        // Save the position once a drag has settled.
        if let Some(r) = ui.input(|i| i.viewport().outer_rect) {
            let cur = [r.min.x, r.min.y];
            if cur[0] > -10000.0 && cur[1] > -10000.0 {
                self.last_outer = Some(cur);
            }
            if self.tracks_position()
                && let Some(p) = self.pos.update(cur, Instant::now())
            {
                self.save_position(p);
            }
            if self.pos.has_pending() {
                ui.ctx().request_repaint_after(POS_SETTLE + Duration::from_millis(50));
            }
        }
        if self.mode == Mode::Running {
            ui.ctx().request_repaint_after(Duration::from_millis(500)); // elapsed clock
        }
        #[cfg(feature = "shot")]
        crate::shot::tick(self, ui.ctx());
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.hush();
        // Don't leave claude (or anything it started) running behind a closed
        // window; an idle claude is let go so apps it opened on purpose stay.
        if self.mode == Mode::Running {
            if let Some(h) = self.run.take() {
                h.kill();
            }
        } else {
            self.let_go_claude();
        }
        if !self.tracks_position() {
            return;
        }
        // Keep an unsent message for next time.
        self.state.keep_draft(&self.input);
        let _ = self.state.save();
        if let Some(p) = self.last_outer
            && self.pos.saved.is_none_or(|s| !same_pos(s, p))
        {
            self.save_position(p);
        }
    }
}

impl App {
    /// Preview runs (feature `shot`) never write the window position.
    fn tracks_position(&self) -> bool {
        #[cfg(feature = "shot")]
        return self.shot.is_none();
        #[cfg(not(feature = "shot"))]
        true
    }
}

/// What the global-hotkey and tray handlers (other threads) act on.
#[derive(Clone)]
struct KeyFlags {
    ctx: egui::Context,
    visible: Arc<AtomicBool>,
    focus: Arc<AtomicBool>,
    stop_req: Arc<AtomicBool>,
}

impl KeyFlags {
    /// Show (and focus) or hide the window; the window has no taskbar entry,
    /// so hidden means "in the tray".
    fn set_visible(&self, show: bool) {
        self.visible.store(show, Ordering::Relaxed);
        self.ctx.send_viewport_cmd(ViewportCommand::Visible(show));
        if show {
            self.focus.store(true, Ordering::Relaxed);
            self.ctx.send_viewport_cmd(ViewportCommand::Focus);
        }
        self.ctx.request_repaint();
    }

    fn toggle(&self) {
        self.set_visible(!self.visible.load(Ordering::Relaxed));
    }

    /// Emergency stop: the UI stops the run on its next frame, and shows itself.
    fn request_stop(&self) {
        self.stop_req.store(true, Ordering::SeqCst);
        self.visible.store(true, Ordering::Relaxed);
        self.ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        self.ctx.request_repaint();
    }
}

impl App {
    fn key_flags(&self) -> KeyFlags {
        KeyFlags {
            ctx: self.ctx.clone(),
            visible: self.visible.clone(),
            focus: self.focus_input.clone(),
            stop_req: self.stop_req.clone(),
        }
    }
}

/// Register a hotkey; an empty spec disables it.
fn register_key(manager: &GlobalHotKeyManager, spec: &str) -> anyhow::Result<Option<HotKey>> {
    if spec.trim().is_empty() {
        return Ok(None);
    }
    let key: HotKey = spec.parse().map_err(|e| anyhow::anyhow!("{spec}: {e}"))?;
    manager.register(key).map_err(|e| hotkey_error(spec, &e))?;
    Ok(Some(key))
}

fn hotkey_error(spec: &str, e: &global_hotkey::Error) -> anyhow::Error {
    match e {
        global_hotkey::Error::AlreadyRegistered(_) => anyhow::anyhow!(
            "{spec} is already used by another program; choose a different key in Settings"
        ),
        other => anyhow::anyhow!("{spec}: {other}"),
    }
}

/// Route `toggle` to show/hide and `stop` to the emergency stop.
fn install_handler(toggle: Option<HotKey>, stop: Option<HotKey>, f: &KeyFlags) {
    let f = f.clone();
    GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
        if ev.state != HotKeyState::Pressed {
            return;
        }
        if stop.is_some_and(|s| s.id() == ev.id) {
            f.request_stop();
        } else if toggle.is_some_and(|t| t.id() == ev.id) {
            f.toggle();
        }
    }));
}

#[cfg(windows)]
fn install_tray(f: &KeyFlags, hotkey: &str) -> anyhow::Result<crate::tray::Tray> {
    let (a, b, c) = (f.clone(), f.clone(), f.clone());
    crate::tray::install(
        crate::tray::Actions {
            toggle: Arc::new(move || a.toggle()),
            stop: Arc::new(move || b.request_stop()),
            // `on_exit` kills a running claude.
            quit: Arc::new(move || c.ctx.send_viewport_cmd(ViewportCommand::Close)),
        },
        &format!("pipclaw ({hotkey} to show)"),
    )
}

pub fn run_gui() -> anyhow::Result<()> {
    let startup = Config::load_for_gui()?;
    let config = startup.config;
    let mut notes = Vec::new();
    if let Some(n) = startup.notice {
        notes.push(Entry::Notice(n));
    }
    if startup.first_run {
        notes.push(Entry::Info(format!(
            "Welcome to pipclaw. Type what you want done and press Enter. {} shows or hides this window; the gear opens the settings.",
            config.ui.hotkey
        )));
        // Without Claude Code nothing works: say what to do right away.
        if let Err(e) = check_claude(&config) {
            notes.push(Entry::Notice(e));
        }
    }
    if config.migrated {
        // Persist the upgrade so the hook (which never writes) reads the same rules.
        if let Err(e) = config.save_to(&Config::path()) {
            eprintln!("could not save the updated settings: {e:#}");
        }
    }
    let waker = Waker::new(true);
    let (gui_tx, gui_rx) = mpsc::channel();
    let timeout = crate::hook::approval_timeout(&config.security) + APPROVAL_GRACE;
    if ipc::serve(&crate::platform::socket_name(), ipc_handler(gui_tx, waker.clone(), timeout)).is_err() {
        rfd::MessageDialog::new()
            .set_title("pipclaw")
            .set_description("pipclaw is already running")
            .set_level(rfd::MessageLevel::Info)
            .show();
        return Ok(());
    }
    let mut vp = egui::ViewportBuilder::default()
        .with_title("pipclaw")
        .with_decorations(false)
        .with_always_on_top()
        .with_resizable(true)
        .with_taskbar(false)
        .with_transparent(true)
        .with_min_inner_size([MIN_WIDTH, BAR + 2.0 * PAD])
        .with_max_inner_size([MAX_WIDTH, target_height(true, true, None, MAX_LOG_H).max(target_height(false, true, Some(SETTINGS), 0.0))])
        .with_inner_size([config.ui.width.clamp(MIN_WIDTH, MAX_WIDTH), target_height(false, false, None, config.ui.log_height)]);
    if let Some([x, y]) = config.ui.position {
        vp = vp.with_position([x, y]);
    }
    // Previews must not take the keyboard from whatever the user is doing.
    #[cfg(feature = "shot")]
    if std::env::var_os("PIPCLAW_SHOT").is_some() {
        vp = vp.with_active(false).with_position([20.0, 20.0]);
    }
    let options = eframe::NativeOptions { viewport: vp, ..Default::default() };
    eframe::run_native(
        "pipclaw",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, config, waker, gui_rx, notes)))),
    )
    .map_err(|e| anyhow::anyhow!("could not start the window: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heights() {
        let bar = BAR + 2.0 * PAD;
        let log = 270.0;
        assert_eq!(target_height(false, false, None, log), bar);
        assert_eq!(target_height(true, false, None, log), bar + STATUS + log);
        assert_eq!(target_height(true, true, None, log), bar + STATUS + log + APPROVAL);
        assert_eq!(target_height(false, false, Some(300.0), log), bar + 300.0, "as tall as the settings panel");
        assert_eq!(target_height(true, false, Some(300.0), log), bar + 300.0, "settings replace the log");
        assert_eq!(target_height(false, false, Some(9000.0), log), bar + SETTINGS, "a long panel scrolls");
        assert_eq!(target_height(true, false, None, 5000.0), bar + STATUS + MAX_LOG_H, "kept within limits");
        assert_eq!(target_height(true, false, None, 1.0), bar + STATUS + MIN_LOG);
    }

    #[test]
    fn pos_tracker_saves_only_after_settling() {
        let t0 = Instant::now();
        let mut t = PosTracker::new(Some([0.0, 0.0]));
        assert_eq!(t.update([0.0, 0.0], t0), None); // unchanged
        assert_eq!(t.update([50.0, 50.0], t0), None); // drag begins
        assert_eq!(t.update([80.0, 60.0], t0 + Duration::from_millis(300)), None); // still moving
        assert_eq!(t.update([80.0, 60.0], t0 + Duration::from_millis(600)), None); // not settled yet
        assert_eq!(t.update([80.0, 60.0], t0 + Duration::from_millis(900)), Some([80.0, 60.0]));
        assert_eq!(t.update([80.0, 60.0], t0 + Duration::from_millis(2000)), None); // already saved
        assert_eq!(t.update([-32000.0, -32000.0], t0 + Duration::from_secs(5)), None); // hidden
    }

    #[test]
    fn answers_are_read_without_markdown() {
        let md = "## Result
Moved **4 PDFs** into `Sorted`.

| File | Size |
|---|---|
| a.pdf | 1KB |

- See [the docs](https://x.y/z)
```
code
```";
        assert_eq!(speakable(md), "Result
Moved 4 PDFs into Sorted.

 File  Size 
 a.pdf  1KB 

See the docs
code");
        assert_eq!(speakable("한국어 **답변**"), "한국어 답변");
    }

    #[test]
    fn taken_hotkey_says_so_plainly() {
        let hk: HotKey = "Ctrl+Alt+Space".parse().unwrap();
        let msg = hotkey_error("Ctrl+Alt+Space", &global_hotkey::Error::AlreadyRegistered(hk)).to_string();
        assert_eq!(msg, "Ctrl+Alt+Space is already used by another program; choose a different key in Settings");
    }

    #[test]
    fn panel_fill_applies_opacity() {
        let base = Color32::from_rgb(30, 30, 30);
        assert_eq!(panel_fill(base, 1.0).a(), 255);
        let a = panel_fill(base, 0.5).a();
        assert!((120..=135).contains(&a), "alpha {a}");
    }

    #[test]
    fn hotkey_parses() {
        assert!("Alt+Space".parse::<global_hotkey::hotkey::HotKey>().is_ok());
    }
}

#[cfg(feature = "shot")]
impl App {
    pub(crate) fn ctx_for_preview(&self) -> egui::Context {
        self.ctx.clone()
    }
    pub(crate) fn set_run_started(&mut self, t: Instant) {
        self.run_started = Some(t);
    }
    pub(crate) fn set_run_took(&mut self, d: Duration) {
        self.run_took = Some(d);
    }
}
