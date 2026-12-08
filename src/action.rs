//! `--action`: keyboard and mouse control for Claude. All `enigo` use lives here.

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use clap::{Parser, Subcommand, ValueEnum};
use enigo::{Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};

use crate::ipc::{self, Request, Response};
use crate::platform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modifier {
    Ctrl,
    Shift,
    Alt,
    Meta,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyName {
    Char(char),
    F(u8),
    Named(&'static str),
}

const NAMED: &[&str] = &[
    "enter", "esc", "tab", "space", "backspace", "delete", "up", "down", "left", "right", "home",
    "end", "pageup", "pagedown",
];

/// Parse `ctrl+shift+s` style combos: `+`-separated, case-insensitive.
pub fn parse_combo(s: &str) -> anyhow::Result<(Vec<Modifier>, KeyName)> {
    let lower = s.trim().to_lowercase();
    if lower.is_empty() {
        bail!("empty key combo");
    }
    let parts: Vec<&str> = lower.split('+').collect();
    let (key, mods) = parts.split_last().expect("split yields at least one part");
    let mut modifiers = Vec::new();
    for m in mods {
        modifiers.push(match *m {
            "ctrl" | "control" => Modifier::Ctrl,
            "shift" => Modifier::Shift,
            "alt" => Modifier::Alt,
            "meta" | "win" | "super" | "cmd" => Modifier::Meta,
            other => bail!("unknown modifier: '{other}'"),
        });
    }
    if key.is_empty() {
        bail!("no key in combo: '{s}'");
    }
    if let Some(name) = NAMED.iter().find(|n| **n == *key) {
        return Ok((modifiers, KeyName::Named(name)));
    }
    if let Some(num) = key.strip_prefix('f').filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
        return match num.parse::<u8>() {
            Ok(n) if (1..=24).contains(&n) => Ok((modifiers, KeyName::F(n))),
            _ => Err(anyhow!("unsupported function key: '{key}'")),
        };
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok((modifiers, KeyName::Char(c))),
        _ => Err(anyhow!("unknown key: '{key}'")),
    }
}

#[derive(Parser, Debug)]
#[command(name = "pipclaw --action", no_binary_name = true, allow_negative_numbers = true)]
struct ActionCli {
    #[command(subcommand)]
    cmd: ActionCmd,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Subcommand, Debug)]
enum ActionCmd {
    /// Type text.
    Type { text: String },
    /// Press a key combo, e.g. ctrl+shift+s.
    Key { combo: String },
    /// Click, optionally after moving to --x/--y.
    Click {
        #[arg(long, value_enum, default_value = "left")]
        button: MouseButton,
        #[arg(long, requires = "y")]
        x: Option<i32>,
        #[arg(long, requires = "x")]
        y: Option<i32>,
    },
    /// Move the mouse to absolute coordinates.
    Move { x: i32, y: i32 },
    /// Record the microphone and print the transcript.
    Stt {
        #[arg(long)]
        seconds: Option<u32>,
    },
}

/// Run an action; returns the process exit code.
pub fn run_action(args: Vec<String>) -> i32 {
    let cli = match ActionCli::try_parse_from(&args) {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() { 2 } else { 0 };
            let _ = e.print();
            return code;
        }
    };
    // Validate everything that can be validated before any IPC or input synthesis.
    let combo = match &cli.cmd {
        ActionCmd::Key { combo } => match parse_combo(combo) {
            Ok(c) => Some(c),
            Err(e) => {
                eprintln!("{e:#}");
                return 1;
            }
        },
        _ => None,
    };
    // STT only reads the microphone and runs the user's whisper command; it
    // synthesizes no OS input, so it skips the approval-pending ActionCheck.
    if let ActionCmd::Stt { seconds } = &cli.cmd {
        return match crate::config::Config::load()
            .and_then(|c| crate::stt::transcribe(&c.stt, *seconds))
        {
            Ok(text) => {
                println!("{text}");
                0
            }
            Err(e) => {
                eprintln!("{e:#}");
                1
            }
        };
    }
    // No GUI (Err) or an explicit allow proceeds; anything else the GUI says refuses.
    match ipc::request(&platform::socket_name(), &Request::ActionCheck, Duration::from_secs(2)) {
        Ok(Response::ActionCheck { allowed: true }) | Err(_) => {}
        Ok(_) => {
            eprintln!("OS control is not allowed while an approval is pending");
            return 3;
        }
    }
    match execute(cli.cmd, combo) {
        Ok(()) => {
            println!("ok");
            0
        }
        Err(e) => {
            eprintln!("{e:#}");
            1
        }
    }
}

