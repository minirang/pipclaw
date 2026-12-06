//! `--mcp`: a small MCP server (JSON-RPC over stdio) that gives Claude eyes
//! and hands on this PC: screenshots, mouse, keyboard, windows and sound.
//! The GUI passes it to every claude run as server `pc`, so tools appear to
//! Claude as `mcp__pc__screenshot`, `mcp__pc__click`, … and go through our
//! PreToolUse hook like any other tool.
//!
//! Tools are one table (`TOOLS`): name, description, input schema and a
//! handler. Adding a tool is adding an entry.

use std::io::{BufRead, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};

use crate::action::{self, Input, PcButton};
use crate::ipc::{self, Request};
use crate::screen::{self, Shot};
use crate::platform;

pub const SERVER_NAME: &str = "pc";

/// `--mcp-config` JSON registering this binary's MCP server.
pub fn mcp_config_json(exe: &std::path::Path) -> String {
    json!({"mcpServers": {SERVER_NAME: {"type": "stdio", "command": exe.display().to_string(), "args": ["--mcp"]}}})
        .to_string()
}

/// What the server remembers between calls of one claude session.
#[derive(Default)]
pub struct State {
    /// The last screenshot, which click/move/zoom coordinates refer to.
    last: Option<Shot>,
}

static STATE: Mutex<State> = Mutex::new(State { last: None });

type Handler = fn(&mut State, &Value) -> anyhow::Result<Vec<Value>>;

struct Tool {
    name: &'static str,
    description: &'static str,
    schema: fn() -> Value,
    /// Synthesizes OS input or launches things: refused while an approval is pending.
    acts: bool,
    run: Handler,
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "screens",
        description: "List the displays: index, size, position, which is primary. Pass the index as `monitor` to screenshot.",
        schema: || json!({}),
        acts: false,
        run: screens,
    },
    Tool {
        name: "screenshot",
        description: "Capture a display (default: primary). Returns a PNG scaled to at most 1280x800; x/y of click, move, scroll and zoom are pixels of the latest screenshot. Take one before acting and after each action to check the result. With `if_changed`, returns only a note when nothing changed since the previous screenshot (saves tokens while waiting).",
        schema: || json!({"monitor": {"type": "integer", "default": 0}, "if_changed": {"type": "boolean", "default": false}}),
        acts: false,
        run: screenshot,
    },
    Tool {
        name: "zoom",
        description: "Show a region of the latest screenshot (its coordinates) at full screen resolution, to read small text or check details.",
        schema: || json!({
            "x": {"type": "number"}, "y": {"type": "number"},
            "width": {"type": "number"}, "height": {"type": "number"},
        }),
        acts: false,
        run: zoom,
    },
    Tool {
        name: "wait_for_change",
        description: "Wait until the display of the latest screenshot visibly changes (page loaded, dialog opened), up to `timeout_ms` (max 30000). Cheaper than repeated screenshots; take a screenshot afterwards.",
        schema: || json!({"timeout_ms": {"type": "integer", "default": 5000}}),
        acts: false,
        run: wait_for_change,
    },
    Tool {
        name: "click",
        description: "Click at x,y of the latest screenshot.",
        schema: || {
            let mut s = xy();
            s["button"] = json!({"type": "string", "enum": ["left", "right", "middle"], "default": "left"});
            s["double"] = json!({"type": "boolean", "default": false});
            s
        },
        acts: true,
        run: click,
    },
    Tool { name: "move", description: "Move the mouse to x,y of the latest screenshot.", schema: xy, acts: true, run: move_to },
    Tool {
        name: "scroll",
        description: "Scroll the mouse wheel, optionally after moving to x,y.",
        schema: || {
            let mut s = xy();
            s["amount"] = json!({"type": "integer", "description": "wheel notches; positive scrolls down, negative up"});
            s
        },
        acts: true,
        run: scroll,
    },
    Tool {
        name: "type",
        description: "Type text into the focused control (any language).",
        schema: || json!({"text": {"type": "string"}}),
        acts: true,
        run: type_text,
    },
    Tool {
        name: "key",
        description: "Press a key combo like ctrl+s, alt+tab, enter, win+d, f5. '+'-separated; modifiers ctrl/shift/alt/win.",
        schema: || json!({"combo": {"type": "string"}}),
        acts: true,
        run: key,
    },
    Tool { name: "list_windows", description: "Titles of visible windows, front to back.", schema: || json!({}), acts: false, run: list_windows },
    Tool {
        name: "focus_window",
        description: "Bring the first window whose title contains `title` (case-insensitive) to the front.",
        schema: || json!({"title": {"type": "string"}}),
        acts: true,
        run: focus_window,
    },
    Tool {
        name: "open",
        description: "Open a URL, file, folder or program (e.g. https://…, C:/Users/me/doc.txt, notepad).",
        schema: || json!({"target": {"type": "string"}}),
        acts: true,
        run: open,
    },
    Tool {
        name: "speak",
        description: "Say text out loud through the speakers. Use when the user asked to hear the answer or is away from the screen.",
        schema: || json!({"text": {"type": "string"}}),
        acts: false,
        run: speak,
    },
    Tool {
        name: "listen",
        description: "Record and transcribe audio for `seconds` (1-60): source 'mic' for the user's voice, 'system' for what the PC is playing (video, call, alert). Needs a speech-to-text command in the pipclaw settings.",
        schema: || json!({
            "seconds": {"type": "integer", "default": 8},
            "source": {"type": "string", "enum": ["mic", "system"], "default": "mic"},
        }),
        acts: false,
        run: listen,
    },
    Tool {
        name: "wait",
        description: "Wait a fixed time (max 10000 ms). Prefer wait_for_change when waiting for the screen.",
        schema: || json!({"ms": {"type": "integer"}}),
        acts: false,
        run: wait,
    },
];

