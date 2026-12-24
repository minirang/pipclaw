//! What the window shows for a run: the entries and how each one is drawn.

use eframe::egui::{self, CornerRadius, RichText, Stroke, Ui, vec2};

use egui_commonmark::{CommonMarkCache, CommonMarkViewer};

use crate::claude::Item;
use crate::ui::{self, Icon};

#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    /// The prompt the user sent.
    User(String),
    /// Assistant prose.
    Text(String),
    /// The model's thinking, shown folded.
    Thinking(String),
    /// A tool call: name and main argument.
    Tool { name: String, detail: String },
    /// A tool call that came back as an error (e.g. our hook denied it).
    ToolError(String),
    /// Final answer, with "12.3s · 3 turns · $0.04" style stats.
    Result { text: String, meta: String, is_error: bool },
    /// Something the user should notice, e.g. a blocked tool call.
    Notice(String),
    /// Low-key status ("Stopped", "Settings imported").
    Info(String),
    Error(String),
    /// claude's stderr or non-JSON output.
    Stderr(String),
    /// A screenshot Claude looked at; only the latest keeps its image.
    Screenshot(Option<Thumb>),
    /// A file Claude wrote, edited or shared; its path opens it.
    File { verb: String, path: String },
    /// A web page a tool made (an artifact); opens in the browser.
    Link { label: String, url: String },
}

/// A screenshot texture (Debug prints its size only).
#[derive(Clone, PartialEq)]
pub struct Thumb(pub egui::TextureHandle);

impl std::fmt::Debug for Thumb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Thumb({:?})", self.0.resolution_vec2())
    }
}

impl From<Item> for Entry {
    fn from(item: Item) -> Self {
        match item {
            Item::Text(t) => Entry::Text(t),
            Item::Thinking(t) => Entry::Thinking(t),
            Item::Tool { name, detail } => Entry::Tool { name, detail },
            Item::ToolError(t) => Entry::ToolError(t),
            Item::Result { text, meta, is_error } => Entry::Result { text, meta: meta.summary(), is_error },
            Item::Raw(t) => Entry::Stderr(t),
            Item::Status(t) => Entry::Info(t),
            Item::File { verb, path } => Entry::File { verb, path },
            Item::Link { label, url } => Entry::Link { label, url },
            // Turned into a texture by the app, which owns the egui context.
            Item::Screenshot(_) => Entry::Screenshot(None),
        }
    }
}

/// Log entry for claude's exit, if it ended badly without producing a result.
pub fn exit_message(code: Option<i32>, saw_result: bool) -> Option<String> {
    match code {
        _ if saw_result => None,
        Some(0) => None,
        Some(c) => Some(format!("claude exited with code {c}")),
        None => Some("claude ended abnormally".to_string()),
    }
}

/// How a GUI notification is shown: block notices stand out, anything else
/// (e.g. recording status) is a quiet line.
pub fn notify_entry(text: String) -> Entry {
    if text.starts_with("Blocked") { Entry::Notice(text) } else { Entry::Info(text) }
}

/// Render markdown (headings, lists, emphasis, code, tables, links, local
/// pictures) in `color`. File paths in it become links that open them.
fn markdown(ui: &mut Ui, cache: &mut CommonMarkCache, text: &str, color: egui::Color32) {
    let text = linked_cached(text);
    ui.scope(|ui| {
        // egui shows **strong** by color, not weight: give it the strongest
        // contrast of the theme so it stands out from the base text.
        let v = ui.visuals_mut();
        v.widgets.noninteractive.fg_stroke.color = color;
        v.widgets.active.fg_stroke.color = if ui::is_light() { egui::Color32::BLACK } else { egui::Color32::WHITE };
        CommonMarkViewer::new().max_image_width(Some(ui.available_width().max(60.0) as usize)).show(ui, cache, &text);
    });
}

