//! Dev-only preview (cargo feature `shot`): render the window in a canned
//! state, save one frame as PNG, and exit. Used to check the look without a
//! claude CLI or a person at the screen.
//!
//! `PIPCLAW_SHOT=out.png PIPCLAW_DEMO=<state>` where state is one of
//! `idle`, `typing`, `running`, `done`, `approval`, `settings`, `error`, `computer`.
//! Point `PIPCLAW_CONFIG_DIR` / `PIPCLAW_SOCKET` at scratch values so
//! the real config and a running instance are left alone.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{self, ViewportCommand};

use crate::app::{App, Mode};
use crate::approval::PendingApproval;
use crate::timeline::Entry;

pub struct Shot {
    out: PathBuf,
    demo: String,
    frame: u32,
    requested: bool,
    done: Arc<AtomicBool>,
}

impl Shot {
    pub fn from_env() -> Option<Shot> {
        let out = std::env::var_os("PIPCLAW_SHOT")?;
        Some(Shot {
            out: PathBuf::from(out),
            demo: std::env::var("PIPCLAW_DEMO").unwrap_or_else(|_| "idle".into()),
            frame: 0,
            requested: false,
            done: Arc::new(AtomicBool::new(false)),
        })
    }
}

fn ago(secs: u64) -> Instant {
    Instant::now().checked_sub(Duration::from_secs(secs)).unwrap_or_else(Instant::now)
}

