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
        .chunks_exact(4)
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
            let rgba = buf.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect();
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

/// Capture display `index`, fitted for Claude: (png, shot).
pub fn capture(index: usize) -> anyhow::Result<(Vec<u8>, Shot)> {
    let (m, _) = monitor(index)?;
    let rgba = crate::platform::capture(&m)?;
    let (iw, ih) = fit(m.w, m.h);
    let small = downscale(&rgba, m.w, m.h, iw, ih);
    let shot = Shot { monitor: index, area: m, image: (iw, ih), sig: signature(&rgba, m.w, m.h) };
    Ok((png_bytes(&small, iw, ih)?, shot))
}

/// Capture only the signature of display `index` (for waiting on changes).
pub fn sample(index: usize) -> anyhow::Result<(Monitor, Vec<u8>)> {
    let (m, _) = monitor(index)?;
    let rgba = crate::platform::capture(&m)?;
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
    fn png_roundtrip() {
        let px: Vec<u8> = (0..3 * 2 * 4).map(|i| (i * 10) as u8).collect();
        let bytes = png_bytes(&px, 3, 2).unwrap();
        assert_eq!(decode_png(&bytes).unwrap(), (3, 2, px));
    }
}
