//! Past conversations, read back from Claude Code's own transcript files
//! (`<claude config>/projects/<folder>/<session id>.jsonl`), so switching to an
//! old session shows its messages, tool calls and thinking as they were.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::claude::{self, Item};
use crate::timeline::Entry;

/// How many entries are shown at once when a conversation is opened, and how
/// many more each "Show earlier" brings back.
pub const PAGE: usize = 500;

/// Split off all but the last `n` entries: (earlier, recent).
pub fn split_recent(mut entries: Vec<Entry>, n: usize) -> (Vec<Entry>, Vec<Entry>) {
    let recent = entries.split_off(entries.len().saturating_sub(n));
    (entries, recent)
}

/// Claude Code's config folder: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
fn claude_home() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return Some(PathBuf::from(d));
    }
    directories::BaseDirs::new().map(|d| d.home_dir().join(".claude"))
}

/// The transcript file of `session_id`, searched in every project folder.
pub fn transcript_path(session_id: &str) -> Option<PathBuf> {
    find_in(&claude_home()?.join("projects"), session_id)
}

fn find_in(projects: &Path, session_id: &str) -> Option<PathBuf> {
    // Guard against path tricks: ids are uuid-like.
    if session_id.is_empty() || !session_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    let file = format!("{session_id}.jsonl");
    std::fs::read_dir(projects).ok()?.flatten().map(|d| d.path().join(&file)).find(|p| p.is_file())
}

/// Whether a user message's text is something the user typed (not a
/// command wrapper, system reminder or other injected text).
fn is_typed_prompt(t: &str) -> bool {
    let t = t.trim_start();
    !t.is_empty() && !t.starts_with('<') && !t.starts_with("Caveat:")
}

/// Entries for one transcript line.
pub fn parse_transcript_line(line: &str) -> Vec<Entry> {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    // Subagent work, injected context and the summary claude writes when it
    // compacts a long conversation are not part of what the user saw.
    let flag = |k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
    if flag("isSidechain") || flag("isMeta") || flag("isCompactSummary") {
        return Vec::new();
    }
    match v.get("type").and_then(Value::as_str) {
        Some("user") => {
            let content = v.pointer("/message/content");
            let typed = match content {
                Some(Value::String(t)) => Some(t.clone()),
                Some(Value::Array(parts)) => {
                    let t: Vec<&str> = parts
                        .iter()
                        .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect();
                    (!t.is_empty()).then(|| t.join("\n"))
                }
                _ => None,
            };
            // Written when the user stopped a turn: shown as in a live run.
            if typed.as_deref().is_some_and(claude::is_stop_notice) {
                return vec![Entry::Info("Stopped".into())];
            }
            if let Some(t) = typed.filter(|t| is_typed_prompt(t)) {
                return vec![Entry::User(t.trim().to_string())];
            }
            to_entries(claude::parse_line(line).items)
        }
        // "system" lines show only where the conversation was compacted.
        Some("assistant" | "system") => to_entries(claude::parse_line(line).items),
        _ => Vec::new(),
    }
}

fn to_entries(items: Vec<Item>) -> Vec<Entry> {
    items
        .into_iter()
        // Old screenshots aren't worth decoding; the tool row says one was taken.
        .filter(|i| !matches!(i, Item::Screenshot(_)))
        // Only the finished compaction is worth a line in an old conversation.
        .filter(|i| !matches!(i, Item::Status(s) if s == claude::COMPACTING))
        .map(Entry::from)
        .collect()
}

/// The last assistant text before each prompt (and at the end) is that
/// turn's answer; show it like a live run's result.
fn mark_answers(entries: &mut [Entry]) {
    let mut i = entries.len();
    let mut answered = false;
    while i > 0 {
        i -= 1;
        match &entries[i] {
            Entry::User(_) => answered = false,
            Entry::Text(t) if !answered => {
                entries[i] = Entry::Result { text: t.clone(), meta: String::new(), is_error: false };
                answered = true;
            }
            Entry::Tool { .. } | Entry::File { .. } if !answered => answered = true, // turn ended on a tool: no answer text
            _ => {}
        }
    }
}

/// The conversation of `session_id`, or `None` if its transcript isn't found.
pub fn load(session_id: &str) -> Option<Vec<Entry>> {
    let text = std::fs::read_to_string(transcript_path(session_id)?).ok()?;
    Some(from_transcript(&text))
}

