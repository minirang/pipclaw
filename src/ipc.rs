//! Local-socket IPC: one JSON line per request, one JSON line per response.
//!
//! Fail-closed: the client treats connect failure, EOF and timeout as `Err`;
//! nothing in this module ever returns a default "allow".

use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Context;
use interprocess::local_socket::{
    GenericNamespaced, ListenerOptions, Stream, ToNsName, prelude::*,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Approval {
        id: u64,
        tool_name: String,
        summary: String,
        matched_rule: String,
        /// What the action is for, in a few words (the tool's `description`).
        #[serde(default)]
        purpose: String,
    },
    Notify {
        text: String,
    },
    ActionCheck,
    /// Hide (or show again) the PIP window around a screenshot, so Claude
    /// sees the desktop rather than our window.
    SetHidden {
        hidden: bool,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Decision { id: u64, decision: Decision },
    ActionCheck { allowed: bool },
    Ack,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Allow,
    Deny,
}

/// Maximum accepted size of a single request/response line.
const MAX_LINE: u64 = 1 << 20;

fn read_line_limited(reader: &mut impl BufRead) -> std::io::Result<Option<String>> {
    use std::io::Read;
    let mut line = String::new();
    let n = reader.take(MAX_LINE).read_line(&mut line)?;
    if n == 0 || !line.ends_with('\n') {
        return Ok(None);
    }
    Ok(Some(line))
}

/// Marker error: nothing is listening on the socket (as opposed to a timeout
/// or a broken exchange). Recover with `err.downcast_ref::<ConnectError>()`.
#[derive(Debug)]
pub struct ConnectError(pub std::io::Error);

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ipc connect failed: {}", self.0)
    }
}

impl std::error::Error for ConnectError {}

/// A request that reached the GUI but got no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoAnswer {
    /// The GUI closed the connection (e.g. it was quit or crashed).
    Closed,
    /// The GUI did not answer in time.
    TimedOut,
}

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            NoAnswer::Closed => "ipc connection closed without response",
            NoAnswer::TimedOut => "ipc request timed out",
        })
    }
}

impl std::error::Error for NoAnswer {}

fn connect(name: &str) -> anyhow::Result<Stream> {
    let ns = name.to_ns_name::<GenericNamespaced>()?;
    Stream::connect(ns).map_err(|e| ConnectError(e).into())
}

/// Bind on the calling thread (errors returned immediately), then serve in background threads.
pub fn serve(
    name: &str,
    handler: impl Fn(Request) -> Option<Response> + Send + Sync + 'static,
) -> anyhow::Result<()> {
    let ns = name.to_ns_name::<GenericNamespaced>()?;
    let listener = ListenerOptions::new()
        .name(ns)
        .create_sync()
        .context("ipc bind failed")?;
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else {
                // Don't spin if the listener keeps failing.
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            };
            let handler = Arc::clone(&handler);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(conn);
                let Ok(Some(line)) = read_line_limited(&mut reader) else {
                    return;
                };
                let Ok(req) = serde_json::from_str::<Request>(line.trim()) else {
                    return;
                };
                if let Some(resp) = handler(req) {
                    if let Ok(mut s) = serde_json::to_string(&resp) {
                        s.push('\n');
                        let conn = reader.get_mut();
                        let _ = conn.write_all(s.as_bytes());
                        let _ = conn.flush();
                    }
                }
            });
        }
    });
    Ok(())
}

/// Send `req` and wait for one response line. Any failure, EOF or timeout is `Err`.
///
/// Connect, write and read all run on a helper thread so `timeout` bounds the
/// whole exchange (a peer that never reads must not hang the caller). On
/// timeout the helper thread is abandoned.
pub fn request(name: &str, req: &Request, timeout: Duration) -> anyhow::Result<Response> {
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    let name = name.to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let exchange = || -> anyhow::Result<Response> {
            let mut conn = connect(&name)?;
            conn.write_all(line.as_bytes())?;
            conn.flush()?;
            let mut reader = BufReader::new(conn);
            match read_line_limited(&mut reader)? {
                Some(l) => Ok(serde_json::from_str::<Response>(l.trim())?),
                None => Err(NoAnswer::Closed.into()),
            }
        };
        let _ = tx.send(exchange());
    });
    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(_) => Err(NoAnswer::TimedOut.into()),
    }
}

