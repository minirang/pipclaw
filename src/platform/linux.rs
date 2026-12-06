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

/// Start the child in its own process group so the whole tree can be killed.
pub fn group_prepare(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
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

pub fn capture_primary() -> anyhow::Result<(u32, u32, Vec<u8>)> {
    anyhow::bail!("화면 캡처는 아직 Windows에서만 지원합니다")
}

pub fn list_windows() -> anyhow::Result<Vec<String>> {
    anyhow::bail!("창 목록은 아직 Windows에서만 지원합니다")
}

pub fn focus_window(_needle: &str) -> anyhow::Result<String> {
    anyhow::bail!("창 전환은 아직 Windows에서만 지원합니다")
}

pub fn foreground_other_window() -> Option<isize> {
    None
}

pub fn set_foreground(_handle: isize) -> bool {
    false
}

pub fn screen_size() -> anyhow::Result<(u32, u32)> {
    anyhow::bail!("화면 크기는 아직 Windows에서만 지원합니다")
}

/// Command that reads text from stdin aloud (espeak-ng).
pub fn speech_command() -> std::process::Command {
    let mut cmd = std::process::Command::new("espeak-ng");
    cmd.arg("--stdin");
    cmd
}
