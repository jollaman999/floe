//! A large clipboard offer in parts (`Msg::ClipPart`), so that the keys and
//! pings sharing the control channel with it go between its parts instead of
//! waiting for all of it.
//!
//! The sender keeps at most [`CLIP_WINDOW`] bytes of parts on the way that
//! the receiver has not acknowledged with `Msg::ClipAck`. Without that, the
//! socket buffers on both ends fill with clipboard bytes (megabytes), and a
//! key written after them waits for them all to cross a slow link.

use std::ops::Range;
use std::sync::Arc;

use crate::error::ProtoError;
use crate::msg::{Msg, TAG_CLIP_OFFER};
use crate::wire::Dec;
use crate::{CLIP_PART_MAX, MAX_FRAME_LEN};

/// Bytes of `ClipPart` data the sender sends ahead of the receiver's
/// `ClipAck`s: about 60 ms of a 4 MiB/s link in front of a key.
pub const CLIP_WINDOW: usize = 256 * 1024;

#[derive(Clone)]
enum Pending {
    /// Small enough for one `ClipOffer`.
    Whole(Msg),
    Parts {
        seq: u32,
        /// The encoded offer, shared by the senders it goes through.
        bytes: Arc<Vec<u8>>,
        sent: usize,
    },
}

/// The clipboard offer one side has yet to send, newest only.
///
/// Encoding a large offer takes milliseconds: a sender made for that on
/// another thread, cloned for each peer (its bytes are shared), hands it over
/// to the one that sends with [`ClipSender::take_over`].
#[derive(Default, Clone)]
pub struct ClipSender {
    pending: Option<Pending>,
    unacked: usize,
}

impl ClipSender {
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes `formats` the offer to send, in place of one not yet sent in
    /// full; the receiver drops the parts it has of that one when the first
    /// part of this one comes.
    pub fn offer(&mut self, seq: u32, formats: Vec<(String, Vec<u8>)>) -> Result<(), ProtoError> {
        let msg = Msg::ClipOffer { seq, formats };
        let bytes = msg.encode()?;
        self.pending = Some(if bytes.len() <= CLIP_PART_MAX {
            Pending::Whole(msg)
        } else {
            Pending::Parts {
                seq,
                bytes: Arc::new(bytes),
                sent: 0,
            }
        });
        Ok(())
    }

    /// Makes the offer `from` has yet to send the one to send, as
    /// [`ClipSender::offer`] does, without encoding or copying it. What is
    /// not acknowledged yet still counts.
    pub fn take_over(&mut self, from: ClipSender) {
        self.pending = from.pending;
    }

    /// The receiver acknowledged `len` bytes of parts.
    pub fn acked(&mut self, len: u32) {
        self.unacked = self.unacked.saturating_sub(len as usize);
    }

    /// Whether [`ClipSender::next`] has a message now.
    pub fn ready(&self) -> bool {
        match self.pending {
            None => false,
            Some(Pending::Whole(_)) => true,
            Some(Pending::Parts { .. }) => self.unacked < CLIP_WINDOW,
        }
    }

    /// The next message to send, if any may go now: the whole `ClipOffer`,
    /// or its next `ClipPart`.
    pub fn next(&mut self) -> Option<Msg> {
        if !self.ready() {
            return None;
        }
        match self.pending.take()? {
            Pending::Whole(m) => Some(m),
            Pending::Parts { seq, bytes, sent } => {
                let end = (sent + CLIP_PART_MAX).min(bytes.len());
                let data = bytes[sent..end].to_vec();
                self.unacked += data.len();
                let msg = Msg::ClipPart {
                    seq,
                    offset: sent as u32,
                    total: bytes.len() as u32,
                    data,
                };
                if end < bytes.len() {
                    self.pending = Some(Pending::Parts {
                        seq,
                        bytes,
                        sent: end,
                    });
                }
                Some(msg)
            }
        }
    }
}

