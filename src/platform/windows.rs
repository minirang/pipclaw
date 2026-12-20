use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLMHF_INJECTED, MSLLHOOKSTRUCT,
    SetWindowsHookExW, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

use super::{InputEdge, next_synthetic};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn no_console(cmd: &mut std::process::Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

pub fn attach_parent_console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    // SAFETY: plain Win32 call with no pointers; failure is ignored.
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Whether the latest mouse-button / key event on the desktop was injected
/// (`SendInput` and friends). Written only by the low-level hooks.
static LAST_INPUT_INJECTED: AtomicBool = AtomicBool::new(false);
static GUARD_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Install `WH_MOUSE_LL` / `WH_KEYBOARD_LL` hooks that record whether input was
/// injected. Must run on a thread that pumps messages for the app's lifetime
/// (the eframe/winit UI thread). The hooks are never removed. Idempotent.
pub fn input_guard_install() -> anyhow::Result<()> {
    if GUARD_INSTALLED.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    // SAFETY: the callbacks are 'static functions; a null module handle is valid
    // for low-level hooks whose procedure lives in the calling process.
    let (mouse, keyboard) = unsafe {
        (
            SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), std::ptr::null_mut(), 0),
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), std::ptr::null_mut(), 0),
        )
    };
    if mouse.is_null() || keyboard.is_null() {
        let e = std::io::Error::last_os_error();
        anyhow::bail!("could not install the input guard hooks (mouse: {}, keyboard: {}): {e}", !mouse.is_null(), !keyboard.is_null());
    }
    Ok(())
}

pub fn last_input_was_synthetic() -> bool {
    LAST_INPUT_INJECTED.load(Ordering::SeqCst)
}

fn record(edge: InputEdge, injected: bool) {
    let prev = LAST_INPUT_INJECTED.load(Ordering::SeqCst);
    LAST_INPUT_INJECTED.store(next_synthetic(prev, edge, injected), Ordering::SeqCst);
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam != 0 {
        let edge = match wparam as u32 {
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => InputEdge::Press,
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => InputEdge::Release,
            _ => InputEdge::Other,
        };
        if edge != InputEdge::Other {
            // SAFETY: for HC_ACTION, lparam points to an MSLLHOOKSTRUCT.
            let flags = unsafe { (*(lparam as *const MSLLHOOKSTRUCT)).flags };
            record(edge, flags & LLMHF_INJECTED != 0);
        }
    }
    // SAFETY: forwarding the unchanged hook arguments.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam != 0 {
        let edge = match wparam as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => InputEdge::Press,
            WM_KEYUP | WM_SYSKEYUP => InputEdge::Release,
            _ => InputEdge::Other,
        };
        if edge != InputEdge::Other {
            // SAFETY: for HC_ACTION, lparam points to a KBDLLHOOKSTRUCT.
            let flags = unsafe { (*(lparam as *const KBDLLHOOKSTRUCT)).flags };
            record(edge, flags & LLKHF_INJECTED != 0);
        }
    }
    // SAFETY: forwarding the unchanged hook arguments.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// Open a file with the default handler via explorer; does not wait.
pub fn open_path(path: &std::path::Path) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new("explorer");
    cmd.arg(explorer_path(path));
    no_console(&mut cmd);
    cmd.spawn().map(|_| ())
}

/// `path` as Explorer reads it: `C:/a/b` opens Documents instead, so use
/// backslashes (web addresses are left as they are).
fn explorer_path(path: &std::path::Path) -> std::path::PathBuf {
    let s = path.to_string_lossy();
    if s.contains("://") { path.to_path_buf() } else { s.replace('/', "\\").into() }
}

/// Open the folder holding `path` with it selected; does not wait.
pub fn show_in_folder(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("explorer");
    // explorer wants `/select,"path"` as one argument, quoted inside.
    cmd.raw_arg(format!("/select,\"{}\"", explorer_path(path).display()));
    no_console(&mut cmd);
    cmd.spawn().map(|_| ())
}

/// PATHEXT extensions in order (default `.COM;.EXE;.BAT;.CMD`).
pub(super) fn path_exts() -> Vec<String> {
    let v = std::env::var("PATHEXT").unwrap_or_default();
    let exts: Vec<String> = v.split(';').map(str::trim).filter(|e| e.starts_with('.')).map(String::from).collect();
    if exts.is_empty() {
        [".COM", ".EXE", ".BAT", ".CMD"].iter().map(|s| s.to_string()).collect()
    } else {
        exts
    }
}