/// `link_paths` of `text`, remembered (answers are drawn every frame).
fn linked_cached(text: &str) -> std::rc::Rc<str> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    thread_local! {
        static DONE: RefCell<HashMap<String, std::rc::Rc<str>>> = RefCell::new(HashMap::new());
    }
    DONE.with(|d| {
        let mut d = d.borrow_mut();
        if let Some(t) = d.get(text) {
            return t.clone();
        }
        if d.len() > 2000 {
            d.clear();
        }
        // Looking for a file on a network share would connect to that server
        // (and sign in to it) just because an answer mentions it.
        let t: std::rc::Rc<str> = link_paths(text, &|p| !is_network_path(p) && p.exists()).into();
        d.insert(text.to_string(), t.clone());
        t
    })
}

/// Make file paths in markdown clickable and local pictures showable:
/// markdown links and images to local paths get a `file:///` address, and
/// a full path written plainly or in `code` becomes a link when `exists`.
/// Fenced code blocks are left alone.
pub fn link_paths(text: &str, exists: &dyn Fn(&std::path::Path) -> bool) -> String {
    use std::sync::LazyLock;
    static PIECE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"(?P<md>!?\[[^\]\n]*\]\([^)\n]+\))|(?P<code>`[^`\n]+`)|(?P<bare>(?:[A-Za-z]:\\|\\\\)[^\s`<>"|*?()\[\]]+)"#,
        )
        .unwrap()
    });
    static MD: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^(!?\[[^\]\n]*\])\((.+)\)$").unwrap());
    let mut out = String::with_capacity(text.len());
    let mut fenced = false;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fenced = !fenced;
        }
        if fenced || t.starts_with("```") || t.starts_with("~~~") {
            out.push_str(line);
            continue;
        }
        // Pieces are rewritten one by one; a plain path may take in the
        // words after it (a path with spaces), so the next piece starts later.
        let mut pos = 0;
        for c in PIECE.captures_iter(line) {
            let m = c.get(0).expect("whole match");
            if m.start() < pos {
                continue;
            }
            out.push_str(&line[pos..m.start()]);
            let all = m.as_str();
            pos = m.end();
            if c.name("md").is_some() {
                let dest = MD.captures(all).map(|x| (x[1].to_string(), x[2].trim().trim_start_matches('<').trim_end_matches('>').to_string()));
                match dest {
                    // A picture is loaded without a click: not from a network share.
                    Some((label, dest)) if label.starts_with('!') && local_path(&dest).is_some_and(|p| is_network_path(&p)) => {
                        out.push_str(&format!("{}(<{}>)", &label[1..], file_uri(&dest)));
                    }
                    Some((label, dest)) if is_local_path(&dest) => out.push_str(&format!("{label}(<{}>)", file_uri(&dest))),
                    _ => out.push_str(all),
                }
            } else if c.name("code").is_some() {
                let inner = all.trim_matches('`').trim();
                if is_local_path(inner) && exists(std::path::Path::new(inner)) {
                    out.push_str(&format!("[{all}](<{}>)", file_uri(inner)));
                } else {
                    out.push_str(all);
                }
            } else {
                // Try the path as matched, then with up to 6 following words
                // ("C:\\My Files\\a b.txt" is matched only up to "My").
                let mut end = m.end();
                let mut linked = None;
                for _ in 0..=6 {
                    if let Some(p) = existing_path(&line[m.start()..end], exists) {
                        linked = Some((p.len(), end));
                        break;
                    }
                    let rest = &line[end..];
                    let Some(word) = rest.strip_prefix(' ') else { break };
                    let len = word.find(|ch: char| ch.is_whitespace() || "<>\"|*?`".contains(ch)).unwrap_or(word.len());
                    if len == 0 {
                        break;
                    }
                    end += 1 + len;
                }
                match linked {
                    Some((len, end)) => {
                        let (p, tail) = line[m.start()..end].split_at(len);
                        // (backslashes doubled so markdown shows them as written)
                        out.push_str(&format!("[{}](<{}>){tail}", p.replace('\\', "\\\\"), file_uri(p)));
                        pos = end;
                    }
                    None => out.push_str(all),
                }
            }
        }
        out.push_str(&line[pos..]);
    }
    out
}

