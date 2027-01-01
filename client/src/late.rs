//! The keys, buttons and wheel turns an input helper had yet to answer for as
//! its client's user's Floe took the input over: which of them went in.
//!
//! The helper counts those that go in as the server does those it sends, on
//! a [`Board`] that both see. Who asks closes it: the helper looks before it
//! puts any in, and what comes to it after that goes in no more. So each goes
//! in on one side, whatever holds the helper up, or if it is gone. Asked
//! while it puts some in, nobody knows of these: what the system has down
//! tells once it is gone, and until then they are left to it. A button takes
//! Windows 20 ms, so that is not rare: one alone goes in here, if what the
//! helper is at can be kept from going in later (`crate::stray`). So is a
//! move it is at, which would come between the cursor's place and a button
//! put in here, or leave the cursor where it was long ago. A wheel turn
//! leaves nothing down to tell by. The helper notes when the last input of
//! the session was before it puts one in: as long as that is so, the turn is
//! not in, and goes in here. With input since then, maybe of the computer's
//! own mouse, it counts as in, rather than turn twice.
//!
//! What was typed for an administrator's window or on a UAC prompt, and how
//! much, the user's Floe does not learn: that goes to the next helper, which
//! has the count from where only helpers see it ([`HeldPage`]) and goes on
//! with the word. So does the same helper on its next connection.
//!
//! Closing takes the word that the server gave the helper over its own
//! connection, new each time the input comes to it. Nobody else can stop the
//! helper with it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use proto::{HelperNote, LatePress, LateWheel, Msg};

use crate::inject::Cmd;
use crate::winmap::{HeldPage, PAGE_COUNT, PAGE_INPUT, PAGE_WORD};

/// What the helper and the user's Floe both see.
#[derive(Debug, Default)]
#[repr(C)]
pub(crate) struct Board {
    /// The word of who asked: a helper that has it puts in no more.
    closed: AtomicU64,
    /// See [`told`].
    count: AtomicU64,
    /// The last word the helper saw in `closed`. It puts one batch in after
    /// the other and looks before each: none from before is on its way by
    /// then.
    seen: AtomicU64,
    /// When the last input was before the helper put in what it is at, with
    /// [`NOTED`] if it says so.
    before: AtomicU64,
}

const NOTED: u64 = 1 << 32;

/// [`Board::count`] while some go in, or when it is not told: how many go in,
/// from [`AT_ONCE`] on, none of them when that is not told, and how many went
/// in before.
const GOING: u64 = 1 << 31;
const AT_ONCE: u32 = 24;
const MOST_AT_ONCE: u64 = (GOING >> AT_ONCE) - 1;
const COUNT: u64 = (1 << AT_ONCE) - 1;

/// How many of those sent with `word` went in: the low half of the word, so
/// that nobody learns it there, and the count, with `going` more on their
/// way; not told when that is too many.
fn told(word: u64, count: u64, going: Option<u64>) -> u64 {
    let going = match going {
        Some(0) if count <= COUNT => 0,
        Some(n) if count <= COUNT && n <= MOST_AT_ONCE => GOING | n << AT_ONCE,
        _ => return word << 32 | GOING,
    };
    word << 32 | going | count
}

/// How long it is looked again whether those that go in went in.
const LOOKS_FOR: Duration = Duration::from_millis(50);

/// How long the cursor waits for them (see [`settle`]): a helper that hangs
/// in a press gets on by then or much later.
const MOVES_AFTER: Duration = Duration::from_millis(200);

impl Board {
    /// Whether the helper has yet to see that it was asked with `word`: what
    /// it is at, if anything, was on its way before that.
    pub(crate) fn is_at_one_before(&self, word: u64) -> bool {
        self.closed.load(Ordering::SeqCst) == word && self.seen.load(Ordering::SeqCst) != word
    }

    /// Whether what the helper is at had not gone in when the last input was
    /// at `last`.
    pub(crate) fn is_untouched(&self, last: u32) -> bool {
        self.going().0 && self.before.load(Ordering::SeqCst) == NOTED | u64::from(last)
    }

    /// Whether some go in, and how many.
    pub(crate) fn going(&self) -> (bool, u64) {
        let count = self.count.load(Ordering::SeqCst);
        (count & GOING != 0, count >> AT_ONCE & MOST_AT_ONCE)
    }

    /// Whether the last word of the helper is that `other` has.
    pub(crate) fn same_word(&self, other: &Board) -> bool {
        let word = |b: &Board| b.count.load(Ordering::SeqCst) >> 32;
        word(self) == word(other)
    }
}

/// Waits, as the input comes here from the helper, until what it puts in went
/// in: a press that hangs goes in where the cursor is by then, which stays
/// where that was made meanwhile.
pub(crate) fn settle(board: &Board, gone: impl Fn() -> bool) {
    let since = Instant::now();
    while let (true, 1..) = board.going()
        && since.elapsed() < MOVES_AFTER
        && !gone()
    {
        thread::sleep(Duration::from_millis(1));
    }
}

/// What a helper put in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Put {
    /// How many went in.
    pub(crate) went: u64,
    /// How many more may have.
    pub(crate) doubt: u64,
    /// It is gone: they went in by now or never do.
    pub(crate) gone: bool,
}

/// What [`told`] says; `None` when it does not tell how many.
fn put(count: u64, gone: bool) -> Option<Put> {
    let (going, doubt) = (count & GOING != 0, count >> AT_ONCE & MOST_AT_ONCE);
    let doubt = if going { doubt } else { 0 };
    (!going || doubt != 0).then_some(Put {
        went: count & COUNT,
        doubt,
        gone,
    })
}

