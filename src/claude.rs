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
    /// The task, given on the command line. `None` keeps claude running and
    /// reads prompts from stdin (`RunHandle::send`), one turn per prompt.
    pub prompt: Option<&'a str>,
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
/// Without a prompt, `--input-format stream-json` makes claude wait for
/// prompts on stdin instead.
pub fn build_args(r: &RunArgs) -> Vec<String> {
    // `--thinking-display summarized`: without it Claude Code asks the API to
    // omit thinking text in print mode, and only empty thinking blocks arrive.
    let mut a: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose", "--thinking-display", "summarized"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if r.prompt.is_none() {
        a.extend(["--input-format".to_string(), "stream-json".to_string()]);
    }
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
    if let Some(p) = r.prompt {
        a.push("--".to_string());
        a.push(p.to_string());
    }
    a
}

/// The stream-json control request that stops the current turn.
pub fn interrupt_request() -> String {
    serde_json::json!({"type": "control_request", "request_id": "pipclaw-stop", "request": {"subtype": "interrupt"}}).to_string()
}

/// One prompt as a stream-json input line (without the newline).
pub fn user_message(prompt: &str) -> String {
    serde_json::json!({"type": "user", "message": {"role": "user", "content": prompt}}).to_string()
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
    /// Something claude is doing on its own, e.g. compacting the conversation.
    Status(String),
    /// A file Claude wrote, edited or shared: what it did and the full path.
    File { verb: String, path: String },
    /// A web page a tool made, e.g. a published artifact.
    Link { label: String, url: String },
}

/// Files a tool call writes or shares, with the verb to show.
fn file_tool(tool: &str, input: &Value) -> Option<(&'static str, Vec<String>)> {
    let one = |k: &str| input.get(k).and_then(Value::as_str).map(|s| vec![s.to_string()]);
    let (verb, paths) = match tool {
        "Write" => ("Write", one("file_path")?),
        "Edit" | "MultiEdit" => ("Edit", one("file_path")?),
        "NotebookEdit" => ("Edit", one("notebook_path")?),
        "SendUserFile" => (
            "Shared",
            input.get("files")?.as_array()?.iter().filter_map(Value::as_str).map(String::from).collect(),
        ),
        _ => return None,
    };
    let paths: Vec<String> = paths.into_iter().filter(|p| !p.trim().is_empty()).collect();
    (!paths.is_empty()).then_some((verb, paths))
}

/// claude's own words for a turn or tool the user stopped.
pub fn is_stop_notice(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("The user doesn't want to proceed with this tool use") || t.starts_with("[Request interrupted by user")
}