fn execute(cmd: ActionCmd, combo: Option<(Vec<Modifier>, KeyName)>) -> anyhow::Result<()> {
    let mut enigo = Enigo::new(&Settings::default()).context("cannot initialize keyboard/mouse input")?;
    match cmd {
        ActionCmd::Type { text } => enigo.text(&text)?,
        ActionCmd::Key { .. } => {
            let (mods, key) = combo.expect("combo parsed for key");
            press_combo(&mut enigo, &mods, key)?;
        }
        ActionCmd::Click { button, x, y } => {
            if let (Some(x), Some(y)) = (x, y) {
                move_pointer(&mut enigo, x, y)?;
            }
            let b = match button {
                MouseButton::Left => Button::Left,
                MouseButton::Right => Button::Right,
                MouseButton::Middle => Button::Middle,
            };
            enigo.button(b, Direction::Click)?;
        }
        ActionCmd::Move { x, y } => move_pointer(&mut enigo, x, y)?,
        ActionCmd::Stt { .. } => unreachable!("stt is handled before execute"),
    }
    Ok(())
}

/// Refuse OS control while the GUI has an approval pending (so Claude can't
/// click its own approval). No GUI running means nothing to protect: allowed.
pub fn os_control_allowed() -> anyhow::Result<()> {
    match ipc::request(&platform::socket_name(), &Request::ActionCheck, Duration::from_secs(2)) {
        Ok(Response::ActionCheck { allowed: true }) | Err(_) => Ok(()),
        Ok(_) => bail!("OS control is not allowed while an approval is pending; wait for the user to answer"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcButton {
    Left,
    Right,
    Middle,
}

/// One input to synthesize; coordinates are screen pixels.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// Text, the reliable way for its content (see `should_paste`).
    Type(String),
    /// Text as keystrokes only (fields that refuse paste).
    TypeKeys(String),
    /// Text through the clipboard only.
    Paste(String),
    Key(String),
    Click { at: Option<(i32, i32)>, button: PcButton, double: bool },
    Move(i32, i32),
    /// Positive `amount` scrolls down.
    Scroll { at: Option<(i32, i32)>, amount: i32 },
}

/// Synthesize `input`. Callers check `os_control_allowed` first.
pub fn perform(input: Input) -> anyhow::Result<()> {
    let combo = match &input {
        Input::Key(c) => Some(parse_combo(c)?),
        _ => None,
    };
    let mut enigo = Enigo::new(&Settings::default()).context("cannot initialize keyboard/mouse input")?;
    match input {
        Input::Type(t) if should_paste(&t) => {
            if paste_text(&mut enigo, &t).is_err() {
                type_keys(&mut enigo, &t)?;
            }
        }
        Input::Type(t) | Input::TypeKeys(t) => type_keys(&mut enigo, &t)?,
        Input::Paste(t) => paste_text(&mut enigo, &t)?,
        Input::Key(_) => {
            let (mods, key) = combo.expect("parsed above");
            press_combo(&mut enigo, &mods, key)?;
        }
        Input::Click { at, button, double } => {
            if let Some((x, y)) = at {
                move_pointer(&mut enigo, x, y)?;
                std::thread::sleep(Duration::from_millis(30));
            }
            let b = match button {
                PcButton::Left => Button::Left,
                PcButton::Right => Button::Right,
                PcButton::Middle => Button::Middle,
            };
            enigo.button(b, Direction::Click)?;
            if double {
                std::thread::sleep(Duration::from_millis(60));
                enigo.button(b, Direction::Click)?;
            }
        }
        Input::Move(x, y) => move_pointer(&mut enigo, x, y)?,
        Input::Scroll { at, amount } => {
            if let Some((x, y)) = at {
                move_pointer(&mut enigo, x, y)?;
            }
            enigo.scroll(amount, enigo::Axis::Vertical)?;
        }
    }
    Ok(())
}

/// Where the mouse pointer is now, in screen pixels.
pub fn pointer() -> Option<(i32, i32)> {
    Enigo::new(&Settings::default()).ok()?.location().ok()
}

/// Whether text should go through the clipboard. Synthetic keystrokes for
/// anything beyond plain ASCII (Hangul, kana, accents, emoji, …) can be
/// mangled by input methods and some apps when they arrive fast, and long
/// text takes long to type; a paste arrives intact and at once.
pub fn should_paste(text: &str) -> bool {
    !text.is_ascii() || text.chars().count() > 40 || text.contains('\n')
}

/// Type as keystrokes; non-ASCII one character at a time with a short gap,
/// so input methods keep up. Line breaks are real Enter presses (a typed
/// newline character can arrive as two).
fn type_keys(enigo: &mut Enigo, text: &str) -> anyhow::Result<()> {
    let text = text.replace("\r\n", "\n");
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            enigo.key(Key::Return, Direction::Click)?;
        }
        if line.is_ascii() {
            enigo.text(line)?;
            continue;
        }
        let mut buf = [0u8; 4];
        for c in line.chars() {
            enigo.text(c.encode_utf8(&mut buf))?;
            std::thread::sleep(Duration::from_millis(8));
        }
    }
    Ok(())
}

