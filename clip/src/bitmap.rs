//! Windows DIBs (a BMP file without its 14-byte file header) to PNG and back.

use std::io::Cursor;

use image::codecs::bmp::BmpDecoder;
use image::codecs::png::{CompressionType, FilterType, PngDecoder, PngEncoder};
use image::{DynamicImage, ImageDecoder};

use crate::ClipError;

/// Largest image converted in either direction (an 8K screen).
pub const MAX_IMAGE_PIXELS: u64 = 7680 * 4320;

const DIB_HEADER_SIZE: usize = 40;
const DIB_PELS_PER_METER: i32 = 2835;

fn image_err(e: image::ImageError) -> ClipError {
    ClipError::Image(e.to_string())
}

fn check_pixels(width: u32, height: u32) -> Result<(), ClipError> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(ClipError::Image(format!(
            "{width}x{height} is empty or too large"
        )));
    }
    Ok(())
}

/// DIB (any header the BMP decoder reads: BITMAPINFOHEADER, V4, V5) to PNG;
/// opaque when the alpha of every pixel is 0.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, ClipError> {
    let header = dib
        .get(..4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
        .ok_or_else(|| ClipError::Image("DIB shorter than its header size".into()))?;
    if header < 12 || header > dib.len() {
        return Err(ClipError::Image("DIB header size out of range".into()));
    }
    let decoder = BmpDecoder::new_without_file_header(Cursor::new(dib)).map_err(image_err)?;
    let (width, height) = decoder.dimensions();
    check_pixels(width, height)?;
    let mut img = DynamicImage::from_decoder(decoder).map_err(image_err)?;
    // A program that does not use the alpha leaves it 0 in every pixel, also
    // where the header says there is one: an image nobody could see.
    if let DynamicImage::ImageRgba8(px) = &mut img
        && px.pixels().all(|p| p[3] == 0)
    {
        px.pixels_mut().for_each(|p| p[3] = 255);
    }
    let mut png = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive);
    img.write_with_encoder(encoder).map_err(image_err)?;
    Ok(png)
}

