//! Speech output: read text aloud with the system's speech synthesizer.

use std::io::Write;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

/// Longest text read aloud; the rest is cut at a sentence end when possible.
const MAX_CHARS: usize = 600;

/// Text as it should be spoken: markdown marks, code blocks and links are
/// dropped, whitespace collapsed, and long text cut short.
pub fn speakable(text: &str) -> String {
    let mut out = String::new();
    let mut in_code = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            continue;
        }
        let line = line.trim_start_matches(|c: char| c == '#' || c == '>' || c == '-' || c == '*' || c.is_whitespace());
        let cleaned: String = line.chars().filter(|c| !matches!(c, '*' | '`' | '_' | '#' | '|')).collect();
        let words: Vec<&str> = cleaned.split_whitespace().filter(|w| !w.contains("://")).collect();
        if !words.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&words.join(" "));
        }
    }
    if out.chars().count() <= MAX_CHARS {
        return out;
    }
    let cut: String = out.chars().take(MAX_CHARS).collect();
    let end = cut
        .char_indices()
        .filter(|(_, c)| matches!(c, '.' | '!' | '?' | '。'))
        .map(|(i, c)| i + c.len_utf8())
        .next_back();
    match end {
        Some(e) if cut[..e].chars().count() > MAX_CHARS / 2 => cut[..e].to_string(),
        _ => format!("{cut}…"),
    }
}

/// Start reading `text` aloud; the returned child can be killed to stop.
pub fn speak(text: &str) -> anyhow::Result<Child> {
    let text = speakable(text);
    anyhow::ensure!(!text.is_empty(), "nothing to read aloud");
    let mut cmd = crate::platform::speech_command();
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| anyhow::anyhow!("cannot start speech output: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    Ok(child)
}

/// Read `text` aloud and wait until done (at most `limit`, then stop).
pub fn speak_and_wait(text: &str, limit: Duration) -> anyhow::Result<()> {
    let mut child = speak(text)?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            anyhow::ensure!(status.success(), "speech output failed ({status})");
            return Ok(());
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            anyhow::bail!("speech took too long and was stopped");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_markdown_code_and_links() {
        let t = "## Result\nMoved **4 PDFs**.\n```\nls -la\n```\n- Details: https://example.com here";
        assert_eq!(speakable(t), "Result Moved 4 PDFs. Details: here");
    }

    #[test]
    fn long_text_is_cut_at_a_sentence() {
        let t = "가나다라. ".repeat(200);
        let s = speakable(&t);
        assert!(s.chars().count() <= MAX_CHARS);
        assert!(s.ends_with('.'));
    }

    #[test]
    fn empty_text_is_refused() {
        assert!(speak("```\ncode only\n```").is_err());
    }
}
