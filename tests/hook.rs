//! End-to-end tests of `pipclaw --hook` as a subprocess.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use pipclaw::config::Config;
use pipclaw::ipc::{self, Decision, Request, Response};
use serde_json::{Value, json};

static N: AtomicU32 = AtomicU32::new(0);

fn uniq_socket() -> String {
    format!("mca-hooktest-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst))
}

struct Out {
    decision: String,
    reason: String,
    elapsed: Duration,
}

fn run_hook(stdin: &str, cfg_dir: &Path, socket: &str) -> Out {
    let t = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pipclaw"))
        .arg("--hook")
        .env("PIPCLAW_CONFIG_DIR", cfg_dir)
        .env("PIPCLAW_SOCKET", socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let elapsed = t.elapsed();
    assert_eq!(out.status.code(), Some(0));
    let s = String::from_utf8(out.stdout).unwrap();
    assert_eq!(s.trim().lines().count(), 1, "exactly one JSON line: {s:?}");
    let v: Value = serde_json::from_str(s.trim()).unwrap();
    let o = &v["hookSpecificOutput"];
    assert_eq!(o["hookEventName"], "PreToolUse");
    Out {
        decision: o["permissionDecision"].as_str().unwrap().to_string(),
        reason: o["permissionDecisionReason"].as_str().unwrap().to_string(),
        elapsed,
    }
}

fn bash(cmd: &str) -> String {
    json!({"session_id": "s", "hook_event_name": "PreToolUse",
           "tool_name": "Bash", "tool_input": {"command": cmd}})
    .to_string()
}

fn cfg_with_timeout(secs: u64) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Config::default();
    c.security.approval_timeout_secs = secs;
    c.save_to(&dir.path().join("config.toml")).unwrap();
    dir
}

fn deny_message() -> String {
    Config::default().security.deny_message
}

#[test]
fn allow_normal_command() {
    let dir = tempfile::tempdir().unwrap();
    let o = run_hook(&bash("ls"), dir.path(), &uniq_socket());
    assert_eq!(o.decision, "allow");
    assert_eq!(o.reason, "");
}

#[test]
fn block_returns_feedback() {
    let dir = tempfile::tempdir().unwrap();
    let o = run_hook(&bash("rm -rf /"), dir.path(), &uniq_socket());
    assert_eq!(o.decision, "deny");
    assert!(o.reason.contains("find a safer way"), "{}", o.reason);
}

#[test]
fn block_notifies_gui() {
    let dir = tempfile::tempdir().unwrap();
    let sock = uniq_socket();
    let (tx, rx) = std::sync::mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    ipc::serve(&sock, move |r| {
        let _ = tx.lock().unwrap().send(r);
        None
    })
    .unwrap();
    let o = run_hook(&bash("rm -rf /"), dir.path(), &sock);
    assert_eq!(o.decision, "deny");
    match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
        Request::Notify { text } => assert!(text.starts_with("Blocked: Bash ("), "{text}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn ask_without_gui_denies() {
    let dir = tempfile::tempdir().unwrap();
    let o = run_hook(&bash("git push --force"), dir.path(), &uniq_socket());
    assert_eq!(o.decision, "deny");
    assert!(o.reason.contains("approval window (pipclaw) is not running"), "{}", o.reason);
    assert!(o.reason.ends_with(&deny_message()));
}

fn answering_server(decision: Decision) -> String {
    let sock = uniq_socket();
    ipc::serve(&sock, move |r| match r {
        Request::Approval { id, tool_name, summary, matched_rule, .. } => {
            assert_eq!(tool_name, "Bash");
            assert_eq!(summary, "git push --force");
            assert!(!matched_rule.is_empty());
            Some(Response::Decision { id, decision })
        }
        _ => None,
    })
    .unwrap();
    sock
}

#[test]
fn ask_with_gui_allow() {
    let dir = tempfile::tempdir().unwrap();
    let o = run_hook(&bash("git push --force"), dir.path(), &answering_server(Decision::Allow));
    assert_eq!(o.decision, "allow");
}

#[test]
fn ask_with_gui_deny() {
    let dir = tempfile::tempdir().unwrap();
    let o = run_hook(&bash("git push --force"), dir.path(), &answering_server(Decision::Deny));
    assert_eq!(o.decision, "deny");
    assert_eq!(o.reason, deny_message());
}

#[test]
fn approval_carries_the_short_purpose_apart_from_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let sock = uniq_socket();
    ipc::serve(&sock, |r| match r {
        Request::Approval { id, summary, purpose, .. } => {
            let ok = summary == "git push --force" && purpose == "원격 저장소에 강제로 올리기";
            Some(Response::Decision { id, decision: if ok { Decision::Allow } else { Decision::Deny } })
        }
        _ => None,
    })
    .unwrap();
    let input = json!({"session_id": "s", "hook_event_name": "PreToolUse", "tool_name": "Bash",
                       "tool_input": {"command": "git push --force", "description": "원격 저장소에 강제로 올리기"}})
    .to_string();
    assert_eq!(run_hook(&input, dir.path(), &sock).decision, "allow", "the window got the purpose separately");
}

#[test]
fn ask_with_mismatched_id_denies() {
    let dir = tempfile::tempdir().unwrap();
    let sock = uniq_socket();
    ipc::serve(&sock, |r| match r {
        Request::Approval { id, .. } => {
            Some(Response::Decision { id: id.wrapping_add(1), decision: Decision::Allow })
        }
        _ => None,
    })
    .unwrap();
    let o = run_hook(&bash("git push --force"), dir.path(), &sock);
    assert_eq!(o.decision, "deny");
}

#[test]
fn ask_timeout_denies() {
    let dir = cfg_with_timeout(1);
    // Warm-up: the first launch of a freshly built exe can take seconds on
    // Windows (AV scan), which would be counted against the timing below.
    run_hook("warm-up", dir.path(), &uniq_socket());
    let sock = uniq_socket();
    ipc::serve(&sock, |_| {
        std::thread::sleep(Duration::from_secs(10));
        None
    })
    .unwrap();
    let o = run_hook(&bash("git push --force"), dir.path(), &sock);
    assert_eq!(o.decision, "deny");
    assert!(o.reason.contains("did not answer in time"), "{}", o.reason);
    assert!(o.elapsed < Duration::from_secs(3), "{:?}", o.elapsed);
}

#[test]
fn approval_window_closing_denies_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let sock = uniq_socket();
    // The GUI takes the request and goes away without answering.
    ipc::serve(&sock, |_| None).unwrap();
    let o = run_hook(&bash("git push --force"), dir.path(), &sock);
    assert_eq!(o.decision, "deny");
    assert!(o.reason.contains("approval window closed"), "{}", o.reason);
}

#[test]
fn garbage_stdin_denies() {
    let dir = tempfile::tempdir().unwrap();
    let o = run_hook("not json", dir.path(), &uniq_socket());
    assert_eq!(o.decision, "deny");
    assert!(o.reason.starts_with("Blocked because the security hook failed: "), "{}", o.reason);
}

#[test]
fn broken_config_denies() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), "[[[").unwrap();
    let o = run_hook(&bash("ls"), dir.path(), &uniq_socket());
    assert_eq!(o.decision, "deny");
    assert!(o.reason.starts_with("Blocked because the security hook failed: "), "{}", o.reason);
}

#[test]
fn invalid_regex_in_config_denies() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Config::default();
    c.security.ask.push("(unclosed".into());
    c.save_to(&dir.path().join("config.toml")).unwrap();
    let o = run_hook(&bash("ls"), dir.path(), &uniq_socket());
    assert_eq!(o.decision, "deny");
    assert!(o.reason.contains("(unclosed"), "{}", o.reason);
}
