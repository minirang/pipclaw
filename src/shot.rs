//! Dev-only preview (cargo feature `shot`): render the window in a canned
//! state, save one frame as PNG, and exit. Used to check the look without a
//! claude CLI or a person at the screen.
//!
//! `PIPCLAW_SHOT=out.png PIPCLAW_DEMO=<state>` where state is one of
//! `idle`, `typing`, `running`, `done`, `approval`, `settings`, `error`,
//! `computer`, `history`, `sessions` (list open), `reopen` (long finished
//! conversation), `stopping`.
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

/// Whether the preview shows `demo` (e.g. to open a menu by itself).
pub fn is(app: &App, demo: &str) -> bool {
    app.shot.as_ref().is_some_and(|s| s.demo.trim_end_matches("-light") == demo)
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
        "typing-long" => {
            app.input = "(예시) 다운로드 폴더에서 지난주에 받은 PDF만 골라 '정리' 폴더로 옮기고, 파일 이름 앞에 날짜를 붙인 다음 목록을 표로 보여줘".into()
        }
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
            p.purpose = "(예시) 정리한 커밋을 원격 main에 강제로 올리기".into();
            app.approvals.push(p, ago(2));
        }
        "settings" | "settings-more" => app.show_settings = true,
        "sessions" => {
            app.state.remember("old-3", "(sample) A very long conversation title that would not fit next to the time and the delete button", "C:/Users/me", now - 60 * 7);
            app.state.remember("3f9a2c71-demo", "(sample) Sort PDFs", "C:/Users/me", now - 30);
            app.log = run_log;
            app.mode = Mode::Done;
        }
        "reopen" => {
            app.state.remember("old-1", "(sample) Weekly report", "C:/Users/me", now - 3600);
            let mut t = String::new();
            for i in 1..=40 {
                t.push_str(&format!(r#"{{"type":"user","message":{{"content":"(sample) question {i}"}}}}"#));
                t.push('\n');
                let a = format!("Answer {i}: **done**.\n\n- point a\n- point b");
                t.push_str(&serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":a}]}}).to_string());
                t.push('\n');
            }
            t.push_str(r#"{"type":"user","message":{"content":"(sample) Summarize the week"}}"#);
            t.push('\n');
            let long: Vec<String> = (1..=12).map(|n| format!("{n}. Item number {n} of the weekly summary, long enough to wrap onto a second line in a narrow window.")).collect();
            t.push_str(&serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":format!("## Weekly summary\n\n{}\n\n**The end of the answer.**", long.join("\n"))}]}}).to_string());
            app.log = crate::history::from_transcript(&t);
            app.mode = Mode::Done;
        }
        "narrow" => {
            app.state.remember("narrow-demo", "(예시) 크롬 게스트모드를 전체화면으로 자유롭게 탐색하며 문서를 읽기", "C:/Users/me/claude-work-folder", now - 30);
            app.config.model = "sonnet".into();
            app.config.workdir = "C:/Users/me/claude-work-folder".into();
            app.log = vec![
                Entry::User("(예시) 크롬 게스트모드로 문서를 읽고 정리해줘".into()),
                Entry::Result {
                    text: "- Chrome 게스트 모드는 `--guest --start-fullscreen` 옵션으로 열었고, 마지막에 F11을 한 번 더 눌러 지금은 전체화면이 아닙니다.\n- 원본 주소: https://web.archive.org/web/2020/https://example.com/a/very/long/path/without/any/spaces\n- 본문은 스크롤하며 읽지 않고 원문 파일을 내려받아 읽었습니다.".into(),
                    meta: "111.6s · 38 turns · $0.540".into(),
                    is_error: false,
                },
            ];
            app.mode = Mode::Done;
        }
        "overflow" => {
            app.state.remember("overflow-demo", "(예시) 이거 englishcentral이거든? 여기서 뭐 남았어", "C:/Users/me", now - 30);
            app.log = vec![
                Entry::User("(예시) 지금 남아 있는 파일 알려줘".into()),
                Entry::Thinking("사용자가 남아 있는 파일을 묻고 있으니 세션 폴더와 스크린샷 폴더를 차례로 살펴보고 크기까지 정리해서 알려주면 되겠다".into()),
                Entry::Result {
                    text: "- 스크린샷 이미지:\n  - 제가 화면을 볼 때 쓴 이미지라서 Claude Code가 세션과 같이 남겨 두고, 직접 지우기 전까지는 남아 있어요.\n- 세션 파일(jsonl):\n  `C:\\Users\\leadb\\.claude\\projects\\C--Users-leadb-Desktop-claude-folder\\63f46aae-6d55-4f9a-927e-3cb41c365272.jsonl`\n  - 대화 내용과 도구 호출 기록이 들어 있고, 약 9.4MB예요.".into(),
                    meta: "11.1s · 2 turns · $0.024".into(),
                    is_error: false,
                },
            ];
            app.mode = Mode::Done;
        }
        "stopping" => {
            app.state.remember("3f9a2c71-demo", "(sample) Sort PDFs", "C:/Users/me", now - 30);
            app.log = run_log;
            app.log.push(Entry::Info("Stopped".into()));
            app.log.push(Entry::User("(sample) Just list them instead".into()));
            app.log.push(Entry::Result { text: "There are **4 PDFs** from last week.".into(), meta: "3.1s · 1 turn".into(), is_error: false });
            app.mode = Mode::Done;
        }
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
