//! Plan usage limits (the 5-hour and weekly windows), as Claude Code reports
//! them in its stream (`rate_limit_event`) on every request.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One usage window: how much of it is used and when it starts over.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Window {
    /// Claude Code's name for it: `five_hour`, `seven_day`, `seven_day_opus`, …
    pub name: String,
    /// Share used, 0.0 to 1.0.
    pub used: f64,
    /// Unix seconds when it resets.
    pub resets_at: u64,
}

/// The last report, and when it came.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Limits {
    pub windows: Vec<Window>,
    /// Unix seconds of the report.
    pub at: u64,
}

/// The windows in a `rate_limit_event` line's `rate_limit_info`, shortest first.
pub fn parse(info: &Value) -> Vec<Window> {
    let window = |name: &str, w: &Value| -> Option<Window> {
        Some(Window {
            name: name.to_string(),
            used: w.get("utilization")?.as_f64()?.clamp(0.0, 1.0),
            resets_at: w.get("resetsAt").and_then(Value::as_u64).unwrap_or(0),
        })
    };
    let mut out: Vec<Window> = match info.get("unifiedWindows").and_then(Value::as_object) {
        Some(all) => all.iter().filter_map(|(name, w)| window(name, w)).collect(),
        // Older reports name one window and its use at the top level.
        None => info.get("rateLimitType").and_then(Value::as_str).and_then(|n| window(n, info)).into_iter().collect(),
    };
    out.sort_by_key(|w| (order(&w.name), w.name.clone()));
    out
}

fn order(name: &str) -> u8 {
    match name {
        "five_hour" => 0,
        "seven_day" => 1,
        _ => 2,
    }
}