/// An offer come whole in parts, found to be a sound `ClipOffer`. Its data
/// is yet to be copied out, which takes milliseconds when it is large: for
/// a thread that keys do not wait for.
pub struct ClipWhole {
    seq: u32,
    bytes: Vec<u8>,
    /// Its formats, and where in `bytes` the data of each is.
    formats: Vec<(String, Range<usize>)>,
}

impl ClipWhole {
    fn new(bytes: Vec<u8>) -> Result<ClipWhole, ProtoError> {
        let mut d = Dec::new(&bytes);
        let tag = d.u8()?;
        if tag != TAG_CLIP_OFFER {
            return Err(ProtoError::UnknownTag(tag));
        }
        let seq = d.u32()?;
        let mut formats = Vec::new();
        for _ in 0..d.count()? {
            let mime = d.string()?;
            let len = d.skip_bytes()?;
            let end = bytes.len() - d.left();
            formats.push((mime, end - len..end));
        }
        d.finish()?;
        Ok(ClipWhole {
            seq,
            bytes,
            formats,
        })
    }

    pub fn seq(&self) -> u32 {
        self.seq
    }

    /// Its formats, and the size of each.
    pub fn sizes(&self) -> impl Iterator<Item = (&str, usize)> {
        self.formats.iter().map(|(m, r)| (m.as_str(), r.len()))
    }

    /// The formats of the `ClipOffer`.
    pub fn into_formats(self) -> Vec<(String, Vec<u8>)> {
        let ClipWhole { bytes, formats, .. } = self;
        formats
            .into_iter()
            .map(|(m, r)| (m, bytes[r].to_vec()))
            .collect()
    }
}

/// Puts the `ClipPart`s of an offer back together.
#[derive(Default)]
pub struct ClipJoiner {
    seq: u32,
    /// Size of the offer being put together; 0 when none is.
    total: usize,
    buf: Vec<u8>,
    /// The offer the peer emptied last (`ClipClear`). The writer sends a
    /// `ClipClear` as soon as it has one, ahead of the parts and the whole
    /// offer still waiting their turn, so what comes of that offer after it
    /// is dropped rather than put on the clipboard.
    cleared: Option<u32>,
}