/// The part of `s` that is an existing path: as written, or with trailing
/// punctuation and Korean (or other non-ASCII) letters dropped, as in
/// "C:\\a.png에". ASCII letters are never dropped, so "C:\\work\\My" can't
/// turn into "C:\\work".
fn existing_path<'a>(s: &'a str, exists: &dyn Fn(&std::path::Path) -> bool) -> Option<&'a str> {
    let mut p = s;
    loop {
        let t = p.trim_end_matches(['.', ',', ';', ':', '\'', '"']);
        if !t.is_empty() && exists(std::path::Path::new(t)) {
            return Some(t);
        }
        match t.chars().last() {
            Some(c) if !c.is_ascii() => p = &t[..t.len() - c.len_utf8()],
            _ => return None,
        }
    }
}

/// A full local path (Windows drive or UNC, Unix absolute) or `file://` address.
fn is_local_path(s: &str) -> bool {
    let b = s.as_bytes();
    s.starts_with("file://")
        || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || s.starts_with("\\\\")
        || (s.starts_with('/') && !s.starts_with("//"))
}

/// A path on another computer (`\\\\server\\share`).
pub fn is_network_path(p: &std::path::Path) -> bool {
    let s = p.to_string_lossy().replace('/', "\\");
    // `\\?\C:\…` is this PC's own long form.
    cfg!(windows) && s.starts_with("\\\\") && !(s.starts_with("\\\\?\\") && !s.to_lowercase().starts_with("\\\\?\\unc"))
}

/// Files that would run something when opened: a link may be labelled as
/// anything, so these are shown in their folder instead.
pub fn is_program(p: &std::path::Path) -> bool {
    const RUNS: &[&str] = &[
        "exe", "com", "scr", "pif", "bat", "cmd", "ps1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta", "msi", "msp", "msix", "appx",
        "appinstaller", "reg", "lnk", "url", "cpl", "jar", "sh", "desktop", "appimage",
    ];
    // Windows ignores trailing dots and spaces: "a.exe." runs a.exe.
    let name = p.file_name().map(|n| n.to_string_lossy().trim_end_matches(['.', ' ']).to_lowercase()).unwrap_or_default();
    name.rsplit_once('.').is_some_and(|(_, e)| RUNS.contains(&e))
}

