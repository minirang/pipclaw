//! Look of the PIP window: palette, fonts, egui style, and the few small
//! hand-drawn widgets (icons, chips, buttons) the window is built from.

use std::f32::consts::{PI, TAU};
use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontFamily, FontId, Pos2, Rect, Response, Sense, Shape, Stroke, TextStyle,
    Ui, Vec2, pos2, vec2,
};

// Flat, neutral palettes with one accent; colors carry meaning only
// (accent = active, amber = needs you, red = danger, green = done).
pub struct Palette {
    pub bg: Color32,
    pub surface: Color32,
    pub surface_hi: Color32,
    pub border: Color32,
    pub text: Color32,
    pub dim: Color32,
    pub faint: Color32,
    pub accent: Color32,
    pub green: Color32,
    pub amber: Color32,
    pub red: Color32,
}

const DARK: Palette = Palette {
    bg: Color32::from_rgb(0x1d, 0x1e, 0x21),
    surface: Color32::from_rgb(0x25, 0x26, 0x2a),
    surface_hi: Color32::from_rgb(0x2e, 0x2f, 0x34),
    border: Color32::from_rgb(0x37, 0x38, 0x3e),
    text: Color32::from_rgb(0xe4, 0xe4, 0xe7),
    dim: Color32::from_rgb(0xa1, 0xa1, 0xaa),
    faint: Color32::from_rgb(0x74, 0x74, 0x7d),
    accent: Color32::from_rgb(0x6f, 0x9c, 0xf2),
    green: Color32::from_rgb(0x6d, 0xbf, 0x8a),
    amber: Color32::from_rgb(0xe0, 0xa8, 0x4a),
    red: Color32::from_rgb(0xe2, 0x63, 0x6b),
};

const LIGHT: Palette = Palette {
    bg: Color32::from_rgb(0xf7, 0xf7, 0xf8),
    surface: Color32::from_rgb(0xff, 0xff, 0xff),
    surface_hi: Color32::from_rgb(0xec, 0xec, 0xef),
    border: Color32::from_rgb(0xdc, 0xdc, 0xe0),
    text: Color32::from_rgb(0x1d, 0x1d, 0x21),
    dim: Color32::from_rgb(0x55, 0x55, 0x5d),
    faint: Color32::from_rgb(0x8a, 0x8a, 0x93),
    accent: Color32::from_rgb(0x3f, 0x6f, 0xd8),
    green: Color32::from_rgb(0x2f, 0x9a, 0x5c),
    amber: Color32::from_rgb(0xb7, 0x79, 0x1f),
    red: Color32::from_rgb(0xd0, 0x44, 0x4f),
};

static LIGHT_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Colors of the current theme.
pub fn pal() -> &'static Palette {
    if LIGHT_MODE.load(std::sync::atomic::Ordering::Relaxed) { &LIGHT } else { &DARK }
}