pub(super) fn is_executable(p: &std::path::Path) -> bool {
    p.is_file()
}

/// A Job Object holding a spawned process and everything it starts.
pub struct ProcGroup {
    job: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: a job handle is a kernel object handle, usable from any thread.
unsafe impl Send for ProcGroup {}
// SAFETY: as above; the Win32 job APIs are thread-safe.
unsafe impl Sync for ProcGroup {}

impl Drop for ProcGroup {
    fn drop(&mut self) {
        // SAFETY: `job` is a handle we own; closing it with KILL_ON_JOB_CLOSE
        // still set terminates the job (`group_release` clears that first).
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.job);
        }
    }
}

/// Nothing to prepare on Windows; the job is attached after spawn.
pub fn group_prepare(_cmd: &mut std::process::Command) {}

fn set_kill_on_close(job: windows_sys::Win32::Foundation::HANDLE, on: bool) -> bool {
    use windows_sys::Win32::System::JobObjects::{
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    if on {
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    }
    // SAFETY: `info` is a valid JOBOBJECT_EXTENDED_LIMIT_INFORMATION of the given size.
    unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) != 0
    }
}

/// Put `child` into a new kill-on-close Job Object. Processes it starts from
/// now on join the job too.
pub fn group_attach(child: &std::process::Child) -> std::io::Result<ProcGroup> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
    // SAFETY: null attributes and name are valid (unnamed job, default security).
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let group = ProcGroup { job };
    if !set_kill_on_close(job, true) {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both handles are valid for the duration of the call.
    if unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as _) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(group)
}

/// Terminate every process in the job.
pub fn group_kill(g: &ProcGroup) {
    // SAFETY: `g.job` is a valid job handle.
    unsafe {
        windows_sys::Win32::System::JobObjects::TerminateJobObject(g.job, 1);
    }
}

/// Let survivors outlive the job handle (e.g. an app Claude opened on purpose).
pub fn group_release(g: &ProcGroup) {
    set_kill_on_close(g.job, false);
}

/// Process ids currently in the job (test helper).
#[cfg(test)]
pub(crate) fn group_pids(g: &ProcGroup) -> Vec<u32> {
    use windows_sys::Win32::System::JobObjects::{JobObjectBasicProcessIdList, QueryInformationJobObject};
    #[repr(C)]
    struct List {
        assigned: u32,
        listed: u32,
        ids: [usize; 64],
    }
    let mut list = List { assigned: 0, listed: 0, ids: [0; 64] };
    // SAFETY: `list` matches JOBOBJECT_BASIC_PROCESS_ID_LIST with room for 64 ids.
    let ok = unsafe {
        QueryInformationJobObject(
            g.job,
            JobObjectBasicProcessIdList,
            &mut list as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<List>() as u32,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Vec::new();
    }
    list.ids[..list.listed.min(64) as usize].iter().map(|&p| p as u32).collect()
}

/// A handle to process `pid` that can be waited on and named (test helper).
#[cfg(test)]
pub(crate) fn open_for_wait(pid: u32) -> Option<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE};
    // SAFETY: plain Win32 call; a non-null result is a handle we own.
    let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    // SAFETY: `h` is a fresh, owned process handle.
    (!h.is_null()).then(|| unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(h as _) })
}

/// Whether the process behind `h` exits within `ms` (test helper).
#[cfg(test)]
pub(crate) fn wait_exited(h: &std::os::windows::io::OwnedHandle, ms: u32) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    // SAFETY: `h` is a valid process handle with SYNCHRONIZE access.
    unsafe { WaitForSingleObject(h.as_raw_handle() as _, ms) == WAIT_OBJECT_0 }
}

