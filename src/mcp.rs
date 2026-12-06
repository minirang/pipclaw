//! `--mcp`: a small MCP server (JSON-RPC over stdio) that gives Claude eyes
//! and hands on this PC: screenshots, mouse, keyboard and windows. The GUI
//! passes it to every claude run as server `pc`, so tools appear to Claude as
//! `mcp__pc__screenshot`, `mcp__pc__click`, … and go through our PreToolUse
//! hook like any other tool.

use std::io::{BufRead, Write};
use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};

use crate::action::{self, Input, PcButton};
use crate::ipc::{self, Request};
use crate::{platform, screen};

pub const SERVER_NAME: &str = "pc";

/// `--mcp-config` JSON registering this binary's MCP server.
pub fn mcp_config_json(exe: &std::path::Path) -> String {
    json!({"mcpServers": {SERVER_NAME: {"type": "stdio", "command": exe.display().to_string(), "args": ["--mcp"]}}})
        .to_string()
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required},
    })
}

fn xy() -> Value {
    json!({
        "x": {"type": "number", "description": "x in screenshot image pixels"},
        "y": {"type": "number", "description": "y in screenshot image pixels"},
    })
}

pub fn tools() -> Vec<Value> {
    let mut click = xy();
    click["button"] = json!({"type": "string", "enum": ["left", "right", "middle"], "default": "left"});
    click["double"] = json!({"type": "boolean", "default": false});
    let mut scroll = xy();
    scroll["amount"] = json!({"type": "integer", "description": "wheel notches; positive scrolls down, negative up"});
    vec![
        tool(
            "screenshot",
            "Capture the primary screen. Returns a PNG scaled to at most 1280x800; all x/y in other tools use this image's pixel coordinates. Take one before acting and after each action to check the result.",
            json!({}),
            &[],
        ),
        tool("click", "Click at x,y (screenshot coordinates).", click, &["x", "y"]),
        tool("move", "Move the mouse to x,y (screenshot coordinates).", xy(), &["x", "y"]),
        tool(
            "scroll",
            "Scroll the mouse wheel, optionally after moving to x,y.",
            scroll,
            &["amount"],
        ),
        tool(
            "type",
            "Type text into the focused control (Unicode, Korean works).",
            json!({"text": {"type": "string"}}),
            &["text"],
        ),
        tool(
            "key",
            "Press a key combo like ctrl+s, alt+tab, enter, win+d, f5. '+'-separated; modifiers ctrl/shift/alt/win.",
            json!({"combo": {"type": "string"}}),
            &["combo"],
        ),
        tool("list_windows", "Titles of visible windows, front to back.", json!({}), &[]),
        tool(
            "focus_window",
            "Bring the first window whose title contains `title` (case-insensitive) to the front.",
            json!({"title": {"type": "string"}}),
            &["title"],
        ),
        tool(
            "open",
            "Open a URL, file, folder or program (e.g. https://…, C:/Users/me/doc.txt, notepad).",
            json!({"target": {"type": "string"}}),
            &["target"],
        ),
        tool(
            "speak",
            "Say text out loud through the speakers (Korean voice for Korean text). Use when the user asked to hear the answer or is away from the screen.",
            json!({"text": {"type": "string"}}),
            &["text"],
        ),
        tool(
            "listen",
            "Record and transcribe audio for `seconds` (1-60): source 'mic' for the user's voice, 'system' for what the PC is playing (video, call, alert). Needs a local speech-to-text command in the settings.",
            json!({
                "seconds": {"type": "integer", "default": 8},
                "source": {"type": "string", "enum": ["mic", "system"], "default": "mic"},
            }),
            &[],
        ),
        tool(
            "wait",
            "Wait for the screen to settle (max 10000 ms).",
            json!({"ms": {"type": "integer"}}),
            &["ms"],
        ),
    ]
}

fn text(t: impl Into<String>) -> Value {
    json!({"type": "text", "text": t.into()})
}

fn num(args: &Value, k: &str) -> anyhow::Result<f64> {
    args.get(k).and_then(Value::as_f64).ok_or_else(|| anyhow::anyhow!("'{k}' 값이 필요합니다"))
}

fn string<'a>(args: &'a Value, k: &str) -> anyhow::Result<&'a str> {
    args.get(k).and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("'{k}' 값이 필요합니다"))
}

/// Screenshot coordinates in `args` mapped to screen pixels.
fn point(args: &Value) -> anyhow::Result<(i32, i32)> {
    let (w, h) = platform::screen_size()?;
    Ok(screen::to_screen(num(args, "x")?, num(args, "y")?, w, h))
}

fn optional_point(args: &Value) -> anyhow::Result<Option<(i32, i32)>> {
    if args.get("x").is_some() || args.get("y").is_some() { point(args).map(Some) } else { Ok(None) }
}

fn set_gui_hidden(hidden: bool) {
    let _ = ipc::request(&platform::socket_name(), &Request::SetHidden { hidden }, Duration::from_secs(1));
}

fn screenshot() -> anyhow::Result<Vec<Value>> {
    set_gui_hidden(true);
    let shot = screen::capture();
    set_gui_hidden(false);
    let (png, (w, h), (iw, ih)) = shot?;
    let data = base64::engine::general_purpose::STANDARD.encode(png);
    Ok(vec![
        json!({"type": "image", "data": data, "mimeType": "image/png"}),
        text(format!("screen {w}x{h}, image {iw}x{ih} (use image coordinates)")),
    ])
}