/// claude.ai pages a tool result points to (artifacts), in order, once each.
fn artifact_links(text: &str) -> Vec<String> {
    static URL: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"https://claude\.ai/[^\s"'<>()\[\]`]*artifact[^\s"'<>()\[\]`]*"#).unwrap());
    let mut out: Vec<String> = Vec::new();
    for m in URL.find_iter(text) {
        let u = m.as_str().trim_end_matches(['.', ',', ';', ':']).to_string();
        if !out.contains(&u) {
            out.push(u);
        }
    }
    out
}

pub const COMPACTING: &str = "Compacting the conversation…";
pub const COMPACTED: &str = "Conversation compacted to fit; it continues as before";
pub const COMPACT_FAILED: &str = "The conversation could not be compacted";

/// Friendly label and detail for our own `mcp__pc__*` tools.
fn pc_tool(tool: &str, input: &Value) -> Option<(String, String)> {
    let tool = tool.strip_prefix("mcp__pc__")?;
    let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let n = |k: &str| input.get(k).and_then(Value::as_f64).map(|v| format!("{v:.0}")).unwrap_or_else(|| "?".into());
    let at = || match input.get("element").and_then(Value::as_u64) {
        Some(e) => format!("#{e}"),
        None if input.get("x").is_some() => format!("({}, {})", n("x"), n("y")),
        None => String::new(),
    };
    let (label, detail) = match tool {
        "screenshot" => ("Screenshot", String::new()),
        "screens" => ("Displays", String::new()),
        "zoom" => ("Zoom", format!("({}, {}) {}×{}", n("x"), n("y"), n("width"), n("height"))),
        "wait_for_change" => (
            "Wait for change",
            input.get("timeout_ms").and_then(Value::as_f64).map(|ms| format!("up to {}s", (ms / 1000.0 * 10.0).round() / 10.0)).unwrap_or_default(),
        ),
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
        "elements" => ("Controls", [s("window"), s("filter")].into_iter().filter(|v| !v.is_empty()).collect::<Vec<_>>().join(" · ")),
        "batch" => {
            let steps = input.get("steps").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
            let names: Vec<&str> = steps.iter().filter_map(|st| st.get("action").and_then(Value::as_str)).collect();
            ("Steps", truncate_chars(&names.join(" → "), 80))
        }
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
    /// Plan usage limits, when the line reports them.
    pub limits: Option<Vec<crate::limits::Window>>,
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
    parse_value(&v)
}

/// `parse_line` for a line that is parsed already.
pub fn parse_value(v: &Value) -> LineInfo {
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
                            // Never cut: this is what Claude said, and a reopened conversation
                            // shows its answers from these lines.
                            info.items.push(Item::Text(t.trim().to_string()));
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
                        if let Some((verb, paths)) = file_tool(name, &input) {
                            for path in paths {
                                info.items.push(Item::File { verb: verb.into(), path });
                            }
                            continue;
                        }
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
                    let text = tool_result_text(item);
                    // What claude says about a tool the user stopped is not an
                    // error; the log says "Stopped" instead.
                    if !is_stop_notice(&text) {
                        info.items.push(Item::ToolError(truncate_chars(text.trim(), 200)));
                    }
                } else if let Some(png) =
                    item.get("content").and_then(Value::as_array).into_iter().flatten().find_map(image_block)
                {
                    info.items.push(Item::Screenshot(png));
                } else {
                    for url in artifact_links(&tool_result_text(item)) {
                        info.items.push(Item::Link { label: "Artifact".into(), url });
                    }
                }
            }
        }
        Some("rate_limit_event") => {
            let windows = v.get("rate_limit_info").map(crate::limits::parse).unwrap_or_default();
            if !windows.is_empty() {
                info.limits = Some(windows);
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
        // A long conversation is summarized by claude to fit; the stream says
        // when that starts ("status") and when it is done (the boundary, also
        // written to the transcript).
        Some("system") => match v.get("subtype").and_then(Value::as_str) {
            Some("status") if v.get("status").and_then(Value::as_str) == Some("compacting") => {
                info.items.push(Item::Status(COMPACTING.into()));
            }
            Some("status") if v.get("compact_result").and_then(Value::as_str).is_some_and(|r| r != "success") => {
                info.items.push(Item::Status(COMPACT_FAILED.into()));
            }
            Some("compact_boundary") => info.items.push(Item::Status(COMPACTED.into())),
            _ => {}
        },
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
    /// Prompt input of a claude started without a prompt.
    stdin: Mutex<Option<std::process::ChildStdin>>,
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

    /// Hand claude the next prompt (claude started without one).
    pub fn send(&self, prompt: &str) -> anyhow::Result<()> {
        use std::io::Write;
        let mut guard = self.stdin.lock().map_err(|_| anyhow::anyhow!("claude's input is unavailable"))?;
        let stdin = guard.as_mut().ok_or_else(|| anyhow::anyhow!("this claude takes no further prompts"))?;
        writeln!(stdin, "{}", user_message(prompt))
            .and_then(|_| stdin.flush())
            .map_err(|e| anyhow::anyhow!("claude stopped taking prompts: {e}"))
    }

    /// Ask claude to stop the current turn. It answers with an error result
    /// and waits for the next prompt; what it opened stays open.
    pub fn interrupt(&self) -> anyhow::Result<()> {
        use std::io::Write;
        let mut guard = self.stdin.lock().map_err(|_| anyhow::anyhow!("claude's input is unavailable"))?;
        let stdin = guard.as_mut().ok_or_else(|| anyhow::anyhow!("this claude takes no requests"))?;
        writeln!(stdin, "{}", interrupt_request()).and_then(|_| stdin.flush()).map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// Close claude's prompt input; it ends after the current turn.
    pub fn close_input(&self) {
        if let Ok(mut s) = self.stdin.lock() {
            s.take();
        }
    }

    /// Whether claude has exited.
    pub fn exited(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
            || self.child.lock().ok().and_then(|mut c| c.try_wait().ok().flatten()).is_some()
    }

    /// Let an idle claude go: it ends on its own once its input closes, and
    /// what it opened on purpose (an app, a document) stays open. Killed if
    /// it has not ended after a while.
    pub fn let_go(self) {
        if let Some(g) = &self.group {
            platform::group_release(g);
        }
        self.close_input();
        self.finished.store(true, Ordering::SeqCst); // Drop must not kill the tree now
        let child = self.child.clone();
        std::thread::spawn(move || {
            for _ in 0..100 {
                if child.lock().ok().and_then(|mut c| c.try_wait().ok().flatten()).is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if let Ok(mut c) = child.lock() {
                let _ = c.kill();
            }
        });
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

/// A full path (not a bare program name) to a file that isn't there.
fn is_missing_file_path(claude_path: &str) -> bool {
    let p = Path::new(claude_path.trim());
    p.components().count() > 1 && !p.exists()
}

/// Find the claude CLI. An explicit `claude_path` is used as given. Otherwise:
/// `claude` on PATH (not an npm batch shim), then the native installer's
/// location, then the copy bundled with Claude Desktop (newest version, so
/// Desktop updates are followed automatically).
pub fn locate_claude(claude_path: &str) -> anyhow::Result<PathBuf> {
    if !is_auto_path(claude_path) {
        let chosen = check_program(claude_path, platform::resolve_program(claude_path).filter(|p| p.is_file()));
        // A path picked earlier disappears when Claude Desktop updates (the
        // version is in its folder name): use the current claude instead.
        return match chosen {
            Err(e) if is_missing_file_path(claude_path) => locate_claude("").map_err(|_| e),
            other => other,
        };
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
        None => anyhow::bail!("cannot find claude. {INSTALL_HINT} If it is somewhere else, set the path in the settings"),
    }
}

/// How to get Claude Code on this system.
#[cfg(windows)]
const INSTALL_HINT: &str = "Install Claude Desktop, or install Claude Code with `irm https://claude.ai/install.ps1 | iex` in PowerShell.";
#[cfg(not(windows))]
const INSTALL_HINT: &str = "Install Claude Code with `curl -fsSL https://claude.ai/install.sh | bash` in a terminal.";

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
    // Without a prompt argument, prompts arrive on stdin.
    let takes_input = args.iter().any(|a| a == "--input-format");
    spawn_with(&program, workdir, args, takes_input, notify)
}