/// PNG to a bottom-up BI_RGB DIB: 24 bits when every pixel is opaque, else
/// 32 bits with the alpha in the fourth byte. A DIB over `max_bytes` is refused,
/// before decoding when even the 24-bit one would be.
pub fn png_to_dib(png: &[u8], max_bytes: usize) -> Result<Vec<u8>, ClipError> {
    let decoder = PngDecoder::new(Cursor::new(png)).map_err(image_err)?;
    let (width, height) = decoder.dimensions();
    check_pixels(width, height)?;
    let smallest = DIB_HEADER_SIZE + row_bytes(width, 3) * height as usize;
    if smallest > max_bytes {
        return Err(ClipError::TooLarge {
            len: smallest,
            max: max_bytes,
        });
    }
    let img = DynamicImage::from_decoder(decoder).map_err(image_err)?;
    let rgba = img.to_rgba8();
    let opaque = rgba.pixels().all(|p| p[3] == 255);
    let bpp = if opaque { 3 } else { 4 };
    let stride = row_bytes(width, bpp);
    let size = DIB_HEADER_SIZE + stride * height as usize;
    if size > max_bytes {
        return Err(ClipError::TooLarge {
            len: size,
            max: max_bytes,
        });
    }
    let mut dib = Vec::with_capacity(size);
    dib.extend_from_slice(&(DIB_HEADER_SIZE as u32).to_le_bytes());
    dib.extend_from_slice(&(width as i32).to_le_bytes());
    dib.extend_from_slice(&(height as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&(bpp as u16 * 8).to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&((stride * height as usize) as u32).to_le_bytes());
    dib.extend_from_slice(&DIB_PELS_PER_METER.to_le_bytes());
    dib.extend_from_slice(&DIB_PELS_PER_METER.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    let pad = stride - width as usize * bpp;
    for row in rgba.rows().rev() {
        for p in row {
            dib.extend_from_slice(&[p[2], p[1], p[0]]);
            if bpp == 4 {
                dib.push(p[3]);
            }
        }
        dib.extend(std::iter::repeat_n(0, pad));
    }
    Ok(dib)
}

fn row_bytes(width: u32, bpp: usize) -> usize {
    (width as usize * bpp).div_ceil(4) * 4
}

/// Width, height and RGBA pixels of a PNG, for comparing images whose files
/// differ (a PNG that went through a DIB and back).
pub fn png_pixels(png: &[u8]) -> Result<(u32, u32, Vec<u8>), ClipError> {
    let decoder = PngDecoder::new(Cursor::new(png)).map_err(image_err)?;
    let (width, height) = decoder.dimensions();
    check_pixels(width, height)?;
    let img = DynamicImage::from_decoder(decoder).map_err(image_err)?;
    Ok((width, height, img.to_rgba8().into_raw()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use image::{ImageFormat, Rgba, RgbaImage};

    pub(crate) fn sample_png(width: u32, height: u32, alpha: u8) -> Vec<u8> {
        let img = RgbaImage::from_fn(width, height, |x, y| {
            Rgba([(x * 40) as u8, (y * 60) as u8, ((x + y) * 7) as u8, alpha])
        });
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn an_opaque_png_becomes_a_24_bit_dib_and_back() {
        let png = sample_png(5, 3, 255);
        let dib = png_to_dib(&png, 1 << 20).unwrap();
        assert_eq!(u16::from_le_bytes([dib[14], dib[15]]), 24);
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 3);
        // 5 pixels * 3 bytes = 15, padded to 16, three rows.
        assert_eq!(dib.len(), 40 + 16 * 3);
        // Bottom-up: the first pixel stored is (0, 2), as BGR.
        assert_eq!(&dib[40..43], &[2 * 7, 120, 0]);
        let back = dib_to_png(&dib).unwrap();
        assert_eq!(png_pixels(&back).unwrap(), png_pixels(&png).unwrap());
    }

    #[test]
    fn a_translucent_png_keeps_its_alpha_in_a_32_bit_dib() {
        let png = sample_png(2, 2, 128);
        let dib = png_to_dib(&png, 1 << 20).unwrap();
        assert_eq!(u16::from_le_bytes([dib[14], dib[15]]), 32);
        assert_eq!(dib.len(), 40 + 8 * 2);
        assert_eq!(dib[40 + 3], 128);
    }

    /// A 2x2 `CF_DIBV5` whose header names an alpha channel, with `alpha`
    /// in the pixels.
    fn dibv5(alpha: [u8; 4]) -> Vec<u8> {
        let mut d = vec![0u8; 124];
        let mut at = |i: usize, v: u32| d[i..i + 4].copy_from_slice(&v.to_le_bytes());
        at(0, 124);
        at(4, 2);
        at(8, 2);
        at(12, 1 | 32 << 16);
        at(16, 3); // BI_BITFIELDS
        at(40, 0x00ff_0000);
        at(44, 0x0000_ff00);
        at(48, 0x0000_00ff);
        at(52, 0xff00_0000);
        d.extend_from_slice(&[0; 12]); // the masks again, as Windows has them
        for a in alpha {
            d.extend_from_slice(&[10, 20, 30, a]);
        }
        d
    }

    #[test]
    fn a_dib_whose_alpha_is_all_0_is_opaque() {
        let alphas = |d: &[u8]| -> Vec<u8> {
            let (w, h, px) = png_pixels(&dib_to_png(d).unwrap()).unwrap();
            assert_eq!((w, h), (2, 2));
            assert_eq!(px[..3], [30, 20, 10]);
            px.chunks(4).map(|p| p[3]).collect()
        };
        assert_eq!(alphas(&dibv5([0; 4])), [255; 4]);
        // One that uses it keeps it, bottom row first in the DIB.
        assert_eq!(alphas(&dibv5([0, 0, 9, 255])), [9, 255, 0, 0]);
    }

    #[test]
    fn a_dib_too_large_or_malformed_is_refused() {
        let png = sample_png(100, 100, 255);
        assert_eq!(
            png_to_dib(&png, 1000),
            Err(ClipError::TooLarge {
                len: 40 + 300 * 100,
                max: 1000
            })
        );
        assert!(matches!(dib_to_png(&[1, 2]), Err(ClipError::Image(_))));
        assert!(matches!(
            dib_to_png(&[200, 0, 0, 0, 0, 0]),
            Err(ClipError::Image(_))
        ));
        assert!(matches!(
            png_to_dib(b"not a png", 1000),
            Err(ClipError::Image(_))
        ));
    }
}
