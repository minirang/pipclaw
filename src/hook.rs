//! `--hook` mode: Claude Code PreToolUse hook. Reads the hook JSON from stdin
//! and always writes exactly one decision JSON to stdout (fail-closed).

use std::io::{Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde_json::Value;

use crate::claude::truncate_chars;
use crate::config::Config;
use crate::ipc::{self, ConnectError, Decision, NoAnswer, Request, Response};
use crate::platform;
use crate::policy::{Policy, Verdict, match_text};

/// Claude Code kills the hook at 300s and then lets the tool run (fail-open),
/// so the approval wait must always end well before that. The budget is
/// measured from `hook_main` start, not process start (startup was seen to
/// take ~6s on a freshly built exe), hence the wide margin.
const MAX_APPROVAL_SECS: u64 = 280;
/// Upper bound for the best-effort block notification.
const NOTIFY_TIMEOUT: Duration = ipc::NOTIFY_TIMEOUT;

/// Hard cap on the whole hook process (> MAX_APPROVAL_SECS + notify, < 300s).
const WATCHDOG: Duration = Duration::from_secs(285);

const ERROR_PREFIX: &str = "Blocked because the security hook failed: ";

pub fn output_json(decision: Decision, reason: &str) -> String {
    let decision = match decision {
        Decision::Allow => "allow",
        Decision::Deny => "deny",
    };
    serde_json::json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": decision,
        "permissionDecisionReason": reason,
    }})
    .to_string()
}

/// Run `decide`, turning a panic into a deny. Returns the output JSON.
fn guarded(decide: impl FnOnce() -> (Decision, String)) -> String {
    let (d, r) = catch_unwind(AssertUnwindSafe(decide))
        .unwrap_or_else(|_| (Decision::Deny, format!("{ERROR_PREFIX}panic")));
    output_json(d, &r)
}

/// Text shown in the approval panel: the match text without the tool name
/// (and without the description, which is shown on its own).
fn summary(tool_name: &str, tool_input: &Value) -> String {
    let mut input = tool_input.clone();
    if let Some(m) = input.as_object_mut() {
        m.remove("description");
    }
    let text = match_text(tool_name, &input);
    let rest = text.strip_prefix(tool_name).unwrap_or(&text).trim_start();
    truncate_chars(rest, 300)
}

/// The tool's own short description of the action (Bash and PowerShell
/// carry one), for the approval panel.
fn purpose(tool_input: &Value) -> String {
    let d = tool_input.get("description").and_then(Value::as_str).unwrap_or("");
    truncate_chars(&d.split_whitespace().collect::<Vec<_>>().join(" "), 120)
}

fn request_id() -> u64 {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    (nanos as u64) ^ (u64::from(std::process::id()) << 32)
}

/// How long an approval may wait: the configured value clamped below
/// Claude Code's own hook timeout.
pub fn approval_timeout(cfg: &crate::config::SecurityConfig) -> Duration {
    Duration::from_secs(cfg.approval_timeout_secs.clamp(1, MAX_APPROVAL_SECS))
}

fn ask(socket: &str, tool_name: &str, tool_input: &Value, rule: String, cfg: &Config) -> (Decision, String) {
    let dm = &cfg.security.deny_message;
    let id = request_id();
    let req = Request::Approval {
        id,
        tool_name: tool_name.to_string(),
        summary: summary(tool_name, tool_input),
        matched_rule: rule,
        purpose: purpose(tool_input),
    };
    match ipc::request(socket, &req, approval_timeout(&cfg.security)) {
        Ok(Response::Decision { id: rid, decision }) if rid == id => match decision {
            Decision::Allow => (Decision::Allow, String::new()),
            Decision::Deny => (Decision::Deny, dm.clone()),
        },
        Ok(_) => (Decision::Deny, format!("Blocked because the approval answer was invalid. {dm}")),
        Err(e) if e.downcast_ref::<ConnectError>().is_some() => (
            Decision::Deny,
            format!("Blocked because the approval window (pipclaw) is not running. {dm}"),
        ),
        Err(e) if e.downcast_ref::<NoAnswer>() == Some(&NoAnswer::Closed) => (
            Decision::Deny,
            format!("Blocked because the approval window closed before the user answered. {dm}"),
        ),
        Err(_) => (Decision::Deny, format!("Blocked because the user did not answer in time. {dm}")),
    }
}

