//! Screenshots for Claude: shrink a display to a size that is cheap to send,
//! map coordinates on that image back to real screen pixels, and detect
//! whether the screen changed.

use crate::platform::Monitor;

/// Largest screenshot sent to Claude. Coordinates Claude gives are in this
/// image's pixels; `Shot::to_screen` maps them back.
pub const MAX_W: u32 = 1280;
pub const MAX_H: u32 = 800;

/// Side of the grayscale thumbnail used to compare frames.
const SIG_W: u32 = 64;
const SIG_H: u32 = 36;

/// Image size for a `w`×`h` area: scaled down to fit MAX_W×MAX_H, never up.
pub fn fit(w: u32, h: u32) -> (u32, u32) {
    let s = (MAX_W as f64 / w as f64).min(MAX_H as f64 / h as f64).min(1.0);
    (((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1))
}

/// A screenshot as Claude saw it: which display area it shows and at what
/// size, so later coordinates can be mapped back to the screen.
#[derive(Debug, Clone, PartialEq)]
pub struct Shot {
    /// Index into `platform::monitors()` at capture time.
    pub monitor: usize,
    /// The display's area in virtual-screen pixels.
    pub area: Monitor,
    /// Size of the image Claude received.
    pub image: (u32, u32),
    /// Grayscale thumbnail for change detection.
    pub sig: Vec<u8>,
}

impl Shot {
    /// Map a point on this screenshot to virtual-screen pixels, clamped onto
    /// the display.
    pub fn to_screen(&self, x: f64, y: f64) -> (i32, i32) {
        let (iw, ih) = self.image;
        let a = &self.area;
        let sx = (x * a.w as f64 / iw as f64).round().clamp(0.0, (a.w - 1) as f64);
        let sy = (y * a.h as f64 / ih as f64).round().clamp(0.0, (a.h - 1) as f64);
        (a.x + sx as i32, a.y + sy as i32)
    }

    /// Where a virtual-screen point appears on this screenshot, if it is on it.
    pub fn to_image(&self, x: i32, y: i32) -> Option<(u32, u32)> {
        let a = &self.area;
        let (dx, dy) = (x - a.x, y - a.y);
        if dx < 0 || dy < 0 || dx >= a.w as i32 || dy >= a.h as i32 {
            return None;
        }
        let (iw, ih) = self.image;
        Some(((dx as u64 * iw as u64 / a.w as u64) as u32, (dy as u64 * ih as u64 / a.h as u64) as u32))
    }
}

/// Screen rectangles (x, y, w, h) left out of change detection: pipclaw's
/// own window, whose log updates while Claude works.
pub type Mask = [(i32, i32, i32, i32)];

/// Black out the parts of `area`'s frame covered by `mask`.
pub fn apply_mask(rgba: &mut [u8], area: &Monitor, mask: &Mask) {
    for &(x, y, w, h) in mask {
        let x0 = (x - area.x).clamp(0, area.w as i32) as usize;
        let y0 = (y - area.y).clamp(0, area.h as i32) as usize;
        let x1 = (x + w - area.x).clamp(0, area.w as i32) as usize;
        let y1 = (y + h - area.y).clamp(0, area.h as i32) as usize;
        for row in y0..y1 {
            let start = (row * area.w as usize + x0) * 4;
            let end = (row * area.w as usize + x1) * 4;
            rgba[start..end].fill(0);
        }
    }
}

/// Box-filter downscale of an RGBA buffer.
pub fn downscale(rgba: &[u8], w: u32, h: u32, iw: u32, ih: u32) -> Vec<u8> {
    if (iw, ih) == (w, h) {
        return rgba.to_vec();
    }
    let mut out = vec![0u8; (iw * ih * 4) as usize];
    for oy in 0..ih {
        let y0 = (oy as u64 * h as u64 / ih as u64) as u32;
        let y1 = (((oy + 1) as u64 * h as u64).div_ceil(ih as u64) as u32).clamp(y0 + 1, h);
        for ox in 0..iw {
            let x0 = (ox as u64 * w as u64 / iw as u64) as u32;
            let x1 = (((ox + 1) as u64 * w as u64).div_ceil(iw as u64) as u32).clamp(x0 + 1, w);
            let mut acc = [0u64; 4];
            for y in y0..y1 {
                let row = (y * w) as usize * 4;
                for x in x0..x1 {
                    let i = row + x as usize * 4;
                    for c in 0..4 {
                        acc[c] += rgba[i + c] as u64;
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u64;
            let o = ((oy * iw + ox) * 4) as usize;
            for c in 0..4 {
                out[o + c] = (acc[c] / n) as u8;
            }
        }
    }
    out
}

/// Small grayscale thumbnail of an RGBA frame, for cheap comparisons.
pub fn signature(rgba: &[u8], w: u32, h: u32) -> Vec<u8> {
    downscale(rgba, w, h, SIG_W.min(w), SIG_H.min(h))
        .as_chunks::<4>().0.iter()
        .map(|p| ((p[0] as u32 * 3 + p[1] as u32 * 6 + p[2] as u32) / 10) as u8)
        .collect()
}

/// How different two signatures are: mean absolute difference (0–255).
/// Different sizes count as completely different.
pub fn difference(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 255.0;
    }
    a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum::<u64>() as f64 / a.len() as f64
}

/// Above this mean difference a screen counts as changed (cursor blinks and
/// clock ticks stay below it).
pub const CHANGE_THRESHOLD: f64 = 0.8;

/// After an action: poll frames until the screen changes and then holds
/// still, so the picture shows the result rather than a half-drawn frame.
/// Gives up waiting for a change after `first` and for calm after `limit`.
/// Returns whether anything changed.
pub fn settle(
    base: &[u8],
    first: std::time::Duration,
    limit: std::time::Duration,
    step: std::time::Duration,
    mut sample: impl FnMut() -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<bool> {
    let start = std::time::Instant::now();
    let mut prev = base.to_vec();
    let mut changed = false;
    loop {
        std::thread::sleep(step);
        let now = sample()?;
        let moving = difference(&prev, &now) >= CHANGE_THRESHOLD;
        changed |= difference(base, &now) >= CHANGE_THRESHOLD;
        let waited = start.elapsed();
        if (changed && !moving) || (!changed && waited >= first) || waited >= limit {
            return Ok(changed);
        }
        prev = now;
    }
}

/// Whether a frame is (almost) uniformly black: the display is off, or a
/// secure desktop blocked the capture.
pub fn looks_blank(sig: &[u8]) -> bool {
    !sig.is_empty() && sig.iter().all(|&v| v < 6)
}

pub fn png_bytes(rgba: &[u8], w: u32, h: u32) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    Ok(out)
}

/// Decode a PNG into RGBA.
pub fn decode_png(bytes: &[u8]) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = dec.read_info()?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or_else(|| anyhow::anyhow!("image too large"))?];
    let info = reader.next_frame(&mut buf)?;
    buf.truncate(info.buffer_size());
    match info.color_type {
        png::ColorType::Rgba => Ok((info.width, info.height, buf)),
        // Gray+alpha after EXPAND|ALPHA (e.g. from some Linux screenshot tools).
        png::ColorType::GrayscaleAlpha => {
            let rgba = buf.as_chunks::<2>().0.iter().flat_map(|p| [p[0], p[0], p[0], p[1]]).collect();
            Ok((info.width, info.height, rgba))
        }
        other => anyhow::bail!("unexpected PNG color type {other:?}"),
    }
}

/// The display `index` (0 = primary) and the full list.
pub fn monitor(index: usize) -> anyhow::Result<(Monitor, Vec<Monitor>)> {
    let list = crate::platform::monitors()?;
    let m = *list
        .get(index)
        .ok_or_else(|| anyhow::anyhow!("there is no display {index}; there are {} (0 = primary)", list.len()))?;
    Ok((m, list))
}

/// Capture display `index`, fitted for Claude: (png, shot). The signature
/// leaves out `mask` so it compares with `sample`s taken with the same mask.
/// Each of `marks` (virtual-screen points, e.g. where a click landed) is
/// drawn as a ring, so Claude sees exactly where it acted.
pub fn capture(index: usize, mask: &Mask, marks: &[(i32, i32)]) -> anyhow::Result<(Vec<u8>, Shot)> {
    let (m, _) = monitor(index)?;
    let mut rgba = crate::platform::capture(&m)?;
    let (iw, ih) = fit(m.w, m.h);
    let mut small = downscale(&rgba, m.w, m.h, iw, ih);
    apply_mask(&mut rgba, &m, mask);
    let shot = Shot { monitor: index, area: m, image: (iw, ih), sig: signature(&rgba, m.w, m.h) };
    for &(x, y) in marks {
        if let Some((cx, cy)) = shot.to_image(x, y) {
            draw_mark(&mut small, iw, ih, cx as i32, cy as i32);
        }
    }
    Ok((png_bytes(&small, iw, ih)?, shot))
}

/// A red ring with a dot in the middle at (cx, cy), outlined in white so it
/// shows on any background.
pub fn draw_mark(rgba: &mut [u8], w: u32, h: u32, cx: i32, cy: i32) {
    const R: f32 = 9.0;
    let span = R as i32 + 3;
    for y in (cy - span).max(0)..=(cy + span).min(h as i32 - 1) {
        for x in (cx - span).max(0)..=(cx + span).min(w as i32 - 1) {
            let d = (((x - cx).pow(2) + (y - cy).pow(2)) as f32).sqrt();
            let color = if (d - R).abs() <= 1.2 || d <= 1.6 {
                [235, 40, 40]
            } else if (d - R).abs() <= 2.4 || d <= 2.8 {
                [255, 255, 255]
            } else {
                continue;
            };
            let i = ((y as u32 * w + x as u32) * 4) as usize;
            rgba[i..i + 3].copy_from_slice(&color);
            rgba[i + 3] = 255;
        }
    }
}

/// Capture only the signature of display `index` (for waiting on changes).
pub fn sample(index: usize, mask: &Mask) -> anyhow::Result<(Monitor, Vec<u8>)> {
    let (m, _) = monitor(index)?;
    let mut rgba = crate::platform::capture(&m)?;
    apply_mask(&mut rgba, &m, mask);
    Ok((m, signature(&rgba, m.w, m.h)))
}

/// A region of the last screenshot (in its image coordinates) at full screen
/// resolution, fitted for Claude: for reading small text.
pub fn zoom(shot: &Shot, x: f64, y: f64, w: f64, h: f64) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(w >= 1.0 && h >= 1.0, "width and height must be at least 1");
    let (x0, y0) = shot.to_screen(x, y);
    let (x1, y1) = shot.to_screen(x + w, y + h);
    let (rw, rh) = ((x1 - x0).max(1) as u32, (y1 - y0).max(1) as u32);
    let full = crate::platform::capture(&shot.area)?;
    let region = crate::platform::crop_rgba(&full, shot.area.w, shot.area.h, x0 - shot.area.x, y0 - shot.area.y, rw, rh);
    let (iw, ih) = fit(rw, rh);
    png_bytes(&downscale(&region, rw, rh, iw, ih), iw, ih)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(area: Monitor) -> Shot {
        Shot { monitor: 0, area, image: fit(area.w, area.h), sig: Vec::new() }
    }

    #[test]
    fn fit_scales_down_only() {
        assert_eq!(fit(2560, 1440), (1280, 720));
        assert_eq!(fit(1920, 1200), (1280, 800));
        assert_eq!(fit(1024, 768), (1024, 768));
        assert_eq!(fit(3840, 1080), (1280, 360));
    }

    #[test]
    fn coordinates_map_back_to_the_display() {
        let primary = shot(Monitor { x: 0, y: 0, w: 2560, h: 1440, primary: true });
        assert_eq!(primary.to_screen(640.0, 360.0), (1280, 720));
        assert_eq!(primary.to_screen(5000.0, -3.0), (2559, 0), "clamped onto the display");
        // A display left of the primary has negative virtual coordinates.
        let left = shot(Monitor { x: -1920, y: 0, w: 1920, h: 1080, primary: false });
        assert_eq!(left.to_screen(0.0, 0.0), (-1920, 0));
        assert_eq!(left.to_screen(1280.0 - 1.0, 720.0 - 1.0), (-1, 1079));
    }

    #[test]
    fn screen_points_map_onto_the_image() {
        let left = shot(Monitor { x: -1920, y: 0, w: 1920, h: 1080, primary: false });
        assert_eq!(left.to_image(-1920, 0), Some((0, 0)));
        assert_eq!(left.to_image(-960, 540), Some((640, 360)));
        assert_eq!(left.to_image(0, 10), None, "right of the display");
        assert_eq!(left.to_image(-5, 1080), None, "below the display");
        // Round trip stays within a pixel.
        let (ix, iy) = left.to_image(-1000, 700).unwrap();
        let (sx, sy) = left.to_screen(ix as f64, iy as f64);
        assert!((sx + 1000).abs() <= 2 && (sy - 700).abs() <= 2);
    }

    #[test]
    fn mask_blacks_out_only_the_covered_part() {
        let area = Monitor { x: 100, y: 0, w: 4, h: 2, primary: false };
        let mut px = vec![255u8; 4 * 2 * 4];
        // Covers columns 2..=3 of row 0 and pokes off the right edge.
        apply_mask(&mut px, &area, &[(102, -5, 50, 6)]);
        let row0: Vec<u8> = px[..16].chunks(4).map(|p| p[0]).collect();
        let row1: Vec<u8> = px[16..].chunks(4).map(|p| p[0]).collect();
        assert_eq!(row0, vec![255, 255, 0, 0]);
        assert_eq!(row1, vec![255, 255, 255, 255]);
        // A rectangle elsewhere changes nothing.
        let before = px.clone();
        apply_mask(&mut px, &area, &[(0, 0, 50, 50)]);
        assert_eq!(px, before);
    }

    #[test]
    fn downscale_averages_blocks() {
        let px = [0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255];
        assert_eq!(downscale(&px, 2, 2, 1, 1), vec![127, 127, 127, 255]);
        assert_eq!(downscale(&px, 2, 2, 2, 2), px.to_vec());
    }

    #[test]
    fn change_detection() {
        let gray = |v: u8| -> Vec<u8> { (0..128 * 72).flat_map(|_| [v, v, v, 255]).collect() };
        let a = signature(&gray(100), 128, 72);
        let mut img = gray(100);
        // A small blinking cursor (2x8 px) is not a change...
        for y in 10..18 {
            let i = (y * 128 + 5) * 4;
            img[i..i + 8].copy_from_slice(&[255; 8]);
        }
        assert!(difference(&a, &signature(&img, 128, 72)) < CHANGE_THRESHOLD);
        // ...a new window is.
        assert!(difference(&a, &signature(&gray(200), 128, 72)) > CHANGE_THRESHOLD);
        assert_eq!(difference(&a, &a[..10]), 255.0);
        assert!(looks_blank(&signature(&gray(0), 128, 72)));
        assert!(!looks_blank(&a));
    }

    #[test]
    fn settle_waits_for_change_then_calm() {
        use std::time::Duration;
        let z = Duration::ZERO;
        let long = Duration::from_secs(60);
        let frame = |v: u8| vec![v; 16];
        // Unchanged screen: stops once `first` has passed.
        assert!(!settle(&frame(10), z, long, z, || Ok(frame(10))).unwrap());
        // Changes, keeps moving for a while, then holds still.
        let mut seq = vec![frame(10), frame(50), frame(90), frame(130), frame(130)].into_iter();
        let mut calls = 0;
        let changed = settle(&frame(10), long, long, z, || {
            calls += 1;
            Ok(seq.next().unwrap())
        })
        .unwrap();
        assert!(changed);
        assert_eq!(calls, 5, "returns on the first calm frame after the change");
        // Never calms down: `limit` ends it.
        let mut v = 0u8;
        assert!(settle(&frame(0), long, Duration::from_millis(30), Duration::from_millis(5), || {
            v = v.wrapping_add(40);
            Ok(frame(v))
        })
        .unwrap());
    }

    #[test]
    fn marks_are_drawn_where_asked_and_clipped_at_edges() {
        let (w, h) = (40u32, 30u32);
        let mut px = vec![0u8; (w * h * 4) as usize];
        draw_mark(&mut px, w, h, 20, 15);
        let at = |x: u32, y: u32| px[((y * w + x) * 4) as usize];
        assert_eq!(at(20, 15), 235, "dot in the middle");
        assert_eq!(at(29, 15), 235, "ring at the radius");
        assert_eq!(at(24, 15), 0, "inside the ring stays clear");
        assert_eq!(at(0, 0), 0, "far away untouched");
        // At a corner: no panic, only the visible part drawn.
        draw_mark(&mut px, w, h, 0, 0);
        draw_mark(&mut px, w, h, 39, 29);
    }

    #[test]
    fn png_roundtrip() {
        let px: Vec<u8> = (0..3 * 2 * 4).map(|i| (i * 10) as u8).collect();
        let bytes = png_bytes(&px, 3, 2).unwrap();
        assert_eq!(decode_png(&bytes).unwrap(), (3, 2, px));
    }
}