/// Short and long names: "5h" / "5-hour", "Week" / "Weekly", …
fn names(name: &str) -> (String, String) {
    match name {
        "five_hour" => ("5h".into(), "5-hour".into()),
        "seven_day" => ("Week".into(), "Weekly".into()),
        other => {
            // e.g. seven_day_opus → "Week Opus" / "Weekly (Opus)"
            let rest = other.strip_prefix("seven_day_").unwrap_or(other);
            let pretty: String = rest
                .split('_')
                .map(|p| {
                    let mut c = p.chars();
                    c.next().map(|f| f.to_uppercase().chain(c).collect::<String>()).unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join(" ");
            if other.starts_with("seven_day_") { (format!("Week {pretty}"), format!("Weekly ({pretty})")) } else { (pretty.clone(), pretty) }
        }
    }
}

/// Use as shown at `now`: a window past its reset time has started over.
fn used_now(w: &Window, now: u64) -> f64 {
    if w.resets_at != 0 && now >= w.resets_at { 0.0 } else { w.used }
}

fn percent(v: f64) -> String {
    format!("{}%", (v * 100.0).round() as u32)
}

/// "2h 10m", "3d 4h", "5m".
pub fn span(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3_600, secs % 3_600 / 60);
    match (d, h) {
        (0, 0) => format!("{}m", m.max(1)),
        (0, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

impl Limits {
    /// The status chip: "5h 50% · Week 59%".
    pub fn summary(&self, now: u64) -> String {
        self.windows.iter().map(|w| format!("{} {}", names(&w.name).0, percent(used_now(w, now)))).collect::<Vec<_>>().join(" · ")
    }

    /// The most used window's share, for the chip's color.
    pub fn highest(&self, now: u64) -> f64 {
        self.windows.iter().map(|w| used_now(w, now)).fold(0.0, f64::max)
    }

    /// The chip's tooltip: one line per window, then how old the report is.
    pub fn details(&self, now: u64) -> String {
        let mut lines: Vec<String> = self
            .windows
            .iter()
            .map(|w| {
                let name = names(&w.name).1;
                if w.resets_at != 0 && now >= w.resets_at {
                    format!("{name}: started over (was {})", percent(w.used))
                } else if w.resets_at != 0 {
                    format!("{name}: {} used · resets in {}", percent(w.used), span(w.resets_at - now))
                } else {
                    format!("{name}: {} used", percent(w.used))
                }
            })
            .collect();
        let age = now.saturating_sub(self.at);
        lines.push(if age < 60 { "Updated just now".to_string() } else { format!("Updated {} ago", span(age)) });
        lines.join("\n")
    }
}

/// How long a check may take before it is given up (it normally takes 2-3 s).
const CHECK_LIMIT: std::time::Duration = std::time::Duration::from_secs(45);

/// What `cmd` prints; it is killed if it isn't done within `limit`.
fn output_within(mut cmd: std::process::Command, limit: std::time::Duration) -> anyhow::Result<String> {
    use std::io::Read;
    let mut child = cmd.stdout(std::process::Stdio::piped()).spawn().map_err(|e| anyhow::anyhow!("cannot start claude: {e}"))?;
    let mut out = child.stdout.take().ok_or_else(|| anyhow::anyhow!("no output from claude"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let got = rx.recv_timeout(limit);
    if got.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let buf = got.map_err(|_| anyhow::anyhow!("Claude did not answer in {} seconds", limit.as_secs()))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Ask Claude for a fresh report with the smallest request there is (a tiny
/// model, no tools, nothing saved), as plan usage changes from other apps too.
pub fn check(claude: &std::path::Path) -> anyhow::Result<Vec<Window>> {
    let mut cmd = std::process::Command::new(claude);
    cmd.args(["-p", "Reply with: ok", "--model", "haiku", "--tools", "", "--no-session-persistence"])
        .args(["--strict-mcp-config", "--disable-slash-commands", "--setting-sources", ""])
        .args(["--output-format", "stream-json", "--verbose"])
        .current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::platform::no_console(&mut cmd);
    let text = output_within(cmd, CHECK_LIMIT)?;
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.get("type").and_then(Value::as_str) == Some("rate_limit_event"))
        .filter_map(|v| v.get("rate_limit_info").map(parse))
        .rfind(|w| !w.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Claude did not report usage limits (an API key has none, and a sign-in may be needed)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_both_windows_shortest_first() {
        let info = json!({"status":"allowed","rateLimitType":"five_hour","unifiedWindows":{
            "seven_day":{"utilization":0.59,"resetsAt":2000,"status":"allowed"},
            "five_hour":{"utilization":0.5,"resetsAt":1000,"status":"allowed"}}});
        let w = parse(&info);
        assert_eq!(w.iter().map(|w| w.name.as_str()).collect::<Vec<_>>(), ["five_hour", "seven_day"]);
        let l = Limits { windows: w, at: 100 };
        assert_eq!(l.summary(100), "5h 50% · Week 59%");
        assert!((l.highest(100) - 0.59).abs() < 1e-9);
        assert_eq!(l.details(100), "5-hour: 50% used · resets in 15m\nWeekly: 59% used · resets in 31m\nUpdated just now");
        assert!(l.details(400).ends_with("Updated 5m ago"));
    }

    #[test]
    fn a_window_past_its_reset_has_started_over() {
        let l = Limits { windows: vec![Window { name: "five_hour".into(), used: 0.97, resets_at: 1000 }], at: 0 };
        assert_eq!(l.summary(999), "5h 97%");
        assert_eq!(l.summary(1000), "5h 0%");
        assert!(l.details(1200).starts_with("5-hour: started over (was 97%)"));
    }

    #[test]
    fn older_reports_and_other_windows() {
        let old = json!({"rateLimitType":"seven_day","utilization":0.2,"resetsAt":50});
        assert_eq!(parse(&old), vec![Window { name: "seven_day".into(), used: 0.2, resets_at: 50 }]);
        assert_eq!(names("seven_day_opus"), ("Week Opus".to_string(), "Weekly (Opus)".to_string()));
        assert!(parse(&json!({"status":"allowed"})).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_check_that_hangs_is_given_up() {
        let mut slow = std::process::Command::new("ping");
        slow.args(["-n", "30", "127.0.0.1"]);
        let t = std::time::Instant::now();
        let e = output_within(slow, std::time::Duration::from_millis(500)).unwrap_err();
        assert!(e.to_string().contains("did not answer"), "{e}");
        assert!(t.elapsed().as_secs() < 5);
        let mut quick = std::process::Command::new("cmd");
        quick.args(["/C", "echo hi"]);
        assert_eq!(output_within(quick, std::time::Duration::from_secs(10)).unwrap().trim(), "hi");
    }

    #[test]
    fn spans_read_naturally() {
        assert_eq!(span(30), "1m");
        assert_eq!(span(7_800), "2h 10m");
        assert_eq!(span(3 * 86_400 + 4 * 3_600), "3d 4h");
    }
}
