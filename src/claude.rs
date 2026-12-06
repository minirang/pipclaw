//! Claude Code CLI runner: argument builder, stream-json line parsing, subprocess.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::platform;

/// Everything that goes on one claude command line.
#[derive(Debug, Default, Clone)]
pub struct RunArgs<'a> {
    pub prompt: &'a str,
    /// Model alias or id; empty means claude's default.
    pub model: Option<&'a str>,
    /// Session to continue.
    pub resume: Option<&'a str>,
    /// `--settings` JSON (our hook).
    pub settings: Option<&'a str>,
    /// `--mcp-config` values: our server first, then the user's extra ones.
    pub mcp_configs: Vec<String>,
    pub system_prompt: Option<&'a str>,
    /// User-configured extra flags (checked by `check_extra_args`).
    pub extra: &'a [String],
}

/// Flags pipclaw sets itself; extra args may not override them, or the run
/// would lose its stream, session handling or security hook.
const RESERVED_FLAGS: &[&str] = &[
    "-p", "--print", "--output-format", "--input-format", "--verbose", "--settings", "--resume", "-r",
    "--continue", "-c", "--mcp-config", "--append-system-prompt", "--system-prompt", "--model", "--",
];

/// Reject extra claude args that would break how pipclaw drives claude.
pub fn check_extra_args(extra: &[String]) -> anyhow::Result<()> {
    for a in extra {
        let flag = a.split('=').next().unwrap_or(a);
        anyhow::ensure!(
            !RESERVED_FLAGS.contains(&flag),
            "extra_args may not contain {flag}: pipclaw sets it itself (use the model or mcp_configs settings instead)"
        );
    }
    Ok(())
}

/// `-p --output-format stream-json --verbose [options] -- <prompt>`. The prompt
/// comes last after `--` so one starting with `-` is not parsed as an option.
pub fn build_args(r: &RunArgs) -> Vec<String> {
    // `--thinking-display summarized`: without it Claude Code asks the API to
    // omit thinking text in print mode, and only empty thinking blocks arrive.
    let mut a: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose", "--thinking-display", "summarized"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for (flag, val) in [
        ("--model", r.model.filter(|m| !m.trim().is_empty())),
        ("--resume", r.resume),
        ("--settings", r.settings),
        ("--append-system-prompt", r.system_prompt),
    ] {
        if let Some(v) = val {
            a.push(flag.to_string());
            a.push(v.to_string());
        }
    }
    if !r.mcp_configs.is_empty() {
        a.push("--mcp-config".to_string());
        a.extend(r.mcp_configs.iter().cloned());
    }
    a.extend(r.extra.iter().cloned());
    a.push("--".to_string());
    a.push(r.prompt.to_string());
    a
}

/// `--settings` JSON that registers `"<exe>" --hook` as a PreToolUse hook for all tools.
pub fn hook_settings_json(exe: &Path) -> String {
    serde_json::json!({"hooks": {"PreToolUse": [{"matcher": "*", "hooks": [{
        "type": "command",
        "command": format!("\"{}\" --hook", exe.display()),
        "timeout": 300,
    }]}]}})
    .to_string()
}

/// One thing worth showing from a stream-json line.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// Assistant prose.
    Text(String),
    /// The model's visible thinking (empty when Claude Code omits it).
    Thinking(String),
    /// A tool call: tool name and its main argument (command, path, url…).
    Tool { name: String, detail: String },
    /// A tool call came back as an error (e.g. our hook denied it).
    ToolError(String),
    /// Final answer with run stats from the `result` line.
    Result { text: String, meta: ResultMeta, is_error: bool },
    /// A screenshot Claude took (PNG bytes from the `pc` server).
    Screenshot(Vec<u8>),
    /// A line that wasn't JSON, shown as-is.
    Raw(String),
}

