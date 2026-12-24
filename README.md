# pipclaw

**Type one line into a small window in the corner of your screen, and Claude looks at your PC and gets the job done.**

pipclaw is a lightweight PIP (picture-in-picture) launcher for [Claude Code](https://docs.anthropic.com/claude-code). One always-on-top input bar hands tasks to Claude and shows progress and results right away, without opening Claude Desktop. Security approvals, an emergency stop and screen-control tools all live in a single executable. Claude answers in the language you write in.

## What it does

- Answers directly: translation, math, writing and explanations are answered at once, without tools.
- Operates the PC: tasks that need your accounts, apps or files are done by Claude looking at the screen and using the mouse and keyboard. For example: "Summarize this week's events from my calendar", "Sort the screenshots on my desktop into folders by date".
- Uses your signed-in browser: sites that need a login (mail, calendar, shopping) are opened in the browser you are already signed in to.
- Listens and speaks: reads answers aloud, and transcribes your microphone or what the PC is playing (transcription needs a local speech-to-text tool).

## Features

| | |
|---|---|
| PIP window | Borderless, always on top. Show/hide hotkey, hide to tray, dark/light theme, adjustable opacity, resizable from the bottom-right corner (within limits) |
| Answers | Copy any message, read any answer aloud (and stop or replay it); Stop ends the current task but keeps the conversation and what Claude opened |
| Files and pictures | Pictures in answers are shown; file paths open the file (programs are shown in their folder, never run); files Claude wrote and published artifacts get a row to open them |
| Conversations | Continue sessions, list of recent conversations, past messages, tool calls and thinking (reopening shows where you left off, and "Show earlier" goes back to the start), unsent text is kept, model picker |
| Plan usage | How much of the 5-hour and weekly limits is used and when they reset, in the status row and the settings (Claude subscriptions) |
| Screen control | Built-in MCP server: screenshots of any display, app controls read as text (Windows), zoom for small text, click, type, keys, scroll, short action batches, windows, open, speak, listen. Actions return the screen once it has settled |
| Quick replies | claude keeps running between messages and starts while you type, so a reply does not wait for it to load |
| Security hook | Every tool call is checked against rules. Dangerous actions are blocked, risky ones need your approval, and any failure blocks |
| Emergency stop | `Ctrl+Alt+Q` anywhere ends Claude and everything it started |
| Clear failures | Usage limits, sign-in problems, server overload and network errors are explained in plain words |

## How it works

```
 [pipclaw window] ──task──▶ claude -p (Claude Code CLI)
        ▲                       │
        │ progress              ├─ every tool call ──▶ pipclaw --hook (security check, approval if needed)
        │                       └─ screen control ───▶ pipclaw --mcp  (screenshots, mouse, keyboard)
        └──────── approvals / results ◀─────────────────┘
```

One executable plays three roles: the window, Claude Code's `PreToolUse` security hook, and the screen-control MCP server. pipclaw passes the hook and the MCP server to every run itself, so your own Claude Code settings are left untouched.

## Getting started

**You need**

- Windows 10/11 (Linux: basic support, see below)
- [Rust](https://rustup.rs) 1.88 or later
- Claude Code: if [Claude Desktop](https://claude.ai/download) is installed, the Claude Code inside it is found automatically. To install it separately, run `irm https://claude.ai/install.ps1 | iex` in PowerShell.

**Build and run**

```powershell
git clone https://github.com/minirang/pipclaw.git
cd pipclaw
cargo run --release
```

Type a task into the bar and press Enter. `Alt+Space` hides and shows the window.

## Settings

Most settings can be changed in the app (gear icon).

Settings file:
- `%APPDATA%\pipclaw\config.toml` (default)
- a `config.toml` next to `pipclaw.exe` is used instead, if present (portable mode)

There is nothing to set up by hand: the folder and the file (with every option explained) are created on the first start. If the file can't be read, for example after a typo, pipclaw starts with the default settings and keeps the old file next to it as `config.unreadable-….toml`.

Every option and the default security rules are described in [`config.example.toml`](config.example.toml). Extra Claude Code flags (`extra_args`) and extra MCP servers (`mcp_configs`) can be added there too.

### Voice input (optional)

The microphone button and the `listen` tool use a local speech-to-text program such as [whisper.cpp](https://github.com/ggml-org/whisper.cpp).

1. Download the Windows zip from the whisper.cpp releases and a model file (e.g. `ggml-large-v3-turbo.bin`).
2. In the settings, set **Voice command** to `"C:/tools/whisper/whisper-cli.exe" -m {model} -f {wav} -nt` and **Voice model** to the model file.

## Security

pipclaw focuses on keeping Claude from doing something dangerous by mistake.

- **Blocked**: formatting disks, deleting the root or home folder, deleting inside system folders, running downloaded scripts directly, …
- **Ask first**: deleting files, force-pushing, installing packages, killing processes, touching sensitive files, opening the Run dialog (Win+R), …
- Only real clicks by a person count on [Allow]; injected input and UI automation are ignored.
- If the hook fails or times out, the action is blocked.

The rules are regular expressions and cannot stop deliberate workarounds. Check the results of important tasks yourself. See [SECURITY.md](SECURITY.md).

## Linux

The structure is cross-platform and the Linux parts are in place, but they are not tested as much as Windows:

- Screenshots via `grim` (Wayland), `maim` or ImageMagick `import` (X11); displays from `xrandr`
- Windows via `wmctrl`; speech via `espeak-ng`
- Reading app controls as text (`elements`) is Windows-only for now; screenshots work instead
- No tray icon (use the hotkey); claude is stopped when pipclaw exits

## Development

```powershell
cargo test                      # tests
cargo build --features shot     # window previews (see src/shot.rs)
```

| Module | Role |
|---|---|
| `app`, `ui`, `timeline` | PIP window, theme and widgets, log |
| `claude`, `history` | CLI launch, stream parsing, failure diagnosis, past conversations |
| `hook`, `policy`, `approval`, `ipc` | security hook, rules, approval card, hook ↔ window messages |
| `mcp`, `screen`, `action` | screen-control MCP server (one tool table), capture and change detection, keyboard/mouse |
| `voice`, `stt` | speech output, recording and transcription |
| `config`, `tray`, `platform` | settings, tray icon, OS-specific code |

## License

[Apache License 2.0](LICENSE)