/// `file:///` address of a local path.
fn file_uri(p: &str) -> String {
    if p.starts_with("file://") {
        return p.to_string();
    }
    let mut s = String::new();
    for ch in p.chars() {
        match ch {
            '\\' => s.push('/'),
            ' ' => s.push_str("%20"),
            '%' => s.push_str("%25"),
            '#' => s.push_str("%23"),
            '?' => s.push_str("%3F"),
            '<' => s.push_str("%3C"),
            '>' => s.push_str("%3E"),
            c => s.push(c),
        }
    }
    if s.starts_with("//") {
        format!("file:{s}")
    } else if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

/// The local file a clicked link means, if it is one (`file://` address or
/// plain path); web addresses are `None`.
pub fn local_path(url: &str) -> Option<std::path::PathBuf> {
    if let Some(rest) = url.strip_prefix("file://") {
        let decoded = percent_decode(rest);
        let p = match decoded.strip_prefix('/') {
            // file:///C:/x -> C:/x ; file:///home/x -> /home/x
            Some(r) if r.as_bytes().get(1) == Some(&b':') => r.to_string(),
            Some(_) => decoded.clone(),
            // file://host/share -> \\host\share
            None => format!("//{decoded}"),
        };
        return Some(native(&p));
    }
    is_local_path(url).then(|| native(url))
}

/// A path with this system's separators (Explorer misreads `C:/a/b`).
fn native(p: &str) -> std::path::PathBuf {
    if cfg!(windows) { p.replace('/', "\\").into() } else { p.into() }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What the user asked for on an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Copy(usize),
    /// Read entry n aloud (again).
    Speak(usize),
    StopSpeaking,
    /// Bring back older entries of the conversation.
    ShowEarlier,
    /// Open the file of entry n / show it in its folder.
    OpenFile(usize),
    ShowInFolder(usize),
}

/// Remembers how tall each entry was, so a long conversation only draws the
/// part on screen (the rest is empty space of the right height).
#[derive(Default)]
pub struct View {
    heights: Vec<f32>,
    width: f32,
    /// Entry under the pointer last frame (its actions are shown).
    hovered: Option<usize>,
    /// Answer just copied, for a short "Copied".
    copied: Option<(usize, std::time::Instant)>,
    /// Entries just added at the front: keep the one that was first in view.
    anchor: Option<usize>,
}

/// Entries this far outside the visible area are still drawn, so scrolling
/// a little never shows a blank.
const OVERDRAW: f32 = 400.0;

impl View {
    /// Forget measurements (the log was replaced).
    pub fn reset(&mut self) {
        self.heights.clear();
        self.hovered = None;
    }

    /// The first `n` entries were dropped from the log.
    pub fn drop_front(&mut self, n: usize) {
        self.heights.drain(..n.min(self.heights.len()));
        self.hovered = None;
    }

    /// `n` older entries were put in front of the log.
    pub fn add_front(&mut self, n: usize) {
        self.heights.splice(0..0, std::iter::repeat_n(f32::NAN, n));
        self.hovered = None;
        self.copied = None;
        self.anchor = Some(n);
    }

    pub fn copied(&mut self, index: usize) {
        self.copied = Some((index, std::time::Instant::now()));
    }

    /// Whether entry `i` at `top` (content coordinates) needs drawing to fill `visible`.
    fn needs_draw(&self, i: usize, top: f32, visible: egui::Rect) -> bool {
        match self.heights.get(i).copied().filter(|h| h.is_finite()) {
            Some(h) => top + h >= visible.top() - OVERDRAW && top <= visible.bottom() + OVERDRAW,
            None => true,
        }
    }
}

/// How the log is drawn this frame.
pub struct Look<'a> {
    pub running: bool,
    /// Entry being read aloud.
    pub speaking: Option<usize>,
    /// How many older entries are not in the log (offered at the top).
    pub earlier: usize,
    pub cache: &'a mut CommonMarkCache,
    pub view: &'a mut View,
}

/// Draw the entries inside a `ScrollArea::show_viewport` (`visible` is its
/// viewport); the last tool call spins while running. Returns what the user
/// clicked on an answer.
pub fn show(ui: &mut Ui, visible: egui::Rect, entries: &[Entry], look: Look) -> Option<Action> {
    let Look { running, speaking, earlier, cache, view } = look;
    let width = ui.available_width();
    if (width - view.width).abs() > 0.5 || view.heights.len() > entries.len() {
        view.reset();
        view.width = width;
    }
    view.heights.resize(entries.len(), f32::NAN);
    let last_tool = entries.iter().rposition(|e| matches!(e, Entry::Tool { .. } | Entry::File { .. }));
    let tail_is_tool = last_tool.is_some_and(|i| i + 1 == entries.len());
    let last_answer = entries.iter().rposition(|e| matches!(e, Entry::Result { .. }));
    let origin = ui.cursor().top();
    let mut action = None;
    if earlier > 0 && show_earlier_row(ui, earlier) {
        action = Some(Action::ShowEarlier);
    }
    let mut hovered = None;
    let mut anchor_top = None;
    for (i, e) in entries.iter().enumerate() {
        let top = ui.cursor().top();
        if view.anchor == Some(i) {
            anchor_top = Some(top);
        }
        if !view.needs_draw(i, top - origin, visible) {
            ui.add_space(view.heights[i]);
            continue;
        }
        let spinning = running && tail_is_tool && Some(i) == last_tool;
        let tools = AnswerTools {
            show: view.hovered == Some(i) || last_answer == Some(i) || speaking == Some(i),
            speaking: speaking == Some(i),
            copied: view.copied.is_some_and(|(c, t)| c == i && t.elapsed().as_secs_f32() < 1.5),
        };
        // Ids tied to the entry, not to how many entries were drawn before
        // it: skipped (off-screen) entries must not shift them, or a text
        // selection loses track of where it started.
        if let Some(a) = ui.push_id(("entry", i), |ui| entry(ui, e, spinning, cache, i, tools)).inner {
            action = Some(a);
        }
        let rect = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), top..=ui.cursor().top());
        if ui.rect_contains_pointer(rect) {
            hovered = Some(i);
        }
        view.heights[i] = ui.cursor().top() - top;
    }
    // Older entries were just added above: stay where the reader was.
    if let Some(top) = anchor_top.filter(|_| view.anchor.take().is_some()) {
        let x = ui.max_rect().left();
        ui.scroll_to_rect(egui::Rect::from_min_size(egui::pos2(x, top), egui::vec2(1.0, 1.0)), Some(egui::Align::TOP));
    }
    if hovered != view.hovered {
        view.hovered = hovered;
        ui.ctx().request_repaint();
    }
    if view.copied.is_some_and(|(_, t)| t.elapsed().as_secs_f32() < 1.6) {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
    }
    if running && !tail_is_tool {
        ui.horizontal(|ui| {
            ui::spinner(ui, 10.0, ui::pal().accent);
            ui.label(RichText::new("Thinking…").font(ui::font(12.0)).color(ui::pal().faint));
        });
    }
    action
}