/// Friendly label and detail for our own `mcp__pc__*` tools.
fn pc_tool(tool: &str, input: &Value) -> Option<(String, String)> {
    let tool = tool.strip_prefix("mcp__pc__")?;
    let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let n = |k: &str| input.get(k).and_then(Value::as_f64).map(|v| format!("{v:.0}")).unwrap_or_else(|| "?".into());
    let at = || if input.get("x").is_some() { format!("({}, {})", n("x"), n("y")) } else { String::new() };
    let (label, detail) = match tool {
        "screenshot" => ("Screenshot", String::new()),
        "click" => {
            let mut d = at();
            if input.get("double").and_then(Value::as_bool) == Some(true) {
                d.push_str(" double");
            }
            match input.get("button").and_then(Value::as_str) {
                Some("right") => d.push_str(" right"),
                Some("middle") => d.push_str(" middle"),
                _ => {}
            }
            ("Click", d)
        }
        "move" => ("Move", at()),
        "scroll" => ("Scroll", format!("{} {}", n("amount"), at()).trim().to_string()),
        "type" => ("Type", truncate_chars(&s("text"), 80)),
        "key" => ("Key", s("combo")),
        "list_windows" => ("Windows", String::new()),
        "focus_window" => ("Focus", s("title")),
        "open" => ("Open", truncate_chars(&s("target"), 80)),
        "wait" => ("Wait", format!("{}ms", n("ms"))),
        "speak" => ("Speak", truncate_chars(&s("text"), 80)),
        "listen" => {
            let src = if s("source") == "system" { "PC sound" } else { "mic" };
            ("Listen", format!("{src} {}s", input.get("seconds").and_then(Value::as_u64).unwrap_or(8)))
        }
        other => return Some((other.to_string(), truncate_chars(&input.to_string(), 80))),
    };
    Some((label.to_string(), detail.trim().to_string()))
}

/// PNG bytes of an image block in a tool result, in either the API shape
/// (`source.data`) or the MCP shape (`data`).
fn image_block(block: &Value) -> Option<Vec<u8>> {
    use base64::Engine;
    if block.get("type").and_then(Value::as_str) != Some("image") {
        return None;
    }
    let data = block.pointer("/source/data").or_else(|| block.get("data")).and_then(Value::as_str)?;
    base64::engine::general_purpose::STANDARD.decode(data).ok()
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResultMeta {
    pub secs: Option<f64>,
    pub turns: Option<u64>,
    pub cost_usd: Option<f64>,
}

impl ResultMeta {
    /// e.g. "12.3s · 3 turns · $0.042"; empty when nothing is known.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(s) = self.secs {
            parts.push(format!("{s:.1}s"));
        }
        if let Some(t) = self.turns {
            parts.push(format!("{t} {}", if t == 1 { "turn" } else { "turns" }));
        }
        if let Some(c) = self.cost_usd {
            parts.push(format!("${c:.3}"));
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LineInfo {
    pub session_id: Option<String>,
    pub items: Vec<Item>,
    pub is_result: bool,
}

/// Truncate to at most `max` chars, appending `…` when cut.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max).collect();
    t.push('…');
    t
}

/// A known reason a run failed, recognized from claude's result or stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// Plan usage or rate limit; `resets_in` seconds when claude said so.
    UsageLimit { resets_in: Option<u64> },
    /// Not logged in, or the credentials were rejected.
    Auth,
    /// The API is overloaded or had a server error.
    Overloaded,
    /// No connection to the API.
    Network,
}

impl Problem {
    pub fn message(&self) -> String {
        match self {
            Problem::UsageLimit { resets_in: Some(s) } => {
                format!("Usage limit reached. It resets in about {}h {}m; try again then.", s / 3600, s % 3600 / 60)
            }
            Problem::UsageLimit { resets_in: None } => "Usage limit reached. Try again later.".into(),
            Problem::Auth => "Claude Code is not logged in. Run `claude` in a terminal once and sign in.".into(),
            Problem::Overloaded => "Claude's servers are busy right now. Try again in a minute.".into(),
            Problem::Network => "Could not reach Claude. Check the internet connection.".into(),
        }
    }
}

/// Recognize why a run failed from its result text or stderr. `now` is unix
/// seconds, for reset times given as a timestamp (`...limit reached|1765000000`).
pub fn diagnose(text: &str, now: u64) -> Option<Problem> {
    let t = text.to_lowercase();
    let has = |ps: &[&str]| ps.iter().any(|p| t.contains(p));
    if has(&["usage limit", "limit reached", "hit your limit", "rate limit", "rate_limit", "status 429", "error 429", "too many requests"]) {
        let resets_in = text
            .split('|')
            .nth(1)
            .and_then(|s| s.trim().chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u64>().ok())
            .map(|at| at.saturating_sub(now));
        return Some(Problem::UsageLimit { resets_in });
    }
    if has(&["invalid api key", "/login", "not logged in", "authentication_error", "oauth token", "status 401", "error 401"]) {
        return Some(Problem::Auth);
    }
    if has(&["overloaded", "status 529", "error 529", "api error: 5", "internal server error"]) {
        return Some(Problem::Overloaded);
    }
    if has(&["econnrefused", "enotfound", "etimedout", "network error", "fetch failed", "unable to connect", "connection error"]) {
        return Some(Problem::Network);
    }
    None
}

