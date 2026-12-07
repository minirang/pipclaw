use std::ffi::OsStr;
use std::path::{Path, PathBuf};

#[cfg(unix)]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use linux::*;
#[cfg(windows)]
pub use windows::*;
#[cfg(all(test, windows))]
pub(crate) use windows::{group_pids, open_for_wait, process_image, wait_exited};

/// A display in virtual-screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Monitor {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub primary: bool,
}

/// A control in an app window (button, field, link, …), in virtual-screen pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct UiElement {
    /// Lower-case kind: button, edit, hyperlink, listitem, …
    pub role: String,
    pub name: String,
    /// Current text of fields that have one.
    pub value: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub enabled: bool,
}

impl UiElement {
    pub fn center(&self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
}

/// Role to show for a UI Automation control type name (`Button`, `Edit`, …);
/// `None` for layout containers and decorations, which only add noise.
#[allow(dead_code)] // used by the Windows reader only
pub(crate) fn ui_role(kind: &str) -> Option<String> {
    const SKIP: &[&str] = &["Pane", "Group", "Custom", "Window", "Separator", "ScrollBar", "Thumb", "TitleBar", "ToolTip", "Image", "StatusBar", "Header", "Table", "Tree", "List", "DataGrid", "ToolBar", "Tab", "Menu", "MenuBar", "Calendar", "SemanticZone", "AppBar"];
    (!SKIP.contains(&kind)).then(|| kind.to_lowercase())
}

/// Primary display first, then left to right, top to bottom.
pub(crate) fn sort_monitors(list: &mut [Monitor]) {
    list.sort_by_key(|m| (!m.primary, m.x, m.y));
}

/// Parse `xrandr --listmonitors` lines like ` 0: +*DP-1 1920/527x1080/296+0+0  DP-1`.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn parse_xrandr_monitors(text: &str) -> Vec<Monitor> {
    text.lines()
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            parts.next()?.strip_suffix(':')?;
            let name = parts.next()?;
            let geo = parts.next()?; // 1920/527x1080/296+0+0
            let (size, pos) = geo.split_once('+')?;
            let (w, h) = size.split_once('x')?;
            let w: u32 = w.split('/').next()?.parse().ok()?;
            let h: u32 = h.split('/').next()?.parse().ok()?;
            let (x, y) = pos.split_once('+')?;
            Some(Monitor { x: x.parse().ok()?, y: y.parse().ok()?, w, h, primary: name.contains('*') })
        })
        .collect()
}

/// Cut a `w`×`h` region at (`x`,`y`) out of a `fw`×`fh` RGBA image; parts
/// outside the image are black.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn crop_rgba(full: &[u8], fw: u32, fh: u32, x: i32, y: i32, w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 4) as usize];
    for row in 0..h as i32 {
        let sy = y + row;
        if sy < 0 || sy >= fh as i32 {
            continue;
        }
        for col in 0..w as i32 {
            let sx = x + col;
            if sx < 0 || sx >= fw as i32 {
                continue;
            }
            let si = ((sy as u32 * fw + sx as u32) * 4) as usize;
            let di = ((row as u32 * w + col as u32) * 4) as usize;
            out[di..di + 4].copy_from_slice(&full[si..si + 4]);
        }
    }
    out
}

/// Locate a program like a shell would. A name containing a path separator is
/// used as-is (on Windows, a missing extension-less path also tries PATHEXT);
/// a bare name is searched in PATH, trying each PATHEXT extension in order
/// (Windows) when the name has no extension of its own.
pub fn resolve_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    resolve_program_in(name, &path, &path_exts())
}

/// `resolve_program` with an explicit PATH value and extension list.
pub(crate) fn resolve_program_in(name: &str, path_var: &OsStr, exts: &[String]) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let has_ext = Path::new(name).extension().is_some();
    let candidates = |base: &Path| -> Vec<PathBuf> {
        if has_ext || exts.is_empty() {
            vec![base.to_path_buf()]
        } else {
            exts.iter().map(|e| PathBuf::from(format!("{}{e}", base.display()))).collect()
        }
    };
    let is_path = name.contains('/') || (cfg!(windows) && (name.contains('\\') || name.contains(':')));
    if is_path {
        let p = PathBuf::from(name);
        if has_ext || p.is_file() {
            return Some(p);
        }
        return candidates(&p).into_iter().find(|c| is_executable(c)).or(Some(p));
    }
    std::env::split_paths(path_var)
        .filter(|d| !d.as_os_str().is_empty())
        .flat_map(|d| candidates(&d.join(name)))
        .find(|c| is_executable(c))
}

/// Kind of a low-level input event, as far as the input guard cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum InputEdge {
    /// Mouse button or key down.
    Press,
    /// Mouse button or key up.
    Release,
    /// Moves, wheel, anything else.
    Other,
}

/// "Last input was synthetic" after one more input event. A press sets it from
/// its own injected flag; an injected release also sets it, so a click with
/// either half injected counts as synthetic. Other events leave it unchanged.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn next_synthetic(prev: bool, edge: InputEdge, injected: bool) -> bool {
    match edge {
        InputEdge::Press => injected,
        InputEdge::Release => prev || injected,
        InputEdge::Other => prev,
    }
}