fn evaluate(raw: &str) -> anyhow::Result<(Decision, String)> {
    let v: Value = serde_json::from_str(raw).context("hook input is not valid JSON")?;
    let tool_name = v.get("tool_name").and_then(Value::as_str).context("hook input has no tool_name")?;
    let tool_input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    // Loaded fresh on every call so config edits apply immediately.
    let cfg = Config::load()?;
    let policy = Policy::new(&cfg.security)?;
    let socket = platform::socket_name();
    Ok(match policy.evaluate(tool_name, &tool_input) {
        Verdict::Allow => (Decision::Allow, String::new()),
        Verdict::Block(rule) => {
            // Bounded so a stuck GUI cannot stall the hook.
            ipc::notify_bounded(&socket, Request::Notify { text: format!("Blocked: {tool_name} ({rule})") }, NOTIFY_TIMEOUT);
            (Decision::Deny, cfg.security.deny_message.clone())
        }
        Verdict::Ask(rule) => ask(&socket, tool_name, &tool_input, rule, &cfg),
    })
}

/// Hook entry point. Never panics or propagates errors; always writes exactly
/// one JSON line to `stdout`. Anything unexpected is a deny.
pub fn run_hook(mut stdin: impl Read, mut stdout: impl Write) {
    let json = guarded(move || {
        let mut raw = String::new();
        let res = stdin
            .read_to_string(&mut raw)
            .context("could not read the hook input")
            .and_then(|_| evaluate(&raw));
        res.unwrap_or_else(|e| (Decision::Deny, format!("{ERROR_PREFIX}{e:#}")))
    });
    let _ = writeln!(stdout, "{json}");
    let _ = stdout.flush();
}

/// Process entry for `--hook`: runs [`run_hook`] under a watchdog so that even
/// a stuck stdin or IPC call yields a deny before Claude Code's 300s hook
/// timeout (which would let the tool run). Exactly one JSON line is printed.
pub fn hook_main() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static PRINTED: AtomicBool = AtomicBool::new(false);
    fn emit(line: &str) {
        if !PRINTED.swap(true, Ordering::SeqCst) {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(line.as_bytes());
            let _ = out.flush();
        }
    }
    std::thread::spawn(|| {
        std::thread::sleep(WATCHDOG);
        let reason = format!("{ERROR_PREFIX}the hook took too long");
        emit(&format!("{}\n", output_json(Decision::Deny, &reason)));
        std::process::exit(0);
    });
    let mut buf = Vec::new();
    run_hook(std::io::stdin().lock(), &mut buf);
    emit(&String::from_utf8_lossy(&buf));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn time_budget_stays_well_under_claude_hook_timeout() {
        let mut c = crate::config::SecurityConfig::default();
        c.approval_timeout_secs = 1000;
        assert_eq!(approval_timeout(&c), Duration::from_secs(280));
        c.approval_timeout_secs = 0;
        assert_eq!(approval_timeout(&c), Duration::from_secs(1));
        assert!(WATCHDOG > Duration::from_secs(MAX_APPROVAL_SECS) + NOTIFY_TIMEOUT);
        assert!(WATCHDOG <= Duration::from_secs(285));
    }

    #[test]
    fn output_json_shape() {
        let v = parse(&output_json(Decision::Deny, "r"));
        let o = &v["hookSpecificOutput"];
        assert_eq!(o["hookEventName"], "PreToolUse");
        assert_eq!(o["permissionDecision"], "deny");
        assert_eq!(o["permissionDecisionReason"], "r");
        let v = parse(&output_json(Decision::Allow, ""));
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "allow");
    }

    #[test]
    fn panic_becomes_deny() {
        let v = parse(&guarded(|| panic!("boom")));
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(
            v["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().contains("security hook failed")
        );
    }

    #[test]
    fn garbage_stdin_writes_single_deny_line() {
        let mut out = Vec::new();
        run_hook(&b"not json"[..], &mut out);
        let s = String::from_utf8(out).unwrap();
        assert_eq!(s.lines().count(), 1);
        let v = parse(s.trim());
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(
            v["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .starts_with("Blocked because the security hook failed: ")
        );
    }

    #[test]
    fn summary_strips_tool_name() {
        assert_eq!(summary("Bash", &json!({"command": "rm a.txt"})), "rm a.txt");
        // The description is shown apart, not mixed into the command.
        let input = json!({"command": "rm a.txt", "description": "임시 파일   삭제
"});
        assert_eq!(summary("Bash", &input), "rm a.txt");
        assert_eq!(purpose(&input), "임시 파일 삭제");
        assert_eq!(purpose(&json!({"file_path": "a"})), "");
        assert_eq!(summary("Bash", &json!({"command": "가".repeat(400)})).chars().count(), 301);
    }
}