pub fn is_stale_session_error(stderr: &str) -> bool {
    stderr.to_lowercase().contains("no conversation found")
}

fn summarize_tool_input(input: &Value) -> String {
    for key in ["command", "file_path", "path", "url", "query", "pattern", "description"] {
        if let Some(s) = input.get(key).and_then(Value::as_str) {
            return truncate_chars(s, 80);
        }
    }
    truncate_chars(&input.to_string(), 80)
}

fn tool_result_text(item: &Value) -> String {
    match item.get("content") {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// Pull out only what the UI shows; the rest of the stream is ignored.
pub fn parse_line(line: &str) -> LineInfo {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return LineInfo { items: vec![Item::Raw(truncate_chars(line, 200))], ..Default::default() };
    };
    let mut info = LineInfo {
        session_id: v.get("session_id").and_then(Value::as_str).map(String::from),
        ..Default::default()
    };
    let content = || v.pointer("/message/content").and_then(Value::as_array).into_iter().flatten();
    match v.get("type").and_then(Value::as_str) {
        Some("assistant") => {
            for item in content() {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = item.get("text").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                            info.items.push(Item::Text(truncate_chars(t.trim(), 600)));
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = item.get("thinking").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                            info.items.push(Item::Thinking(truncate_chars(t.trim(), 4000)));
                        }
                    }
                    Some("tool_use") => {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("?");
                        let input = item.get("input").cloned().unwrap_or(Value::Null);
                        let (name, detail) = pc_tool(name, &input)
                            .unwrap_or_else(|| (name.to_string(), item.get("input").map(summarize_tool_input).unwrap_or_default()));
                        info.items.push(Item::Tool { name, detail });
                    }
                    _ => {}
                }
            }
        }
        Some("user") => {
            for item in content() {
                if item.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                if item.get("is_error").and_then(Value::as_bool) == Some(true) {
                    info.items.push(Item::ToolError(truncate_chars(tool_result_text(item).trim(), 200)));
                } else if let Some(png) =
                    item.get("content").and_then(Value::as_array).into_iter().flatten().find_map(image_block)
                {
                    info.items.push(Item::Screenshot(png));
                }
            }
        }
        Some("result") => {
            let meta = ResultMeta {
                secs: v.get("duration_ms").and_then(Value::as_f64).map(|ms| ms / 1000.0),
                turns: v.get("num_turns").and_then(Value::as_u64),
                cost_usd: v.get("total_cost_usd").and_then(Value::as_f64),
            };
            let text = v.get("result").and_then(Value::as_str).unwrap_or_default().trim().to_string();
            let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            info.items.push(Item::Result { text, meta, is_error });
            info.is_result = true;
        }
        _ => {}
    }
    info
}

#[derive(Debug)]
pub enum RunEvent {
    Line(LineInfo),
    Stderr(String),
    Exited(Option<i32>),
}

pub struct RunHandle {
    pub rx: Receiver<RunEvent>,
    child: Arc<Mutex<std::process::Child>>,
    /// Job Object (Windows) / process group (Linux) holding claude and its tools.
    group: Option<platform::ProcGroup>,
    /// Set just before `Exited` is sent.
    finished: Arc<AtomicBool>,
}

impl RunHandle {
    /// Kill claude and every process it started. Does not wait.
    pub fn kill(&self) {
        if let Some(g) = &self.group {
            platform::group_kill(g);
        }
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
        }
    }
}

impl Drop for RunHandle {
    /// A run dropped while still going (stop, window close) takes its whole
    /// process tree with it; after a normal finish, leftovers (e.g. an app
    /// Claude opened on purpose) are released instead.
    fn drop(&mut self) {
        if self.finished.load(Ordering::SeqCst) {
            if let Some(g) = &self.group {
                platform::group_release(g);
            }
        } else {
            self.kill();
        }
    }
}