/// "Show earlier" at the top of a log that doesn't hold the whole
/// conversation; true when clicked.
fn show_earlier_row(ui: &mut Ui, earlier: usize) -> bool {
    let n = earlier.min(crate::history::PAGE);
    let text = if n == earlier {
        format!("Show {n} earlier items")
    } else {
        format!("Show {n} earlier items ({earlier} not shown)")
    };
    let r = ui
        .vertical_centered(|ui| {
            ui.add(egui::Label::new(RichText::new(text).font(ui::font(11.5)).color(ui::pal().accent)).sense(egui::Sense::click()))
        })
        .inner;
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui.add_space(4.0);
    r.clicked()
}

/// The small actions under an answer.
#[derive(Clone, Copy)]
struct AnswerTools {
    /// Shown (else only their space is kept, so nothing jumps on hover).
    show: bool,
    speaking: bool,
    copied: bool,
}

fn text_action(ui: &mut Ui, label: &str, tip: &str, color: egui::Color32) -> bool {
    ui.add(egui::Button::new(RichText::new(label).font(ui::font(11.0)).color(color)).frame(false).small())
        .on_hover_text(tip)
        .clicked()
}

fn icon_slot(ui: &mut Ui, icon: Icon, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(14.0, 18.0), egui::Sense::hover());
    ui::paint_icon(ui.painter(), rect, icon, color);
}

/// A block with a thin colored bar on its left, for the prompt and the answer.
fn barred(ui: &mut Ui, color: egui::Color32, add: impl FnOnce(&mut Ui)) {
    // (the closure may borrow the markdown cache mutably)
    let r = egui::Frame::new().inner_margin(egui::Margin { left: 10, right: 0, top: 1, bottom: 1 }).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui);
    });
    let rect = r.response.rect;
    ui.painter().rect_filled(
        egui::Rect::from_min_size(rect.min, vec2(2.0, rect.height())),
        CornerRadius::same(1),
        color,
    );
}