pub fn is_light() -> bool {
    LIGHT_MODE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Switch theme and restyle egui to match.
pub fn set_theme(ctx: &egui::Context, light: bool) {
    LIGHT_MODE.store(light, std::sync::atomic::Ordering::Relaxed);
    apply_style(ctx);
}

/// Font family for headings and emphasis (bold face when available).
pub fn bold() -> FontFamily {
    FontFamily::Name("bold".into())
}

pub fn font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

pub fn bold_font(size: f32) -> FontId {
    FontId::new(size, bold())
}

pub fn mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

/// Install system fonts (Hangul-capable regular/bold, a monospace face) in
/// front of egui's bundled ones, which stay as fallbacks for symbols.
pub fn install_fonts(ctx: &egui::Context) {
    let paths = crate::platform::ui_fonts();
    let mut fonts = egui::FontDefinitions::default();
    let mut load = |key: &str, path: &Option<std::path::PathBuf>| -> bool {
        match path.as_ref().and_then(|p| std::fs::read(p).ok()) {
            Some(bytes) => {
                fonts.font_data.insert(key.into(), Arc::new(FontData::from_owned(bytes)));
                true
            }
            None => false,
        }
    };
    let has_regular = load("ui-regular", &paths.regular);
    let has_bold = load("ui-bold", &paths.bold);
    let has_mono = load("ui-mono", &paths.mono);
    let base = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut prop = base.clone();
    if has_regular {
        prop.insert(0, "ui-regular".into());
    }
    let mut bold_fam = prop.clone();
    if has_bold {
        bold_fam.insert(0, "ui-bold".into());
    }
    let mut mono_fam = fonts.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
    if has_mono {
        mono_fam.insert(0, "ui-mono".into());
    }
    if has_regular {
        mono_fam.push("ui-regular".into()); // Hangul inside code
    }
    fonts.families.insert(FontFamily::Proportional, prop);
    fonts.families.insert(bold(), bold_fam);
    fonts.families.insert(FontFamily::Monospace, mono_fam);
    ctx.set_fonts(fonts);
}

/// Dark style: our palette, softer corners, roomier spacing.
pub fn apply_style(ctx: &egui::Context) {
    ctx.set_theme(if is_light() { egui::Theme::Light } else { egui::Theme::Dark });
    ctx.all_styles_mut(|s| {
        s.text_styles = [
            (TextStyle::Heading, bold_font(15.0)),
            (TextStyle::Body, font(13.5)),
            (TextStyle::Button, font(13.0)),
            (TextStyle::Small, font(11.5)),
            (TextStyle::Monospace, mono(12.5)),
        ]
        .into();
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.button_padding = vec2(10.0, 5.0);
        s.spacing.interact_size.y = 26.0;
        s.interaction.tooltip_delay = 0.25;
        let v = &mut s.visuals;
        *v = if is_light() { egui::Visuals::light() } else { egui::Visuals::dark() };
        v.panel_fill = Color32::TRANSPARENT;
        v.window_fill = pal().surface;
        v.window_stroke = Stroke::new(1.0, pal().border);
        v.window_corner_radius = CornerRadius::same(8);
        v.menu_corner_radius = CornerRadius::same(8);
        v.extreme_bg_color = pal().surface;
        v.faint_bg_color = pal().surface;
        v.override_text_color = None;
        v.hyperlink_color = pal().accent;
        v.selection.bg_fill = pal().accent.gamma_multiply(0.30);
        v.selection.stroke = Stroke::new(1.0, pal().accent);
        v.text_cursor.stroke = Stroke::new(2.0, pal().accent);
        let (hover_fill, hover_stroke, active_fill) = if is_light() {
            (Color32::from_rgb(0xe2, 0xe2, 0xe6), Color32::from_rgb(0xc8, 0xc8, 0xce), Color32::from_rgb(0xd8, 0xd8, 0xdd))
        } else {
            (Color32::from_rgb(0x34, 0x35, 0x3b), Color32::from_rgb(0x44, 0x45, 0x4c), Color32::from_rgb(0x3a, 0x3b, 0x42))
        };
        for (w, fill, stroke, text) in [
            (&mut v.widgets.noninteractive, pal().surface, pal().border, pal().dim),
            (&mut v.widgets.inactive, pal().surface_hi, pal().border, pal().text),
            (&mut v.widgets.hovered, hover_fill, hover_stroke, pal().text),
            (&mut v.widgets.active, active_fill, pal().accent, pal().text),
            (&mut v.widgets.open, pal().surface_hi, pal().border, pal().text),
        ] {
            w.bg_fill = fill;
            w.weak_bg_fill = fill;
            w.bg_stroke = Stroke::new(1.0, stroke);
            w.fg_stroke = Stroke::new(1.0, text);
            w.corner_radius = CornerRadius::same(6);
            w.expansion = 0.0;
        }
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, pal().border);
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Mic,
    Plus,
    Gear,
    Stop,
    Send,
    Folder,
    Shield,
    Check,
    Cross,
    Chevron,
    Minus,
    /// A half dial with a needle (usage limits).
    Gauge,
}

fn arc(center: Pos2, r: f32, from: f32, to: f32) -> Vec<Pos2> {
    let n = 18;
    (0..=n)
        .map(|i| {
            let a = from + (to - from) * i as f32 / n as f32;
            center + r * Vec2::angled(a)
        })
        .collect()
}

/// Draw `icon` centered in `rect` (sized by the smaller side).
pub fn paint_icon(p: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    let c = rect.center();
    let s = rect.width().min(rect.height());
    let w = (s * 0.11).max(1.4);
    let st = Stroke::new(w, color);
    match icon {
        Icon::Mic => {
            let body = Rect::from_center_size(c - vec2(0.0, s * 0.12), vec2(s * 0.30, s * 0.46));
            p.rect_stroke(body, CornerRadius::same((s * 0.15) as u8), st, egui::StrokeKind::Middle);
            p.add(Shape::line(arc(c - vec2(0.0, s * 0.08), s * 0.28, 0.0, PI), st));
            p.line_segment([c + vec2(0.0, s * 0.20), c + vec2(0.0, s * 0.36)], st);
        }
        Icon::Plus => {
            let r = s * 0.30;
            p.line_segment([c - vec2(r, 0.0), c + vec2(r, 0.0)], st);
            p.line_segment([c - vec2(0.0, r), c + vec2(0.0, r)], st);
        }
        Icon::Gear => {
            p.circle_stroke(c, s * 0.17, st);
            for i in 0..8 {
                let d = Vec2::angled(i as f32 * TAU / 8.0);
                p.line_segment([c + d * s * 0.26, c + d * s * 0.38], st);
            }
        }
        Icon::Stop => {
            p.rect_filled(Rect::from_center_size(c, Vec2::splat(s * 0.72)), CornerRadius::same(2), color);
        }
        Icon::Send => {
            let r = s * 0.30;
            p.line_segment([c + vec2(0.0, r), c - vec2(0.0, r)], st);
            p.add(Shape::line(vec![c + vec2(-r * 0.8, -r * 0.1), c - vec2(0.0, r), c + vec2(r * 0.8, -r * 0.1)], st));
        }
        Icon::Folder => {
            let r = Rect::from_center_size(c + vec2(0.0, s * 0.05), vec2(s * 0.80, s * 0.56));
            let tab = Rect::from_min_size(r.min - vec2(0.0, s * 0.12), vec2(s * 0.34, s * 0.16));
            p.rect_filled(tab, CornerRadius::same(1), color);
            p.rect_stroke(r, CornerRadius::same(2), st, egui::StrokeKind::Middle);
        }
        Icon::Shield => {
            let (t, b, hw) = (c.y - s * 0.38, c.y + s * 0.40, s * 0.32);
            let pts = vec![
                pos2(c.x, t),
                pos2(c.x + hw, t + s * 0.12),
                pos2(c.x + hw * 0.9, c.y + s * 0.08),
                pos2(c.x, b),
                pos2(c.x - hw * 0.9, c.y + s * 0.08),
                pos2(c.x - hw, t + s * 0.12),
            ];
            p.add(Shape::closed_line(pts, st));
        }
        Icon::Check => {
            p.add(Shape::line(
                vec![c + vec2(-s * 0.28, 0.0), c + vec2(-s * 0.08, s * 0.20), c + vec2(s * 0.30, -s * 0.22)],
                st,
            ));
        }
        Icon::Cross => {
            let r = s * 0.24;
            p.line_segment([c - vec2(r, r), c + vec2(r, r)], st);
            p.line_segment([c + vec2(-r, r), c + vec2(r, -r)], st);
        }
        Icon::Minus => {
            let r = s * 0.30;
            p.line_segment([c - vec2(r, 0.0), c + vec2(r, 0.0)], st);
        }
        Icon::Gauge => {
            let base = c + vec2(0.0, s * 0.18);
            p.add(Shape::line(arc(base, s * 0.40, PI, TAU), st));
            p.line_segment([base, base + Vec2::angled(-PI * 0.30) * s * 0.30], st);
        }
        Icon::Chevron => {
            let r = s * 0.18;
            p.add(Shape::line(vec![c + vec2(-r, -r * 2.0), c + vec2(r, 0.0), c + vec2(-r, r * 2.0)], st));
        }
    }
}

/// Square icon button; `tint` colors the icon (and its hover background).
pub fn icon_button(ui: &mut Ui, icon: Icon, tooltip: &str, tint: Option<Color32>) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
    let resp = resp.on_hover_text(tooltip);
    let hovered = resp.hovered();
    let fg = match tint {
        Some(t) => t,
        None if hovered => pal().text,
        None => pal().dim,
    };
    let p = ui.painter();
    if hovered {
        let bg = tint.map_or(pal().surface_hi, |t| t.gamma_multiply(0.16));
        p.rect_filled(rect, CornerRadius::same(6), bg);
    }
    if resp.has_focus() {
        p.rect_stroke(rect, CornerRadius::same(6), Stroke::new(1.0, pal().accent), egui::StrokeKind::Inside);
    }
    paint_icon(p, rect.shrink(7.0), icon, fg);
    resp
}

/// Plain clickable text with a small lead (dot or icon), used in the status
/// line: no box, brightens on hover.
pub fn chip(ui: &mut Ui, lead: ChipLead, text: &str, color: Color32, tooltip: &str) -> Response {
    chip_fit(ui, lead, text, color, tooltip, f32::INFINITY)
}

/// One line of `text`, cut with "…" to fit `max_w`.
/// How wide a chip label is drawn, for laying out a row before drawing it.
pub fn chip_text_width(ui: &Ui, text: &str) -> f32 {
    fitted(ui, text, pal().text, f32::INFINITY).size().x
}

fn fitted(ui: &Ui, text: &str, color: Color32, max_w: f32) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font(12.0), color);
    job.wrap = egui::text::TextWrapping { max_width: max_w.max(1.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
    ui.painter().layout_job(job)
}

/// A chip at most `max_w` wide; a longer label is shortened with "…".
pub fn chip_fit(ui: &mut Ui, lead: ChipLead, text: &str, color: Color32, tooltip: &str, max_w: f32) -> Response {
    let lead_w = 12.0;
    let text_w = max_w - lead_w - 5.0;
    let galley = fitted(ui, text, color, text_w);
    let size = vec2(lead_w + 5.0 + galley.size().x, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_text(tooltip);
    let c = if resp.hovered() { pal().text } else { color };
    let p = ui.painter();
    let lead_rect = Rect::from_center_size(pos2(rect.min.x + lead_w / 2.0, rect.center().y), Vec2::splat(lead_w));
    match lead {
        ChipLead::Dot => {
            p.circle_filled(lead_rect.center(), 3.0, color);
        }
        ChipLead::Icon(i) => paint_icon(p, lead_rect, i, c),
    }
    let galley = fitted(ui, text, c, text_w);
    p.galley(pos2(lead_rect.max.x + 5.0, rect.center().y - galley.size().y / 2.0), galley, c);
    resp
}

#[derive(Debug, Clone, Copy)]
pub enum ChipLead {
    Dot,
    Icon(Icon),
}

/// Tool name in the timeline: short, bold, fixed column so details line up.
pub fn tag(ui: &mut Ui, text: &str, color: Color32) {
    let galley = ui.painter().layout_no_wrap(text.to_string(), bold_font(11.5), color);
    let w = galley.size().x.max(44.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, 18.0), Sense::hover());
    ui.painter().galley(pos2(rect.min.x, rect.center().y - galley.size().y / 2.0), galley, color);
}

/// Text button. `filled`: solid `color` with light text; otherwise a quiet
/// bordered button with `color` text.
pub fn action_button(ui: &mut Ui, text: &str, color: Color32, filled: bool, enabled: bool) -> Response {
    let (fill, stroke, fg) = if filled {
        (color, Stroke::NONE, Color32::from_rgb(0xfa, 0xfa, 0xfa))
    } else {
        (pal().surface, Stroke::new(1.0, pal().border), color)
    };
    let fg = if enabled { fg } else { fg.gamma_multiply(0.4) };
    let fill = if enabled { fill } else { fill.gamma_multiply(0.5) };
    let btn = egui::Button::new(egui::RichText::new(text).font(bold_font(13.0)).color(fg))
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(6))
        .min_size(vec2(84.0, 30.0));
    ui.add_enabled(enabled, btn)
}