pub fn from_transcript(text: &str) -> Vec<Entry> {
    let mut entries: Vec<Entry> = text.lines().flat_map(parse_transcript_line).collect();
    mark_answers(&mut entries);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = r#"{"type":"session-owner","sessionId":"s"}
{"type":"user","message":{"role":"user","content":"open notepad"},"sessionId":"s"}
{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"Look at the screen first"}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"Opening it."},{"type":"tool_use","name":"mcp__pc__open","input":{"target":"notepad"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","content":"opened"}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"Notepad is **open**."}]}}
{"type":"user","isMeta":true,"message":{"content":"<system-reminder>x</system-reminder>"}}
{"type":"user","message":{"content":"<command-name>/clear</command-name>"}}
{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"subagent"}]}}
{"type":"user","message":{"content":[{"type":"text","text":"thanks"}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"You're welcome"}]}}"#;

    #[test]
    fn transcript_becomes_conversation() {
        let e = from_transcript(T);
        assert_eq!(
            e,
            vec![
                Entry::User("open notepad".into()),
                Entry::Thinking("Look at the screen first".into()),
                Entry::Text("Opening it.".into()),
                Entry::Tool { name: "Open".into(), detail: "notepad".into() },
                Entry::Result { text: "Notepad is **open**.".into(), meta: String::new(), is_error: false },
                Entry::User("thanks".into()),
                Entry::Result { text: "You're welcome".into(), meta: String::new(), is_error: false },
            ]
        );
    }

    #[test]
    fn a_long_conversation_opens_on_its_last_page() {
        let t: String = (0..1200)
            .map(|i| format!("{}\n", serde_json::json!({"type":"user","message":{"content":format!("prompt {i}")}})))
            .collect();
        let all = from_transcript(&t);
        assert_eq!(all.len(), 1200, "everything is read; nothing dropped");
        let (earlier, recent) = split_recent(all, PAGE);
        assert_eq!((earlier.len(), recent.len()), (700, 500));
        assert_eq!(recent[0], Entry::User("prompt 700".into()));
        assert_eq!(earlier[699], Entry::User("prompt 699".into()));
        let (none, short) = split_recent(vec![Entry::Info("x".into())], PAGE);
        assert!(none.is_empty() && short.len() == 1);
    }

    #[test]
    fn a_compacted_conversation_shows_one_line_not_the_summary() {
        // Shaped like Claude Code's transcript around an automatic compaction.
        let t = r#"{"type":"user","message":{"role":"user","content":"first task"}}
{"type":"assistant","message":{"content":[{"type":"text","text":"Done with the first."}]}}
{"parentUuid":null,"type":"system","subtype":"compact_boundary","content":"Conversation compacted","level":"info","compactMetadata":{"trigger":"auto","preTokens":901233}}
{"type":"user","isVisibleInTranscriptOnly":true,"isCompactSummary":true,"message":{"role":"user","content":"This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation."}}
{"type":"user","message":{"role":"user","content":"second task"}}
{"type":"assistant","message":{"content":[{"type":"text","text":"Done with the second."}]}}"#;
        let entries = from_transcript(t);
        let answer = |s: &str| Entry::Result { text: s.into(), meta: String::new(), is_error: false };
        assert_eq!(
            entries,
            vec![
                Entry::User("first task".into()),
                answer("Done with the first."),
                Entry::Info(claude::COMPACTED.into()),
                Entry::User("second task".into()),
                answer("Done with the second."),
            ]
        );
    }

    #[test]
    fn a_stopped_turn_reopens_as_stopped() {
        let t = r#"{"type":"user","message":{"role":"user","content":"ping it"}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"ping -n 60 127.0.0.1"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","is_error":true,"content":"The user doesn't want to proceed with this tool use. The tool use was rejected."}]}}
{"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}}"#;
        assert_eq!(
            from_transcript(t),
            vec![
                Entry::User("ping it".into()),
                Entry::Tool { name: "Bash".into(), detail: "ping -n 60 127.0.0.1".into() },
                Entry::Info("Stopped".into()),
            ]
        );
    }

    #[test]
    fn long_answers_come_back_whole() {
        let answer: String = (1..=80).map(|i| format!("- 항목 {i}: 끝까지 보여야 하는 긴 답변의 한 줄입니다.\n")).collect::<String>() + "마지막 문장.";
        let t = format!(
            "{}\n{}",
            r#"{"type":"user","message":{"content":"긴 답 줘"}}"#,
            serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":answer}]}})
        );
        let e = from_transcript(&t);
        match e.last() {
            Some(Entry::Result { text, .. }) => {
                assert_eq!(text, answer.trim());
                assert!(text.ends_with("마지막 문장."));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn finds_transcript_in_any_project_folder() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("C--Users-me-작업");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("abc-123.jsonl"), T).unwrap();
        assert_eq!(find_in(dir.path(), "abc-123"), Some(proj.join("abc-123.jsonl")));
        assert_eq!(find_in(dir.path(), "nope"), None);
        assert_eq!(find_in(dir.path(), "../abc-123"), None, "no path tricks");
    }
}