/// Fill the app with the canned state.
pub fn prepare(app: &mut App) {
    let Some(demo) = app.shot.as_ref().map(|s| s.demo.clone()) else { return };
    // "<state>-light" previews the light theme.
    let demo = match demo.strip_suffix("-light") {
        Some(d) => {
            app.config.ui.theme = "light".into();
            crate::ui::set_theme(&app.ctx_for_preview(), true);
            d.to_string()
        }
        None => demo,
    };
    // Sample data only: nothing here touches real files.
    let now = crate::config::now_secs();
    app.state.sessions.clear();
    app.state.remember("old-2", "Meeting notes in Notepad", "C:/Users/me", now - 86400 * 2);
    app.state.remember("old-1", "Exchange rate in the browser", "C:/Users/me", now - 3600 * 3);
    app.state.session_id = None;
    let tool = |n: &str, d: &str| Entry::Tool { name: n.into(), detail: d.into() };
    let run_log = vec![
        Entry::User("(sample) Move last week's PDFs in Downloads into a 'Sorted' folder".into()),
        Entry::Text("I'll look in Downloads for PDFs from last week.".into()),
        tool("Bash", "Get-ChildItem ~/Downloads -Filter *.pdf | Where LastWriteTime -gt (Get-Date).AddDays(-7)"),
        tool("Bash", "New-Item -ItemType Directory ~/Downloads/Sorted -Force"),
        tool("Bash", "Move-Item ~/Downloads/*.pdf ~/Downloads/Sorted/"),
    ];
    match demo.as_str() {
        "typing" => app.input = "Open Notepad and list my tasks for today".into(),
        "running" => {
            app.state.remember("3f9a2c71-demo", "(sample) Sort PDFs", "C:/Users/me", now - 30);
            app.log = run_log;
            app.mode = Mode::Running;
            app.set_run_started(ago(14));
        }
        "done" => {
            app.state.remember("3f9a2c71-demo", "(sample) Sort PDFs", "C:/Users/me", now - 30);
            app.log = run_log;
            app.log.push(Entry::Result {
                text: "Moved **4 PDFs** into `Sorted`.\n\n| File | Size |\n|---|---|\n| quote.pdf | 120KB |\n| receipt_1129.pdf | 48KB |\n\n- Nothing was deleted\n- Duplicates were skipped".into(),
                meta: "18.4s · 4 turns · $0.031".into(),
                is_error: false,
            });
            app.mode = Mode::Done;
            app.set_run_took(Duration::from_millis(18_400));
        }
        "approval" => {
            app.state.remember("3f9a2c71-demo", "(sample) Sort PDFs", "C:/Users/me", now - 30);
            app.log = vec![
                Entry::User("(sample) Clean the build folder and force-push to main".into()),
                tool("Bash", "cargo clean"),
                tool("Bash", "git push --force origin main"),
            ];
            app.mode = Mode::Running;
            app.set_run_started(ago(9));
            let mut p = PendingApproval::preview(
                "Bash",
                "git push --force origin main",
                r"\bgit\s+push\b.*\s(--force\S*|-f)(\s|$)",
            );
            p.received_at = ago(19);
            app.approvals.push(p, ago(2));
        }
        "settings" => app.show_settings = true,
        "history" => {
            app.state.remember("old-1", "Exchange rate in the browser", "C:/Users/me", now - 3600 * 3);
            app.log = crate::history::from_transcript(concat!(
                r#"{"type":"user","message":{"content":"(sample) Check today's dollar exchange rate in the browser"}}"#, "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"A web search is enough; no login needed."}]}}"#, "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"WebSearch","input":{"query":"USD EUR exchange rate"}}]}}"#, "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Today **1 USD = 0.92 EUR** or so.\n\n- Up 0.3% from yesterday\n- Bank rates can differ slightly"}]}}"#, "\n",
                r#"{"type":"user","message":{"content":"(sample) And the yen?"}}"#, "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"About **151 JPY** per dollar."}]}}"#
            ));
            app.mode = Mode::Done;
        }
        "computer" => {
            app.state.remember("3f9a2c71-demo", "(sample) Sort PDFs", "C:/Users/me", now - 30);
            app.log = vec![
                Entry::User("(sample) Write today's meeting summary in Notepad and save it to the desktop".into()),
                tool("Open", "notepad"),
                tool("Screenshot", ""),
            ];
            // A stand-in desktop: a gradient with a white "window".
            let (w, h) = (1280u32, 720u32);
            let mut px = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    let win = (300..980).contains(&x) && (120..560).contains(&y);
                    let bar = win && y < 150;
                    let c = if bar { [60, 64, 72] } else if win { [250, 250, 250] } else { [(20 + x / 16) as u8, (40 + y / 12) as u8, 120] };
                    px.extend_from_slice(&[c[0], c[1], c[2], 255]);
                }
            }
            let png = crate::screen::png_bytes(&px, w, h).expect("encode");
            app.push_screenshot(&png);
            app.log.push(tool("Click", "(640, 300)"));
            app.log.push(tool("Type", "12/6 summary: release date fixed, 2 more QA days"));
            app.log.push(tool("Key", "ctrl+s"));
            app.mode = Mode::Running;
            app.set_run_started(ago(23));
        }
        "error" => {
            app.log = vec![
                Entry::User("(sample) Empty the screenshots folder on the desktop".into()),
                tool("Bash", "Remove-Item C:\\Windows\\Temp\\* -Recurse"),
                Entry::ToolError("The user blocked this action for security reasons. Do not try the same action again…".into()),
                Entry::Notice("Blocked: Bash (remove-item … windows)".into()),
                Entry::Text("I'll clean only the Screenshots folder on the desktop instead of a system folder.".into()),
                Entry::Error("claude exited with code 1".into()),
            ];
            app.mode = Mode::Done;
        }
        _ => {}
    }
}

/// Wait for layout and the resize to settle, grab a frame, save it, quit.
pub fn tick(app: &mut App, ctx: &egui::Context) {
    let Some(s) = app.shot.as_mut() else { return };
    s.frame += 1;
    if s.done.load(Ordering::SeqCst) {
        ctx.send_viewport_cmd(ViewportCommand::Close);
        return;
    }
    if s.frame >= 20 && !s.requested {
        s.requested = true;
        let (out, done) = (s.out.clone(), s.done.clone());
        let c = ctx.clone();
        ctx.request_screenshot(move |img| {
            if let Err(e) = save_png(&out, &img) {
                eprintln!("screenshot failed: {e}");
            }
            done.store(true, Ordering::SeqCst);
            c.request_repaint();
        });
    }
    ctx.request_repaint_after(Duration::from_millis(30));
}

fn save_png(path: &std::path::Path, img: &egui::ColorImage) -> anyhow::Result<()> {
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let [w, h] = img.resolution();
    let mut enc = png::Encoder::new(file, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header()?;
    let bytes: Vec<u8> = img.pixels().iter().flat_map(|p| p.to_srgba_unmultiplied()).collect();
    writer.write_image_data(&bytes)?;
    Ok(())
}