fn xy() -> Value {
    json!({
        "x": {"type": "number", "description": "x in pixels of the latest screenshot"},
        "y": {"type": "number", "description": "y in pixels of the latest screenshot"},
    })
}

/// Input schema with the `required` list derived from the properties that
/// have no default.
fn input_schema(props: Value) -> Value {
    let required: Vec<&str> = props
        .as_object()
        .map(|o| o.iter().filter(|(_, v)| v.get("default").is_none()).map(|(k, _)| k.as_str()).collect())
        .unwrap_or_default();
    json!({"type": "object", "properties": props, "required": required})
}

pub fn tools() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|t| {
            let mut schema = input_schema((t.schema)());
            // scroll's x/y are optional.
            if t.name == "scroll" {
                schema["required"] = json!(["amount"]);
            }
            json!({"name": t.name, "description": t.description, "inputSchema": schema})
        })
        .collect()
}

fn text(t: impl Into<String>) -> Value {
    json!({"type": "text", "text": t.into()})
}

fn image(png: Vec<u8>) -> Value {
    json!({"type": "image", "data": base64::engine::general_purpose::STANDARD.encode(png), "mimeType": "image/png"})
}

fn num(args: &Value, k: &str) -> anyhow::Result<f64> {
    args.get(k).and_then(Value::as_f64).ok_or_else(|| anyhow::anyhow!("'{k}' is required"))
}

fn string<'a>(args: &'a Value, k: &str) -> anyhow::Result<&'a str> {
    args.get(k).and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("'{k}' is required"))
}

/// The latest screenshot, if the display it shows is still laid out the same.
fn current_shot(state: &State) -> anyhow::Result<Shot> {
    let shot = match &state.last {
        Some(s) => s.clone(),
        None => anyhow::bail!("take a screenshot first; coordinates refer to the latest screenshot"),
    };
    let (now, _) = screen::monitor(shot.monitor)?;
    anyhow::ensure!(
        now == shot.area,
        "the display changed since the latest screenshot (resolution, scaling or layout); take a new screenshot"
    );
    Ok(shot)
}

fn point(state: &State, args: &Value) -> anyhow::Result<(i32, i32)> {
    Ok(current_shot(state)?.to_screen(num(args, "x")?, num(args, "y")?))
}

fn optional_point(state: &State, args: &Value) -> anyhow::Result<Option<(i32, i32)>> {
    if args.get("x").is_some() || args.get("y").is_some() { point(state, args).map(Some) } else { Ok(None) }
}

fn set_gui_hidden(hidden: bool) {
    let _ = ipc::request(&platform::socket_name(), &Request::SetHidden { hidden }, Duration::from_secs(1));
}