/// Full image path of the process behind `h` (test helper).
#[cfg(test)]
pub(crate) fn process_image(h: &std::os::windows::io::OwnedHandle) -> String {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::{PROCESS_NAME_WIN32, QueryFullProcessImageNameW};
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` has room for `len` UTF-16 units; `h` has QUERY_LIMITED_INFORMATION.
    let ok = unsafe { QueryFullProcessImageNameW(h.as_raw_handle() as _, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

// ---------- screen and windows (for the built-in MCP server) ----------

/// Make this process see physical pixels, so screenshots and enigo's
/// absolute mouse coordinates agree on high-DPI displays.
pub fn set_dpi_aware() {
    use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
    // SAFETY: plain Win32 call; failure (already set) is harmless.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Displays in virtual-screen pixels, primary first (needs `set_dpi_aware`).
pub fn monitors() -> anyhow::Result<Vec<super::Monitor>> {
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
    const MONITORINFOF_PRIMARY: u32 = 1;
    unsafe extern "system" fn collect(hmon: HMONITOR, _: HDC, _: *mut RECT, lparam: LPARAM) -> windows_sys::core::BOOL {
        // SAFETY: lparam is the &mut Vec passed below, alive for the EnumDisplayMonitors call.
        let out = unsafe { &mut *(lparam as *mut Vec<super::Monitor>) };
        let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(hmon, &mut info) } != 0 {
            let r = info.rcMonitor;
            out.push(super::Monitor {
                x: r.left,
                y: r.top,
                w: (r.right - r.left).max(0) as u32,
                h: (r.bottom - r.top).max(0) as u32,
                primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        1
    }
    let mut out: Vec<super::Monitor> = Vec::new();
    // SAFETY: the callback only touches `out` through lparam during this call.
    unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(collect), &mut out as *mut _ as LPARAM) };
    out.retain(|m| m.w > 0 && m.h > 0);
    anyhow::ensure!(!out.is_empty(), "no display found (is the screen off or the session disconnected?)");
    super::sort_monitors(&mut out);
    Ok(out)
}

/// Capture one display as RGBA (`m.w * m.h * 4` bytes).
pub fn capture(m: &super::Monitor) -> anyhow::Result<Vec<u8>> {
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap, CreateCompatibleDC,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
    };
    let (w, h) = (m.w as i32, m.h as i32);
    anyhow::ensure!(w > 0 && h > 0, "display has no size");
    // SAFETY: every handle is created, used and released within this block;
    // the buffer is sized for the 32-bit top-down DIB requested from GetDIBits.
    // The screen DC spans the whole virtual screen, so a display is addressed
    // by its virtual-screen origin (which may be negative).
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        anyhow::ensure!(!screen.is_null(), "cannot access the screen");
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp as _);
        let ok = BitBlt(mem, 0, 0, w, h, screen, m.x, m.y, SRCCOPY | CAPTUREBLT) != 0;
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h; // top-down
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        SelectObject(mem, old);
        let lines = if ok { GetDIBits(mem, bmp, 0, h as u32, buf.as_mut_ptr().cast(), &mut info, DIB_RGB_COLORS) } else { 0 };
        DeleteObject(bmp as _);
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
        anyhow::ensure!(
            lines == h,
            "the screen cannot be captured right now (locked screen, sign-in or UAC prompt, or display off)"
        );
        for px in buf.as_chunks_mut::<4>().0 {
            px.swap(0, 2); // BGRA → RGBA
            px[3] = 255;
        }
        Ok(buf)
    }
}

/// Put the mouse pointer at virtual-screen coordinates (any display).
pub fn move_cursor(x: i32, y: i32) -> anyhow::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::SetCursorPos;
    // SAFETY: plain Win32 call.
    anyhow::ensure!(unsafe { SetCursorPos(x, y) } != 0, "cannot move the mouse pointer");
    Ok(())
}

fn window_title(hwnd: windows_sys::Win32::Foundation::HWND) -> String {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowTextW;
    let mut buf = [0u16; 512];
    // SAFETY: buffer length passed matches the buffer.
    let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn visible_windows() -> Vec<(windows_sys::Win32::Foundation::HWND, String)> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, IsWindowVisible};
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
        // SAFETY: lparam is the &mut Vec passed below, alive for the EnumWindows call.
        let out = unsafe { &mut *(lparam as *mut Vec<(HWND, String)>) };
        if unsafe { IsWindowVisible(hwnd) } != 0 {
            let t = window_title(hwnd);
            if !t.trim().is_empty() {
                out.push((hwnd, t));
            }
        }
        1
    }
    let mut out: Vec<(HWND, String)> = Vec::new();
    // SAFETY: the callback only touches `out` through lparam during this call.
    unsafe { EnumWindows(Some(collect), &mut out as *mut _ as LPARAM) };
    out
}

/// Whether `hwnd` is a window a person would call an app window: not
/// hidden by the system (cloaked: other virtual desktops, suspended Store
/// apps, input panels), not a tool window, not the desktop itself.
fn is_app_window(hwnd: windows_sys::Win32::Foundation::HWND, title: &str) -> bool {
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GetWindowLongPtrW, WS_EX_TOOLWINDOW};
    if title == "Program Manager" {
        return false;
    }
    let mut cloaked = 0u32;
    // SAFETY: plain Win32 queries; the out pointer and size match.
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW != 0 {
            return false;
        }
        DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, &mut cloaked as *mut u32 as *mut _, 4);
    }
    cloaked == 0
}

/// Titles of open app windows, front to back (not pipclaw's own).
pub fn list_windows() -> anyhow::Result<Vec<String>> {
    Ok(visible_windows()
        .into_iter()
        .filter(|(h, t)| is_app_window(*h, t) && !is_pipclaw_window(*h))
        .map(|(_, t)| t)
        .collect())
}

/// Bring the first window whose title contains `needle` (case-insensitive)
/// to the front; returns its full title.
pub fn focus_window(needle: &str) -> anyhow::Result<String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow};
    let n = needle.to_lowercase();
    let (hwnd, title) = visible_windows()
        .into_iter()
        .find(|(_, t)| t.to_lowercase().contains(&n))
        .ok_or_else(|| anyhow::anyhow!("no window title contains '{needle}'"))?;
    // SAFETY: hwnd came from EnumWindows just now.
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        if SetForegroundWindow(hwnd) == 0 {
            anyhow::bail!("could not bring '{title}' to the front (try clicking it in the taskbar)");
        }
    }
    Ok(title)
}

/// Whether `hwnd` belongs to a pipclaw process (the window, not an app Claude works in).
fn is_pipclaw_window(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    let Ok(me) = std::env::current_exe() else { return false };
    let mut pid = 0u32;
    // SAFETY: plain Win32 calls; the buffer length passed matches the buffer and
    // the process handle is closed before returning.
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == std::process::id() {
            return true;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(process);
        // By program name, not full path: a copy built or installed elsewhere is pipclaw too.
        let stem = |p: &std::path::Path| p.file_stem().map(|s| s.to_string_lossy().to_lowercase());
        ok && stem(std::path::Path::new(&String::from_utf16_lossy(&buf[..len as usize]))) == stem(&me)
    }
}

/// Screen rectangles (x, y, w, h) of pipclaw's own visible windows.
pub fn own_window_rects() -> Vec<(i32, i32, i32, i32)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
    visible_windows()
        .into_iter()
        .filter(|(h, _)| is_pipclaw_window(*h))
        .filter_map(|(h, _)| {
            let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            // SAFETY: h came from EnumWindows just now; r is a valid out pointer.
            (unsafe { GetWindowRect(h, &mut r) } != 0).then_some((r.left, r.top, r.right - r.left, r.bottom - r.top))
        })
        .collect()
}

/// The window Claude means: the first whose title contains `needle`, or else
/// the frontmost one that is not pipclaw's own.
fn target_window(needle: Option<&str>) -> anyhow::Result<(windows_sys::Win32::Foundation::HWND, String)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::IsIconic;
    let windows = visible_windows();
    let found = match needle.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => {
            let n = n.to_lowercase();
            windows.into_iter().find(|(_, t)| t.to_lowercase().contains(&n))
        }
        None => {
            use windows_sys::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GetForegroundWindow, GetWindowLongPtrW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST};
            // SAFETY: plain Win32 queries on handles that came from EnumWindows just now.
            let usable = |h: windows_sys::Win32::Foundation::HWND| unsafe { IsIconic(h) } == 0 && !is_pipclaw_window(h);
            let windows: Vec<_> = windows.into_iter().filter(|(h, t)| is_app_window(*h, t)).collect();
            let floating = |h| {
                let ex = unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) } as u32;
                ex & (WS_EX_TOPMOST | WS_EX_TOOLWINDOW) != 0
            };
            // The window the user was working in, unless that is pipclaw; then the
            // frontmost normal app, passing over always-on-top toolbars and overlays.
            let fg = unsafe { GetForegroundWindow() };
            windows
                .iter()
                .find(|(h, _)| *h == fg && usable(*h))
                .or_else(|| windows.iter().find(|(h, _)| usable(*h) && !floating(*h)))
                .or_else(|| windows.iter().find(|(h, _)| usable(*h)))
                .cloned()
        }
    };
    found.ok_or_else(|| match needle {
        Some(n) => anyhow::anyhow!("no window title contains '{n}'"),
        None => anyhow::anyhow!("there is no open window"),
    })
}

/// Controls of the window Claude means, read through UI Automation: buttons,
/// fields, links, list items, … with their on-screen rectangles. A frozen app
/// can stall UI Automation, so the walk runs on its own thread with a deadline.
pub fn ui_elements(window: Option<&str>) -> anyhow::Result<(String, Vec<super::UiElement>)> {
    let (hwnd, title) = target_window(window)?;
    let handle = hwnd as isize;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(walk_elements(handle));
    });
    let list = rx
        .recv_timeout(std::time::Duration::from_secs(8))
        .map_err(|_| anyhow::anyhow!("'{title}' did not answer in time (it may be busy); use a screenshot instead"))??;
    Ok((title, list))
}

fn walk_elements(hwnd: isize) -> anyhow::Result<Vec<super::UiElement>> {
    use uiautomation::types::{ControlType, Handle, TreeScope, UIProperty};
    use uiautomation::variants::Variant;
    let auto = uiautomation::UIAutomation::new()?;
    let root = auto.element_from_handle(Handle::from(hwnd))?;
    let cache = auto.create_cache_request()?;
    for p in [UIProperty::Name, UIProperty::ControlType, UIProperty::BoundingRectangle, UIProperty::IsEnabled, UIProperty::ValueValue] {
        cache.add_property(p)?;
    }
    let visible = auto.create_property_condition(UIProperty::IsOffscreen, Variant::from(false), None)?;
    let found = root.find_all_build_cache(TreeScope::Descendants, &visible, &cache)?;
    let mut out = Vec::new();
    for e in found {
        let Ok(kind) = e.get_cached_control_type() else { continue };
        let role = super::ui_role(&format!("{kind:?}"));
        let Some(role) = role else { continue };
        let Ok(r) = e.get_cached_bounding_rectangle() else { continue };
        let (x, y, w, h) = (r.get_left(), r.get_top(), r.get_right() - r.get_left(), r.get_bottom() - r.get_top());
        if w <= 0 || h <= 0 {
            continue;
        }
        let name = e.get_cached_name().unwrap_or_default();
        let value = e
            .get_cached_property_value(UIProperty::ValueValue)
            .ok()
            .and_then(|v| TryInto::<String>::try_into(&v).ok())
            .unwrap_or_default();
        let enabled = e
            .get_cached_property_value(UIProperty::IsEnabled)
            .ok()
            .and_then(|v| TryInto::<bool>::try_into(&v).ok())
            .unwrap_or(true);
        let text_entry = matches!(kind, ControlType::Edit | ControlType::Document | ControlType::ComboBox);
        if name.trim().is_empty() && value.trim().is_empty() && !text_entry {
            continue;
        }
        out.push(super::UiElement { role, name, value, x, y, w, h, enabled });
    }
    Ok(out)
}

/// The foreground window if it belongs to another process (as an opaque handle).
pub fn foreground_other_window() -> Option<isize> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    // SAFETY: plain Win32 calls on the current foreground window.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        (pid != std::process::id()).then_some(hwnd as isize)
    }
}

/// Bring a window from `foreground_other_window` back to the front.
pub fn set_foreground(handle: isize) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsWindow, SetForegroundWindow};
    let hwnd = handle as windows_sys::Win32::Foundation::HWND;
    // SAFETY: IsWindow guards against a handle that has gone away meanwhile.
    unsafe { IsWindow(hwnd) != 0 && SetForegroundWindow(hwnd) != 0 }
}

/// Command that reads UTF-8 text from stdin aloud with the Windows speech
/// synthesizer, picking a Korean voice for Hangul text when one is installed.
pub fn speech_command() -> std::process::Command {
    const SCRIPT: &str = r#"[Console]::InputEncoding=[Text.Encoding]::UTF8;Add-Type -AssemblyName System.Speech;$s=New-Object System.Speech.Synthesis.SpeechSynthesizer;$t=[Console]::In.ReadToEnd();if($t -match '[\uAC00-\uD7A3]'){$v=$s.GetInstalledVoices()|Where-Object{$_.VoiceInfo.Culture.Name -eq 'ko-KR'}|Select-Object -First 1;if($v){$s.SelectVoice($v.VoiceInfo.Name)}};$s.Speak($t)"#;
    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", SCRIPT]);
    no_console(&mut cmd);
    cmd
}
