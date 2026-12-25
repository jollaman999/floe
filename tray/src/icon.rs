//! The tray icon: the Floe icon from `assets/`, with a small state dot at the
//! lower right (light green while connected, grey while waiting or
//! connecting, red on an error), drawn with a thin black edge so it reads on
//! light and dark panels.
//!
//! The macOS menu bar takes a picture in one colour instead ([`template`]),
//! which it draws dark or light to match the bar: the light parts of the
//! icon (the floes, the cursor and its trail), and beside them a mark for
//! the state.

use std::sync::{Arc, Mutex};

use super::Dot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

pub const LIME: Rgb = Rgb(0x8f, 0xd1, 0x4f);
pub const GRAY: Rgb = Rgb(0x8c, 0x95, 0x9f);
pub const RED: Rgb = Rgb(0xcf, 0x22, 0x2e);
const BLACK: Rgb = Rgb(0, 0, 0);

/// The pictures in `assets/`, smallest first.
const PNGS: [(u32, &[u8]); 7] = [
    (16, include_bytes!("../../assets/floe-16.png")),
    (24, include_bytes!("../../assets/floe-24.png")),
    (32, include_bytes!("../../assets/floe-32.png")),
    (48, include_bytes!("../../assets/floe-48.png")),
    (64, include_bytes!("../../assets/floe-64.png")),
    (128, include_bytes!("../../assets/floe-128.png")),
    (256, include_bytes!("../../assets/floe-256.png")),
];

/// Side of the square the dot is given in.
const VIEW: f32 = 256.0;
/// The dot: centre x, centre y and radius, and the width of its black edge.
const DOT: (f32, f32, f32) = (208.0, 208.0, 44.0);
const EDGE: f32 = 12.0;
/// The edge never gets thinner than this many pixels.
const MIN_EDGE_PX: f32 = 1.0;

/// Square image, straight (not premultiplied) RGBA, rows top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub size: u32,
    pub rgba: Vec<[u8; 4]>,
}

impl Image {
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        self.rgba[(y * self.size + x) as usize]
    }

    /// ARGB32 in network byte order, as StatusNotifierItem wants it.
    pub fn argb_be(&self) -> Vec<u8> {
        self.rgba
            .iter()
            .flat_map(|&[r, g, b, a]| [a, r, g, b])
            .collect()
    }

    pub fn rgba_bytes(&self) -> Vec<u8> {
        self.rgba.iter().flatten().copied().collect()
    }
}

pub fn color(dot: Dot) -> Rgb {
    match dot {
        Dot::Green => LIME,
        Dot::Gray => GRAY,
        Dot::Red => RED,
    }
}

/// The Floe icon at `size` pixels: the picture of that size, or the next
/// larger one scaled down.
pub fn base(size: u32) -> Image {
    let (have, png) = PNGS
        .iter()
        .copied()
        .find(|(s, _)| *s >= size)
        .unwrap_or(PNGS[PNGS.len() - 1]);
    let mut img = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .expect("the icons in assets/ are PNG")
        .into_rgba8();
    if have != size {
        img = image::imageops::resize(&img, size, size, image::imageops::FilterType::Lanczos3);
    }
    Image {
        size,
        rgba: img.pixels().map(|p| p.0).collect(),
    }
}

/// Puts `top` with coverage `alpha` (0..=1) over `under`.
fn over(under: [u8; 4], top: Rgb, alpha: f32) -> [u8; 4] {
    let ua = under[3] as f32 / 255.0;
    let a = alpha + ua * (1.0 - alpha);
    if a <= 0.0 {
        return [0, 0, 0, 0];
    }
    let mix = |t: u8, u: u8| {
        ((t as f32 * alpha + u as f32 * ua * (1.0 - alpha)) / a)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    [
        mix(top.0, under[0]),
        mix(top.1, under[1]),
        mix(top.2, under[2]),
        (a * 255.0).round() as u8,
    ]
}

/// The icon at `size` with the dot in `dot`, antialiased.
pub fn render(size: u32, dot: Dot) -> Image {
    let mut img = base(size);
    let fill = color(dot);
    let scale = VIEW / size as f32;
    let half_edge = EDGE.max(MIN_EDGE_PX * scale) / 2.0;
    let (cx, cy, r) = DOT;
    let n = 8u32;
    for py in 0..size {
        for px in 0..size {
            let (mut edge, mut inside) = (0u32, 0u32);
            for sy in 0..n {
                for sx in 0..n {
                    let x = (px as f32 + (sx as f32 + 0.5) / n as f32) * scale;
                    let y = (py as f32 + (sy as f32 + 0.5) / n as f32) * scale;
                    let d = ((x - cx) * (x - cx) + (y - cy) * (y - cy)).sqrt();
                    if d <= r + half_edge {
                        if d >= r - half_edge {
                            edge += 1;
                        } else {
                            inside += 1;
                        }
                    }
                }
            }
            if edge + inside == 0 {
                continue;
            }
            let total = (n * n) as f32;
            let i = (py * size + px) as usize;
            // Edge first, so that the fill over it leaves each its own share.
            let mut p = img.rgba[i];
            if edge > 0 {
                p = over(p, BLACK, edge as f32 / (total - inside as f32));
            }
            if inside > 0 {
                p = over(p, fill, inside as f32 / total);
            }
            img.rgba[i] = p;
        }
    }
    img
}

/// `render(size, dot)`, drawn once and kept.
pub fn cached(size: u32, dot: Dot) -> Arc<Image> {
    type Drawn = Vec<((u32, Dot), Arc<Image>)>;
    static DRAWN: Mutex<Drawn> = Mutex::new(Vec::new());
    let mut drawn = DRAWN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, image)) = drawn.iter().find(|(key, _)| *key == (size, dot)) {
        return Arc::clone(image);
    }
    let image = Arc::new(render(size, dot));
    drawn.push(((size, dot), Arc::clone(&image)));
    image
}

