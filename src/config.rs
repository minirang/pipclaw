use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::platform;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub claude_path: String,
    /// Claude model alias or id (`opus`, `sonnet`, `haiku`, …); empty = claude's default.
    pub model: String,
    /// Extra flags for every claude run (e.g. `["--effort", "high"]`).
    pub extra_args: Vec<String>,
    /// Extra MCP server configs (file paths or JSON strings) for every run,
    /// next to pipclaw's own screen-control server.
    pub mcp_configs: Vec<String>,
    pub workdir: String,
    pub ui: UiConfig,
    pub security: SecurityConfig,
    pub stt: SttConfig,
    /// Set by `load_from` when an older file was upgraded in memory; the GUI
    /// writes such a config back. Never serialized.
    #[serde(skip)]
    pub migrated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UiConfig {
    pub hotkey: String,
    /// Stops the running task from anywhere; empty disables it.
    pub stop_hotkey: String,
    pub width: f32,
    /// Height of the conversation area below the bar (drag the corner grip).
    pub log_height: f32,
    pub opacity: f32,
    /// Read Claude's final answer aloud.
    pub speak_results: bool,
    /// "dark" or "light".
    pub theme: String,
    pub position: Option<[f32; 2]>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SecurityConfig {
    /// Version of the built-in rule set this file was written with. Files
    /// from before versioning (missing key → 0) get the defaults filled in.
    #[serde(default)]
    pub rules_version: u32,
    pub deny_message: String,
    pub approval_timeout_secs: u64,
    pub block: Vec<String>,
    pub ask: Vec<String>,
    pub allow: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SttConfig {
    pub whisper_cmd: String,
    pub model: String,
    pub record_seconds: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            claude_path: "claude".into(),
            model: String::new(),
            extra_args: Vec::new(),
            mcp_configs: Vec::new(),
            workdir: String::new(),
            ui: UiConfig::default(),
            security: SecurityConfig::default(),
            stt: SttConfig::default(),
            migrated: false,
        }
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self { hotkey: "Alt+Space".into(), stop_hotkey: "Ctrl+Alt+Q".into(), width: DEFAULT_WIDTH, log_height: DEFAULT_LOG_HEIGHT, opacity: 0.95, speak_results: false, theme: "dark".into(), position: None }
    }
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            rules_version: RULES_VERSION,
            deny_message: "The user blocked this action for security reasons. Do not try the same action again; find a safer way to reach the goal and continue. If there is none, explain why.".into(),
            approval_timeout_secs: 280,
            block: DEFAULT_BLOCK.iter().map(|s| s.to_string()).collect(),
            ask: DEFAULT_ASK.iter().map(|s| s.to_string()).collect(),
            allow: Vec::new(),
        }
    }
}

/// Write `text` to a sibling temp file, then rename it over `path` (creating
/// the folder if needed), so a reader never sees half a file.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("failed to create the folder {}", dir.display()))?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let res = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.with_context(|| format!("failed to write {}", path.display()))
}

/// Current version of the built-in rule set (see `SecurityConfig::rules_version`).
pub const RULES_VERSION: u32 = 2;
/// Default window width; version-0 files carry the old default of 380.
pub const DEFAULT_WIDTH: f32 = 440.0;
const OLD_DEFAULT_WIDTH: f32 = 380.0;
/// Default height of the conversation area.
pub const DEFAULT_LOG_HEIGHT: f32 = 270.0;