/// Best-effort fire-and-forget; errors ignored, no response awaited.
pub fn notify(name: &str, req: &Request) {
    let Ok(mut conn) = connect(name) else { return };
    if let Ok(mut line) = serde_json::to_string(req) {
        line.push('\n');
        let _ = conn.write_all(line.as_bytes());
        let _ = conn.flush();
    }
}

/// Upper bound for a best-effort notification.
pub const NOTIFY_TIMEOUT: Duration = Duration::from_secs(2);

/// Fire-and-forget `notify` that returns after at most `timeout`, even if the
/// GUI accepts the connection but never reads (the send finishes in the background).
pub fn notify_bounded(name: &str, req: Request, timeout: Duration) {
    let name = name.to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        notify(&name, &req);
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(timeout);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    static N: AtomicU32 = AtomicU32::new(0);
    fn uniq() -> String {
        format!(
            "mca-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        )
    }
    fn approval() -> Request {
        Request::Approval {
            id: 7,
            tool_name: "Bash".into(),
            summary: "ls".into(),
            matched_rule: "r".into(),
            purpose: String::new(),
        }
    }

    #[test]
    fn json_shape() {
        let s = serde_json::to_string(&Response::Decision {
            id: 1,
            decision: Decision::Deny,
        })
        .unwrap();
        assert_eq!(s, r#"{"type":"decision","id":1,"decision":"deny"}"#);
    }

    #[test]
    fn request_roundtrip() {
        let n = uniq();
        serve(&n, |r| match r {
            Request::Approval { id, .. } => Some(Response::Decision {
                id,
                decision: Decision::Allow,
            }),
            _ => None,
        })
        .unwrap();
        let r = request(&n, &approval(), Duration::from_secs(5)).unwrap();
        assert_eq!(
            r,
            Response::Decision {
                id: 7,
                decision: Decision::Allow
            }
        );
    }

    #[test]
    fn request_without_server_errs() {
        let e = request(&uniq(), &approval(), Duration::from_secs(1)).unwrap_err();
        assert!(e.downcast_ref::<ConnectError>().is_some(), "{e:#}");
    }

    #[test]
    fn request_times_out() {
        let n = uniq();
        serve(&n, |_| {
            std::thread::sleep(Duration::from_secs(3));
            None
        })
        .unwrap();
        let t = Instant::now();
        assert!(request(&n, &approval(), Duration::from_millis(300)).is_err());
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn request_times_out_when_server_never_reads() {
        let n = uniq();
        let ns = n.as_str().to_ns_name::<GenericNamespaced>().unwrap();
        let listener = ListenerOptions::new().name(ns).create_sync().unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for c in listener.incoming() {
                held.push(c); // accept, never read, never respond
            }
        });
        // Large enough that the write alone cannot complete into the pipe buffer.
        let big = Request::Notify { text: "x".repeat(4 << 20) };
        let t = Instant::now();
        assert!(request(&n, &big, Duration::from_millis(500)).is_err());
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn notify_bounded_returns_when_server_never_reads() {
        let n = uniq();
        let ns = n.as_str().to_ns_name::<GenericNamespaced>().unwrap();
        let listener = ListenerOptions::new().name(ns).create_sync().unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for c in listener.incoming() {
                held.push(c); // accept, never read
            }
        });
        let big = Request::Notify { text: "x".repeat(4 << 20) };
        let t = Instant::now();
        notify_bounded(&n, big, Duration::from_millis(300));
        assert!(t.elapsed() < Duration::from_secs(3));
        // No server at all: returns promptly too.
        let t = Instant::now();
        notify_bounded(&uniq(), Request::Notify { text: "x".into() }, Duration::from_secs(2));
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn handler_none_closes() {
        let n = uniq();
        serve(&n, |_| None).unwrap();
        let r = request(&n, &Request::Notify { text: "x".into() }, Duration::from_secs(5));
        assert!(r.is_err());
    }

    #[test]
    fn second_server_on_same_name_fails() {
        let n = uniq();
        serve(&n, |_| None).unwrap();
        assert!(serve(&n, |_| None).is_err());
    }
}
