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
    app.state.remember("old-2", "메모장으로 회의록 정리", "C:/Users/me", now - 86400 * 2);
    app.state.remember("old-1", "브라우저에서 환율 확인", "C:/Users/me", now - 3600 * 3);
    app.state.session_id = None;
    let tool = |n: &str, d: &str| Entry::Tool { name: n.into(), detail: d.into() };
    let run_log = vec![
        Entry::User("(예시) 다운로드 폴더에서 지난주 PDF만 '정리' 폴더로 옮겨줘".into()),
        Entry::Text("다운로드 폴더를 확인하고 지난주에 받은 PDF를 찾아볼게요.".into()),
        tool("Bash", "Get-ChildItem ~/Downloads -Filter *.pdf | Where LastWriteTime -gt (Get-Date).AddDays(-7)"),
        tool("Bash", "New-Item -ItemType Directory ~/Downloads/정리 -Force"),
        tool("Bash", "Move-Item ~/Downloads/*.pdf ~/Downloads/정리/"),
    ];
    match demo.as_str() {
        "typing" => app.input = "메모장 열고 오늘 할 일 정리해줘".into(),
        "running" => {
            app.state.remember("3f9a2c71-demo", "(예시) PDF 정리", "C:/Users/me", now - 30);
            app.log = run_log;
            app.mode = Mode::Running;
            app.set_run_started(ago(14));
        }
        "done" => {
            app.state.remember("3f9a2c71-demo", "(예시) PDF 정리", "C:/Users/me", now - 30);
            app.log = run_log;
            app.log.push(Entry::Result {
                text: "PDF **4개**를 `정리` 폴더로 옮겼습니다.\n\n| 파일 | 크기 |\n|---|---|\n| 견적서.pdf | 120KB |\n| 영수증_1129.pdf | 48KB |\n\n- 원본은 삭제하지 않았습니다\n- 중복 파일은 건너뛰었습니다".into(),
                meta: "18.4초 · 4턴 · $0.031".into(),
                is_error: false,
            });
            app.mode = Mode::Done;
            app.set_run_took(Duration::from_millis(18_400));
        }
        "approval" => {
            app.state.remember("3f9a2c71-demo", "(예시) PDF 정리", "C:/Users/me", now - 30);
            app.log = vec![
                Entry::User("빌드 폴더 정리하고 main에 강제로 푸시해줘".into()),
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
            app.state.remember("old-1", "브라우저에서 환율 확인", "C:/Users/me", now - 3600 * 3);
            app.log = crate::history::from_transcript(concat!(
                r#"{"type":"user","message":{"content":"(예시) 브라우저에서 오늘 달러 환율 확인해줘"}}"#, "
",
                r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"검색 엔진에서 환율을 보면 된다. 로그인은 필요 없다."}]}}"#, "
",
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"WebSearch","input":{"query":"USD KRW 환율"}}]}}"#, "
",
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"오늘 **1달러 = 1,385원** 안팎입니다.\n\n- 어제보다 4원 올랐어요\n- 은행 고시 환율은 조금 다를 수 있어요"}]}}"#, "
",
                r#"{"type":"user","message":{"content":"(예시) 엔화는?"}}"#, "
",
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"100엔에 약 **915원**입니다."}]}}"#
            ));
            app.mode = Mode::Done;
        }
        "computer" => {
            app.state.remember("3f9a2c71-demo", "(예시) PDF 정리", "C:/Users/me", now - 30);
            app.log = vec![
                Entry::User("메모장 열어서 오늘 회의 요약 적고 바탕화면에 저장해줘".into()),
                tool("열기", "notepad"),
                tool("화면 보기", ""),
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
            app.log.push(tool("클릭", "(640, 300)"));
            app.log.push(tool("입력", "12/6 회의 요약: 배포 일정 확정, QA 2일 추가"));
            app.log.push(tool("키", "ctrl+s"));
            app.mode = Mode::Running;
            app.set_run_started(ago(23));
        }
        "error" => {
            app.log = vec![
                Entry::User("바탕화면 스크린샷 폴더 비워줘".into()),
                tool("Bash", "Remove-Item C:\\Windows\\Temp\\* -Recurse"),
                Entry::ToolError("사용자가 보안상의 이유로 이 작업을 차단했습니다. 같은 작업을 다시 시도하지 말고…".into()),
                Entry::Notice("차단: Bash (remove-item … windows)".into()),
                Entry::Text("시스템 폴더 대신 바탕화면의 Screenshots 폴더만 정리하겠습니다.".into()),
                Entry::Error("claude 종료 코드 1".into()),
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
