//! The positions just before another one, as a stroke carries them: in the
//! motion datagrams while a button is held and in `Msg::ButtonAt`.
//!
//! `count << 1 | unit` in a byte (see [`BUTTON_COUNTS`]), then from the newest
//! to the oldest how far each is from the one after it, across and down, as
//! zigzag varints: in 1/[`SUBPIXELS`] of a pixel with `unit` 1, in whole
//! pixels with 0 (all of them are whole then).
//! A mouse moves a few pixels from one position to the next, so most take 2
//! to 4 bytes. It ends with the datagram or the byte string it is in.

use crate::error::ProtoError;
use crate::motion::{Frac, SUBPIXELS};

/// A position in client screen pixels, and how far past them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Spot {
    pub x: i32,
    pub y: i32,
    pub frac: Frac,
}

/// How many counts of buttons there are, before they start again from 0: far
/// more than buttons are on their way at once.
pub const BUTTON_COUNTS: u8 = 128;

const FINE: u8 = 1;

/// The most bytes of one distance: the farthest two positions are apart
/// takes 42 bits.
const VARINT_MAX: usize = 6;

impl Spot {
    /// In 1/[`SUBPIXELS`] of a pixel.
    fn fine(self) -> (i64, i64) {
        let at = |v: i32, f: u8| i64::from(v) * i64::from(SUBPIXELS) + i64::from(f);
        (at(self.x, self.frac.0), at(self.y, self.frac.1))
    }

    fn of_fine((x, y): (i64, i64)) -> Option<Spot> {
        let one = i64::from(SUBPIXELS);
        Some(Spot {
            x: i32::try_from(x.div_euclid(one)).ok()?,
            y: i32::try_from(y.div_euclid(one)).ok()?,
            frac: (x.rem_euclid(one) as u8, y.rem_euclid(one) as u8),
        })
    }
}

fn put_varint(buf: &mut Vec<u8>, v: i64) {
    let mut v = ((v << 1) ^ (v >> 63)) as u64;
    while v >= 0x80 {
        buf.push(v as u8 | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

fn take_varint(buf: &mut &[u8]) -> Result<i64, ProtoError> {
    let mut v = 0u64;
    for i in 0..VARINT_MAX {
        let (&b, rest) = buf.split_first().ok_or(ProtoError::Truncated)?;
        *buf = rest;
        v |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Ok((v >> 1) as i64 ^ -((v & 1) as i64));
        }
    }
    Err(ProtoError::BadTrail)
}

/// Appends `count`, below [`BUTTON_COUNTS`], and the trail of `at` to `buf`:
/// the newest of `trail` (oldest first) that fit in `room` bytes.
pub(crate) fn put(buf: &mut Vec<u8>, at: Spot, count: u8, trail: &[Spot], room: usize) {
    let end = buf.len() + room;
    let fine = at.frac != (0, 0) || trail.iter().any(|s| s.frac != (0, 0));
    buf.push(count << 1 | if fine { FINE } else { 0 });
    let unit = if fine { 1 } else { i64::from(SUBPIXELS) };
    let mut next = at.fine();
    for s in trail.iter().rev() {
        let kept = buf.len();
        let to = s.fine();
        put_varint(buf, (to.0 - next.0) / unit);
        put_varint(buf, (to.1 - next.1) / unit);
        if buf.len() > end {
            buf.truncate(kept);
            return;
        }
        next = to;
    }
}

/// Reads the trail of `at`, all of `buf`, into `out`, oldest first, and
/// returns the count with it.
pub(crate) fn take(mut buf: &[u8], at: Spot, out: &mut Vec<Spot>) -> Result<u8, ProtoError> {
    out.clear();
    let (&head, rest) = buf.split_first().ok_or(ProtoError::Truncated)?;
    buf = rest;
    let fine = head & FINE != 0;
    let unit = if fine { 1 } else { i64::from(SUBPIXELS) };
    let mut next = at.fine();
    while !buf.is_empty() {
        next.0 += take_varint(&mut buf)? * unit;
        next.1 += take_varint(&mut buf)? * unit;
        out.push(Spot::of_fine(next).ok_or(ProtoError::BadTrail)?);
    }
    out.reverse();
    Ok(head >> 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spot(x: i32, y: i32, frac: Frac) -> Spot {
        Spot { x, y, frac }
    }

    fn round(at: Spot, trail: &[Spot]) -> (usize, Vec<Spot>) {
        let mut buf = Vec::new();
        let count = trail.len() as u8 * 40;
        put(&mut buf, at, count, trail, 1000);
        let mut out = vec![Spot::default()];
        assert_eq!(take(&buf, at, &mut out).unwrap(), count);
        (buf.len(), out)
    }

    #[test]
    fn positions_come_back_as_they_were() {
        let (min, max) = (i32::MIN, i32::MAX);
        for (at, trail, len) in [
            (spot(5, 5, (0, 0)), vec![], 1),
            // Whole pixels: a byte each way.
            (
                spot(5, 5, (0, 0)),
                vec![spot(-1, 9, (0, 0)), spot(2, 7, (0, 0))],
                5,
            ),
            (
                spot(-5, 5, (1, 255)),
                vec![spot(-6, 5, (255, 0)), spot(-6, 6, (0, 1))],
                1 + 3 + 4,
            ),
            (
                spot(max, min, (255, 0)),
                vec![spot(max, min, (0, 0)), spot(min, max, (0, 255))],
                1 + 12 + 12,
            ),
        ] {
            let (n, got) = round(at, &trail);
            assert_eq!(got, trail);
            assert_eq!(n, len, "{trail:?}");
        }
    }

    #[test]
    fn a_broken_trail_is_an_error() {
        let at = spot(i32::MAX, 0, (0, 0));
        let mut out = Vec::new();
        for bad in [
            &[][..],
            &[0, 0],
            &[0, 0x80, 0x80],
            &[0, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0],
            // Past the last pixel there is.
            &[0, 2, 0],
        ] {
            assert!(take(bad, at, &mut out).is_err(), "{bad:?}");
        }
        assert!(take(&[0, 1, 0], at, &mut out).is_ok());
    }
}