/// Where the app kept its settings under its old name (my-claw-agent), for a
/// one-time copy into the new folder. `None` with an override or portable mode.
pub fn legacy_config_dir() -> Option<PathBuf> {
    if std::env::var_os("PIPCLAW_CONFIG_DIR").is_some() || portable_dir().is_some() {
        return None;
    }
    directories::BaseDirs::new().map(|d| d.config_dir().join("my-claw-agent"))
}

/// Config directory: `PIPCLAW_CONFIG_DIR` override, else `<config_dir>/pipclaw`.
/// Folder of the running executable if a `config.toml` sits next to it
/// (portable mode: settings travel with the program).
fn portable_dir() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    dir.join("config.toml").is_file().then_some(dir)
}

/// Whether settings are read from next to the executable.
pub fn is_portable() -> bool {
    std::env::var_os("PIPCLAW_CONFIG_DIR").is_none() && portable_dir().is_some()
}

/// Where config.toml and state.toml live: `PIPCLAW_CONFIG_DIR`, else
/// next to the executable when a config.toml is there, else the user's
/// config folder (%APPDATA%\pipclaw on Windows).
pub fn config_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("PIPCLAW_CONFIG_DIR") {
        return PathBuf::from(v);
    }
    if let Some(d) = portable_dir() {
        return d;
    }
    directories::BaseDirs::new()
        .map(|d| d.config_dir().join("pipclaw"))
        .unwrap_or_else(|| PathBuf::from(".pipclaw"))
}

/// IPC socket name: `PIPCLAW_SOCKET` override, else per-user name.
pub fn socket_name() -> String {
    if let Ok(v) = std::env::var("PIPCLAW_SOCKET") {
        return v;
    }
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".to_string());
    format!("pipclaw-{user}.sock")
}

/// A system font file with Hangul glyphs, if one is known to exist.
/// Where a claude CLI may be installed besides PATH, best first: the native
/// installer's location, then copies bundled with Claude Desktop (newest
/// version of each). Entries may not exist; callers check.
pub fn claude_install_candidates() -> Vec<PathBuf> {
    let Some(dirs) = directories::BaseDirs::new() else { return Vec::new() };
    let exe = if cfg!(windows) { "claude.exe" } else { "claude" };
    let mut out = vec![dirs.home_dir().join(".local").join("bin").join(exe)];
    if cfg!(windows) {
        // Store (MSIX) build: %LOCALAPPDATA%\Claude-Data\<id>\claude-code\<ver>\[<hash>\]claude.exe
        if let Ok(ids) = std::fs::read_dir(dirs.data_local_dir().join("Claude-Data")) {
            for id in ids.flatten() {
                out.extend(newest_bundled(&id.path().join("claude-code"), exe));
            }
        }
        // Classic installer: %APPDATA%\Claude\claude-code\<ver>\claude.exe
        out.extend(newest_bundled(&dirs.config_dir().join("Claude").join("claude-code"), exe));
    } else {
        out.push(dirs.home_dir().join(".claude").join("local").join(exe));
    }
    out
}

/// In `base/<version>/`, the newest version's `exe`, directly inside or one
/// folder deeper.
fn newest_bundled(base: &Path, exe: &str) -> Option<PathBuf> {
    let versions = std::fs::read_dir(base).ok()?.flatten().filter(|e| e.path().is_dir());
    let dir = crate::claude::newest_version(versions.map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())))?;
    let direct = dir.join(exe);
    if direct.is_file() {
        return Some(direct);
    }
    std::fs::read_dir(&dir).ok()?.flatten().map(|e| e.path().join(exe)).find(|p| p.is_file())
}

/// System fonts for the UI, each `None` when not installed: a Hangul-capable
/// regular and bold face, and a monospace face.
pub struct UiFonts {
    pub regular: Option<PathBuf>,
    pub bold: Option<PathBuf>,
    pub mono: Option<PathBuf>,
}

pub fn ui_fonts() -> UiFonts {
    let find = |c: &[&str]| c.iter().map(PathBuf::from).find(|p| p.exists());
    if cfg!(windows) {
        UiFonts {
            regular: find(&[r"C:\Windows\Fonts\malgun.ttf"]),
            bold: find(&[r"C:\Windows\Fonts\malgunbd.ttf"]),
            mono: find(&[r"C:\Windows\Fonts\CascadiaMono.ttf", r"C:\Windows\Fonts\consola.ttf"]),
        }
    } else {
        UiFonts {
            regular: korean_font_path(),
            bold: find(&[
                "/usr/share/fonts/truetype/nanum/NanumGothicBold.ttf",
                "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
            ]),
            mono: find(&["/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"]),
        }
    }
}

pub fn korean_font_path() -> Option<PathBuf> {
    let candidates: &[&str] = if cfg!(windows) {
        &["C:\\Windows\\Fonts\\malgun.ttf"]
    } else {
        &[
            "/usr/share/fonts/truetype/nanum/NanumGothic.ttf",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/System/Library/Fonts/AppleSDGothicNeo.ttc",
        ]
    };
    candidates.iter().map(PathBuf::from).find(|p| p.exists())
}