fn is_batch_file(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// Decide what to launch for `claude_path`, given what PATH resolution found.
/// Batch files are refused: Rust cannot pass our multi-line arguments to them.
pub fn check_program(claude_path: &str, resolved: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    match resolved {
        None => anyhow::bail!(
            "cannot find the claude executable ({claude_path}). Install Claude Code or set claude_path in the settings"
        ),
        Some(p) if is_batch_file(&p) => anyhow::bail!(
            "claude is installed as an npm batch file ({}), which cannot be run with pipclaw's arguments. Install the native claude.exe or set claude_path to an .exe",
            p.display()
        ),
        Some(p) => Ok(p),
    }
}

/// `claude_path` values meaning "find it for me".
pub fn is_auto_path(claude_path: &str) -> bool {
    let p = claude_path.trim();
    p.is_empty() || p.eq_ignore_ascii_case("claude")
}

/// Find the claude CLI. An explicit `claude_path` is used as given. Otherwise:
/// `claude` on PATH (not an npm batch shim), then the native installer's
/// location, then the copy bundled with Claude Desktop (newest version, so
/// Desktop updates are followed automatically).
pub fn locate_claude(claude_path: &str) -> anyhow::Result<PathBuf> {
    if !is_auto_path(claude_path) {
        return check_program(claude_path, platform::resolve_program(claude_path).filter(|p| p.is_file()));
    }
    let on_path = platform::resolve_program("claude");
    if let Some(p) = on_path.as_ref().filter(|p| !is_batch_file(p)) {
        return Ok(p.clone());
    }
    if let Some(p) = platform::claude_install_candidates().into_iter().find(|p| p.is_file()) {
        return Ok(p);
    }
    match on_path {
        Some(p) => check_program(claude_path, Some(p)),
        None => anyhow::bail!(
            "cannot find claude. Install Claude Desktop, or install Claude Code with `irm https://claude.ai/install.ps1 | iex` in PowerShell. If it is somewhere else, set the path in the settings"
        ),
    }
}

/// Pick the entry with the highest dotted version ("2.1.335" > "2.1.99").
/// Names that aren't versions are ignored.
pub fn newest_version<T>(entries: impl IntoIterator<Item = (String, T)>) -> Option<T> {
    let parse = |s: &str| -> Option<Vec<u64>> { s.split('.').map(|n| n.parse().ok()).collect() };
    entries
        .into_iter()
        .filter_map(|(name, v)| parse(&name).map(|k| (k, v)))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, v)| v)
}

fn read_lines<R: Read + Send + 'static>(
    r: R,
    tx: Sender<RunEvent>,
    notify: Arc<dyn Fn() + Send + Sync>,
    make: fn(String) -> RunEvent,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(r);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&buf);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                continue;
            }
            if tx.send(make(line.to_string())).is_err() {
                break;
            }
            notify();
        }
    })
}