/// Has the helper that was given `word` put in no more: how many it did,
/// `None` when that is not known. `gone`: whether there is no such helper any
/// more.
pub(crate) fn ask(board: &Board, word: u64, gone: impl Fn() -> bool) -> Option<Put> {
    // Before the count is read, as the helper writes that before it looks at
    // this: one of the two sees the other.
    board.closed.store(word, Ordering::SeqCst);
    let since = Instant::now();
    loop {
        let last = since.elapsed() >= LOOKS_FOR;
        // Before the count: what it did last is in that.
        let gone = gone();
        let count = board.count.load(Ordering::SeqCst);
        if count >> 32 != word & u64::from(u32::MAX) {
            return None;
        }
        let put = put(count, gone)?;
        if put.doubt == 0 || gone || last {
            return Some(put);
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Up to which of `presses`, the first one number `first`, none is to go in
/// here, as they went in there or still do. `pressed`: whether the system has
/// one down. `catches`: has the buttons and wheel turns the helper is still at
/// not go in any more, when none was in yet by all one could tell; whether
/// that is so (true: with a wheel turn). `untouched`: none of them was in
/// ([`Board::is_untouched`]).
pub(crate) fn went_in(
    put: Put,
    first: u64,
    presses: &[LatePress],
    pressed: impl Fn(&LatePress) -> bool,
    catches: impl Fn(bool) -> bool,
    untouched: bool,
) -> Option<u64> {
    if put.doubt == 0 {
        return Some(put.went);
    }
    let at = usize::try_from((put.went + 1).checked_sub(first)?).ok()?;
    let doubt = presses.get(at..at + put.doubt as usize)?;
    if !put.gone {
        if let [p] = doubt
            && p.button.is_some()
            && pressed(p) != p.down
            && catches(false)
            && pressed(p) != p.down
        {
            return Some(put.went);
        }
        let wheel = doubt.iter().any(|p| p.wheel.is_some());
        let mouse = |p: &LatePress| p.wheel.is_some() || p.button.is_some();
        if untouched && wheel && doubt.iter().all(mouse) && catches(true) {
            return Some(put.went);
        }
        // A key may be another without the one held down before it: that one
        // is known to be down, or none goes in.
        let unsure = |p: &LatePress| p.down && p.button.is_none() && !pressed(p);
        return (!doubt.iter().any(unsure)).then_some(put.went + put.doubt);
    }
    if untouched {
        return Some(put.went);
    }
    if (1..doubt.len()).any(|i| doubt[..i].iter().any(|p| same(p, &doubt[i]))) {
        return None;
    }
    let went = doubt
        .iter()
        .take_while(|p| p.wheel.is_some() || pressed(p) == p.down)
        .count();
    Some(put.went + went as u64)
}

/// Whether the helper may be at a button or the wheel of `presses` that still goes in
/// there, as [`went_in`] has it.
pub(crate) fn leaves_button(
    put: Put,
    first: u64,
    presses: &[LatePress],
    went: Option<u64>,
) -> bool {
    let at = (put.went + 1).saturating_sub(first);
    let at = usize::try_from(at).unwrap_or(usize::MAX);
    went != Some(put.went)
        && presses
            .iter()
            .skip(at)
            .take(put.doubt as usize)
            .any(|p| p.button.is_some() || p.wheel.is_some())
}

/// The helper's side: the keys, buttons and wheel turns it puts in, from one
/// [`Gate::stamp`] on.
#[derive(Debug, Default)]
pub(crate) struct Gate {
    board: Option<&'static Board>,
    /// Where the next helper reads the count, whatever window they went to.
    page: Option<&'static HeldPage>,
    /// The word, and how many of those the server sent on this connection
    /// went in.
    now: Option<(u64, u64)>,
    /// The last word there was.
    last: Option<u64>,
    /// Some went in on another desktop or in an administrator's window since
    /// the word: how many is not told any more, as the next count would tell.
    hidden: bool,
    /// Asked as the count was told: no more go in.
    asked: bool,
    /// What [`Board::seen`] has.
    seen: u64,
}

impl Gate {
    pub(crate) fn new(board: Option<&'static Board>) -> Gate {
        Gate {
            board,
            ..Gate::default()
        }
    }

    /// The count is kept in `page` for the next helper, where the one before
    /// kept its own.
    pub(crate) fn passed_on(mut self, page: Option<&'static HeldPage>) -> Gate {
        self.page = page;
        self
    }

    /// What the page says: the word's low half, and the count as [`told`].
    fn kept(&self) -> Option<u64> {
        let of = |i: usize| self.page.map(|p| u64::from(p[i].load(Ordering::SeqCst)));
        Some(of(PAGE_WORD)? << 32 | of(PAGE_COUNT)?)
    }

    /// [`Gate::kept`], if it is of `word`.
    fn kept_of(&self, word: u64) -> Option<u64> {
        self.kept()
            .filter(|kept| kept >> 32 == word & u64::from(u32::MAX))
    }

    fn keeps(&self, count: u64) {
        if let Some(p) = self.page {
            p[PAGE_COUNT].store(count as u32, Ordering::SeqCst);
        }
    }

    /// Up to which of `presses`, the first one number `first`, went in with
    /// `word`: at the helper before this one, which is gone, or here on
    /// another connection, whose commands are all applied; `None` when that is
    /// not known. `pressed` as for [`went_in`].
    pub(crate) fn last_put_in(
        &self,
        word: u64,
        first: u64,
        presses: &[LatePress],
        pressed: impl Fn(&LatePress) -> bool,
    ) -> Option<u64> {
        let mut put = put(self.kept_of(word)?, true)?;
        // The server tells of many in several lots: those in doubt may be of
        // the next ones too.
        let end = first.saturating_add(presses.len() as u64);
        put.doubt = put.doubt.min(end.saturating_sub(put.went + 1));
        // Nobody noted for it when the last input was: a wheel turn in doubt
        // counts as in, rather than turn twice.
        went_in(put, first, presses, pressed, |_| false, false)
    }

    /// The server gave `word` after it sent `sent` of them.
    pub(crate) fn stamp(&mut self, word: u64, sent: u64) {
        self.counts_from(word, sent, Some(0), false);
    }

    /// The helper goes on with the `word` of the one before it, or its own of
    /// a connection before, `sent` of them being in. That count is of what
    /// was typed where the user's Floe could not put it in: it is not told.
    ///
    /// The server tells of many in several lots, and `sent` is no more than
    /// the last of one: what the page says of those after it stays for the
    /// next lot, or they would go in twice. Of a word the page does not have
    /// (the helper before kept its count on another) nothing is known of any
    /// of them.
    pub(crate) fn goes_on(&mut self, word: u64, sent: u64) {
        let (sent, going) = match self.kept_of(word).and_then(|kept| put(kept, true)) {
            None => (sent, None),
            Some(Put { went, doubt, .. }) => {
                let from = sent.max(went);
                (from, Some((went + doubt).saturating_sub(from)))
            }
        };
        self.counts_from(word, sent, going, true);
    }

    /// `sent` of them are in, and `going` more may be, as for [`told`].
    fn counts_from(&mut self, word: u64, sent: u64, going: Option<u64>, hidden: bool) {
        if let Some(p) = self.page {
            if self.kept_of(word).is_none() {
                // Ended amid these, the count is not known.
                self.keeps(GOING);
                p[PAGE_WORD].store(word as u32, Ordering::SeqCst);
            }
            p[PAGE_INPUT].store(1, Ordering::SeqCst);
        }
        self.now = Some((word, sent));
        self.last = Some(word);
        self.hidden = hidden;
        self.asked = false;
        self.tells(going, (!hidden).then_some(0));
    }

    /// The input came or went, or the connection ended: the word is for what
    /// was before.
    pub(crate) fn leaves(&mut self) {
        self.now = None;
        // The count stays: this helper may be asked for it on its next
        // connection.
        if let Some(p) = self.page {
            p[PAGE_INPUT].store(0, Ordering::SeqCst);
        }
    }

    /// What goes in is counted for the user's Floe.
    pub(crate) fn counts(&self) -> bool {
        self.board.is_some() && self.now.is_some()
    }

    /// The user's Floe asked: what is here still is not to go in. Not when
    /// it was not told how many did: then it leaves all of them to this side.
    pub(crate) fn closed(&mut self) -> bool {
        self.is_asked() && (self.asked || !self.hidden)
    }

    /// The user's Floe asked with the last word, also since [`Gate::leaves`]:
    /// the server told it what is held here just before.
    pub(crate) fn has_user_taken_over(&mut self) -> bool {
        self.asked_with()
            .is_some_and(|asked| self.last == Some(asked))
    }

    fn is_asked(&mut self) -> bool {
        self.asked_with()
            .is_some_and(|asked| self.now.is_some_and(|(word, _)| word == asked))
    }

    /// The word the user's Floe asked with last.
    fn asked_with(&mut self) -> Option<u64> {
        let b = self.board?;
        let asked = b.closed.load(Ordering::SeqCst);
        if asked != self.seen {
            self.seen = asked;
            b.seen.store(asked, Ordering::SeqCst);
        }
        Some(asked)
    }

    /// The last input was at `last` before those that [`Gate::goes`] is asked
    /// about next; `None` when that is not to be told of them.
    pub(crate) fn comes_after(&self, last: Option<u32>) {
        if let Some(b) = self.board {
            let last = last.map_or(0, |last| NOTED | u64::from(last));
            b.before.store(last, Ordering::SeqCst);
        }
    }

    /// `n` are to go in now; false when they are not to. The count is told
    /// only of those for the user's own windows (`shown`): when keys are typed
    /// on a UAC prompt or the lock screen, and how many, is nobody's to see.
    pub(crate) fn goes(&mut self, n: u64, shown: bool) -> bool {
        let was_told = !self.hidden;
        self.hidden |= !shown;
        self.tells(Some(n), (!self.hidden).then_some(n));
        // After that, as it reads the count after it asks.
        self.asked |= was_told && self.is_asked();
        let goes = !self.closed();
        if !goes {
            self.went(0, shown);
        }
        goes
    }

    /// `n` of them went in.
    pub(crate) fn went(&mut self, n: u64, shown: bool) {
        let Some((_, went)) = &mut self.now else {
            return;
        };
        *went += n;
        self.hidden |= !shown;
        self.tells(Some(0), (!self.hidden).then_some(0));
    }

    /// Writes the count, with `kept` more on their way for the next helper
    /// and `shown` for the user's Floe, as for [`told`].
    fn tells(&self, kept: Option<u64>, shown: Option<u64>) {
        let Some((word, went)) = self.now else {
            return;
        };
        self.keeps(told(word, went, kept));
        if let Some(b) = self.board {
            b.count.store(told(word, went, shown), Ordering::SeqCst);
        }
    }
}

/// What the user's Floe does about one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// It went in there, or is not to go in any more: only what is down is
    /// put right ([`HelperNote::HoldsKey`], [`HelperNote::HoldsButton`]).
    Holds(HelperNote),
    /// It goes in here, as one made so many ms ago.
    Goes(LatePress),
}

impl Step {
    /// As the server would send it now.
    pub(crate) fn msg(self) -> Msg {
        match self {
            Step::Holds(note) => Msg::Helper(note),
            Step::Goes(p) => match (p.button, p.wheel) {
                (Some((button, _)), _) => Msg::Button {
                    button,
                    down: p.down,
                },
                (None, Some(LateWheel { dx, dy, .. })) => Msg::Wheel { dx, dy },
                (None, None) => Msg::Key {
                    code: p.code,
                    down: p.down,
                },
            },
        }
    }
}

fn holds(p: &LatePress, down: bool) -> Step {
    Step::Holds(match p.button {
        Some((button, _)) => HelperNote::HoldsButton { button, down },
        None => HelperNote::HoldsKey { code: p.code, down },
    })
}

/// Whether both are of one key or button.
fn same(a: &LatePress, b: &LatePress) -> bool {
    let what = |p: &LatePress| (p.code, p.button.map(|b| b.0));
    a.wheel.is_none() && b.wheel.is_none() && what(a) == what(b)
}

/// How many of `len`, the first one number `first`, are up to number `went`;
/// all of them when that is not known.
pub(crate) fn there(first: u64, len: usize, went: Option<u64>) -> usize {
    let there = went.map_or(u64::MAX, |n| (n + 1).saturating_sub(first));
    usize::try_from(there).map_or(len, |n| n.min(len))
}

/// The turn of two right after each other, if both are the same way. They
/// would go in with nothing between them, and Windows makes one message of
/// those a window has yet to read: as it reads the first just then, the
/// second is lost or the first counts twice.
fn both_turns((ax, ay): (i32, i32), (bx, by): (i32, i32)) -> Option<(i32, i32)> {
    let same_way = ax.signum() == bx.signum() && ay.signum() == by.signum();
    same_way.then_some((ax.checked_add(bx)?, ay.checked_add(by)?))
}

/// [`both_turns`] of two at one place. It is as old as the first, which was
/// made for what was there then.
fn one_turn(a: &LatePress, b: &LatePress) -> Option<LatePress> {
    let (v, w) = (a.wheel?, b.wheel?);
    let (dx, dy) = both_turns((v.dx, v.dy), (w.dx, w.dy)).filter(|_| v.at == w.at)?;
    Some(LatePress {
        wheel: Some(LateWheel { dx, dy, at: v.at }),
        ..*a
    })
}

/// Makes one of the wheel turns of `batch` that are right after each other
/// (see [`both_turns`]), as what came while nothing could go in is.
pub(crate) fn join_turns(batch: &mut Vec<Cmd>) {
    batch.dedup_by(|b, a| {
        let (Cmd::Wheel { dx, dy }, &mut Cmd::Wheel { dx: bx, dy: by }) = (a, b) else {
            return false;
        };
        let both = both_turns((*dx, *dy), (bx, by));
        if let Some(both) = both {
            (*dx, *dy) = both;
        }
        both.is_some()
    });
}

/// What to do about `presses`, oldest first and the first one number `first`,
/// of which those up to number `went` went in at the helper, or are left to
/// it ([`went_in`]); `None` when that is not known.
pub(crate) fn steps(first: u64, presses: &[LatePress], went: Option<u64>) -> Vec<Step> {
    let (there, here) = presses.split_at(there(first, presses.len(), went));
    let mut steps = Vec::new();
    for (i, p) in there.iter().enumerate() {
        if p.wheel.is_none() && !there[i + 1..].iter().any(|q| same(p, q)) {
            steps.push(holds(p, p.down));
        }
    }
    // One let go of here was down before.
    for (i, p) in here.iter().enumerate() {
        let up = !p.down && p.wheel.is_none();
        if up && !there.iter().chain(&here[..i]).any(|q| same(p, q)) {
            steps.push(holds(p, true));
        }
    }
    for &p in here {
        if let Some(Step::Goes(last)) = steps.last_mut()
            && let Some(both) = one_turn(last, &p)
        {
            *last = both;
        } else {
            steps.push(Step::Goes(p));
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::winmap::has_input;

    fn key(code: u32, down: bool) -> LatePress {
        LatePress {
            code,
            button: None,
            wheel: None,
            down,
            ago_ms: 0,
        }
    }

    fn wheel(dy: i32) -> LatePress {
        LatePress {
            wheel: Some(LateWheel {
                dx: 0,
                dy,
                at: Some((10, 20)),
            }),
            ..key(0, false)
        }
    }

    fn button(down: bool) -> LatePress {
        LatePress {
            code: 0,
            button: Some((1, (10, 20))),
            wheel: None,
            down,
            ago_ms: 0,
        }
    }

    /// A word whose halves differ.
    fn word(n: u64) -> u64 {
        (n + 100) << 32 | n
    }

    fn gate() -> (Gate, &'static Board) {
        let board: &'static Board = Box::leak(Box::default());
        (Gate::new(Some(board)), board)
    }

    /// Asks one that is still there.
    fn went(board: &Board, word: u64) -> Option<u64> {
        let put = ask(board, word, || false)?;
        assert_eq!((put.doubt, put.gone), (0, false));
        Some(put.went)
    }

    #[test]
    fn what_a_helper_put_in_is_told_and_the_last_it_does() {
        let (mut g, b) = gate();
        assert!(g.goes(1, true), "a server that gives no word");
        g.went(1, true);
        assert_eq!(went(b, word(7)), None);
        g.stamp(word(8), 100);
        for asked in [word(9), 8, 0] {
            went(b, asked);
            assert!(g.goes(1, true), "{asked} does not stop it");
            g.went(1, true);
        }
        assert_eq!(went(b, word(8)), Some(103));
        assert!(g.closed());
        assert!(!g.goes(1, true), "asked, it puts in no more");
        assert_eq!(went(b, word(8)), Some(103));
        g.leaves();
        assert_eq!(went(b, word(8)), Some(103), "asked once its input went");
        assert!(!g.closed());
        g.stamp(word(10), 200);
        assert!(g.goes(1, true));
        g.went(2, true);
        assert_eq!(went(b, word(10)), Some(202));
        // One that had yet to hear its word goes by it all the same.
        went(b, word(11));
        g.stamp(word(11), 300);
        assert!(!g.goes(1, true));
    }

    #[test]
    fn a_helper_is_at_a_move_from_before_it_was_asked_until_it_looks_again() {
        let (mut g, b) = gate();
        g.stamp(word(1), 0);
        assert!(!g.closed(), "a move goes in");
        assert!(!b.is_at_one_before(word(1)), "nobody asked");
        assert_eq!(went(b, word(1)), Some(0));
        assert!(b.is_at_one_before(word(1)), "it says nothing of that move");
        assert!(g.closed());
        assert!(!b.is_at_one_before(word(1)));

        // Asked as it is at a button, and again with the next word.
        g.leaves();
        g.stamp(word(2), 0);
        assert!(g.goes(1, true));
        b.closed.store(word(2), Ordering::SeqCst);
        assert!(b.is_at_one_before(word(2)));
        g.went(1, true);
        assert!(b.is_at_one_before(word(2)), "it has yet to look");
        assert!(!g.goes(1, true));
        assert!(!b.is_at_one_before(word(2)));

        // The input left it before it was asked: what it puts in next is new.
        g.stamp(word(3), 0);
        g.leaves();
        went(b, word(3));
        assert!(b.is_at_one_before(word(3)));
        assert!(!g.closed());
        assert!(!b.is_at_one_before(word(3)));
    }

    #[test]
    fn a_helper_that_lost_its_connection_sees_that_its_user_took_over() {
        let (mut g, b) = gate();
        assert!(!g.has_user_taken_over(), "there was no word");
        g.stamp(word(1), 0);
        g.leaves();
        assert!(!g.has_user_taken_over());
        went(b, word(1));
        assert!(g.has_user_taken_over() && !g.closed());
        // The input came back, and nobody asked since.
        g.stamp(word(2), 0);
        assert!(!g.has_user_taken_over());
        g.leaves();
        assert!(!g.has_user_taken_over());
        assert!(!Gate::new(None).has_user_taken_over());
    }

    #[test]
    fn a_button_left_to_the_helper_is_told_from_keys_and_from_one_caught() {
        let presses = [key(30, true), button(true), button(false), key(30, false)];
        let left = |went, doubt, to| {
            let put = Put {
                went,
                doubt,
                gone: false,
            };
            leaves_button(put, 5, &presses, to)
        };
        assert!(!left(5, 1, Some(5)), "it goes in here");
        assert!(left(5, 1, Some(6)) && left(4, 2, None) && left(5, 2, Some(7)));
        assert!(!left(4, 1, Some(5)) && !left(7, 1, Some(8)) && !left(4, 1, None));
        assert!(!left(4, 0, Some(4)));
    }

    #[test]
    fn a_helper_asked_as_it_puts_some_in_tells_how_many() {
        let (mut g, b) = gate();
        g.stamp(word(7), 40);
        assert!(g.goes(2, true));
        let put = |doubt, gone| {
            Some(Put {
                went: 40,
                doubt,
                gone,
            })
        };
        assert_eq!(ask(b, word(7), || false), put(2, false));
        assert_eq!(ask(b, word(7), || true), put(2, true));
        g.went(2, true);
        assert_eq!(went(b, word(7)), Some(42), "it got on");
        assert!(!g.goes(1, true), "no more go in all the same");
    }

    #[test]
    fn the_cursor_waits_for_what_a_helper_puts_in_and_no_other() {
        let (mut g, b) = gate();
        let waited = |gone| {
            let since = Instant::now();
            settle(b, || gone);
            since.elapsed() >= MOVES_AFTER
        };
        assert!(!g.counts());
        g.stamp(word(7), 40);
        assert!(g.counts() && !Gate::new(None).counts());
        assert!(!waited(false), "none goes in");
        assert!(g.goes(1, true));
        assert!(waited(false), "not for ever");
        assert!(!waited(true), "it never does");
        thread::scope(|s| {
            let settles = s.spawn(|| settle(b, || false));
            thread::sleep(Duration::from_millis(20));
            assert!(!settles.is_finished());
            g.went(1, true);
        });
        assert!(g.goes(1, false));
        assert!(!waited(false), "not told");
    }

    #[test]
    fn too_many_are_not_told() {
        for (n, sent) in [(MOST_AT_ONCE + 1, 0), (1, COUNT + 1)] {
            let (mut g, b) = gate();
            g.stamp(word(7), sent);
            assert!(g.goes(n, true));
            assert_eq!(ask(b, word(7), || true), None);
        }
    }

    #[test]
    fn those_in_doubt_go_in_here_when_the_system_has_them_not_from_a_helper_gone() {
        let all = [
            key(29, true),
            button(true),
            button(false),
            key(46, true),
            key(46, false),
        ];
        let put = |went, doubt, gone| Put { went, doubt, gone };
        // All that is said to be down is that.
        let ask = |put, down: &[u32]| {
            let pressed = |p: &LatePress| down.contains(&p.code);
            went_in(put, 5, &all, pressed, |_| false, false)
        };
        assert_eq!(ask(put(6, 0, false), &[]), Some(6), "none in doubt");
        // Number 6, a press of the button (code 0 here).
        assert_eq!(ask(put(5, 1, true), &[29]), Some(5), "it never does");
        assert_eq!(ask(put(5, 1, true), &[29, 0]), Some(6), "it did");
        // Number 7, its release.
        assert_eq!(ask(put(6, 1, true), &[29, 0]), Some(6));
        assert_eq!(ask(put(6, 1, true), &[29]), Some(7));
        // Several at once: in order.
        assert_eq!(ask(put(4, 2, true), &[]), Some(4));
        assert_eq!(ask(put(4, 2, true), &[29]), Some(5));
        assert_eq!(ask(put(4, 2, true), &[29, 0]), Some(6));
        assert_eq!(ask(put(5, 2, true), &[29]), None, "pressed or never");
        // One that is still there may put them in later.
        assert_eq!(ask(put(5, 1, false), &[29]), Some(6));
        assert_eq!(ask(put(6, 1, false), &[29, 0]), Some(7));
        assert_eq!(ask(put(4, 1, false), &[]), None, "Ctrl of what follows");
        assert_eq!(ask(put(4, 1, false), &[29]), Some(5), "it is down");
        assert_eq!(ask(put(7, 1, false), &[29]), None);
        assert_eq!(ask(put(7, 1, false), &[29, 46]), Some(8));
        // Unless it can be kept from it: then one goes in here.
        let caught = |put, down: &[u32]| {
            let pressed = |p: &LatePress| down.contains(&p.code);
            went_in(put, 5, &all, pressed, |wheel| !wheel, true)
        };
        assert_eq!(caught(put(5, 1, false), &[29]), Some(5));
        assert_eq!(caught(put(5, 1, false), &[29, 0]), Some(6), "it is down");
        assert_eq!(caught(put(6, 1, false), &[29, 0]), Some(6));
        assert_eq!(caught(put(6, 1, false), &[29]), Some(7), "it is up");
        assert_eq!(caught(put(5, 2, false), &[29]), Some(7), "not one alone");
        // Not all of those are there.
        assert_eq!(ask(put(9, 1, true), &[]), None);
        assert_eq!(ask(put(3, 1, true), &[]), None);
    }

    #[test]
    fn a_wheel_turn_in_doubt_goes_in_once_in_its_place_among_the_keys() {
        // Ctrl and the wheel, two turns alike.
        let all = [
            key(29, true),
            wheel(120),
            wheel(120),
            key(29, false),
            wheel(-120),
        ];
        let ask = |went, doubt, gone, down: &[u32]| {
            let put = Put { went, doubt, gone };
            let pressed = |p: &LatePress| down.contains(&p.code);
            went_in(put, 1, &all, pressed, |_| false, false)
        };
        // Killed as it was at them: not twice.
        assert_eq!(ask(1, 1, true, &[29]), Some(2));
        assert_eq!(ask(1, 3, true, &[29]), Some(3), "Ctrl is down still");
        assert_eq!(ask(1, 3, true, &[]), Some(4));
        assert_eq!(ask(0, 2, true, &[]), Some(0), "nor was Ctrl");
        assert_eq!(ask(3, 2, true, &[29]), Some(3));
        // One that is still there puts them in.
        assert_eq!(ask(1, 2, false, &[29]), Some(3));
        assert_eq!(ask(0, 2, false, &[]), None, "the wheel without Ctrl");
        let goes = |p: &[LatePress]| p.iter().map(|&p| Step::Goes(p)).collect::<Vec<_>>();
        let both = [all[0], wheel(240), all[3], all[4]];
        assert_eq!(steps(1, &all, Some(0)), goes(&both));
        let mut want = vec![holds(&all[0], true)];
        want.extend(goes(&all[2..]));
        assert_eq!(steps(1, &all, Some(2)), want);
        assert_eq!(steps(1, &all, Some(5)), [holds(&all[3], false)]);
        assert_eq!(Step::Goes(all[4]).msg(), Msg::Wheel { dx: 0, dy: -120 });
    }

    #[test]
    fn a_wheel_turn_goes_in_here_when_nothing_came_since_the_helper_was_to_put_it_in() {
        let all = [wheel(120), button(true), wheel(120), key(29, true)];
        let ask = |went, doubt, gone, catches: bool, untouched| {
            let put = Put { went, doubt, gone };
            went_in(put, 1, &all, |_| false, |_| catches, untouched)
        };
        // Of one that is gone, whatever it was at.
        for doubt in 1..4 {
            assert_eq!(ask(0, doubt, true, false, true), Some(0), "{doubt}");
        }
        assert_eq!(ask(0, 1, true, false, false), Some(1), "it may be in");
        // Of one that is there, if none can come later.
        for doubt in 1..4 {
            assert_eq!(ask(0, doubt, false, true, true), Some(0), "{doubt}");
            assert_eq!(ask(0, doubt, false, false, true), Some(doubt));
            assert_eq!(ask(0, doubt, false, true, false), Some(doubt));
        }
        assert_eq!(ask(2, 2, false, true, true), None, "a key is not caught");
    }

    #[test]
    fn turns_with_nothing_between_them_go_in_as_one() {
        let at = |dx, dy, x, ago_ms| LatePress {
            wheel: Some(LateWheel {
                dx,
                dy,
                at: Some((x, 20)),
            }),
            ago_ms,
            ..key(0, false)
        };
        let all = [
            at(0, 120, 10, 90),
            at(0, 1, 10, 80),
            at(0, 7, 10, 70),
            // The other way, across, and elsewhere.
            at(0, -120, 10, 60),
            at(120, 0, 10, 50),
            at(120, 0, 11, 40),
            at(1, 0, 11, 30),
            key(30, true),
            at(1, 0, 11, 20),
            at(i32::MAX, 0, 11, 10),
        ];
        let want = [
            at(0, 128, 10, 90),
            at(0, -120, 10, 60),
            at(120, 0, 10, 50),
            at(121, 0, 11, 40),
            key(30, true),
            at(1, 0, 11, 20),
            at(i32::MAX, 0, 11, 10),
        ];
        assert_eq!(steps(1, &all, Some(0)), want.map(Step::Goes));
        assert_eq!(there(1, 10, Some(0)), 0);
        assert_eq!((there(5, 3, Some(5)), there(5, 3, Some(90))), (1, 3));
        assert_eq!((there(5, 3, None), there(5, 3, Some(1))), (3, 0));
    }

    #[test]
    fn turns_that_come_at_once_with_nothing_between_them_go_in_as_one() {
        let w = |dx, dy| Cmd::Wheel { dx, dy };
        let key = Cmd::Key {
            code: 29,
            down: true,
        };
        let mut batch = vec![
            w(0, 120),
            w(0, 1),
            w(0, 7),
            w(0, -120),
            key,
            w(0, -1),
            w(0, i32::MIN),
            w(3, 0),
            w(4, 0),
        ];
        join_turns(&mut batch);
        let want = [
            w(0, 128),
            w(0, -120),
            key,
            w(0, -1),
            w(0, i32::MIN),
            w(7, 0),
        ];
        assert_eq!(batch, want);
    }

    #[test]
    fn a_helper_notes_the_last_input_before_what_it_is_at() {
        let (mut g, b) = gate();
        g.stamp(word(7), 0);
        g.comes_after(Some(0));
        assert!(!b.is_untouched(0), "it is at nothing");
        assert!(g.goes(1, true));
        assert!(b.is_untouched(0) && !b.is_untouched(1));
        g.went(1, true);
        assert!(!b.is_untouched(0), "it is through");
        g.comes_after(None);
        assert!(g.goes(1, true));
        assert!(!b.is_untouched(0), "it does not say");
    }

    #[test]
    fn keys_on_another_desktop_leave_no_trace() {
        let (mut g, b) = gate();
        g.stamp(word(7), 5);
        let mut seen = Vec::new();
        for n in 1..4 {
            assert!(g.goes(1, false));
            seen.push(b.count.load(Ordering::SeqCst));
            g.went(n, false);
            seen.push(b.count.load(Ordering::SeqCst));
        }
        // Nor how many they were, once the user's own window is in front.
        assert!(g.goes(1, true));
        g.went(1, true);
        seen.push(b.count.load(Ordering::SeqCst));
        seen.dedup();
        assert_eq!(seen.len(), 1, "{seen:x?}");
        g.stamp(word(8), 0);
        assert!(g.goes(1, true));
        g.went(1, true);
        assert_eq!(went(b, word(8)), Some(1), "told again with the next word");
    }

    #[test]
    fn a_helper_that_does_not_tell_how_many_puts_them_in_itself() {
        let (mut g, b) = gate();
        g.stamp(word(7), 5);
        assert!(g.goes(1, false));
        g.went(1, false);
        assert_eq!(ask(b, word(7), || false), None);
        assert!(!g.closed() && g.goes(1, true));
        // Asked while it told: what the other side has by now is that one's.
        g.stamp(word(8), 0);
        assert_eq!(went(b, word(8)), Some(0));
        assert!(!g.goes(1, false) && !g.goes(1, false) && g.closed());
    }

    #[test]
    fn each_goes_in_on_one_side_whenever_it_is_asked() {
        for round in 0..200 {
            let (mut g, b) = gate();
            g.stamp(word(round), 0);
            let helper = thread::spawn(move || {
                let mut put = 0;
                while put < 100_000 && g.goes(1, true) {
                    put += 1;
                    g.went(1, true);
                }
                put
            });
            thread::sleep(Duration::from_micros(round));
            // A busy computer may keep the helper from the one it is at for
            // longer than this side looks: asked again then, as the user's
            // Floe does no more than leave that one to the helper.
            let said = loop {
                match ask(b, word(round), || false) {
                    Some(put) if put.doubt != 0 => {}
                    put => break put.map(|p| p.went),
                }
            };
            let put = helper.join().unwrap();
            assert_eq!(said, Some(put));
        }
    }

    #[test]
    fn what_did_not_go_in_there_goes_in_here_in_order() {
        let all = [
            key(29, true),
            button(true),
            button(false),
            key(46, true),
            key(29, false),
        ];
        let goes = |p: &[LatePress]| p.iter().map(|&p| Step::Goes(p)).collect::<Vec<_>>();
        assert_eq!(steps(5, &all, Some(4)), goes(&all), "none went in there");
        let mut want = vec![holds(&all[0], true), holds(&all[1], true)];
        want.extend(goes(&all[2..]));
        assert_eq!(steps(5, &all, Some(6)), want);
        assert_eq!(
            steps(5, &all, Some(9)),
            [
                holds(&all[2], false),
                holds(&all[3], true),
                holds(&all[4], false)
            ],
            "all did"
        );
        assert_eq!(steps(5, &all, None), steps(5, &all, Some(9)), "not known");
    }

    #[test]
    fn the_next_helper_knows_what_the_one_before_put_in_and_the_users_floe_does_not() {
        let page: &'static HeldPage = Box::leak(Box::default());
        let all = [key(30, true), key(30, false), key(31, true)];
        let put_in =
            |g: &Gate, word, down: &[u32]| g.last_put_in(word, 5, &all, |p| down.contains(&p.code));
        let next = |word, down: &[u32]| put_in(&Gate::new(None).passed_on(Some(page)), word, down);
        assert_eq!(next(word(7), &[]), None, "the first one");
        let board: &'static Board = Box::leak(Box::default());
        let mut g = Gate::new(Some(board)).passed_on(Some(page));
        g.stamp(word(7), 0);
        // An administrator's window is in front.
        assert!(g.goes(5, false));
        g.went(5, false);
        assert_eq!(next(word(7), &[]), Some(5));
        assert_eq!(went(board, word(7)), None, "not told");
        assert_eq!(next(word(8), &[]), None, "another word");
        // Ended as two more go in.
        g.goes(2, false);
        assert_eq!(next(word(7), &[]), Some(6), "it went up, and no more");
        assert_eq!(next(word(7), &[31]), Some(7));
        assert_eq!(next(word(7), &[30]), Some(5));
        g.went(2, false);
        assert_eq!(next(word(7), &[]), Some(7));
        assert!(has_input(page), "the next one is started at once");
        // Its connection ended: it knows on the next one what it put in.
        g.leaves();
        assert!(!has_input(page));
        assert_eq!(put_in(&g, word(7), &[]), Some(7));
        // The next helper goes on with the word, from what that one put in.
        let mut n = Gate::new(Some(board)).passed_on(Some(page));
        n.goes_on(word(7), 7);
        assert_eq!(next(word(7), &[]), Some(7), "ended as it took the word");
        assert_eq!(went(board, word(7)), None, "nor is that told");
        assert!(!n.closed(), "so it is not stopped either");
        assert!(n.goes(1, false));
        n.went(1, false);
        assert_eq!(next(word(7), &[]), Some(8));
        // It counts anew as the input comes again.
        g.stamp(word(9), 0);
        assert_eq!(next(word(7), &[]), None);
        assert_eq!(next(word(9), &[]), Some(0));
        // A word whose low half is 0 is one as any.
        g.stamp(5 << 32, 3);
        assert_eq!(next(5 << 32, &[]), Some(3));
        assert!(has_input(page));
    }

    /// The server tells the next helper of many in several lots, each
    /// looked at once the one before is in.
    #[test]
    fn what_comes_in_several_lots_goes_in_once_however_far_the_helper_before_got() {
        const ALL: u32 = 78;
        let all: Vec<_> = (1..=ALL).map(|n| key(n, true)).collect();
        /// Takes those of `lot`, the first one number `first`, as the session
        /// does: the numbers of those that go in. `down`: what is down.
        fn takes(g: &mut Gate, first: u64, lot: &[LatePress], down: &[u32]) -> Vec<u32> {
            let went = g.last_put_in(word(7), first, lot, |p| down.contains(&p.code));
            let last = first + lot.len() as u64 - 1;
            let counted = went.map_or(last, |w| w.clamp(first - 1, last));
            g.goes_on(word(7), counted);
            let rest = &lot[there(first, lot.len(), Some(counted))..];
            if !rest.is_empty() {
                assert!(g.goes(rest.len() as u64, true));
                g.went(rest.len() as u64, true);
            }
            rest.iter().map(|p| p.code).collect()
        }
        // How many the helper before put in, how many more it was at as it
        // ended, and how many of these went in.
        for (before, at, of_these) in [
            (78, 0, 0),
            (70, 0, 0),
            (64, 0, 0),
            (50, 0, 0),
            (0, 0, 0),
            (70, 8, 0),
            (70, 8, 5),
            (70, 8, 8),
            (64, 14, 3),
            (60, 10, 0),
            (60, 10, 2),
            (60, 10, 4),
            (60, 10, 7),
            (60, 10, 10),
            (50, 10, 6),
        ] {
            // Whether the next one ends too, and the one after it is told of
            // all of them again: after the first lot, as it took the word and
            // put none in yet, or after both.
            for ends in ["no", "one lot", "the word", "both"] {
                let what = format!("{before} {at} {of_these} {ends}");
                let page: &'static HeldPage = Box::leak(Box::default());
                let gate = || Gate::new(None).passed_on(Some(page));
                let mut g = gate();
                g.stamp(word(7), 0);
                for _ in 0..before {
                    assert!(g.goes(1, true));
                    g.went(1, true);
                }
                if at != 0 {
                    assert!(g.goes(at, true));
                }
                let mut put_in: Vec<u32> = (1..=before + of_these).collect();
                let mut n = gate();
                if ends == "the word" {
                    let lot = &all[..64];
                    let went = n.last_put_in(word(7), 1, lot, |p| put_in.contains(&p.code));
                    n.goes_on(word(7), went.map_or(64, |w| w.min(64)));
                    n = gate();
                } else if ends != "no" {
                    let more = takes(&mut n, 1, &all[..64], &put_in);
                    put_in.extend(more);
                    if ends == "both" {
                        let more = takes(&mut n, 65, &all[64..], &put_in);
                        put_in.extend(more);
                    }
                    n = gate();
                }
                for (first, lot) in [(1, &all[..64]), (65, &all[64..])] {
                    let more = takes(&mut n, first, lot, &put_in);
                    put_in.extend(more);
                }
                assert!(put_in.iter().copied().eq(1..=ALL), "{what}: {put_in:?}");
                // What is typed next is counted on from there.
                assert!(n.goes(1, true));
                n.went(1, true);
                let next = [key(ALL + 1, true)];
                let last = n.last_put_in(word(7), u64::from(ALL) + 1, &next, |_| false);
                assert_eq!(last, Some(u64::from(ALL) + 1), "{what}");
            }
        }
        // Nothing is known of them when the helper before was at more than are
        // told, or the next one has a page of its own or none (another
        // service started it): as none of the first lot goes in, none of the
        // next does, nor at the one after it.
        for (many, own) in [(true, false), (false, true), (false, false)] {
            let page = || -> &'static HeldPage { Box::leak(Box::default()) };
            let (first, mut next) = (page(), Some(page()));
            let mut g = Gate::new(None).passed_on(Some(first));
            g.stamp(word(7), 0);
            if many {
                next = Some(first);
                assert!(g.goes(MOST_AT_ONCE + 1, true));
            } else {
                assert!(g.goes(78, true));
                g.went(78, true);
                next = next.filter(|_| own);
            }
            for _ in 0..2 {
                let board: &'static Board = Box::leak(Box::default());
                let mut n = Gate::new(Some(board)).passed_on(next);
                assert_eq!(takes(&mut n, 1, &all[..64], &[]), [], "{many} {own}");
                assert_eq!(went(board, word(7)), None, "nor is the user's Floe told");
                assert_eq!(takes(&mut n, 65, &all[64..], &[]), [], "{many} {own}");
            }
        }
        // One that hung as it was at some puts them in late, with the next one
        // there already: it is the page of the two that says so.
        let page: &'static HeldPage = Box::leak(Box::default());
        let gate = || Gate::new(None).passed_on(Some(page));
        let mut g = gate();
        g.stamp(word(7), 0);
        assert!(g.goes(70, true));
        g.went(70, true);
        let mut n = gate();
        assert_eq!(takes(&mut n, 1, &all[..64], &[]), []);
        assert!(g.goes(8, true));
        g.went(8, true);
        assert_eq!(takes(&mut n, 65, &all[64..], &[]), []);
    }

    #[test]
    fn what_was_down_before_is_let_go_of_here() {
        let up = [button(false), key(30, false)];
        assert_eq!(
            steps(3, &up, Some(2)),
            [
                holds(&up[0], true),
                holds(&up[1], true),
                Step::Goes(up[0]),
                Step::Goes(up[1])
            ]
        );
    }
}