/// Status dot at the left of the input bar; a small spinner while busy.
pub fn orb(ui: &mut Ui, color: Color32, busy: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(20.0, 28.0), Sense::click_and_drag());
    let c = rect.center();
    let p = ui.painter();
    if busy {
        let t = ui.input(|i| i.time) as f32;
        p.circle_stroke(c, 6.0, Stroke::new(1.6, pal().border));
        let start = t * 5.0;
        p.add(Shape::line(arc(c, 6.0, start, start + PI * 1.1), Stroke::new(1.6, color)));
        ui.ctx().request_repaint_after(ANIM_FRAME);
    } else {
        p.circle_filled(c, 4.0, color);
    }
    resp
}

/// Frame interval for busy animations: smooth enough, and cheap during long
/// runs (egui's own Spinner repaints at full frame rate).
pub const ANIM_FRAME: std::time::Duration = std::time::Duration::from_millis(80);

/// Small rotating arc showing work in progress.
pub fn spinner(ui: &mut Ui, size: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size + 4.0), Sense::hover());
    let c = rect.center();
    let r = size / 2.0;
    let t = ui.input(|i| i.time) as f32 * 5.0;
    let p = ui.painter();
    p.circle_stroke(c, r, Stroke::new(1.5, pal().border));
    p.add(Shape::line(arc(c, r, t, t + PI * 1.1), Stroke::new(1.5, color)));
    ui.ctx().request_repaint_after(ANIM_FRAME);
    resp
}