#[cfg(test)]
mod tests {
    #[test]
    fn ui_roles_skip_containers() {
        assert_eq!(super::ui_role("Button").as_deref(), Some("button"));
        assert_eq!(super::ui_role("ListItem").as_deref(), Some("listitem"));
        assert_eq!(super::ui_role("Pane"), None);
        assert_eq!(super::ui_role("Group"), None);
    }

    use super::*;
    use InputEdge::*;

    #[test]
    fn synthetic_state_follows_clicks_and_keys() {
        // A press takes its own injected flag.
        assert!(next_synthetic(false, Press, true));
        assert!(!next_synthetic(true, Press, false));
        // A release can only taint: either half of a click being injected counts.
        assert!(next_synthetic(true, Release, false));
        assert!(next_synthetic(false, Release, true));
        assert!(!next_synthetic(false, Release, false));
        // Moves, wheel and anything else leave it alone.
        assert!(next_synthetic(true, Other, false));
        assert!(!next_synthetic(false, Other, true));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_program_searches_path_with_pathext_order() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::write(a.path().join("tool.cmd"), "").unwrap();
        std::fs::write(b.path().join("tool.exe"), "").unwrap();
        std::fs::write(b.path().join("other.exe"), "").unwrap();
        let path = std::env::join_paths([a.path(), b.path()]).unwrap();
        let exts: Vec<String> = [".COM", ".EXE", ".BAT", ".CMD"].iter().map(|s| s.to_string()).collect();
        // First PATH directory wins; within it, PATHEXT order.
        assert_eq!(resolve_program_in("tool", &path, &exts), Some(a.path().join("tool.CMD")));
        assert_eq!(resolve_program_in("other", &path, &exts), Some(b.path().join("other.EXE")));
        // An explicit extension is not expanded.
        assert_eq!(resolve_program_in("tool.exe", &path, &exts), Some(b.path().join("tool.exe")));
        assert_eq!(resolve_program_in("missing", &path, &exts), None);
        // Paths are used as-is.
        let p = b.path().join("tool.exe").display().to_string();
        assert_eq!(resolve_program_in(&p, &path, &exts), Some(PathBuf::from(&p)));
        let stem = b.path().join("other").display().to_string();
        assert_eq!(resolve_program_in(&stem, OsStr::new(""), &exts), Some(b.path().join("other.EXE")));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_program_finds_system_cmd() {
        let p = resolve_program("cmd").expect("cmd on PATH");
        assert!(p.to_string_lossy().to_lowercase().ends_with("cmd.exe"), "{}", p.display());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_program_searches_path() {
        use std::os::unix::fs::PermissionsExt;
        let a = tempfile::tempdir().unwrap();
        let exe = a.path().join("tool");
        std::fs::write(&exe, "").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(a.path().join("plain"), "").unwrap();
        let path = std::env::join_paths([a.path()]).unwrap();
        assert_eq!(resolve_program_in("tool", &path, &[]), Some(exe));
        assert_eq!(resolve_program_in("plain", &path, &[]), None);
        assert_eq!(resolve_program_in("/x/y", &path, &[]), Some(PathBuf::from("/x/y")));
    }

    #[test]
    fn no_synthetic_input_seen_without_hooks() {
        // Tests never install the guard (a global LL hook on a thread without a
        // message pump would stall all desktop input), so nothing is recorded.
        assert!(!last_input_was_synthetic());
    }

    #[test]
    fn xrandr_monitors_parse() {
        let t = "Monitors: 2\n 0: +*DP-1 1920/527x1080/296+0+0  DP-1\n 1: +HDMI-1 2560/597x1440/336+1920+-200  HDMI-1\n";
        let m = parse_xrandr_monitors(t);
        assert_eq!(m, vec![
            Monitor { x: 0, y: 0, w: 1920, h: 1080, primary: true },
            Monitor { x: 1920, y: -200, w: 2560, h: 1440, primary: false },
        ]);
    }

    #[test]
    fn monitors_sort_primary_first() {
        let mut m = vec![
            Monitor { x: -1920, y: 0, w: 1920, h: 1080, primary: false },
            Monitor { x: 1920, y: 0, w: 1920, h: 1080, primary: false },
            Monitor { x: 0, y: 0, w: 1920, h: 1080, primary: true },
        ];
        sort_monitors(&mut m);
        assert_eq!(m.iter().map(|m| m.x).collect::<Vec<_>>(), [0, -1920, 1920]);
    }

    #[test]
    fn crop_takes_region_and_pads_outside() {
        // 2x2 image: pixel value = index
        let full: Vec<u8> = (0..4u8).flat_map(|i| [i, i, i, 255]).collect();
        assert_eq!(crop_rgba(&full, 2, 2, 1, 1, 1, 1), vec![3, 3, 3, 255]);
        assert_eq!(crop_rgba(&full, 2, 2, 1, 0, 2, 1), vec![1, 1, 1, 255, 0, 0, 0, 0]);
    }
}