// Patterns are matched case-insensitively against "<ToolName> <command/path/...>".
// Guards against Claude's own mistakes, not deliberate obfuscation.
const DEFAULT_BLOCK: &[&str] = &[
    // rm -rf / or ~ (but not rm -rf /tmp/x)
    r"\brm\s+(-[a-z]+\s+)*-[a-z]*r[a-z]*\s+(-[a-z]+\s+)*(/|~|\$HOME)(\s|/?\*|$)",
    r"\bformat(\.com)?\s+[a-z]:",
    r"\b(diskpart|bcdedit)\b",
    r"\b(format-volume|clear-disk|initialize-disk|remove-partition)\b",
    r"\bvssadmin\s+delete\b",
    r#"\breg(\.exe)?\s+delete\s+["']?hk"#,
    // download piped straight into a shell
    r"\b(iwr|irm|curl|wget|invoke-webrequest|invoke-restmethod)\b[^|]*\|\s*(iex|invoke-expression|sh|bash|pwsh|powershell)\b",
    // recursive delete inside system directories
    r"\bremove-item\b.*[a-z]:\\(windows|program files|programdata)\b",
];

const DEFAULT_ASK: &[&str] = &[
    // deleting
    r"\b(rm|rmdir|rd|ri|del|erase)\s",
    r"\bremove-item\b",
    // risky git
    r"\bgit\s+push\b.*\s(--force\S*|-f)(\s|$)",
    r"\bgit\s+reset\s+--hard\b",
    r"\bgit\s+clean\s+-[a-z]*f",
    // installing / uninstalling packages
    r"\b(npm|pnpm|yarn)\s+(install|i|add|uninstall|remove)\b",
    r"\bpip3?\s+(install|uninstall)\b",
    r"\bcargo\s+install\b",
    r"\b(winget|choco|scoop)\s+(install|uninstall)\b",
    // processes, services, scheduled tasks, power, registry
    r"\b(taskkill|shutdown)\b",
    r"\b(stop-process|stop-service|restart-computer|set-executionpolicy)\b",
    r"\bsc(\.exe)?\s+(stop|delete|config|create)\b",
    r"\bschtasks\b.*/(create|delete|change)\b",
    r"\breg(\.exe)?\s+add\b",
    // sensitive files
    r"[\\/]\.ssh[\\/]",
    r"\bid_(rsa|ed25519|ecdsa)\b",
    r"(^|[\s\\/])\.env(\.\w+)?(\s|$)",
    r"[\\/]\.aws[\\/]credentials",
    // writing into system directories
    r"^(write|edit|notebookedit) [a-z]:\\(windows|program files|programdata)",
    // screen control (v2): the Run dialog / power-user menu, launching programs or scripts by path
    r"^mcp__pc__key\s+(win|meta|super|cmd)\+(r|x)$",
    r"^mcp__pc__open\s+\S*\.(exe|bat|cmd|ps1|msi|vbs|reg|lnk)\b",
];

/// Ask rules added in rules version 2; appended to older files' lists.
const ASK_ADDED_V2: &[&str] = &[
    r"^mcp__pc__key\s+(win|meta|super|cmd)\+(r|x)$",
    r"^mcp__pc__open\s+\S*\.(exe|bat|cmd|ps1|msi|vbs|reg|lnk)\b",
];

impl Default for SttConfig {
    fn default() -> Self {
        Self { whisper_cmd: String::new(), model: String::new(), record_seconds: 8 }
    }
}

/// What a first run writes: the example file, every option explained.
const TEMPLATE: &str = include_str!("../config.example.toml");

/// The example file as a real settings file: its "copy this" header
/// replaced by one saying what the file is.
fn first_run_text() -> String {
    let template = TEMPLATE.replace("\r\n", "\n");
    let body = template.split_once("\n\n").map_or(template.as_str(), |(_, rest)| rest).to_string();
    format!("# pipclaw settings. Most of these can also be changed in the app (gear icon).\n# Anything you delete goes back to its default.\n\n{body}")
}

/// Settings for the window, and what the user should hear about them.
pub struct Startup {
    pub config: Config,
    /// No settings existed: pipclaw was just set up.
    pub first_run: bool,
    /// The settings file was unreadable and was set aside.
    pub notice: Option<String>,
}