fn entry(ui: &mut Ui, e: &Entry, spinning: bool, cache: &mut CommonMarkCache, index: usize, tools: AnswerTools) -> Option<Action> {
    let mut action = None;
    match e {
        Entry::Thinking(t) => {
            // A fold line cut to the window ("…"): a header that kept its
            // natural width would widen the whole log past the window edge.
            let first = t.lines().find(|l| !l.trim().is_empty()).unwrap_or_default();
            let id = ui.make_persistent_id(("thinking", index));
            let open = ui.data(|d| d.get_temp::<bool>(id).unwrap_or(false));
            let row = ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let arrow = if open { "▾" } else { "▸" };
                ui.label(RichText::new(arrow).font(ui::font(11.0)).color(ui::pal().faint));
                ui.add(
                    egui::Label::new(RichText::new(format!("Thinking · {}", first.trim())).font(ui::font(11.5)).color(ui::pal().faint))
                        .truncate()
                        .sense(egui::Sense::click()),
                )
            });
            let head = row.inner.union(row.response);
            if head.clicked() {
                ui.data_mut(|d| d.insert_temp(id, !open));
            }
            if head.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if open {
                ui.indent(("thinking-body", index), |ui| markdown(ui, cache, t, ui::pal().faint));
            }
        }
        Entry::User(t) => {
            ui.add_space(4.0);
            barred(ui, ui::pal().accent, |ui| {
                // Copy sits to the right on hover; its room is always kept so
                // the text doesn't rewrap when the pointer moves.
                ui.horizontal_top(|ui| {
                    let room = 52.0;
                    let w = (ui.available_width() - room).max(60.0);
                    ui.allocate_ui(egui::vec2(w, 0.0), |ui| {
                        ui.add(egui::Label::new(RichText::new(t).font(ui::bold_font(13.5)).color(ui::pal().text)).wrap());
                    });
                    if tools.show {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            let copy = if tools.copied { "Copied" } else { "Copy" };
                            if text_action(ui, copy, "Copy this message", ui::pal().dim) {
                                action = Some(Action::Copy(index));
                            }
                        });
                    }
                });
            });
        }
        Entry::Text(t) => {
            ui.add_space(3.0);
            markdown(ui, cache, t, ui::pal().dim);
        }
        Entry::Tool { name, detail } => {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if spinning {
                    ui::spinner(ui, 9.0, ui::pal().accent);
                } else {
                    ui.add_space(14.0);
                }
                ui::tag(ui, name, if spinning { ui::pal().text } else { ui::pal().dim });
                if !detail.is_empty() {
                    // A cut-off label already shows the whole text on hover.
                    ui.add(egui::Label::new(RichText::new(detail).font(ui::mono(11.5)).color(ui::pal().faint)).truncate());
                }
            });
        }
        Entry::File { verb, path } => {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if spinning {
                    ui::spinner(ui, 9.0, ui::pal().accent);
                } else {
                    ui.add_space(14.0);
                }
                ui::tag(ui, verb, if spinning { ui::pal().text } else { ui::pal().dim });
                // "Folder" shows on hover; its room is kept so nothing shifts.
                let w = (ui.available_width() - 50.0).max(40.0);
                ui.allocate_ui(vec2(w, 18.0), |ui| {
                    // The file name first (a long path would hide it), then its folder.
                    let p = std::path::Path::new(path);
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.clone());
                    let folder = p.parent().map(|d| d.display().to_string()).unwrap_or_default();
                    let mut job = egui::text::LayoutJob::default();
                    let fmt = |color| egui::TextFormat { font_id: ui::mono(11.5), color, ..Default::default() };
                    job.append(&name, 0.0, fmt(ui::pal().accent));
                    if !folder.is_empty() {
                        job.append(&folder, 8.0, fmt(ui::pal().faint));
                    }
                    let r = ui
                        .add(egui::Label::new(job).truncate().sense(egui::Sense::click()));
                    if r.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if r.clicked() {
                        action = Some(Action::OpenFile(index));
                    }
                });
                if tools.show && text_action(ui, "Folder", "Show it in its folder", ui::pal().dim) {
                    action = Some(Action::ShowInFolder(index));
                }
            });
        }
        Entry::Link { label, url } => {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.add_space(14.0);
                ui::tag(ui, label, ui::pal().dim);
                let r = ui
                    .add(egui::Label::new(RichText::new(url).font(ui::mono(11.5)).color(ui::pal().accent)).truncate().sense(egui::Sense::click()));
                if r.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if r.clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                }
            });
        }
        Entry::ToolError(t) => {
            ui.horizontal(|ui| {
                icon_slot(ui, Icon::Cross, ui::pal().red);
                ui.add(egui::Label::new(RichText::new(t).font(ui::font(12.0)).color(ui::pal().red)).wrap());
            });
        }
        Entry::Result { text, meta, is_error } => {
            ui.add_space(4.0);
            let tone = if *is_error { ui::pal().red } else { ui::pal().green };
            barred(ui, tone, |ui| {
                if !text.is_empty() {
                    markdown(ui, cache, text, ui::pal().text.gamma_multiply(0.88));
                }
                let line = match (*is_error, meta.is_empty()) {
                    (true, true) => "Ended with an error".to_string(),
                    (true, false) => format!("Ended with an error · {meta}"),
                    (false, _) => meta.clone(),
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    ui.set_min_height(18.0);
                    if !line.is_empty() {
                        ui.label(RichText::new(line).font(ui::font(11.0)).color(ui::pal().faint));
                    }
                    if !tools.show || text.trim().is_empty() {
                        return;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let c = ui::pal().dim;
                        if tools.speaking {
                            if text_action(ui, "Stop reading", "Stop reading this answer aloud", ui::pal().accent) {
                                action = Some(Action::StopSpeaking);
                            }
                        } else if text_action(ui, "Read aloud", "Read this answer aloud", c) {
                            action = Some(Action::Speak(index));
                        }
                        let copy = if tools.copied { "Copied" } else { "Copy" };
                        if text_action(ui, copy, "Copy this answer (markdown)", c) {
                            action = Some(Action::Copy(index));
                        }
                    });
                });
            });
        }
        Entry::Notice(t) => {
            ui.horizontal(|ui| {
                icon_slot(ui, Icon::Shield, ui::pal().amber);
                ui.add(egui::Label::new(RichText::new(t).font(ui::font(12.0)).color(ui::pal().amber)).wrap());
            });
        }
        Entry::Info(t) => {
            ui.add(egui::Label::new(RichText::new(t).font(ui::font(12.0)).color(ui::pal().faint)).wrap());
        }
        Entry::Error(t) => {
            ui.horizontal(|ui| {
                icon_slot(ui, Icon::Cross, ui::pal().red);
                ui.add(egui::Label::new(RichText::new(t).font(ui::font(12.5)).color(ui::pal().red)).wrap());
            });
        }
        Entry::Stderr(t) => {
            ui.add(egui::Label::new(RichText::new(t).font(ui::mono(11.0)).color(ui::pal().faint)).wrap());
        }
        Entry::Screenshot(Some(Thumb(tex))) => {
            let size = tex.resolution_vec2();
            let h = (ui.available_width() * size.y / size.x).min(132.0);
            let w = h * size.x / size.y;
            let r = ui.add(egui::Image::new((tex.id(), vec2(w, h))).corner_radius(CornerRadius::same(4)));
            ui.painter().rect_stroke(r.rect, CornerRadius::same(4), Stroke::new(1.0, ui::pal().border), egui::StrokeKind::Outside);
            r.on_hover_text("What Claude saw");
        }
        Entry::Screenshot(None) => {}
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::ResultMeta;

    #[test]
    fn exit_message_only_for_bad_exits_without_result() {
        assert_eq!(exit_message(Some(0), false), None);
        assert_eq!(exit_message(Some(1), true), None);
        assert_eq!(exit_message(None, true), None);
        assert_eq!(exit_message(Some(1), false).as_deref(), Some("claude exited with code 1"));
        assert_eq!(exit_message(None, false).as_deref(), Some("claude ended abnormally"));
    }

    #[test]
    fn notifications_are_not_errors() {
        assert!(matches!(notify_entry("Blocked: Bash (rule)".into()), Entry::Notice(_)));
        assert!(matches!(notify_entry("Recording (8s)".into()), Entry::Info(_)));
    }

    #[test]
    fn items_map_to_entries() {
        let meta = ResultMeta { secs: Some(2.0), turns: None, cost_usd: None };
        assert_eq!(
            Entry::from(Item::Result { text: "ok".into(), meta, is_error: false }),
            Entry::Result { text: "ok".into(), meta: "2.0s".into(), is_error: false }
        );
        assert_eq!(Entry::from(Item::Raw("x".into())), Entry::Stderr("x".into()));
    }
    #[test]
    fn paths_in_answers_become_links_and_pictures() {
        let have = ["C:\\work\\report.docx", "C:\\work\\chart.png", "C:\\My Files\\a b.txt", "C:\\work"];
        let exists = |p: &std::path::Path| have.iter().any(|h| std::path::Path::new(h) == p);
        // In backticks, even with spaces.
        assert_eq!(
            link_paths("Saved to `C:\\My Files\\a b.txt`.", &exists),
            "Saved to [`C:\\My Files\\a b.txt`](<file:///C:/My%20Files/a%20b.txt>)."
        );
        // Plain, running into a Korean particle and a period.
        assert_eq!(
            link_paths("C:\\work\\report.docx에 저장했습니다.", &exists),
            "[C:\\\\work\\\\report.docx](<file:///C:/work/report.docx>)에 저장했습니다."
        );
        // A plain path with spaces is found by taking in the following words.
        assert_eq!(
            link_paths("저장: C:\\My Files\\a b.txt 입니다", &exists),
            "저장: [C:\\\\My Files\\\\a b.txt](<file:///C:/My%20Files/a%20b.txt>) 입니다"
        );
        // A plain path with a space is not cut back to its parent folder.
        assert_eq!(link_paths("see C:\\work\\My File.png now", &exists), "see C:\\work\\My File.png now");
        // Pictures and links get a file address; web links are left alone.
        assert_eq!(link_paths("![chart](C:\\work\\chart.png)", &exists), "![chart](<file:///C:/work/chart.png>)");
        assert_eq!(link_paths("[site](https://example.com)", &exists), "[site](https://example.com)");
        // Unknown paths and code blocks are untouched.
        assert_eq!(link_paths("`C:\\nope\\x.txt`", &exists), "`C:\\nope\\x.txt`");
        let block = "```\nC:\\work\\report.docx\n```\n";
        assert_eq!(link_paths(block, &exists), block);
    }

    #[cfg(windows)]
    #[test]
    fn network_shares_are_never_touched_without_a_click() {
        use std::path::Path;
        assert!(is_network_path(Path::new(r"\\evil\share\a.png")));
        assert!(is_network_path(Path::new("//evil/share/a.png")));
        assert!(!is_network_path(Path::new(r"C:\work\a.png")));
        assert!(!is_network_path(Path::new(r"\\?\C:\work\a.png")));
        for img in [r"![x](\\evil\share\a.png)", "![x](file://evil/share/a.png)"] {
            let t = link_paths(img, &|_| true);
            assert!(t.starts_with("[x]("), "a link, not a picture: {t}");
        }
        assert!(link_paths("![x](C:\\work\\a.png)", &|_| true).starts_with("![x]("));
    }

    #[test]
    fn programs_are_told_from_documents() {
        use std::path::Path;
        for p in ["C:/a/setup.EXE", "C:/a/run.bat", "C:/a/x.ps1", "C:/a/x.exe.", "C:/a/report.pdf.lnk"] {
            assert!(is_program(Path::new(p)), "{p}");
        }
        for p in ["C:/a/report.pdf", "C:/a/chart.html", "C:/a/exe", "C:/a/notes.txt"] {
            assert!(!is_program(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn clicked_file_addresses_map_back_to_paths() {
        use std::path::PathBuf;
        assert_eq!(local_path("file:///C:/My%20Files/a%20b.txt"), Some(native("C:/My Files/a b.txt")));
        assert_eq!(local_path("file:///C:/work/보고서.md"), Some(native("C:/work/보고서.md")));
        if cfg!(windows) {
            assert_eq!(local_path("file:///C:/work/a.zip"), Some(PathBuf::from("C:\\work\\a.zip")), "Explorer needs backslashes");
        }
        assert_eq!(local_path("C:\\work\\x.png"), Some(PathBuf::from("C:\\work\\x.png")));
        assert_eq!(local_path("file:///home/me/a.txt"), Some(native("/home/me/a.txt")));
        assert_eq!(local_path("https://claude.ai/artifact/x"), None);
        assert_eq!(file_uri("C:\\a#1\\b.png"), "file:///C:/a%231/b.png");
    }
}