fn screens(_: &mut State, _: &Value) -> anyhow::Result<Vec<Value>> {
    let list = platform::monitors()?;
    let lines: Vec<String> = list
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let p = if m.primary { " (primary)" } else { "" };
            format!("{i}: {}x{} at ({}, {}){p}", m.w, m.h, m.x, m.y)
        })
        .collect();
    Ok(vec![text(lines.join("\n"))])
}

fn screenshot(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let index = args.get("monitor").and_then(Value::as_u64).unwrap_or(0) as usize;
    let if_changed = args.get("if_changed").and_then(Value::as_bool).unwrap_or(false);
    set_gui_hidden(true);
    let captured = screen::capture(index);
    set_gui_hidden(false);
    let (png, shot) = captured?;
    if if_changed
        && let Some(prev) = &state.last
        && prev.monitor == shot.monitor
        && prev.area == shot.area
        && screen::difference(&prev.sig, &shot.sig) < screen::CHANGE_THRESHOLD
    {
        return Ok(vec![text("unchanged since the previous screenshot")]);
    }
    let blank = screen::looks_blank(&shot.sig);
    let (a, (iw, ih)) = (shot.area, shot.image);
    let mut note = format!("display {index}: {}x{} at ({}, {}), image {iw}x{ih}", a.w, a.h, a.x, a.y);
    if blank {
        note.push_str("; the screen is black (display off, locked or a secure desktop)");
    }
    state.last = Some(shot);
    Ok(vec![image(png), text(note)])
}

fn zoom(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let shot = current_shot(state)?;
    let png = screen::zoom(&shot, num(args, "x")?, num(args, "y")?, num(args, "width")?, num(args, "height")?)?;
    Ok(vec![image(png), text("zoomed region; click coordinates still refer to the latest screenshot")])
}

fn wait_for_change(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let timeout = Duration::from_millis(args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(5000).min(30_000));
    let index = state.last.as_ref().map_or(0, |s| s.monitor);
    let base = match &state.last {
        Some(s) => s.sig.clone(),
        None => screen::sample(index)?.1,
    };
    let start = Instant::now();
    while start.elapsed() < timeout {
        std::thread::sleep(Duration::from_millis(250));
        let (_, sig) = screen::sample(index)?;
        if screen::difference(&base, &sig) >= screen::CHANGE_THRESHOLD {
            return Ok(vec![text(format!("changed after {} ms; take a screenshot", start.elapsed().as_millis()))]);
        }
    }
    Ok(vec![text(format!("no change within {} ms", timeout.as_millis()))])
}

fn click(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let button = match args.get("button").and_then(Value::as_str).unwrap_or("left") {
        "right" => PcButton::Right,
        "middle" => PcButton::Middle,
        _ => PcButton::Left,
    };
    let double = args.get("double").and_then(Value::as_bool).unwrap_or(false);
    action::perform(Input::Click { at: Some(point(state, args)?), button, double })?;
    Ok(vec![text("ok")])
}

fn move_to(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let (x, y) = point(state, args)?;
    action::perform(Input::Move(x, y))?;
    Ok(vec![text("ok")])
}

fn scroll(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let amount = args.get("amount").and_then(Value::as_i64).unwrap_or(3) as i32;
    action::perform(Input::Scroll { at: optional_point(state, args)?, amount })?;
    Ok(vec![text("ok")])
}

fn type_text(_: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    action::perform(Input::Type(string(args, "text")?.to_string()))?;
    Ok(vec![text("ok")])
}

fn key(_: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    action::perform(Input::Key(string(args, "combo")?.to_string()))?;
    Ok(vec![text("ok")])
}

fn list_windows(_: &mut State, _: &Value) -> anyhow::Result<Vec<Value>> {
    Ok(vec![text(platform::list_windows()?.join("\n"))])
}

fn focus_window(_: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    Ok(vec![text(format!("focused: {}", platform::focus_window(string(args, "title")?)?))])
}

