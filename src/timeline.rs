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

/// Render markdown (headings, lists, emphasis, code, tables, links) in `color`.
fn markdown(ui: &mut Ui, cache: &mut CommonMarkCache, text: &str, color: egui::Color32) {
    ui.scope(|ui| {
        // egui shows **strong** by color, not weight: give it the strongest
        // contrast of the theme so it stands out from the base text.
        let v = ui.visuals_mut();
        v.widgets.noninteractive.fg_stroke.color = color;
        v.widgets.active.fg_stroke.color = if ui::is_light() { egui::Color32::BLACK } else { egui::Color32::WHITE };
        CommonMarkViewer::new().show(ui, cache, text);
    });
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
    let last_tool = entries.iter().rposition(|e| matches!(e, Entry::Tool { .. }));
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
                    ui.add(egui::Label::new(RichText::new(detail).font(ui::mono(11.5)).color(ui::pal().faint)).truncate())
                        .on_hover_text(detail);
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
}