impl Config {
    /// Load for the window, never failing on a bad file: one that can't be
    /// read is kept under another name and pipclaw starts from defaults,
    /// so a typo in config.toml can't keep the program from starting.
    pub fn load_for_gui() -> Result<Startup> {
        let path = Self::path();
        let first_run = !path.exists();
        match Self::load() {
            Ok(config) => Ok(Startup { config, first_run, notice: None }),
            Err(e) if path.is_file() => {
                let backup = path.with_file_name(format!("config.unreadable-{}.toml", now_secs()));
                std::fs::rename(&path, &backup).with_context(|| format!("failed to set aside {}", path.display()))?;
                let config = Self::load()?;
                let notice = format!(
                    "Your settings file could not be read ({e:#}), so pipclaw started with the default settings. The old file was kept as {}.",
                    backup.display()
                );
                Ok(Startup { config, first_run: false, notice: Some(notice) })
            }
            Err(e) => Err(e),
        }
    }

    pub fn path() -> PathBuf {
        platform::config_dir().join("config.toml")
    }

    /// Load the config, creating a default file if none exists.
    pub fn load() -> Result<Config> {
        let path = Self::path();
        if !path.exists() {
            // Settings from before the rename (my-claw-agent) carry over once.
            if let Some(old) = platform::legacy_config_dir().filter(|d| d.join("config.toml").is_file()) {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::copy(old.join("config.toml"), &path)?;
                let _ = std::fs::copy(old.join("state.toml"), platform::config_dir().join("state.toml"));
                return Self::load_from(&path);
            }
            // First run: create the folder and a commented settings file.
            write_atomic(&path, &first_run_text())?;
            return Self::load_from(&path);
        }
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))?;
        cfg.migrated = cfg.migrate();
        Ok(cfg)
    }

    /// Upgrade a config written before `rules_version` existed: such files were
    /// created with empty rule lists, which would leave the hook guarding nothing,
    /// and with the old default width. Values the user changed are kept.
    /// Returns whether anything changed.
    pub fn migrate(&mut self) -> bool {
        if self.security.rules_version >= RULES_VERSION {
            return false;
        }
        let d = SecurityConfig::default();
        if self.security.rules_version < 1 {
            if self.security.block.is_empty() && self.security.ask.is_empty() {
                self.security.block = d.block;
                self.security.ask = d.ask;
            }
            if self.ui.width == OLD_DEFAULT_WIDTH {
                self.ui.width = DEFAULT_WIDTH;
            }
        }
        // v2: rules for the screen-control tools.
        for r in ASK_ADDED_V2 {
            if !self.security.ask.iter().any(|a| a == r) {
                self.security.ask.push(r.to_string());
            }
        }
        self.security.rules_version = RULES_VERSION;
        true
    }

    /// Atomic: write a sibling temp file, then rename over the target, so a
    /// concurrent reader (the hook) never sees a partial file.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        write_atomic(path, &toml::to_string_pretty(self)?)
    }

    /// Policy compiles, hotkey parses, opacity 0.2..=1.0, width 200..=1200.
    pub fn validate(&self) -> Result<()> {
        crate::policy::Policy::new(&self.security)?;
        crate::claude::check_extra_args(&self.extra_args)?;
        self.ui
            .hotkey
            .parse::<global_hotkey::hotkey::HotKey>()
            .map_err(|e| anyhow::anyhow!("invalid hotkey {:?}: {e}", self.ui.hotkey))?;
        if !self.ui.stop_hotkey.trim().is_empty() {
            let stop: global_hotkey::hotkey::HotKey = self
                .ui
                .stop_hotkey
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid stop_hotkey {:?}: {e}", self.ui.stop_hotkey))?;
            let toggle: global_hotkey::hotkey::HotKey = self.ui.hotkey.parse()?;
            anyhow::ensure!(stop.id() != toggle.id(), "stop_hotkey must differ from hotkey");
        }
        anyhow::ensure!((0.2..=1.0).contains(&self.ui.opacity), "ui.opacity must be between 0.2 and 1.0");
        anyhow::ensure!((200.0..=1200.0).contains(&self.ui.width), "ui.width must be between 200 and 1200");
        anyhow::ensure!((100.0..=1400.0).contains(&self.ui.log_height), "ui.log_height must be between 100 and 1400");
        Ok(())
    }

    pub fn import(path: &Path) -> Result<Config> {
        let cfg = Self::load_from(path)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Persist only `ui.position` into the current config file.
    pub fn save_position(pos: [f32; 2]) -> Result<()> {
        let path = Self::path();
        let mut cfg = Self::load_from(&path)?;
        if cfg.ui.position == Some(pos) {
            return Ok(());
        }
        cfg.ui.position = Some(pos);
        cfg.save_to(&path)
    }

    /// Write only the window size (after the user resized it).
    pub fn save_size(width: f32, log_height: f32) -> Result<()> {
        let path = Self::path();
        let mut cfg = Self::load_from(&path)?;
        if cfg.ui.width == width && cfg.ui.log_height == log_height {
            return Ok(());
        }
        cfg.ui.width = width;
        cfg.ui.log_height = log_height;
        cfg.save_to(&path)
    }

    /// Working directory; the home directory when `workdir` is empty.
    pub fn workdir_path(&self) -> PathBuf {
        if self.workdir.is_empty() {
            directories::BaseDirs::new()
                .map(|d| d.home_dir().to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."))
        } else {
            PathBuf::from(&self.workdir)
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct State {
    /// The session the next message continues; `None` starts a new one.
    pub session_id: Option<String>,
    /// Recent sessions, newest first.
    pub sessions: Vec<SessionInfo>,
    /// A message typed but not sent when pipclaw was closed.
    pub draft: Option<Draft>,
    /// Plan usage limits as last reported.
    pub limits: Option<crate::limits::Limits>,
}

/// Unsent text and the conversation it was typed in (`None`: a new one).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Draft {
    pub session: Option<String>,
    pub text: String,
}

/// A past conversation the user can switch back to.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SessionInfo {
    pub id: String,
    /// The first prompt of the conversation.
    pub title: String,
    /// Folder claude ran in; a session can only be resumed from there.
    pub cwd: String,
    /// Unix seconds of the last message.
    pub updated: u64,
}

/// How many sessions the list keeps.
const MAX_SESSIONS: usize = 30;

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl State {
    /// Record activity in session `id`: new sessions get `title` and `cwd`,
    /// known ones keep theirs. Moves it to the top and makes it current.
    pub fn remember(&mut self, id: &str, title: &str, cwd: &str, now: u64) {
        let mut info = match self.sessions.iter().position(|s| s.id == id) {
            Some(i) => self.sessions.remove(i),
            None => SessionInfo { id: id.into(), title: title.trim().into(), cwd: cwd.into(), updated: now },
        };
        info.updated = now;
        self.sessions.insert(0, info);
        self.sessions.truncate(MAX_SESSIONS);
        self.session_id = Some(id.into());
    }

    /// Drop session `id` from the list (and stop continuing it).
    pub fn forget(&mut self, id: &str) {
        self.sessions.retain(|s| s.id != id);
        if self.session_id.as_deref() == Some(id) {
            self.session_id = None;
        }
    }

    /// Keep `text` as the unsent message of the current conversation
    /// (nothing is kept for an empty box).
    pub fn keep_draft(&mut self, text: &str) {
        self.draft = (!text.trim().is_empty()).then(|| Draft { session: self.session_id.clone(), text: text.to_string() });
    }

    /// The unsent message kept for the current conversation, if any; it is
    /// handed over once, so a later save doesn't bring it back again.
    pub fn take_draft(&mut self) -> String {
        match self.draft.take() {
            Some(d) if d.session == self.session_id => d.text,
            _ => String::new(),
        }
    }

    pub fn current(&self) -> Option<&SessionInfo> {
        let id = self.session_id.as_deref()?;
        self.sessions.iter().find(|s| s.id == id)
    }

    fn path() -> PathBuf {
        platform::config_dir().join("state.toml")
    }

    /// The saved state; a file that can't be read is set aside (not
    /// overwritten by the next save), so its conversation list isn't lost.
    pub fn load() -> State {
        let path = Self::path();
        let Ok(text) = std::fs::read_to_string(&path) else { return State::default() };
        toml::from_str(&text).unwrap_or_else(|_| {
            let _ = std::fs::rename(&path, path.with_file_name(format!("state.unreadable-{}.toml", now_secs())));
            State::default()
        })
    }

    pub fn save(&self) -> Result<()> {
        write_atomic(&Self::path(), &toml::to_string_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn defaults_match_spec() {
        let c = Config::default();
        assert_eq!(c.claude_path, "claude");
        assert_eq!(c.ui.hotkey, "Alt+Space");
        assert_eq!(c.ui.width, 440.0);
        assert_eq!(c.security.rules_version, RULES_VERSION);
        assert_eq!(c.security.approval_timeout_secs, 280);
        assert!(c.security.deny_message.starts_with("The user blocked this action"));
        assert_eq!(c.stt.record_seconds, 8);
    }

    #[test]
    fn roundtrip_save_load() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub").join("config.toml");
        let mut c = Config::default();
        c.workdir = "C:/x".into();
        c.ui.position = Some([10.0, 20.5]);
        c.security.block.push("rm -rf".into());
        c.save_to(&p).unwrap();
        assert_eq!(Config::load_from(&p).unwrap(), c);
    }

    #[test]
    fn partial_file_fills_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "claude_path = \"x\"").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.claude_path, "x");
        assert_eq!(c.ui.hotkey, "Alt+Space");
        assert_eq!(c.stt.record_seconds, 8);
    }

    #[test]
    fn load_creates_default_file_and_state_roundtrip() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: env mutation is serialized by ENV_LOCK within this test module.
        unsafe { std::env::set_var("PIPCLAW_CONFIG_DIR", dir.path()) };
        let c = Config::load().unwrap();
        assert!(Config::path().exists());
        assert_eq!(c, Config::default());
        assert_eq!(State::load(), State::default());
        let s = State { session_id: Some("abc".into()), ..Default::default() };
        s.save().unwrap();
        assert!(dir.path().join("state.toml").exists());
        assert_eq!(State::load().session_id.as_deref(), Some("abc"));
        unsafe { std::env::remove_var("PIPCLAW_CONFIG_DIR") };
    }

    fn write_cfg(dir: &Path, body: &str) -> PathBuf {
        let p = dir.join("in.toml");
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn import_rejects_bad_files() {
        let dir = tempfile::tempdir().unwrap();
        for body in [
            "[security]
ask = [\"(\"]
",
            "[ui]
hotkey = \"Ctrl+Nope\"
",
            "this is = = not toml [",
            "[ui]
opacity = 0.0
",
            "[ui]
opacity = 1.5
",
            "[ui]
width = 100.0
",
            "[ui]
width = 5000.0
",
        ] {
            let p = write_cfg(dir.path(), body);
            assert!(Config::import(&p).is_err(), "should reject: {body}");
        }
    }

    #[test]
    fn import_accepts_good_and_export_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_cfg(dir.path(), "[ui]
hotkey = \"Ctrl+Alt+Space\"
opacity = 0.5
");
        let c = Config::import(&p).unwrap();
        assert_eq!(c.ui.hotkey, "Ctrl+Alt+Space");
        let mut orig = Config::default();
        orig.ui.position = Some([1.0, 2.0]);
        let out = dir.path().join("export.toml");
        orig.save_to(&out).unwrap();
        assert_eq!(Config::import(&out).unwrap(), orig);
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn save_to_is_atomic_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        Config::default().save_to(&p).unwrap();
        let mut c = Config::default();
        c.workdir = "x".into();
        c.save_to(&p).unwrap();
        assert_eq!(Config::load_from(&p).unwrap(), c);
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("config.toml")]);
    }

    #[test]
    fn first_run_creates_folder_and_explained_settings() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let cfg_dir = dir.path().join("새 폴더").join("pipclaw");
        unsafe { std::env::set_var("PIPCLAW_CONFIG_DIR", &cfg_dir) };
        let s = Config::load_for_gui().unwrap();
        assert!(s.first_run && s.notice.is_none());
        let text = std::fs::read_to_string(cfg_dir.join("config.toml")).unwrap();
        assert!(text.starts_with("# pipclaw settings."), "own header, not the example's");
        assert!(text.contains("# Global hotkey"), "explanations kept");
        assert_eq!(s.config.ui.hotkey, Config::default().ui.hotkey);
        assert_eq!(s.config.security.block, SecurityConfig::default().block);
        // Second start: not a first run any more.
        assert!(!Config::load_for_gui().unwrap().first_run);
        unsafe { std::env::remove_var("PIPCLAW_CONFIG_DIR") };
    }

    #[test]
    fn unreadable_settings_are_set_aside_not_fatal() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("PIPCLAW_CONFIG_DIR", dir.path()) };
        std::fs::write(dir.path().join("config.toml"), "[ui
hotkey = ").unwrap();
        let s = Config::load_for_gui().unwrap();
        let notice = s.notice.expect("the user is told");
        assert!(notice.contains("default settings") && notice.contains("config.unreadable-"), "{notice}");
        assert_eq!(s.config.ui.hotkey, Config::default().ui.hotkey);
        let kept: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(kept.iter().any(|n| n.starts_with("config.unreadable-")), "{kept:?}");
        assert!(Config::load_from(&dir.path().join("config.toml")).is_ok(), "a fresh, readable file");
        unsafe { std::env::remove_var("PIPCLAW_CONFIG_DIR") };
    }

    #[test]
    fn save_position_changes_only_position() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("PIPCLAW_CONFIG_DIR", dir.path()) };
        let mut c = Config::default();
        c.workdir = "w".into();
        c.save_to(&Config::path()).unwrap();
        Config::save_position([5.0, 6.0]).unwrap();
        let l = Config::load_from(&Config::path()).unwrap();
        assert_eq!(l.ui.position, Some([5.0, 6.0]));
        assert_eq!(l.workdir, "w");
        unsafe { std::env::remove_var("PIPCLAW_CONFIG_DIR") };
    }

    #[test]
    fn unversioned_file_with_empty_rules_gets_defaults() {
        let dir = tempfile::tempdir().unwrap();
        // What the first builds wrote: no rules_version, empty lists, width 380.
        let p = write_cfg(dir.path(), "[ui]
width = 380.0
[security]
block = []
ask = []
allow = []
");
        let c = Config::load_from(&p).unwrap();
        assert!(c.migrated);
        let d = SecurityConfig::default();
        assert_eq!((c.security.block.clone(), c.security.ask.clone()), (d.block, d.ask));
        assert_eq!(c.security.rules_version, RULES_VERSION);
        assert_eq!(c.ui.width, DEFAULT_WIDTH);
        // Writing it back makes the next load a no-op.
        c.save_to(&p).unwrap();
        assert!(!Config::load_from(&p).unwrap().migrated);
    }

    #[test]
    fn migration_keeps_user_rules_and_width() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_cfg(dir.path(), "[ui]
width = 500.0
[security]
block = [\"x\"]
ask = []
");
        let c = Config::load_from(&p).unwrap();
        assert!(c.migrated);
        assert_eq!(c.security.block, vec!["x".to_string()]);
        assert_eq!(c.security.ask, ASK_ADDED_V2.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "only the v2 additions");
        assert_eq!(c.ui.width, 500.0);
    }

    #[test]
    fn current_version_with_empty_rules_is_respected() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_cfg(dir.path(), &format!("[security]
rules_version = {RULES_VERSION}
block = []
ask = []
"));
        let c = Config::load_from(&p).unwrap();
        assert!(!c.migrated);
        assert!(c.security.block.is_empty() && c.security.ask.is_empty());
    }

    #[test]
    fn v1_file_gets_screen_control_rules_once() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_cfg(dir.path(), "[ui]
width = 380.0
[security]
rules_version = 1
ask = [\"mine\"]
");
        let c = Config::load_from(&p).unwrap();
        assert!(c.migrated);
        assert_eq!(c.security.ask[0], "mine");
        for r in ASK_ADDED_V2 {
            assert_eq!(c.security.ask.iter().filter(|a| a == r).count(), 1, "{r}");
        }
        assert_eq!(c.ui.width, 380.0, "v1 widths are the user's choice");
        c.save_to(&p).unwrap();
        assert!(!Config::load_from(&p).unwrap().migrated);
    }

    #[test]
    fn stop_hotkey_validated() {
        let mut c = Config::default();
        c.validate().unwrap();
        c.ui.stop_hotkey = String::new();
        c.validate().unwrap();
        c.ui.stop_hotkey = "Alt+Space".into();
        assert!(c.validate().is_err(), "same as the show/hide hotkey");
        c.ui.stop_hotkey = "Ctrl+Nope".into();
        assert!(c.validate().is_err());
    }

    #[test]
    fn sessions_are_remembered_newest_first() {
        let mut s = State::default();
        s.remember("a", "first chat", "C:/x", 10);
        s.remember("b", "second", "C:/y", 20);
        s.remember("a", "ignored", "C:/z", 30);
        assert_eq!(s.session_id.as_deref(), Some("a"));
        assert_eq!(s.sessions.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        let a = s.current().unwrap();
        assert_eq!((a.title.as_str(), a.cwd.as_str(), a.updated), ("first chat", "C:/x", 30));
        s.forget("a");
        assert_eq!(s.session_id, None);
        assert_eq!(s.sessions.len(), 1);
        for i in 0..40 {
            s.remember(&i.to_string(), "t", "", i);
        }
        assert_eq!(s.sessions.len(), MAX_SESSIONS);
        assert_eq!(s.sessions[0].id, "39");
    }

    #[test]
    fn old_state_file_still_loads() {
        let s: State = toml::from_str("session_id = \"abc\"").unwrap();
        assert_eq!(s.session_id.as_deref(), Some("abc"));
        assert!(s.sessions.is_empty());
    }

    #[test]
    fn a_broken_state_file_is_kept_aside() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: serialized by ENV_LOCK, like the other tests that set it.
        unsafe { std::env::set_var("PIPCLAW_CONFIG_DIR", dir.path()) };
        std::fs::write(dir.path().join("state.toml"), "session_id = \"abc").unwrap();
        let s = State::load();
        s.save().unwrap();
        unsafe { std::env::remove_var("PIPCLAW_CONFIG_DIR") };
        assert_eq!(s, State::default());
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(names.iter().any(|n| n.starts_with("state.unreadable-")), "{names:?}");
        assert!(!names.iter().any(|n| n.ends_with(".tmp")), "{names:?}");
    }

    #[test]
    fn an_unsent_message_comes_back_in_its_conversation() {
        let mut s = State::default();
        s.remember("a", "first", "C:/w", 1);
        s.keep_draft("반쯤 쓴 메시지 \"따옴표\"");
        let back: State = toml::from_str(&toml::to_string_pretty(&s).unwrap()).unwrap();
        let mut back2 = back.clone();
        assert_eq!(back2.take_draft(), "반쯤 쓴 메시지 \"따옴표\"");
        assert_eq!(back2.take_draft(), "", "handed over once");

        // A new conversation keeps its own draft too.
        let mut n = State::default();
        n.keep_draft("new one");
        assert_eq!(n.draft.as_ref().unwrap().session, None);
        assert_eq!(n.take_draft(), "new one");

        // Not shown in another conversation; an empty box keeps nothing.
        let mut other = back;
        other.session_id = Some("b".into());
        assert_eq!(other.take_draft(), "");
        other.keep_draft("   ");
        assert_eq!(other.draft, None);
    }
}
