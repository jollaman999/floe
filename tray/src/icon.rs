//! The tray icon: the Floe icon from `assets/`, with a small state dot at the
//! lower right (light green while connected, grey while waiting or
//! connecting, red on an error), drawn with a thin black edge so it reads on
//! light and dark panels.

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
    fn argb_be_moves_alpha_first() {
        let img = Image {
            size: 1,
            rgba: vec![[1, 2, 3, 4]],
        };
        assert_eq!(img.argb_be(), [4, 1, 2, 3]);
        assert_eq!(img.rgba_bytes(), [1, 2, 3, 4]);
    }
}