pub fn spawn(
    claude_path: &str,
    workdir: &Path,
    args: Vec<String>,
    notify: impl Fn() + Send + Sync + 'static,
) -> anyhow::Result<RunHandle> {
    if !workdir.is_dir() {
        anyhow::bail!("the working folder (workdir) does not exist: {}", workdir.display());
    }
    let program = locate_claude(claude_path)?;
    let mut cmd = Command::new(&program);
    // Launched from inside another Claude Code session, the child would think
    // it is nested; it is a session of its own.
    cmd.env_remove("CLAUDECODE");
    cmd.args(&args)
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    platform::no_console(&mut cmd);
    platform::group_prepare(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| {
        anyhow::anyhow!(
            "cannot start claude ({}): {e}. Set claude_path in the settings",
            program.display()
        )
    })?;
    // Without a group, kill falls back to the direct child only.
    let group = platform::group_attach(&child)
        .map_err(|e| eprintln!("could not set up the process group: {e}"))
        .ok();
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");
    let child = Arc::new(Mutex::new(child));
    let (tx, rx) = mpsc::channel();
    let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(notify);

    let out_t = read_lines(stdout, tx.clone(), notify.clone(), |l| {
        RunEvent::Line(parse_line(&l))
    });
    let err_t = read_lines(stderr, tx.clone(), notify.clone(), RunEvent::Stderr);

    let waiter_child = child.clone();
    let finished = Arc::new(AtomicBool::new(false));
    let waiter_finished = finished.clone();
    std::thread::spawn(move || {
        // Poll so that `kill` can take the lock from the UI thread meanwhile.
        let code = loop {
            let status = waiter_child.lock().ok().and_then(|mut c| c.try_wait().transpose());
            match status {
                Some(Ok(s)) => break s.code(),
                Some(Err(_)) => break None,
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        let _ = out_t.join();
        let _ = err_t.join();
        waiter_finished.store(true, Ordering::SeqCst);
        let _ = tx.send(RunEvent::Exited(code));
        notify();
    });

    Ok(RunHandle { rx, child, group, finished })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn args_new_session() {
        assert_eq!(
            build_args(&RunArgs { prompt: "hi", ..Default::default() }),
            vec!["-p", "--output-format", "stream-json", "--verbose", "--thinking-display", "summarized", "--", "hi"]
        );
    }
    #[test]
    fn args_full() {
        let extra = vec!["--effort".to_string(), "high".to_string()];
        let a = build_args(&RunArgs {
            prompt: "hi",
            model: Some("opus"),
            resume: Some("s1"),
            settings: Some("{}"),
            mcp_configs: vec!["{m}".into(), "C:/x.json".into()],
            system_prompt: Some("SYS"),
            extra: &extra,
        });
        assert_eq!(
            &a[6..],
            &[
                "--model", "opus", "--resume", "s1", "--settings", "{}", "--append-system-prompt", "SYS",
                "--mcp-config", "{m}", "C:/x.json", "--effort", "high", "--", "hi"
            ]
        );
    }
    #[test]
    fn extra_args_cannot_override_reserved_flags() {
        assert!(check_extra_args(&["--effort".into(), "high".into(), "--add-dir".into(), "D:/x".into()]).is_ok());
        for bad in ["--settings", "--output-format=json", "-p", "--resume", "--"] {
            assert!(check_extra_args(&[bad.to_string()]).is_err(), "{bad}");
        }
    }
    #[test]
    fn args_dash_prompt_is_last_after_separator() {
        let a = build_args(&RunArgs { prompt: "-rf 지워줘", model: Some(" "), resume: Some("s1"), ..Default::default() });
        assert_eq!(&a[a.len() - 2..], &["--", "-rf 지워줘"]);
        assert_eq!(a.iter().filter(|x| *x == "--").count(), 1);
    }
    #[test]
    fn refuses_npm_batch_shim() {
        for p in [r"C:\Users\me\AppData\Roaming\npm\claude.cmd", r"C:\x\CLAUDE.CMD", r"C:\x\claude.Bat"] {
            let e = check_program("claude", Some(PathBuf::from(p))).unwrap_err().to_string();
            assert!(e.contains("batch file") && e.contains("claude.exe") && e.contains("claude_path"), "{e}");
        }
        let ok = check_program("claude", Some(PathBuf::from(r"C:\x\claude.exe"))).unwrap();
        assert_eq!(ok, PathBuf::from(r"C:\x\claude.exe"));
        let e = check_program("claude", None).unwrap_err().to_string();
        assert!(e.contains("claude_path") && e.contains("cannot find"), "{e}");
    }
    #[test]
    fn auto_paths() {
        assert!(is_auto_path("") && is_auto_path(" claude ") && is_auto_path("Claude"));
        assert!(!is_auto_path(r"C:\x\claude.exe"));
    }
    #[test]
    fn newest_version_compares_numerically() {
        let e = vec![("2.1.99".to_string(), 'a'), ("2.1.335".to_string(), 'b'), ("latest".to_string(), 'c'), ("2.0.400".to_string(), 'd')];
        assert_eq!(newest_version(e), Some('b'));
        assert_eq!(newest_version(Vec::<(String, char)>::new()), None);
    }
    #[test]
    fn explicit_missing_path_is_reported() {
        let e = locate_claude(r"Z:\nope\claude.exe").unwrap_err().to_string();
        assert!(e.contains("claude_path"), "{e}");
    }
    #[test]
    fn spawn_missing_workdir_names_workdir() {
        let e = spawn("cmd", Path::new("Z:\\no\\such\\dir-xyz"), vec![], || {}).err().unwrap();
        let e = e.to_string();
        assert!(e.contains("workdir") && !e.contains("claude_path"), "{e}");
    }
    #[test]
    fn hook_settings_shape() {
        let v: Value = serde_json::from_str(&hook_settings_json(Path::new("C:\\a\\b.exe"))).unwrap();
        let h = &v["hooks"]["PreToolUse"][0];
        assert_eq!(h["matcher"], "*");
        assert_eq!(h["hooks"][0]["type"], "command");
        assert_eq!(h["hooks"][0]["timeout"], 300);
        assert_eq!(h["hooks"][0]["command"], "\"C:\\a\\b.exe\" --hook");
    }
    #[test]
    fn hook_settings_quotes_unicode_path() {
        let p = Path::new("C:\\Users\\me\\작업 폴더\\pipclaw.exe");
        let v: Value = serde_json::from_str(&hook_settings_json(p)).unwrap();
        assert_eq!(
            v["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "\"C:\\Users\\me\\작업 폴더\\pipclaw.exe\" --hook"
        );
    }
    #[test]
    fn extracts_session_id_from_init() {
        let l = parse_line(r#"{"type":"system","subtype":"init","session_id":"abc-123"}"#);
        assert_eq!(l.session_id.as_deref(), Some("abc-123"));
        assert!(l.items.is_empty());
    }
    #[test]
    fn summarizes_tool_use() {
        let l = parse_line(r#"{"type":"assistant","session_id":"s","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"ls -la"}}]}}"#);
        assert_eq!(l.items, vec![Item::Tool { name: "Bash".into(), detail: "ls -la".into() }]);
    }
    #[test]
    fn summarizes_text_and_joins_multiple() {
        let l = parse_line(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hello"},{"type":"tool_use","name":"Read","input":{"file_path":"a.rs"}}]}}"#);
        assert_eq!(
            l.items,
            vec![Item::Text("hello".into()), Item::Tool { name: "Read".into(), detail: "a.rs".into() }]
        );
    }
    #[test]
    fn tool_use_without_known_key_shows_input_json() {
        let l = parse_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"X","input":{"foo":1}}]}}"#);
        assert_eq!(l.items, vec![Item::Tool { name: "X".into(), detail: r#"{"foo":1}"#.into() }]);
    }
    #[test]
    fn result_line() {
        let l = parse_line(
            r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":12345,"num_turns":3,"total_cost_usd":0.0421,"result":"done","session_id":"s"}"#,
        );
        let Item::Result { text, meta, is_error } = &l.items[0] else { panic!("{l:?}") };
        assert_eq!((text.as_str(), *is_error), ("done", false));
        assert_eq!(meta.summary(), "12.3s · 3 turns · $0.042");
        assert!(l.is_result);
        assert_eq!(l.session_id.as_deref(), Some("s"));
    }
    #[test]
    fn ignores_user_lines() {
        let l = parse_line(r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#);
        assert!(l.items.is_empty());
        assert!(!l.is_result);
    }
    #[test]
    fn pc_tools_get_friendly_labels() {
        let l = parse_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__pc__click","input":{"x":512.4,"y":300,"double":true}}]}}"#);
        assert_eq!(l.items, vec![Item::Tool { name: "Click".into(), detail: "(512, 300) double".into() }]);
        let l = parse_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__pc__type","input":{"text":"안녕 hello"}}]}}"#);
        assert_eq!(l.items, vec![Item::Tool { name: "Type".into(), detail: "안녕 hello".into() }]);
        let l = parse_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__pc__screenshot","input":{}}]}}"#);
        assert_eq!(l.items, vec![Item::Tool { name: "Screenshot".into(), detail: String::new() }]);
    }
    #[test]
    fn screenshot_results_become_images() {
        // "iVBORw==" is the base64 of the PNG signature's first bytes.
        for block in [
            r#"{"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw=="}}"#,
            r#"{"type":"image","mimeType":"image/png","data":"iVBORw=="}"#,
        ] {
            let line = format!(r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","content":[{block},{{"type":"text","text":"screen"}}]}}]}}}}"#);
            assert_eq!(parse_line(&line).items, vec![Item::Screenshot(vec![0x89, b'P', b'N', b'G'])]);
        }
    }
    #[test]
    fn tool_errors_are_shown() {
        let l = parse_line(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","is_error":true,"content":[{"type":"text","text":"The user blocked this action"}]}]}}"#,
        );
        assert_eq!(l.items, vec![Item::ToolError("The user blocked this action".into())]);
    }
    #[test]
    fn result_meta_summary_skips_unknowns() {
        assert_eq!(ResultMeta::default().summary(), "");
        assert_eq!(ResultMeta { turns: Some(1), ..Default::default() }.summary(), "1 turn");
    }
    #[test]
    fn invalid_json_shown_raw() {
        assert_eq!(parse_line("oops").items, vec![Item::Raw("oops".into())]);
    }
    #[test]
    fn truncates_korean_without_panic() {
        let s = "가".repeat(300);
        let t = truncate_chars(&s, 120);
        assert_eq!(t.chars().count(), 121);
        assert!(t.ends_with('…'));
        assert_eq!(truncate_chars("abc", 3), "abc");
    }
    #[test]
    fn diagnoses_common_failures() {
        let now = 1_000_000;
        assert_eq!(
            diagnose("Claude AI usage limit reached|1007200", now),
            Some(Problem::UsageLimit { resets_in: Some(7200) })
        );
        assert_eq!(diagnose("You've hit your limit · resets 3pm", now), Some(Problem::UsageLimit { resets_in: None }));
        assert_eq!(diagnose("API Error: 429 rate_limit_error", now), Some(Problem::UsageLimit { resets_in: None }));
        assert_eq!(diagnose("Invalid API key · Please run /login", now), Some(Problem::Auth));
        assert_eq!(diagnose("API Error: 529 {\"type\":\"overloaded_error\"}", now), Some(Problem::Overloaded));
        assert_eq!(diagnose("Error: connect ECONNREFUSED", now), Some(Problem::Network));
        assert_eq!(diagnose("The file was moved.", now), None);
        assert!(Problem::UsageLimit { resets_in: Some(3900) }.message().contains("1h 5m"));
    }
    #[test]
    fn detects_stale_session_error() {
        assert!(is_stale_session_error("Error: No conversation found with session ID: x"));
        assert!(is_stale_session_error("no CONVERSATION found"));
        assert!(!is_stale_session_error("network error"));
    }
    #[test]
    fn spawn_missing_binary_reports_claude_path() {
        let e = spawn("definitely-not-claude-xyz", Path::new("."), vec![], || {})
            .err()
            .unwrap();
        assert!(e.to_string().contains("claude_path"));
    }
    #[cfg(windows)]
    #[test]
    fn spawn_streams_lines_then_exited_last() {
        let h = spawn(
            "cmd",
            Path::new("."),
            vec!["/C".into(), "echo hello& echo oops 1>&2".into()],
            || {},
        )
        .unwrap();
        let mut events = Vec::new();
        loop {
            let ev = h.rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            let done = matches!(ev, RunEvent::Exited(_));
            events.push(ev);
            if done {
                break;
            }
        }
        assert!(h.rx.try_recv().is_err());
        assert!(events.iter().any(|e| matches!(e, RunEvent::Line(l) if l.items == vec![Item::Raw("hello".into())])));
        assert!(events.iter().any(|e| matches!(e, RunEvent::Stderr(s) if s.contains("oops"))));
        assert!(matches!(events.last(), Some(RunEvent::Exited(Some(0)))));
    }
    /// Spawn cmd -> ping, end the run with `end`, assert the whole tree is gone.
    #[cfg(windows)]
    fn assert_tree_dies(end: impl FnOnce(RunHandle) -> Option<RunHandle>) {
        use std::time::{Duration, Instant};
        let h = spawn("cmd", Path::new("."), vec!["/C".into(), "ping -n 30 127.0.0.1 >NUL".into()], || {}).unwrap();
        let g = h.group.as_ref().expect("job attached");
        // Wait for ping itself (the job also holds conhost), then open every
        // process in the tree so their exit can be observed after `end`.
        let start = Instant::now();
        let handles = loop {
            let handles: Vec<_> =
                crate::platform::group_pids(g).into_iter().filter_map(crate::platform::open_for_wait).collect();
            let has_ping = handles.iter().any(|h| crate::platform::process_image(h).to_lowercase().ends_with(r"\ping.exe"));
            if has_ping {
                break handles;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "grandchild ping never started");
            std::thread::sleep(Duration::from_millis(50));
        };
        let kept = end(h);
        for hd in &handles {
            assert!(crate::platform::wait_exited(hd, 5000), "a process in the tree survived");
        }
        drop(kept);
    }
    #[cfg(windows)]
    #[test]
    fn kill_takes_down_grandchildren() {
        // Handle kept alive: only `kill` itself can end the tree.
        assert_tree_dies(|h| {
            h.kill();
            Some(h)
        });
    }
    #[cfg(windows)]
    #[test]
    fn dropping_running_handle_takes_down_grandchildren() {
        assert_tree_dies(|h| {
            drop(h);
            None
        });
    }
}