fn open(target: &str) -> anyhow::Result<()> {
    let t = target.trim();
    anyhow::ensure!(!t.is_empty(), "'target' 값이 필요합니다");
    if t.contains("://") || std::path::Path::new(t).exists() {
        platform::open_path(std::path::Path::new(t))?;
        return Ok(());
    }
    let prog = platform::resolve_program(t).ok_or_else(|| anyhow::anyhow!("'{t}'을(를) 찾을 수 없습니다"))?;
    let mut cmd = std::process::Command::new(prog);
    cmd.spawn()?;
    Ok(())
}

/// Run one tool. Input tools are refused while an approval is pending.
pub fn call_tool(name: &str, args: &Value) -> anyhow::Result<Vec<Value>> {
    let input = |i: Input| -> anyhow::Result<Vec<Value>> {
        action::os_control_allowed()?;
        action::perform(i)?;
        Ok(vec![text("ok")])
    };
    match name {
        "screenshot" => screenshot(),
        "click" => {
            let button = match args.get("button").and_then(Value::as_str).unwrap_or("left") {
                "right" => PcButton::Right,
                "middle" => PcButton::Middle,
                _ => PcButton::Left,
            };
            let double = args.get("double").and_then(Value::as_bool).unwrap_or(false);
            input(Input::Click { at: Some(point(args)?), button, double })
        }
        "move" => {
            let (x, y) = point(args)?;
            input(Input::Move(x, y))
        }
        "scroll" => {
            let amount = args.get("amount").and_then(Value::as_i64).unwrap_or(3) as i32;
            input(Input::Scroll { at: optional_point(args)?, amount })
        }
        "type" => input(Input::Type(string(args, "text")?.to_string())),
        "key" => input(Input::Key(string(args, "combo")?.to_string())),
        "list_windows" => Ok(vec![text(platform::list_windows()?.join("\n"))]),
        "focus_window" => {
            action::os_control_allowed()?;
            Ok(vec![text(format!("focused: {}", platform::focus_window(string(args, "title")?)?))])
        }
        "open" => {
            action::os_control_allowed()?;
            open(string(args, "target")?)?;
            Ok(vec![text("opened")])
        }
        "speak" => {
            crate::voice::speak_and_wait(string(args, "text")?, Duration::from_secs(120))?;
            Ok(vec![text("spoken")])
        }
        "listen" => {
            let secs = args.get("seconds").and_then(Value::as_u64).unwrap_or(8).clamp(1, 60) as u32;
            let source = match args.get("source").and_then(Value::as_str) {
                Some("system") => crate::stt::Source::System,
                _ => crate::stt::Source::Mic,
            };
            let cfg = crate::config::Config::load()?;
            let heard = crate::stt::transcribe_from(&cfg.stt, Some(secs), source, true)?;
            Ok(vec![text(if heard.trim().is_empty() { "(no speech recognized)".to_string() } else { heard })])
        }
        "wait" => {
            let ms = args.get("ms").and_then(Value::as_u64).unwrap_or(500).min(10_000);
            std::thread::sleep(Duration::from_millis(ms));
            Ok(vec![text("ok")])
        }
        other => anyhow::bail!("알 수 없는 도구: {other}"),
    }
}

/// Answer one JSON-RPC message; `None` for notifications.
pub fn handle(msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => json!({
            "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(json!("2025-06-18")),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "pipclaw", "version": env!("CARGO_PKG_VERSION")},
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call_tool(name, &args) {
                Ok(content) => json!({"content": content, "isError": false}),
                Err(e) => json!({"content": [text(format!("{e:#}"))], "isError": true}),
            }
        }
        _ => {
            return Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("method not found: {method}")}}));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

pub fn mcp_main() {
    platform::set_dpi_aware();
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&msg),
            Err(e) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": e.to_string()}})),
        };
        if let Some(r) = reply {
            if writeln!(out, "{r}").and_then(|_| out.flush()).is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_echoes_protocol_and_lists_tools() {
        let r = handle(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}})).unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        assert!(handle(&json!({"jsonrpc":"2.0","method":"notifications/initialized"})).is_none());
        let r = handle(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        let names: Vec<&str> = r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        for n in ["screenshot", "click", "type", "key", "scroll", "list_windows", "focus_window", "open", "speak", "listen", "wait"] {
            assert!(names.contains(&n), "{n}");
        }
    }

    #[test]
    fn bad_calls_are_tool_errors_not_crashes() {
        let r = handle(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"click","arguments":{}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
        let r = handle(&json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"nope","arguments":{}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
        let r = handle(&json!({"jsonrpc":"2.0","id":5,"method":"bogus"})).unwrap();
        assert_eq!(r["error"]["code"], -32601);
    }

    #[test]
    fn wait_is_capped() {
        let r = call_tool("wait", &json!({"ms": 1})).unwrap();
        assert_eq!(r[0]["text"], "ok");
    }

    #[test]
    fn config_json_registers_pc_server() {
        let v: Value = serde_json::from_str(&mcp_config_json(std::path::Path::new("C:\\작업 폴더\\a.exe"))).unwrap();
        assert_eq!(v["mcpServers"]["pc"]["command"], "C:\\작업 폴더\\a.exe");
        assert_eq!(v["mcpServers"]["pc"]["args"][0], "--mcp");
    }
}