/// What was on the clipboard before a paste, to put back afterwards.
enum Saved {
    Text(String),
    Image(arboard::ImageData<'static>),
    Nothing,
}

/// Paste `text` with Ctrl+V and put the user's clipboard back (text or
/// image; other kinds of content are not kept).
fn paste_text(enigo: &mut Enigo, text: &str) -> anyhow::Result<()> {
    let mut cb = arboard::Clipboard::new().map_err(|e| anyhow!("the clipboard is unavailable: {e}"))?;
    let saved = match cb.get_text() {
        Ok(t) => Saved::Text(t),
        Err(_) => cb.get_image().map(|i| Saved::Image(i.to_owned_img())).unwrap_or(Saved::Nothing),
    };
    cb.set_text(text).map_err(|e| anyhow!("cannot put the text on the clipboard: {e}"))?;
    std::thread::sleep(Duration::from_millis(40));
    let pasted = press_combo(enigo, &[Modifier::Ctrl], KeyName::Char('v'));
    // The app reads the clipboard after it gets the key; give it time first.
    std::thread::sleep(Duration::from_millis(300));
    let _ = match saved {
        Saved::Text(t) => cb.set_text(t),
        Saved::Image(i) => cb.set_image(i),
        Saved::Nothing => cb.clear(),
    };
    pasted
}

/// Move to virtual-screen coordinates. The platform call reaches every
/// display; enigo's absolute moves are relative to the primary one only.
fn move_pointer(enigo: &mut Enigo, x: i32, y: i32) -> anyhow::Result<()> {
    if platform::move_cursor(x, y).is_err() {
        enigo.move_mouse(x, y, Coordinate::Abs)?;
    }
    Ok(())
}

fn modifier_key(m: Modifier) -> Key {
    match m {
        Modifier::Ctrl => Key::Control,
        Modifier::Shift => Key::Shift,
        Modifier::Alt => Key::Alt,
        Modifier::Meta => Key::Meta,
    }
}

fn to_key(k: KeyName) -> Key {
    match k {
        KeyName::Char(c) => Key::Unicode(c),
        KeyName::F(n) => match n {
            1 => Key::F1,
            2 => Key::F2,
            3 => Key::F3,
            4 => Key::F4,
            5 => Key::F5,
            6 => Key::F6,
            7 => Key::F7,
            8 => Key::F8,
            9 => Key::F9,
            10 => Key::F10,
            11 => Key::F11,
            12 => Key::F12,
            13 => Key::F13,
            14 => Key::F14,
            15 => Key::F15,
            16 => Key::F16,
            17 => Key::F17,
            18 => Key::F18,
            19 => Key::F19,
            20 => Key::F20,
            21 => Key::F21,
            22 => Key::F22,
            23 => Key::F23,
            _ => Key::F24,
        },
        KeyName::Named(n) => match n {
            "enter" => Key::Return,
            "esc" => Key::Escape,
            "tab" => Key::Tab,
            "space" => Key::Space,
            "backspace" => Key::Backspace,
            "delete" => Key::Delete,
            "up" => Key::UpArrow,
            "down" => Key::DownArrow,
            "left" => Key::LeftArrow,
            "right" => Key::RightArrow,
            "home" => Key::Home,
            "end" => Key::End,
            "pageup" => Key::PageUp,
            _ => Key::PageDown,
        },
    }
}

fn press_combo(enigo: &mut Enigo, mods: &[Modifier], key: KeyName) -> anyhow::Result<()> {
    let mut pressed = Vec::new();
    let mut result = Ok(());
    for m in mods {
        let k = modifier_key(*m);
        match enigo.key(k, Direction::Press) {
            Ok(()) => pressed.push(k),
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    if result.is_ok() {
        result = enigo.key(to_key(key), Direction::Click);
    }
    // Always release what was pressed, so a failure never leaves a modifier stuck.
    for k in pressed.into_iter().rev() {
        let _ = enigo.key(k, Direction::Release);
    }
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_short_ascii_is_typed_as_keys() {
        assert!(!should_paste("hello world"));
        assert!(!should_paste("C:/Users/me/a.txt"));
        for t in ["안녕하세요", "こんにちは", "café", "emoji 😀", "line1\nline2", &"a".repeat(41)] {
            assert!(should_paste(t), "{t}");
        }
    }

    #[test]
    fn combos() {
        assert_eq!(parse_combo("ctrl+shift+s").unwrap(), (vec![Modifier::Ctrl, Modifier::Shift], KeyName::Char('s')));
        assert_eq!(parse_combo("Alt+F4").unwrap(), (vec![Modifier::Alt], KeyName::F(4)));
        assert_eq!(parse_combo("win+r").unwrap(), (vec![Modifier::Meta], KeyName::Char('r')));
        assert_eq!(parse_combo("enter").unwrap(), (vec![], KeyName::Named("enter")));
        for bad in ["", "ctrl+", "foo+x", "ctrl+f99"] {
            assert!(parse_combo(bad).is_err(), "{bad}");
        }
    }
}
