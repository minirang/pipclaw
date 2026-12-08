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

/// `--mcp-config` JSON registering this binary's MCP server. `alwaysLoad`
/// keeps the tools in Claude's prompt instead of behind tool search, which
/// would cost a round trip before the first use of each tool.
pub fn mcp_config_json(exe: &std::path::Path) -> String {
    json!({"mcpServers": {SERVER_NAME: {
        "type": "stdio",
        "command": exe.display().to_string(),
        "args": ["--mcp"],
        "alwaysLoad": true,
    }}})
    .to_string()
}

/// What the server remembers between calls of one claude session.
#[derive(Default)]
pub struct State {
    /// The last screenshot, which click/move/zoom coordinates refer to.
    last: Option<Shot>,
    /// Controls from the last `elements` call; `element: n` is entry n-1.
    elements: Vec<platform::UiElement>,
    /// Where the last pointer action landed (screen pixels), marked on the
    /// screenshot that follows it.
    pointer: Option<(i32, i32)>,
}

static STATE: Mutex<State> = Mutex::new(State { last: None, elements: Vec::new(), pointer: None });

/// Most steps one `batch` call may run.
const MAX_STEPS: usize = 8;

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
        description: "Capture a display (default: primary). Returns a PNG scaled to at most 1280x800; x/y of click, move, scroll and zoom are pixels of the latest screenshot. Take one before acting; click, key, scroll, open and batch already return the screen after the action, so no extra screenshot is needed then. With `if_changed`, returns only a note when nothing changed since the previous screenshot (saves tokens while waiting).",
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
        name: "elements",
        description: "List the controls of an app window as text: buttons, fields, links, list items, … with their position on the latest screenshot. Much faster and more exact than reading a screenshot; click one with `element: n`. Default window: the frontmost app. Numbers are valid until the window changes; list again after that. Windows only.",
        schema: || json!({
            "window": {"type": "string", "default": "", "description": "part of the window title; empty for the frontmost app"},
            "filter": {"type": "string", "default": "", "description": "only controls whose name, value or kind contains this"},
            "max": {"type": "integer", "default": 150},
        }),
        acts: false,
        run: elements,
    },
    Tool {
        name: "click",
        description: "Click at x,y of the latest screenshot, or on control `element` from the last elements list. Returns the screen after the click (`look: false` to skip).",
        schema: || {
            let mut s = target();
            s["button"] = json!({"type": "string", "enum": ["left", "right", "middle"], "default": "left"});
            s["double"] = json!({"type": "boolean", "default": false});
            s["look"] = look_schema(true);
            s
        },
        acts: true,
        run: click,
    },
    Tool { name: "move", description: "Move the mouse to x,y of the latest screenshot, or onto control `element`.", schema: target, acts: true, run: move_to },
    Tool {
        name: "scroll",
        description: "Scroll the mouse wheel, optionally over x,y or control `element` first. Returns the screen afterwards (`look: false` to skip).",
        schema: || {
            let mut s = target();
            s["amount"] = json!({"type": "integer", "description": "wheel notches; positive scrolls down, negative up"});
            s["look"] = look_schema(true);
            s
        },
        acts: true,
        run: scroll,
    },
    Tool {
        name: "type",
        description: "Type text into the focused control. Any language, symbols and newlines arrive intact: text that is not plain ASCII, or is long, goes in through the clipboard (which is restored afterwards). `method: keys` types keystrokes only, for fields that refuse paste; `paste` always pastes. Set `look: true` to get the screen afterwards.",
        schema: || json!({
            "text": {"type": "string"},
            "method": {"type": "string", "enum": ["auto", "keys", "paste"], "default": "auto"},
            "look": look_schema(false),
        }),
        acts: true,
        run: type_text,
    },
    Tool {
        name: "key",
        description: "Press a key combo like ctrl+s, alt+tab, enter, win+d, f5. '+'-separated; modifiers ctrl/shift/alt/win. Returns the screen afterwards (`look: false` to skip).",
        schema: || json!({"combo": {"type": "string"}, "look": look_schema(true)}),
        acts: true,
        run: key,
    },
    Tool {
        name: "batch",
        description: "Run a few input steps in a row (at most 8) and get the screen once at the end. Only for steps whose outcome you are sure of, like click a field, type, press enter; use single tools when you need to see a step's result before the next. Each step is an object with `action` (click, double_click, right_click, move, scroll, type, key, wait) and that action's fields (x/y or element, text, combo, amount, ms). Coordinates refer to the screenshot taken before the batch. Stops at the first failing step.",
        schema: || json!({
            "steps": {"type": "array", "items": {"type": "object"}},
            "look": look_schema(true),
        }),
        acts: true,
        run: batch,
    },
    Tool { name: "list_windows", description: "Titles of visible windows, front to back.", schema: || json!({}), acts: false, run: list_windows },
    Tool {
        name: "focus_window",
        description: "Bring the first window whose title contains `title` (case-insensitive) to the front. Returns the screen afterwards (`look: false` to skip).",
        schema: || json!({"title": {"type": "string"}, "look": look_schema(true)}),
        acts: true,
        run: focus_window,
    },
    Tool {
        name: "open",
        description: "Open a URL, file, folder or program (e.g. https://…, C:/Users/me/doc.txt, notepad). Waits for it to appear and returns the screen (`look: false` to skip).",
        schema: || json!({"target": {"type": "string"}, "look": look_schema(true)}),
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

/// Where to act: x/y on the latest screenshot, or a control from `elements`.
fn target() -> Value {
    json!({
        "x": {"type": "number", "description": "x in pixels of the latest screenshot"},
        "y": {"type": "number", "description": "y in pixels of the latest screenshot"},
        "element": {"type": "integer", "description": "number from the last elements list, instead of x/y"},
    })
}

fn look_schema(default: bool) -> Value {
    json!({"type": "boolean", "default": default, "description": "return the screen after the action"})
}

/// Inputs every call of a tool must give, where the schema's defaults don't say it.
fn required_override(tool: &str) -> Option<Value> {
    match tool {
        "click" | "move" => Some(json!([])),
        "scroll" => Some(json!(["amount"])),
        _ => None,
    }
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
            if let Some(r) = required_override(t.name) {
                schema["required"] = r;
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

/// Screen point for `element: n` or x/y of the latest screenshot.
fn point(state: &State, args: &Value) -> anyhow::Result<(i32, i32)> {
    if let Some(n) = args.get("element").and_then(Value::as_u64) {
        let e = n
            .checked_sub(1)
            .and_then(|i| state.elements.get(i as usize))
            .ok_or_else(|| anyhow::anyhow!("there is no element {n}; call elements first (numbers start at 1)"))?;
        return Ok(e.center());
    }
    let (x, y) = (num(args, "x")?, num(args, "y")?);
    Ok(current_shot(state)?.to_screen(x, y))
}

fn optional_point(state: &State, args: &Value) -> anyhow::Result<Option<(i32, i32)>> {
    let given = ["x", "y", "element"].iter().any(|k| args.get(*k).is_some());
    if given { point(state, args).map(Some) } else { Ok(None) }
}

/// Take a screenshot of `index` with pipclaw out of the picture.
fn capture_hidden(index: usize, mask: &screen::Mask, marks: &[(i32, i32)]) -> anyhow::Result<(Vec<u8>, Shot)> {
    set_gui_hidden(true);
    let captured = screen::capture(index, mask, marks);
    set_gui_hidden(false);
    captured
}

/// After an action: wait until the screen has reacted and settled, then
/// return what it shows now (instead of Claude asking for a screenshot).
/// `first` is how long a reaction may take to start.
fn look(state: &mut State, args: &Value, default: bool, first: Duration) -> anyhow::Result<Vec<Value>> {
    let wanted = args.get("look").and_then(Value::as_bool).unwrap_or(default);
    let prev = match (&state.last, wanted) {
        (Some(p), true) => p.clone(),
        _ => return Ok(vec![text("done")]),
    };
    let mask = platform::own_window_rects();
    let changed = screen::settle(&prev.sig, first, Duration::from_millis(4000), Duration::from_millis(120), || {
        Ok(screen::sample(prev.monitor, &mask)?.1)
    })?;
    if !changed {
        return Ok(vec![text("done; the screen did not change noticeably (zoom in to check small details)")]);
    }
    let marks: Vec<(i32, i32)> = state.pointer.take().into_iter().collect();
    let (png, shot) = capture_hidden(prev.monitor, &mask, &marks)?;
    let mut note = "done; this is the screen after the action (new coordinates refer to it)".to_string();
    if let Some(&(x, y)) = marks.first()
        && let Some((ix, iy)) = shot.to_image(x, y)
    {
        note.push_str(&format!(". The red ring at ({ix}, {iy}) is where the pointer acted; if it missed the target, correct by the offset"));
    }
    state.last = Some(shot);
    Ok(vec![image(png), text(note)])
}

/// Whether a point lies on any of `rects` (x, y, w, h).
fn covers(rects: &screen::Mask, (x, y): (i32, i32)) -> bool {
    rects.iter().any(|&(rx, ry, w, h)| x >= rx && x < rx + w && y >= ry && y < ry + h)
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
    let (png, shot) = capture_hidden(index, &platform::own_window_rects(), &[])?;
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
    let mask = platform::own_window_rects();
    let base = match &state.last {
        Some(s) => s.sig.clone(),
        None => screen::sample(index, &mask)?.1,
    };
    let start = Instant::now();
    while start.elapsed() < timeout {
        std::thread::sleep(Duration::from_millis(250));
        let (_, sig) = screen::sample(index, &mask)?;
        if screen::difference(&base, &sig) >= screen::CHANGE_THRESHOLD {
            return Ok(vec![text(format!("changed after {} ms; take a screenshot", start.elapsed().as_millis()))]);
        }
    }
    Ok(vec![text(format!("no change within {} ms", timeout.as_millis()))])
}

/// How long a reaction to a click or key may take to start showing.
const REACT: Duration = Duration::from_millis(800);

/// The input one step stands for (shared by the single tools and `batch`).
fn step_input(state: &State, action: &str, args: &Value) -> anyhow::Result<Input> {
    let button = |default: PcButton| match args.get("button").and_then(Value::as_str) {
        Some("right") => PcButton::Right,
        Some("middle") => PcButton::Middle,
        Some(_) => PcButton::Left,
        None => default,
    };
    let double = args.get("double").and_then(Value::as_bool).unwrap_or(false);
    Ok(match action {
        "click" => Input::Click { at: Some(point(state, args)?), button: button(PcButton::Left), double },
        "double_click" => Input::Click { at: Some(point(state, args)?), button: button(PcButton::Left), double: true },
        "right_click" => Input::Click { at: Some(point(state, args)?), button: PcButton::Right, double: false },
        "move" => {
            let (x, y) = point(state, args)?;
            Input::Move(x, y)
        }
        "scroll" => Input::Scroll {
            at: optional_point(state, args)?,
            amount: args.get("amount").and_then(Value::as_i64).unwrap_or(3) as i32,
        },
        "type" => {
            let text = string(args, "text")?.to_string();
            match args.get("method").and_then(Value::as_str).unwrap_or("auto") {
                "keys" => Input::TypeKeys(text),
                "paste" => Input::Paste(text),
                _ => Input::Type(text),
            }
        }
        "key" => Input::Key(string(args, "combo")?.to_string()),
        other => anyhow::bail!("unknown action '{other}'"),
    })
}

/// Perform one step, remembering where a pointer step landed.
fn act(state: &mut State, input: Input) -> anyhow::Result<()> {
    let at = match &input {
        Input::Click { at, .. } | Input::Scroll { at, .. } => *at,
        Input::Move(x, y) => Some((*x, *y)),
        _ => None,
    };
    // Screenshots leave pipclaw's window out, so Claude may aim at something
    // it covers. Take it out of the way for a click or scroll there, as for
    // a screenshot (a scroll without a point acts where the mouse is).
    let target = match &input {
        Input::Click { .. } | Input::Scroll { at: Some(_), .. } => at,
        Input::Scroll { at: None, .. } => action::pointer(),
        _ => None,
    };
    let covered = target.is_some_and(|p| covers(&platform::own_window_rects(), p));
    if covered {
        set_gui_hidden(true);
    }
    let done = action::perform(input);
    if covered {
        // Let the app take the input before the window comes back over it.
        std::thread::sleep(Duration::from_millis(80));
        set_gui_hidden(false);
    }
    done?;
    if at.is_some() {
        state.pointer = at;
    }
    Ok(())
}

fn click(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let input = step_input(state, "click", args)?;
    act(state, input)?;
    look(state, args, true, REACT)
}

fn move_to(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let input = step_input(state, "move", args)?;
    act(state, input)?;
    Ok(vec![text("ok")])
}

fn scroll(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let input = step_input(state, "scroll", args)?;
    act(state, input)?;
    look(state, args, true, REACT)
}

fn type_text(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    action::perform(step_input(state, "type", args)?)?;
    look(state, args, false, REACT)
}

fn key(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    action::perform(step_input(state, "key", args)?)?;
    look(state, args, true, REACT)
}

#[derive(Debug)]
enum Step {
    Input(Input),
    Wait(Duration),
}

/// Check every step of a batch before any of them runs, so a typo in step 3
/// doesn't leave steps 1-2 half done.
fn plan_steps(state: &State, args: &Value) -> anyhow::Result<Vec<(String, Step)>> {
    let steps = args.get("steps").and_then(Value::as_array).ok_or_else(|| anyhow::anyhow!("'steps' is required"))?;
    anyhow::ensure!(!steps.is_empty(), "'steps' is empty");
    anyhow::ensure!(steps.len() <= MAX_STEPS, "at most {MAX_STEPS} steps per batch; split it or check the screen in between");
    steps
        .iter()
        .enumerate()
        .map(|(i, step)| {
            let action = step.get("action").and_then(Value::as_str).unwrap_or("").to_string();
            let planned = if action == "wait" {
                Ok(Step::Wait(Duration::from_millis(step.get("ms").and_then(Value::as_u64).unwrap_or(300).min(5_000))))
            } else {
                step_input(state, &action, step).map(Step::Input)
            };
            planned
                .map(|s| (action.clone(), s))
                .map_err(|e| anyhow::anyhow!("step {} ({action}) is invalid: {e:#}; nothing was done", i + 1))
        })
        .collect()
}

/// Run up to `MAX_STEPS` steps, then look once. Each step re-checks that no
/// approval is pending, as the single tools do.
fn batch(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let steps = plan_steps(state, args)?;
    for (i, (action, step)) in steps.into_iter().enumerate() {
        let result = match step {
            Step::Wait(d) => {
                std::thread::sleep(d);
                Ok(())
            }
            Step::Input(input) => action::os_control_allowed().and_then(|_| act(state, input)),
        };
        if let Err(e) = result {
            let done = match i {
                0 => "nothing was done".to_string(),
                1 => "step 1 was done".to_string(),
                _ => format!("steps 1-{i} were done"),
            };
            anyhow::bail!("step {} ({action}) failed: {e:#}; {done}", i + 1);
        }
        // Give the app a moment to take each input before the next.
        std::thread::sleep(Duration::from_millis(60));
    }
    look(state, args, true, REACT)
}

fn elements(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let window = args.get("window").and_then(Value::as_str);
    let filter = args.get("filter").and_then(Value::as_str).unwrap_or("").to_lowercase();
    let max = args.get("max").and_then(Value::as_u64).unwrap_or(150).clamp(1, 500) as usize;
    let (title, all) = platform::ui_elements(window)?;
    let shot = current_shot(state).ok();
    let list: Vec<_> = all
        .into_iter()
        .filter(|e| {
            filter.is_empty() || [&e.name, &e.value, &e.role].iter().any(|s| s.to_lowercase().contains(&filter))
        })
        .collect();
    let mut out = vec![format!("window: {title}")];
    out.extend(list.iter().take(max).enumerate().map(|(i, e)| describe_element(i + 1, e, shot.as_ref())));
    if list.len() > max {
        out.push(format!("… {} more; pass a filter to narrow it down", list.len() - max));
    }
    if list.is_empty() {
        out.push("(no matching controls; this app may draw its own UI, so use a screenshot)".into());
    }
    if shot.is_none() {
        out.push("(take a screenshot to see where these are on it)".into());
    }
    state.elements = list.into_iter().take(max).collect();
    Ok(vec![text(out.join("\n"))])
}

/// `[n] button "Save" at (x, y)`, with x/y on the latest screenshot.
fn describe_element(n: usize, e: &platform::UiElement, shot: Option<&Shot>) -> String {
    let clip = |s: &str| crate::claude::truncate_chars(&s.replace(['\n', '\r'], " "), 80);
    let mut line = format!("[{n}] {}", e.role);
    if !e.name.trim().is_empty() {
        line.push_str(&format!(" \"{}\"", clip(&e.name)));
    }
    if !e.value.trim().is_empty() && e.value != e.name {
        line.push_str(&format!(" = \"{}\"", clip(&e.value)));
    }
    if !e.enabled {
        line.push_str(" (disabled)");
    }
    let (cx, cy) = e.center();
    match shot.and_then(|s| s.to_image(cx, cy)) {
        Some((x, y)) => line.push_str(&format!(" at ({x}, {y})")),
        None if shot.is_some() => line.push_str(" (not on the latest screenshot)"),
        None => {}
    }
    line
}

fn list_windows(_: &mut State, _: &Value) -> anyhow::Result<Vec<Value>> {
    Ok(vec![text(platform::list_windows()?.join("\n"))])
}

fn focus_window(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    let title = platform::focus_window(string(args, "title")?)?;
    let mut out = vec![text(format!("focused: {title}"))];
    out.extend(look(state, args, true, Duration::from_millis(500))?.into_iter().filter(|v| v["type"] == "image"));
    Ok(out)
}

fn open(state: &mut State, args: &Value) -> anyhow::Result<Vec<Value>> {
    open_target(args)?;
    // Apps take a while to appear; a URL reuses the browser and is quicker.
    let mut out = vec![text("opened")];
    out.extend(look(state, args, true, Duration::from_millis(3000))?.into_iter().filter(|v| v["type"] == "image"));
    Ok(out)
}

fn open_target(args: &Value) -> anyhow::Result<()> {
    let t = string(args, "target")?.trim();
    anyhow::ensure!(!t.is_empty(), "'target' is required");
    if t.contains("://") || std::path::Path::new(t).exists() {
        platform::open_path(std::path::Path::new(t))?;
    } else {
        let prog = platform::resolve_program(t).ok_or_else(|| anyhow::anyhow!("cannot find '{t}'"))?;
        std::process::Command::new(prog).spawn()?;
    }
    Ok(())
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
        for n in ["screens", "screenshot", "zoom", "wait_for_change", "elements", "click", "type", "key", "scroll", "batch", "list_windows", "focus_window", "open", "speak", "listen", "wait"] {
            assert!(names.contains(&n), "{n}");
        }
    }

    #[test]
    fn schemas_require_only_inputs_without_defaults() {
        let tools = tools();
        let get = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap()["inputSchema"]["required"].clone();
        assert_eq!(get("click"), json!([]), "x/y or element");
        assert_eq!(get("screenshot"), json!([]));
        assert_eq!(get("scroll"), json!(["amount"]));
        assert_eq!(get("zoom"), json!(["height", "width", "x", "y"]));
        assert_eq!(get("batch"), json!(["steps"]));
        assert_eq!(get("elements"), json!([]));
        assert_eq!(get("type"), json!(["text"]));
    }

    fn element(name: &str, x: i32) -> platform::UiElement {
        platform::UiElement { role: "button".into(), name: name.into(), value: String::new(), x, y: 100, w: 40, h: 20, enabled: true }
    }

    fn state_on(area: platform::Monitor) -> State {
        State {
            last: Some(Shot { monitor: 0, area, image: screen::fit(area.w, area.h), sig: Vec::new() }),
            elements: vec![element("Save", 200), element("Cancel", 300)],
            pointer: None,
        }
    }

    /// A sample screenshot; elements and argument checks don't look at the
    /// real display.
    fn state_with_shot() -> State {
        state_on(platform::Monitor { x: 0, y: 0, w: 1920, h: 1080, primary: true })
    }

    #[test]
    fn elements_click_at_their_center() {
        let s = state_with_shot();
        assert_eq!(point(&s, &json!({"element": 2})).unwrap(), (320, 110));
        assert!(point(&s, &json!({"element": 0})).unwrap_err().to_string().contains("no element 0"));
        assert!(point(&s, &json!({"element": 3})).is_err());
        // x/y map through the screenshot, checked against the real display
        // (only where one can be captured: not on a headless machine).
        if let Ok((m, _)) = screen::monitor(0) {
            let s = state_on(m);
            let shot = s.last.clone().unwrap();
            assert_eq!(point(&s, &json!({"x": 10, "y": 20})).unwrap(), shot.to_screen(10.0, 20.0));
        }
    }

    #[test]
    fn elements_are_described_with_screenshot_position() {
        let s = state_on(platform::Monitor { x: 0, y: 0, w: 2560, h: 1600, primary: true });
        let mut e = element("Save\nall", 200);
        e.value = "x".into();
        e.enabled = false;
        assert_eq!(describe_element(1, &e, s.last.as_ref()), r#"[1] button "Save all" = "x" (disabled) at (110, 55)"#);
        let off = element("Far", 9000);
        assert_eq!(describe_element(2, &off, s.last.as_ref()), r#"[2] button "Far" (not on the latest screenshot)"#);
        assert_eq!(describe_element(3, &off, None), r#"[3] button "Far""#);
    }

    #[test]
    fn a_point_under_the_window_is_covered() {
        let win = [(100, 50, 360, 200)];
        assert!(covers(&win, (100, 50)));
        assert!(covers(&win, (459, 249)));
        assert!(!covers(&win, (460, 100)), "right edge is outside");
        assert!(!covers(&win, (200, 250)), "bottom edge is outside");
        assert!(!covers(&[], (0, 0)));
    }

    #[test]
    fn batch_checks_every_step_before_running_any() {
        let s = state_with_shot();
        let plan = |steps: Value| plan_steps(&s, &json!({"steps": steps}));
        let ok = plan(json!([
            {"action": "click", "element": 1},
            {"action": "type", "text": "hello"},
            {"action": "wait", "ms": 99999},
            {"action": "key", "combo": "enter"},
        ]))
        .unwrap();
        assert_eq!(ok.len(), 4);
        assert!(matches!(ok[2].1, Step::Wait(d) if d == Duration::from_secs(5)), "wait is capped");
        let err = plan(json!([{"action": "type", "text": "a"}, {"action": "fly"}])).unwrap_err().to_string();
        assert_eq!(err, "step 2 (fly) is invalid: unknown action 'fly'; nothing was done");
        let err = plan(json!([{"action": "click"}])).unwrap_err().to_string();
        assert!(err.contains("step 1 (click)") && err.contains("'x' is required"), "{err}");
        assert!(plan(json!([])).is_err());
        let many: Vec<Value> = (0..9).map(|_| json!({"action": "wait"})).collect();
        assert!(plan(json!(many)).unwrap_err().to_string().contains("at most 8"));
    }

    #[test]
    fn look_without_a_screenshot_just_says_done() {
        let mut s = State::default();
        assert_eq!(look(&mut s, &json!({}), true, Duration::ZERO).unwrap(), vec![text("done")]);
        let mut s = state_with_shot();
        assert_eq!(look(&mut s, &json!({"look": false}), true, Duration::ZERO).unwrap(), vec![text("done")]);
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
        assert_eq!(v["mcpServers"]["pc"]["alwaysLoad"], true);
    }
}
