pub fn no_console(_cmd: &mut std::process::Command) {}

pub fn attach_parent_console() {}

/// No input guard on Linux.
pub fn input_guard_install() -> anyhow::Result<()> {
    Ok(())
}

/// Injected input is not detected on Linux.
pub fn last_input_was_synthetic() -> bool {
    false
}

/// Open a file with the desktop's default handler; does not wait.
pub fn open_path(path: &std::path::Path) -> std::io::Result<()> {
    std::process::Command::new("xdg-open").arg(path).spawn().map(|_| ())
}

/// Show `path` in the file manager, selected (the desktop's FileManager1
/// service: Nautilus, Dolphin, Nemo, …); without one, open the folder
/// holding it. Does not wait.
pub fn show_in_folder(path: &std::path::Path) -> std::io::Result<()> {
    let path = path.to_path_buf();
    let folder = path.parent().unwrap_or(&path).to_path_buf();
    if !path.exists() {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "not found"));
    }
    std::thread::spawn(move || {
        let uri = format!("file://{}", path.display()).replace(' ', "%20");
        let selected = std::process::Command::new("gdbus")
            .args(["call", "--session", "--dest", "org.freedesktop.FileManager1", "--object-path", "/org/freedesktop/FileManager1"])
            .args(["--method", "org.freedesktop.FileManager1.ShowItems", &format!("['{uri}']"), ""])
            .stderr(std::process::Stdio::null())
            .output()
            // gdbus can exit 0 even when no file manager answered; a real
            // reply prints "()".
            .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "()");
        if !selected {
            let _ = open_path(&folder);
        }
    });
    Ok(())
}

/// No PATHEXT on Linux.
pub(super) fn path_exts() -> Vec<String> {
    Vec::new()
}

pub(super) fn is_executable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The process group of a spawned child (its pid, as it leads the group).
pub struct ProcGroup {
    pgid: libc::pid_t,
}

/// Start the child in its own process group so the whole tree can be killed,
/// and have it killed if pipclaw itself dies (no orphaned agent).
pub fn group_prepare(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    // SAFETY: prctl is async-signal-safe; nothing else runs between fork and exec here.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
}

pub fn group_attach(child: &std::process::Child) -> std::io::Result<ProcGroup> {
    Ok(ProcGroup { pgid: child.id() as libc::pid_t })
}

/// SIGKILL every process in the group.
pub fn group_kill(g: &ProcGroup) {
    // SAFETY: plain syscall; a stale group id just yields ESRCH.
    unsafe {
        libc::killpg(g.pgid, libc::SIGKILL);
    }
}

/// Nothing to release: a process group is not killed implicitly.
pub fn group_release(_g: &ProcGroup) {}

pub fn set_dpi_aware() {}

pub fn foreground_other_window() -> Option<isize> {
    None
}

pub fn set_foreground(_handle: isize) -> bool {
    false
}

/// Command that reads text from stdin aloud (espeak-ng).
pub fn speech_command() -> std::process::Command {
    let mut cmd = std::process::Command::new("espeak-ng");
    cmd.arg("--stdin");
    cmd
}

/// Displays from `xrandr --listmonitors`, primary first; one display the size
/// of a full capture when xrandr isn't available (e.g. Wayland).
pub fn monitors() -> anyhow::Result<Vec<super::Monitor>> {
    if let Ok(out) = std::process::Command::new("xrandr").arg("--listmonitors").output()
        && out.status.success()
    {
        let mut list = super::parse_xrandr_monitors(&String::from_utf8_lossy(&out.stdout));
        // Some setups (e.g. WSLg) mark no display as primary: take the first.
        if !list.iter().any(|m| m.primary)
            && let Some(m) = list.first_mut()
        {
            m.primary = true;
        }
        if !list.is_empty() {
            super::sort_monitors(&mut list);
            return Ok(list);
        }
    }
    let (w, h, _) = capture_full()?;
    Ok(vec![super::Monitor { x: 0, y: 0, w, h, primary: true }])
}

/// Whole-desktop screenshot via the first available tool: grim (Wayland),
/// maim or ImageMagick `import` (X11). Returns (width, height, RGBA).
fn capture_full() -> anyhow::Result<(u32, u32, Vec<u8>)> {
    let tools: [(&str, &[&str]); 3] = [("grim", &["-"]), ("maim", &[]), ("import", &["-window", "root", "png:-"])];
    let mut failures = Vec::new();
    for (tool, args) in tools {
        match std::process::Command::new(tool).args(args).output() {
            Ok(out) if out.status.success() && !out.stdout.is_empty() => return crate::screen::decode_png(&out.stdout),
            Ok(out) => failures.push(format!("{tool}: {}", first_line(&out.stderr))),
            Err(_) => {} // not installed
        }
    }
    if failures.is_empty() {
        anyhow::bail!("no screenshot tool found: install grim (Wayland), maim or ImageMagick (X11)");
    }
    anyhow::bail!(
        "the screen could not be captured ({}); the desktop may not allow screenshots (e.g. a Wayland compositor without screencopy, or WSLg)",
        failures.join("; ")
    )
}

/// First line of a tool's error output, for messages.
fn first_line(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("failed").trim();
    crate::claude::truncate_chars(line, 120)
}

/// Capture one display as RGBA (`m.w * m.h * 4` bytes).
pub fn capture(m: &super::Monitor) -> anyhow::Result<Vec<u8>> {
    let (w, h, full) = capture_full()?;
    Ok(super::crop_rgba(&full, w, h, m.x, m.y, m.w, m.h))
}

/// Not available here; callers fall back to the input library.
pub fn move_cursor(_x: i32, _y: i32) -> anyhow::Result<()> {
    anyhow::bail!("unsupported")
}

/// pipclaw's own window is not located on Linux; change detection sees it.
pub fn own_window_rects() -> Vec<(i32, i32, i32, i32)> {
    Vec::new()
}

/// Not available yet (would need AT-SPI); screenshots still work.
pub fn ui_elements(_window: Option<&str>) -> anyhow::Result<(String, Vec<super::UiElement>)> {
    anyhow::bail!("reading app controls is not supported on Linux yet; use screenshots")
}

/// Titles of visible windows via `wmctrl -l`.
pub fn list_windows() -> anyhow::Result<Vec<String>> {
    let out = std::process::Command::new("wmctrl")
        .arg("-l")
        .output()
        .map_err(|_| anyhow::anyhow!("listing windows needs wmctrl (X11)"))?;
    anyhow::ensure!(
        out.status.success(),
        "wmctrl could not list windows ({}); it needs an X11 window manager",
        first_line(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.splitn(4, char::is_whitespace).filter(|s| !s.is_empty()).nth(3).map(|t| t.trim().to_string()))
        .filter(|t| !t.is_empty())
        .collect())
}

/// Bring the first window whose title contains `needle` to the front (wmctrl).
pub fn focus_window(needle: &str) -> anyhow::Result<String> {
    let n = needle.to_lowercase();
    let title = list_windows()?
        .into_iter()
        .find(|t| t.to_lowercase().contains(&n))
        .ok_or_else(|| anyhow::anyhow!("no window title contains '{needle}'"))?;
    let ok = std::process::Command::new("wmctrl").args(["-a", &title]).status().is_ok_and(|s| s.success());
    anyhow::ensure!(ok, "could not bring '{title}' to the front");
    Ok(title)
}
