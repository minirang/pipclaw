//! Screenshots for Claude: shrink the screen to a size that is cheap to send,
//! and map coordinates on that image back to real screen pixels.

/// Largest screenshot sent to Claude. Coordinates Claude gives are in this
/// image's pixels; `to_screen` maps them back.
pub const MAX_W: u32 = 1280;
pub const MAX_H: u32 = 800;

/// Image size for a `w`×`h` screen: scaled down to fit MAX_W×MAX_H, never up.
pub fn fit(w: u32, h: u32) -> (u32, u32) {
    let s = (MAX_W as f64 / w as f64).min(MAX_H as f64 / h as f64).min(1.0);
    (((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1))
}

/// Map a point on the fitted image of a `w`×`h` screen to screen pixels,
/// clamped onto the screen.
pub fn to_screen(x: f64, y: f64, w: u32, h: u32) -> (i32, i32) {
    let (iw, ih) = fit(w, h);
    let sx = (x * w as f64 / iw as f64).round().clamp(0.0, (w - 1) as f64);
    let sy = (y * h as f64 / ih as f64).round().clamp(0.0, (h - 1) as f64);
    (sx as i32, sy as i32)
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

/// Decode a PNG into RGBA (for showing Claude's screenshots in the window).
pub fn decode_png(bytes: &[u8]) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = dec.read_info()?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or_else(|| anyhow::anyhow!("image too large"))?];
    let info = reader.next_frame(&mut buf)?;
    buf.truncate(info.buffer_size());
    anyhow::ensure!(info.color_type == png::ColorType::Rgba, "unexpected PNG color type {:?}", info.color_type);
    Ok((info.width, info.height, buf))
}

/// Take a screenshot of the primary monitor, fitted for Claude.
/// Returns (png, screen size, image size).
pub fn capture() -> anyhow::Result<(Vec<u8>, (u32, u32), (u32, u32))> {
    let (w, h, rgba) = crate::platform::capture_primary()?;
    let (iw, ih) = fit(w, h);
    let small = downscale(&rgba, w, h, iw, ih);
    Ok((png_bytes(&small, iw, ih)?, (w, h), (iw, ih)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_scales_down_only() {
        assert_eq!(fit(2560, 1440), (1280, 720));
        assert_eq!(fit(1920, 1200), (1280, 800));
        assert_eq!(fit(1024, 768), (1024, 768));
        assert_eq!(fit(3840, 1080), (1280, 360));
    }

    #[test]
    fn coordinates_map_back_to_screen() {
        assert_eq!(to_screen(640.0, 360.0, 2560, 1440), (1280, 720));
        assert_eq!(to_screen(0.0, 0.0, 2560, 1440), (0, 0));
        assert_eq!(to_screen(5000.0, -3.0, 2560, 1440), (2559, 0), "clamped onto the screen");
        assert_eq!(to_screen(100.0, 50.0, 1024, 768), (100, 50), "no scaling when it fits");
    }

    #[test]
    fn downscale_averages_blocks() {
        // 2×2 → 1×1: average of black and white pixels.
        let px = [0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255];
        assert_eq!(downscale(&px, 2, 2, 1, 1), vec![127, 127, 127, 255]);
        assert_eq!(downscale(&px, 2, 2, 2, 2), px.to_vec());
    }

    #[test]
    fn png_roundtrip() {
        let px: Vec<u8> = (0..3 * 2 * 4).map(|i| (i * 10) as u8).collect();
        let bytes = png_bytes(&px, 3, 2).unwrap();
        assert_eq!(decode_png(&bytes).unwrap(), (3, 2, px));
    }
}