/// The menu bar picture's size in points: the glyph in a square as high as
/// the bar's pictures, and the state mark to its right.
pub const MENU_BAR: (u32, u32) = (25, 18);
/// How light (the least of red, green and blue) a pixel of the icon must be
/// to begin to be part of the glyph, and to be all of it: the blue square is
/// darker, and the shaded sides of the cursor and the floes are lighter.
const GLYPH_FROM: f32 = 90.0;
const GLYPH_FULL: f32 = 150.0;
/// The mark, in heights of the picture: its centre's distance from the
/// right and bottom edges, its radius, the width of the ring and half the
/// width of the cross's strokes.
const MARK_INSET: f32 = 0.17;
const MARK_R: f32 = 0.14;
const RING: f32 = 0.065;
const STROKE: f32 = 0.045;

/// A picture in one colour: how much of each pixel it covers, rows top to
/// bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mask {
    pub width: u32,
    pub height: u32,
    pub alpha: Vec<u8>,
}

impl Mask {
    pub fn at(&self, x: u32, y: u32) -> u8 {
        self.alpha[(y * self.width + x) as usize]
    }
}

/// The light parts of the icon, cut to the square around them, at `size`.
fn glyph(size: u32) -> image::GrayImage {
    let icon = base(PNGS[PNGS.len() - 1].0);
    let side = icon.size;
    let light = image::GrayImage::from_fn(side, side, |x, y| {
        let [r, g, b, a] = icon.pixel(x, y);
        let l = ((r.min(g).min(b) as f32 - GLYPH_FROM) / (GLYPH_FULL - GLYPH_FROM)).clamp(0.0, 1.0);
        image::Luma([(l * a as f32).round() as u8])
    });
    let (mut x0, mut y0, mut x1, mut y1) = (side, side, 0, 0);
    for (x, y, p) in light.enumerate_pixels() {
        if p.0[0] > 127 {
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
        }
    }
    let cut = (x1.saturating_sub(x0))
        .max(y1.saturating_sub(y0))
        .clamp(1, side);
    let left = ((x0 + x1) / 2).saturating_sub(cut / 2).min(side - cut);
    let top = ((y0 + y1) / 2).saturating_sub(cut / 2).min(side - cut);
    let square = image::imageops::crop_imm(&light, left, top, cut, cut).to_image();
    image::imageops::resize(&square, size, size, image::imageops::FilterType::Lanczos3)
}

/// Whether the mark for `dot` covers the point `(u, v)` away from its
/// centre, in heights of the picture: a dot while connected, a ring while
/// waiting or connecting, a cross on an error.
fn on_mark(dot: Dot, u: f32, v: f32) -> bool {
    let d = (u * u + v * v).sqrt();
    match dot {
        Dot::Green => d <= MARK_R,
        Dot::Gray => d <= MARK_R && d >= MARK_R - RING,
        Dot::Red => {
            let reach = MARK_R * 0.8;
            let line = STROKE * std::f32::consts::SQRT_2;
            u.abs() <= reach && v.abs() <= reach && ((u - v).abs() <= line || (u + v).abs() <= line)
        }
    }
}

