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

/// Draw the entries; the last tool call spins while `running`.
pub fn show(ui: &mut Ui, entries: &[Entry], running: bool, cache: &mut CommonMarkCache) {
    let last_tool = entries.iter().rposition(|e| matches!(e, Entry::Tool { .. }));
    let tail_is_tool = last_tool.is_some_and(|i| i + 1 == entries.len());
    for (i, e) in entries.iter().enumerate() {
        let spinning = running && tail_is_tool && Some(i) == last_tool;
        entry(ui, e, spinning, cache, i);
    }
    if running && !tail_is_tool {
        ui.horizontal(|ui| {
            ui::spinner(ui, 10.0, ui::pal().accent);
            ui.label(RichText::new("Thinking…").font(ui::font(12.0)).color(ui::pal().faint));
        });
    }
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

fn entry(ui: &mut Ui, e: &Entry, spinning: bool, cache: &mut CommonMarkCache, index: usize) {
    match e {
        Entry::Thinking(t) => {
            let first = t.lines().find(|l| !l.trim().is_empty()).unwrap_or_default();
            let head = format!("Thinking · {}", crate::claude::truncate_chars(first.trim(), 48));
            egui::CollapsingHeader::new(RichText::new(head).font(ui::font(11.5)).color(ui::pal().faint))
                .id_salt(("thinking", index))
                .default_open(false)
                .show(ui, |ui| markdown(ui, cache, t, ui::pal().faint));
        }
        Entry::User(t) => {
            ui.add_space(4.0);
            barred(ui, ui::pal().accent, |ui| {
                ui.add(egui::Label::new(RichText::new(t).font(ui::bold_font(13.5)).color(ui::pal().text)).wrap());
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
                if !line.is_empty() {
                    ui.label(RichText::new(line).font(ui::font(11.0)).color(ui::pal().faint));
                }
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