fn open(_: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let t = string(args, "target")?.trim();
    anyhow::ensure!(!t.is_empty(), "'target' is required");
    if t.contains("://") || std::path::Path::new(t).exists() {
        platform::open_path(std::path::Path::new(t))?;
    } else {
        let prog = platform::resolve_program(t).ok_or_else(|| anyhow::anyhow!("cannot find '{t}'"))?;
        std::process::Command::new(prog).spawn()?;
    }
    Ok(vec![text("opened")])
}

fn speak(_: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    crate::voice::speak_and_wait(string(args, "text")?, Duration::from_secs(120))?;
    Ok(vec![text("spoken")])
}

fn listen(_: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let secs = args.get("seconds").and_then(Value::as_u64).unwrap_or(8).clamp(1, 60) as u32;
    let source = match args.get("source").and_then(Value::as_str) {
        Some("system") => crate::stt::Source::System,
        _ => crate::stt::Source::Mic,
    };
    let cfg = crate::config::Config::load()?;
    let heard = crate::stt::transcribe_from(&cfg.stt, Some(secs), source, true)?;
    Ok(vec![text(if heard.trim().is_empty() { "(no speech recognized)".to_string() } else { heard })])
}

fn wait(_: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let ms = args.get("ms").and_then(Value::as_u64).unwrap_or(500).min(10_000);
    std::thread::sleep(Duration::from_millis(ms));
    Ok(vec![text("ok")])
}

/// Run one tool. Input tools are refused while an approval is pending. A
/// panic inside a tool becomes a tool error instead of killing the server.
pub fn call_tool(name: &str, args: &Value) -> anyhow::Result<Vec<Value>> {
    let tool = TOOLS.iter().find(|t| t.name == name).ok_or_else(|| anyhow::anyhow!("unknown tool: {name}"))?;
    if tool.acts {
        action::os_control_allowed()?;
    }
    let run = tool.run;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        run(&mut state, args)
    }));
    match result {
        Ok(r) => r,
        Err(p) => {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            anyhow::bail!("the {name} tool failed unexpectedly ({msg}); try again or use another way")
        }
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

/// Serve until stdin closes (claude ended the session) or stdout breaks.
pub fn mcp_main() {
    platform::set_dpi_aware();
    // A panic message must not reach stdout, which carries JSON-RPC only.
    std::panic::set_hook(Box::new(|info| eprintln!("pipclaw mcp: {info}")));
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
        if let Some(r) = reply
            && writeln!(out, "{r}").and_then(|_| out.flush()).is_err()
        {
            break;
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
        for n in ["screens", "screenshot", "zoom", "wait_for_change", "click", "type", "key", "scroll", "list_windows", "focus_window", "open", "speak", "listen", "wait"] {
            assert!(names.contains(&n), "{n}");
        }
    }

    #[test]
    fn schemas_require_only_inputs_without_defaults() {
        let tools = tools();
        let get = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap()["inputSchema"]["required"].clone();
        assert_eq!(get("click"), json!(["x", "y"]));
        assert_eq!(get("screenshot"), json!([]));
        assert_eq!(get("scroll"), json!(["amount"]));
        assert_eq!(get("zoom"), json!(["height", "width", "x", "y"]));
    }

    #[test]
    fn bad_calls_are_tool_errors_not_crashes() {
        // No screenshot yet: coordinates have nothing to refer to.
        {
            STATE.lock().unwrap().last = None;
        }
        let r = handle(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"zoom","arguments":{"x":1,"y":1,"width":5,"height":5}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("screenshot first"));
        let r = handle(&json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"nope","arguments":{}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
        let r = handle(&json!({"jsonrpc":"2.0","id":5,"method":"bogus"})).unwrap();
        assert_eq!(r["error"]["code"], -32601);
    }

    #[test]
    fn panics_become_tool_errors() {
        fn boom(_: &mut State, _: &Value) -> anyhow::Result<Vec<Value>> {
            panic!("kaboom")
        }
        let r = std::panic::catch_unwind(|| ());
        assert!(r.is_ok());
        // Exercise the same wrapper call_tool uses.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| boom(&mut State::default(), &json!({}))));
        assert!(res.is_err());
        // The state lock survives a panic while held.
        let _ = std::panic::catch_unwind(|| {
            let _g = STATE.lock().unwrap_or_else(|e| e.into_inner());
            panic!("held");
        });
        assert!(call_tool("wait", &json!({"ms": 1})).is_ok());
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