/// "just now", "5m ago", "3h ago", "2d ago" for `secs` ago.
pub fn ago(secs: u64) -> String {
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

/// "m:ss" for a countdown.
pub fn mmss(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Last path component for compact display ("~" for the home folder).
pub fn short_dir(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    if home.is_some_and(|h| h == path) {
        return "~".into();
    }
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn ago_formats() {
        assert_eq!(ago(5), "just now");
        assert_eq!(ago(300), "5m ago");
        assert_eq!(ago(7200), "2h ago");
        assert_eq!(ago(3 * 86400), "3d ago");
    }

    #[test]
    fn mmss_formats() {
        assert_eq!(mmss(0), "0:00");
        assert_eq!(mmss(65), "1:05");
        assert_eq!(mmss(280), "4:40");
    }

    #[test]
    fn short_dir_names() {
        let home = Path::new("C:/Users/me");
        assert_eq!(short_dir(home, Some(home)), "~");
        assert_eq!(short_dir(Path::new("C:/Users/me/작업"), Some(home)), "작업");
        // A drive root has no folder name: shown as it is.
        #[cfg(windows)]
        assert_eq!(short_dir(Path::new("C:/"), Some(home)), "C:/");
        #[cfg(unix)]
        assert_eq!(short_dir(Path::new("/"), Some(home)), "/");
    }
}