fn spawn_with(
    program: &Path,
    workdir: &Path,
    args: Vec<String>,
    takes_input: bool,
    notify: impl Fn() + Send + Sync + 'static,
) -> anyhow::Result<RunHandle> {
    let mut cmd = Command::new(program);
    // Launched from inside another Claude Code session, the child would think
    // it is nested; it is a session of its own.
    cmd.env_remove("CLAUDECODE");
    cmd.args(&args)
        .current_dir(workdir)
        .stdin(if takes_input { Stdio::piped() } else { Stdio::null() })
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
    let stdin = Mutex::new(child.stdin.take());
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

    Ok(RunHandle { rx, child, stdin, group, finished })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn args_new_session() {
        assert_eq!(
            build_args(&RunArgs { prompt: Some("hi"), ..Default::default() }),
            vec!["-p", "--output-format", "stream-json", "--verbose", "--thinking-display", "summarized", "--", "hi"]
        );
    }
    #[test]
    fn args_full() {
        let extra = vec!["--effort".to_string(), "high".to_string()];
        let a = build_args(&RunArgs {
            prompt: Some("hi"),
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
    fn args_without_prompt_read_prompts_from_stdin() {
        let a = build_args(&RunArgs { prompt: None, resume: Some("s1"), ..Default::default() });
        assert_eq!(&a[6..], &["--input-format", "stream-json", "--resume", "s1"]);
        assert!(!a.contains(&"--".to_string()));
        let m: Value = serde_json::from_str(&user_message("줄1\n\"따옴표\"")).unwrap();
        assert_eq!(m["type"], "user");
        assert_eq!(m["message"]["role"], "user");
        assert_eq!(m["message"]["content"], "줄1\n\"따옴표\"");
        assert!(!user_message("a\nb").contains('\n'), "one line per prompt");
    }
    #[cfg(windows)]
    #[test]
    fn prompts_go_to_stdin_one_line_each() {
        // findstr echoes every non-empty input line, like claude reading prompts.
        let h = spawn_with(Path::new("findstr"), Path::new("."), vec!["/R".into(), ".".into()], true, || {}).unwrap();
        h.send("첫 번째").unwrap();
        h.send("second
line").unwrap();
        h.close_input();
        let mut lines = 0;
        loop {
            match h.rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap() {
                RunEvent::Line(_) => lines += 1,
                RunEvent::Exited(code) => {
                    assert_eq!(code, Some(0));
                    break;
                }
                RunEvent::Stderr(e) => panic!("{e}"),
            }
        }
        assert_eq!(lines, 2, "one line per prompt, newlines inside stay escaped");
        assert!(h.exited());
        assert!(h.send("too late").is_err());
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
        let a = build_args(&RunArgs { prompt: Some("-rf 지워줘"), model: Some(" "), resume: Some("s1"), ..Default::default() });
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
    fn explicit_missing_program_name_is_reported() {
        let e = locate_claude("definitely-not-claude-xyz").unwrap_err().to_string();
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
        let l = parse_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__pc__click","input":{"element":7}}]}}"#);
        assert_eq!(l.items, vec![Item::Tool { name: "Click".into(), detail: "#7".into() }]);
        let l = parse_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__pc__batch","input":{"steps":[{"action":"click","x":1,"y":2},{"action":"type","text":"a"},{"action":"key","combo":"enter"}]}}]}}"#);
        assert_eq!(l.items, vec![Item::Tool { name: "Steps".into(), detail: "click → type → key".into() }]);
        let l = parse_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__pc__elements","input":{"filter":"save"}}]}}"#);
        assert_eq!(l.items, vec![Item::Tool { name: "Controls".into(), detail: "save".into() }]);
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
    #[test]
    fn usage_limits_in_the_stream_are_picked_up() {
        let l = parse_line(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","unifiedWindows":{"five_hour":{"utilization":0.5,"resetsAt":1797783600,"status":"allowed"},"seven_day":{"utilization":0.59,"resetsAt":1798243200,"status":"allowed"}}},"session_id":"s"}"#,
        );
        let w = l.limits.expect("limits");
        assert_eq!(w.len(), 2);
        assert_eq!((w[0].name.as_str(), w[0].used, w[0].resets_at), ("five_hour", 0.5, 1797783600));
        assert!(l.items.is_empty(), "nothing extra in the log");
    }

    #[test]
    fn a_stopped_tool_is_not_shown_as_an_error() {
        let stopped = parse_line(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","is_error":true,"content":"The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed."}]}}"#,
        );
        assert!(stopped.items.is_empty());
        let real = parse_line(r#"{"type":"user","message":{"content":[{"type":"tool_result","is_error":true,"content":"exit code 1"}]}}"#);
        assert_eq!(real.items, vec![Item::ToolError("exit code 1".into())]);
    }

    #[test]
    fn every_screen_tool_has_a_short_name() {
        let tool = |name: &str, input: &str| {
            let line = format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"mcp__pc__{name}","input":{input}}}]}}}}"#);
            parse_line(&line).items
        };
        assert_eq!(tool("wait_for_change", r#"{"timeout_ms":4000}"#), vec![Item::Tool { name: "Wait for change".into(), detail: "up to 4s".into() }]);
        assert_eq!(tool("zoom", r#"{"x":10,"y":20,"width":300,"height":200}"#), vec![Item::Tool { name: "Zoom".into(), detail: "(10, 20) 300×200".into() }]);
        assert_eq!(tool("screens", "{}"), vec![Item::Tool { name: "Displays".into(), detail: String::new() }]);
    }

    #[test]
    fn written_and_shared_files_become_file_rows() {
        let l = parse_line(
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{"file_path":"C:\\work\\보고서.md","content":"x"}}]}}"#,
        );
        assert_eq!(l.items, vec![Item::File { verb: "Write".into(), path: r"C:\work\보고서.md".into() }]);
        let l = parse_line(
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"SendUserFile","input":{"files":["C:/a/chart.png","C:/a/data.xlsx"],"status":"normal"}}]}}"#,
        );
        assert_eq!(
            l.items,
            vec![
                Item::File { verb: "Shared".into(), path: "C:/a/chart.png".into() },
                Item::File { verb: "Shared".into(), path: "C:/a/data.xlsx".into() },
            ]
        );
        // Without a path it stays an ordinary tool row.
        let l = parse_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{}}]}}"#);
        assert!(matches!(l.items[..], [Item::Tool { .. }]));
    }

    #[test]
    fn artifact_addresses_in_tool_results_become_links() {
        let l = parse_line(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":[{"type":"text","text":"Published. URL: https://claude.ai/artifact/0f1e2d3c-aaaa. Again: https://claude.ai/artifact/0f1e2d3c-aaaa"}]}]}}"#,
        );
        assert_eq!(l.items, vec![Item::Link { label: "Artifact".into(), url: "https://claude.ai/artifact/0f1e2d3c-aaaa".into() }]);
        let plain = parse_line(r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"see https://claude.ai/settings"}]}}"#);
        assert!(plain.items.is_empty(), "other claude.ai pages are not artifacts");
    }

    #[test]
    fn a_chosen_path_that_is_gone_falls_back_to_finding_claude() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("claude-code").join("2.1.335").join("b4d854cb6e07").join("claude.exe");
        let gone = gone.to_string_lossy();
        // Same as leaving the setting empty, whether or not claude is installed here.
        assert_eq!(locate_claude(&gone).ok(), locate_claude("").ok());
        if locate_claude("").is_err() {
            assert!(locate_claude(&gone).unwrap_err().to_string().contains("2.1.335"), "the error names the chosen path");
        }
        // A file that exists is used as given, even if it is not the newest.
        let there = dir.path().join("my-claude.exe");
        std::fs::write(&there, b"").unwrap();
        assert_eq!(locate_claude(&there.to_string_lossy()).unwrap(), there);
    }

    #[test]
    fn compaction_in_the_stream_is_reported() {
        let start = parse_line(r#"{"type":"system","subtype":"status","status":"compacting","session_id":"s"}"#);
        assert_eq!(start.items, vec![Item::Status(COMPACTING.into())]);
        let done = parse_line(
            r#"{"type":"system","subtype":"compact_boundary","session_id":"s","compact_metadata":{"trigger":"auto","pre_tokens":180000}}"#,
        );
        assert_eq!(done.items, vec![Item::Status(COMPACTED.into())]);
        assert_eq!(done.session_id.as_deref(), Some("s"));
        // Other system lines (init, status cleared) show nothing.
        assert!(parse_line(r#"{"type":"system","subtype":"init","session_id":"s"}"#).items.is_empty());
        assert!(parse_line(r#"{"type":"system","subtype":"status","status":null}"#).items.is_empty());
        assert!(parse_line(r#"{"type":"system","subtype":"status","status":null,"compact_result":"success"}"#).items.is_empty());
        let failed = parse_line(r#"{"type":"system","subtype":"status","status":null,"compact_result":"failed"}"#);
        assert_eq!(failed.items, vec![Item::Status(COMPACT_FAILED.into())]);
        // The summary claude feeds itself afterwards is not shown.
        assert!(parse_line(r#"{"type":"user","message":{"role":"user","content":"This session is being continued from a previous conversation"},"session_id":"s"}"#).items.is_empty());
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
