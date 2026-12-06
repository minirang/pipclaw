//! `pipclaw --action` as a subprocess. Only paths that exit before any
//! input synthesis are exercised: these tests must never touch the real desktop.

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use pipclaw::ipc::{self, Decision, Request, Response};

static N: AtomicU32 = AtomicU32::new(0);

fn uniq_socket() -> String {
    format!("mca-actiontest-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst))
}

fn run(socket: &str, args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_pipclaw"))
        .arg("--action")
        .args(args)
        .env("PIPCLAW_SOCKET", socket)
        .output()
        .unwrap();
    (
        o.status.code().unwrap(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

#[test]
fn action_refused_while_approval_pending() {
    let sock = uniq_socket();
    ipc::serve(&sock, |r| match r {
        Request::ActionCheck => Some(Response::ActionCheck { allowed: false }),
        _ => None,
    })
    .unwrap();
    let (code, out, err) = run(&sock, &["move", "10", "10"]);
    assert_eq!(code, 3, "stderr: {err}");
    assert!(out.is_empty());
    assert!(err.contains("not allowed while an approval is pending"), "{err}");
}

#[test]
fn action_refused_on_unexpected_reply() {
    let sock = uniq_socket();
    ipc::serve(&sock, |r| match r {
        Request::ActionCheck => Some(Response::Decision { id: 0, decision: Decision::Allow }),
        _ => None,
    })
    .unwrap();
    // `type ""` synthesizes nothing even if the check were wrongly passed.
    let (code, out, err) = run(&sock, &["type", ""]);
    assert_eq!(code, 3, "stdout: {out} stderr: {err}");
    assert!(out.is_empty());
    assert!(err.contains("not allowed while an approval is pending"), "{err}");
}

#[test]
fn action_bad_combo_exit_1() {
    let (code, _, err) = run(&uniq_socket(), &["key", "foo+x"]);
    assert_eq!(code, 1, "stderr: {err}");
    assert!(!err.is_empty());
}

#[test]
fn action_stt_empty_whisper_cmd_exit_1() {
    let cfg = tempfile::tempdir().unwrap();
    // Default config has an empty whisper_cmd; this must fail before any recording.
    let o = Command::new(env!("CARGO_BIN_EXE_pipclaw"))
        .args(["--action", "stt", "--seconds", "1"])
        .env("PIPCLAW_SOCKET", uniq_socket())
        .env("PIPCLAW_CONFIG_DIR", cfg.path())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "stderr: {err}");
    assert!(o.stdout.is_empty());
    assert!(err.contains("whisper_cmd"), "{err}");
}