/// The menu bar picture for `dot`, [`MENU_BAR`] times `scale` pixels.
pub fn template(scale: u32, dot: Dot) -> Mask {
    let (width, height) = (MENU_BAR.0 * scale, MENU_BAR.1 * scale);
    let glyph = glyph(height);
    let h = height as f32;
    let (cx, cy) = (width as f32 / h - MARK_INSET, 1.0 - MARK_INSET);
    let n = 8u32;
    let mut alpha = Vec::with_capacity((width * height) as usize);
    for py in 0..height {
        for px in 0..width {
            let mut on = 0u32;
            for sy in 0..n {
                for sx in 0..n {
                    let u = (px as f32 + (sx as f32 + 0.5) / n as f32) / h;
                    let v = (py as f32 + (sy as f32 + 0.5) / n as f32) / h;
                    on += on_mark(dot, u - cx, v - cy) as u32;
                }
            }
            let mark = (on * 255 + n * n / 2) / (n * n);
            let glyph = if px < height {
                glyph.get_pixel(px, py).0[0] as u32
            } else {
                0
            };
            alpha.push(mark.max(glyph) as u8);
        }
    }
    Mask {
        width,
        height,
        alpha,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(img: &Image, x: f32, y: f32) -> [u8; 4] {
        let s = img.size as f32 / VIEW;
        img.pixel((x * s) as u32, (y * s) as u32)
    }

    #[test]
    fn every_size_comes_from_the_assets() {
        for size in [16, 20, 22, 24, 32, 40, 48, 64] {
            let img = base(size);
            assert_eq!(img.rgba.len(), (size * size) as usize, "{size}");
            // The middle of the icon is the opaque blue background.
            let mid = img.pixel(size / 2, size / 4);
            assert_eq!(mid[3], 255, "{size}: {mid:?}");
            assert!(mid[2] > mid[0], "{size}: {mid:?}");
        }
    }

    #[test]
    fn the_dot_shows_the_state_and_leaves_the_rest() {
        let (cx, cy, r) = DOT;
        for (dot, Rgb(cr, cg, cb)) in [(Dot::Green, LIME), (Dot::Gray, GRAY), (Dot::Red, RED)] {
            let img = render(64, dot);
            assert_eq!(at(&img, cx, cy), [cr, cg, cb, 255], "{dot:?}");
            let edge = at(&img, cx + r, cy);
            assert!(edge[..3].iter().all(|&c| c < 40), "{dot:?}: {edge:?}");
            assert_eq!(edge[3], 255);
            let plain = base(64);
            assert_eq!(at(&img, 40.0, 40.0), at(&plain, 40.0, 40.0));
        }
        assert_ne!(*cached(32, Dot::Green), *cached(32, Dot::Red));
        assert!(Arc::ptr_eq(&cached(16, Dot::Gray), &cached(16, Dot::Gray)));
    }

    #[test]
    fn the_menu_bar_picture_is_the_glyph_and_a_mark() {
        for scale in [1, 2] {
            let m = template(scale, Dot::Green);
            assert_eq!((m.width, m.height), (25 * scale, 18 * scale));
            assert_eq!(m.alpha.len(), (m.width * m.height) as usize);
        }
        let h = 36.0;
        // The mark's centre, a point on its rim and one on its diagonal
        // (on the cross).
        let at = |m: &Mask, u: f32, v: f32| {
            let (cx, cy) = (50.0 / h - MARK_INSET, 1.0 - MARK_INSET);
            m.at(((cx + u) * h) as u32, ((cy + v) * h) as u32)
        };
        let (rim, diag) = (MARK_R - RING / 2.0, MARK_R * 0.5);
        let green = template(2, Dot::Green);
        let gray = template(2, Dot::Gray);
        let red = template(2, Dot::Red);
        assert_eq!(at(&green, 0.0, 0.0), 255);
        assert_eq!(at(&green, rim, 0.0), 255);
        assert_eq!(at(&gray, 0.0, 0.0), 0);
        assert_eq!(at(&gray, rim, 0.0), 255);
        assert_eq!(at(&red, 0.0, 0.0), 255);
        assert_eq!(at(&red, diag, diag), 255);
        assert_eq!(at(&red, rim, 0.0), 0);
        // Between the glyph and the mark, and above the mark: nothing.
        for m in [&green, &gray, &red] {
            for y in 0..36 {
                assert_eq!(m.at(37, y), 0, "{y}");
            }
            assert!((36..50).all(|x| m.at(x, 2) == 0));
        }
        // The glyph is the same in each, and its light parts only: the
        // middle of the cursor and of the front floe, not the blue around
        // them nor the picture's corner.
        for x in 0..36 {
            for y in 0..36 {
                assert_eq!(green.at(x, y), red.at(x, y), "{x},{y}");
            }
        }
        let floe = green.at(24, 27);
        let cursor = green.at(21, 10);
        assert!(floe > 220 && cursor > 220, "{floe} {cursor}");
        assert_eq!(green.at(0, 0), 0);
        assert!(green.at(4, 4) < 30, "{}", green.at(4, 4));
        // In one colour: macOS takes the coverage alone.
        assert!(green.alpha.iter().any(|&a| a > 0 && a < 255));
    }

    #[test]
    fn argb_be_moves_alpha_first() {
        let img = Image {
            size: 1,
            rgba: vec![[1, 2, 3, 4]],
        };
        assert_eq!(img.argb_be(), [4, 1, 2, 3]);
        assert_eq!(img.rgba_bytes(), [1, 2, 3, 4]);
    }
}