impl ClipJoiner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes one part; returns the `ClipOffer` with its last part. A part that
    /// does not carry on from the one before drops what came of its offer.
    pub fn part(
        &mut self,
        seq: u32,
        offset: u32,
        total: u32,
        data: &[u8],
    ) -> Result<Option<Msg>, ProtoError> {
        let whole = self.part_whole(seq, offset, total, data)?;
        Ok(whole.map(|w| Msg::ClipOffer {
            seq: w.seq(),
            formats: w.into_formats(),
        }))
    }

    /// [`ClipJoiner::part`], the data left to be copied out elsewhere.
    pub fn part_whole(
        &mut self,
        seq: u32,
        offset: u32,
        total: u32,
        data: &[u8],
    ) -> Result<Option<ClipWhole>, ProtoError> {
        let (offset, total) = (offset as usize, total as usize);
        if total > MAX_FRAME_LEN {
            return Err(ProtoError::TooLarge {
                len: total,
                max: MAX_FRAME_LEN,
            });
        }
        let end = offset + data.len();
        if end > total {
            return Err(ProtoError::TooLarge {
                len: end,
                max: total,
            });
        }
        if self.cleared == Some(seq) {
            self.total = 0;
            self.buf = Vec::new();
            return Ok(None);
        }
        if offset == 0 {
            self.seq = seq;
            self.total = total;
            // At once: growing it would copy what came again and again.
            self.buf = Vec::with_capacity(total);
        } else if self.total == 0
            || seq != self.seq
            || total != self.total
            || offset != self.buf.len()
        {
            self.total = 0;
            self.buf = Vec::new();
            return Ok(None);
        }
        self.buf.extend_from_slice(data);
        if self.buf.len() < total {
            return Ok(None);
        }
        let bytes = std::mem::take(&mut self.buf);
        self.total = 0;
        ClipWhole::new(bytes).map(Some)
    }

    /// The peer emptied its offer `seq` (`ClipClear`): what came of it is
    /// dropped, and its parts still to come are not put together. Returns
    /// whether some of it had come.
    pub fn clear(&mut self, seq: u32) -> bool {
        self.cleared = Some(seq);
        if self.total == 0 || self.seq != seq {
            return false;
        }
        self.total = 0;
        self.buf = Vec::new();
        true
    }

    /// Whether offer `seq`, come whole, was emptied by the peer before it
    /// came: it is not to be put on the clipboard.
    pub fn cleared(&self, seq: u32) -> bool {
        self.cleared == Some(seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn formats(fill: u8, len: usize) -> Vec<(String, Vec<u8>)> {
        vec![("text/plain".into(), vec![fill; len])]
    }

    /// Sends everything `s` has, acknowledging each part at once.
    fn drain(s: &mut ClipSender, j: &mut ClipJoiner) -> (usize, Vec<Msg>) {
        let (mut parts, mut whole) = (0, Vec::new());
        while let Some(m) = s.next() {
            match m {
                Msg::ClipPart {
                    seq,
                    offset,
                    total,
                    data,
                } => {
                    parts += 1;
                    s.acked(data.len() as u32);
                    whole.extend(j.part(seq, offset, total, &data).unwrap());
                }
                m => whole.push(m),
            }
        }
        (parts, whole)
    }

    #[test]
    fn a_small_offer_goes_whole_and_a_large_one_in_parts() {
        let (mut s, mut j) = (ClipSender::new(), ClipJoiner::new());
        s.offer(1, formats(b'a', 100)).unwrap();
        let (parts, got) = drain(&mut s, &mut j);
        assert_eq!(parts, 0);
        assert_eq!(
            got,
            vec![Msg::ClipOffer {
                seq: 1,
                formats: formats(b'a', 100)
            }]
        );

        s.offer(2, formats(b'b', 1 << 20)).unwrap();
        let (parts, got) = drain(&mut s, &mut j);
        assert_eq!(parts, (1 << 20) / CLIP_PART_MAX + 1);
        assert_eq!(
            got,
            vec![Msg::ClipOffer {
                seq: 2,
                formats: formats(b'b', 1 << 20)
            }]
        );
    }

    #[test]
    fn no_more_than_the_window_goes_unacknowledged() {
        let mut s = ClipSender::new();
        s.offer(1, formats(b'a', 4 << 20)).unwrap();
        let mut sent = 0;
        while let Some(Msg::ClipPart { data, .. }) = s.next() {
            sent += data.len();
        }
        assert!(
            (CLIP_WINDOW..CLIP_WINDOW + CLIP_PART_MAX).contains(&sent),
            "{sent}"
        );
        assert!(!s.ready());
        s.acked(CLIP_PART_MAX as u32);
        assert!(s.ready());
    }

    #[test]
    fn a_newer_offer_replaces_one_half_sent() {
        let (mut s, mut j) = (ClipSender::new(), ClipJoiner::new());
        s.offer(1, formats(b'a', 1 << 20)).unwrap();
        for _ in 0..3 {
            let Some(Msg::ClipPart {
                seq,
                offset,
                total,
                data,
            }) = s.next()
            else {
                panic!("expected a part");
            };
            s.acked(data.len() as u32);
            assert_eq!(j.part(seq, offset, total, &data).unwrap(), None);
        }
        s.offer(2, formats(b'b', 1 << 20)).unwrap();
        let (_, got) = drain(&mut s, &mut j);
        assert_eq!(
            got,
            vec![Msg::ClipOffer {
                seq: 2,
                formats: formats(b'b', 1 << 20)
            }]
        );
    }

    #[test]
    fn an_offer_encoded_elsewhere_replaces_one_half_sent_and_keeps_the_window() {
        let mut encoded = ClipSender::new();
        encoded.offer(2, formats(b'b', 1 << 20)).unwrap();
        for _ in 0..2 {
            let (mut s, mut j) = (ClipSender::new(), ClipJoiner::new());
            s.offer(1, formats(b'a', 1 << 20)).unwrap();
            let mut on_the_way = 0;
            while let Some(Msg::ClipPart { data, .. }) = s.next() {
                on_the_way += data.len();
            }
            s.take_over(encoded.clone());
            assert!(!s.ready(), "the parts on the way still count");
            s.acked(on_the_way as u32);
            assert_eq!(
                drain(&mut s, &mut j).1,
                vec![Msg::ClipOffer {
                    seq: 2,
                    formats: formats(b'b', 1 << 20)
                }]
            );
        }
    }

    #[test]
    fn an_offer_emptied_before_it_came_in_full_is_dropped() {
        let (mut s, mut j) = (ClipSender::new(), ClipJoiner::new());
        s.offer(1, formats(b'a', 1 << 20)).unwrap();
        for _ in 0..3 {
            let Some(Msg::ClipPart {
                seq,
                offset,
                total,
                data,
            }) = s.next()
            else {
                panic!("expected a part");
            };
            s.acked(data.len() as u32);
            assert_eq!(j.part(seq, offset, total, &data).unwrap(), None);
        }
        // The peer's ClipClear overtakes the parts still to come.
        assert!(j.clear(1));
        assert_eq!(
            drain(&mut s, &mut j),
            ((1 << 20) / CLIP_PART_MAX - 2, vec![])
        );
        assert!(j.cleared(1));

        // Emptied before any part came.
        assert!(!j.clear(2));
        s.offer(2, formats(b'b', 1 << 20)).unwrap();
        assert_eq!(drain(&mut s, &mut j).1, vec![]);
        // A whole offer is the caller's to drop.
        assert!(j.cleared(2));

        // The next offer comes as before.
        assert!(!j.cleared(3));
        s.offer(3, formats(b'c', 1 << 20)).unwrap();
        assert_eq!(
            drain(&mut s, &mut j).1,
            vec![Msg::ClipOffer {
                seq: 3,
                formats: formats(b'c', 1 << 20)
            }]
        );
    }

    #[test]
    fn a_part_out_of_place_drops_the_offer_and_bad_ones_are_errors() {
        let mut j = ClipJoiner::new();
        assert_eq!(j.part(1, 10, 100, &[0; 10]).unwrap(), None);
        assert_eq!(j.part(1, 0, 100, &[0; 10]).unwrap(), None);
        // A gap: the rest of offer 1 is dropped.
        assert_eq!(j.part(1, 20, 100, &[0; 80]).unwrap(), None);
        assert_eq!(j.part(1, 10, 100, &[0; 90]).unwrap(), None);
        assert!(j.part(1, 90, 100, &[0; 20]).is_err());
        assert!(j.part(1, 0, (MAX_FRAME_LEN + 1) as u32, &[0]).is_err());
        // Whole, but not a ClipOffer.
        let bye = Msg::Bye.encode().unwrap();
        assert!(j.part(1, 0, bye.len() as u32, &bye).is_err());
        // One cut short or with something after it.
        let mut offer = Msg::ClipOffer {
            seq: 1,
            formats: vec![("a".into(), vec![1, 2]), ("b".into(), Vec::new())],
        }
        .encode()
        .unwrap();
        let w = j.part_whole(1, 0, offer.len() as u32, &offer).unwrap();
        let w = w.unwrap();
        assert_eq!(w.seq(), 1);
        assert_eq!(w.sizes().collect::<Vec<_>>(), [("a", 2), ("b", 0)]);
        assert_eq!(
            w.into_formats(),
            [("a".into(), vec![1, 2]), ("b".into(), Vec::new())]
        );
        for len in 1..offer.len() {
            assert!(j.part(1, 0, len as u32, &offer[..len]).is_err(), "{len}");
        }
        offer.push(0);
        assert!(j.part(1, 0, offer.len() as u32, &offer).is_err());
    }
}
