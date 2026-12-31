//! Which way a mouse button goes in on Windows.
//!
//! Every one with `SendInput`, unless a test switches the `InputInjector` on
//! (see `press_win`, which has the reason).
//!
//! Measured: `SendInput` takes 17 to 29 ms over the first press after the
//! cursor moved, `InputInjector` about one. Switched on, it is taken for
//! those presses and for the release of each, and for nothing else, as it
//!
//! - returns before the input is in: the next one waits until the system
//!   says that the button is where it was put. A program that takes the
//!   button for itself (a mouse hook) keeps it from saying so, though the
//!   input came: a press that is not seen to come is never put in again, nor
//!   is its release ([`Went::Unseen`]). The release of one that was seen is,
//!   with `SendInput`: a button that stays down is worse than one let go of
//!   twice;
//! - drops moves that come fast;
//! - keeps in mind, for each process, which buttons it pressed: it drops the
//!   release of one it did not press, and the press of one it takes to be
//!   down still. A button pressed with it and let go of another way is
//!   therefore not pressed with it ([`Presses::handed_over`]) until it let
//!   go of it too: of a later press, one of `SendInput`'s, as its release
//!   without a press comes as one more to the programs.
//!
//! `SendInput` works for each of those, whatever went before.

use std::ops::Range;

/// What an input is to [`Presses`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The cursor goes there.
    Move(i32, i32),
    /// The button, 0 to 7, goes down or up.
    Button {
        button: u8,
        down: bool,
    },
    Other,
}

/// What came of a button given to the `InputInjector`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Went {
    /// It is in.
    In,
    /// It was taken, but the system does not say that it is in: it comes
    /// late, or a program took it for itself.
    Unseen,
    /// The call failed.
    Refused,
}

/// How inputs go in.
pub trait Ways {
    /// Those of `range` with `SendInput`: how many the system took.
    fn send(&mut self, range: Range<usize>) -> usize;
    /// Whether input goes where this process puts it, and the system tells it
    /// of the buttons there.
    fn reaches(&mut self) -> bool;
    /// Whether it can be told that `button` went down: it is up.
    fn tells(&mut self, button: u8) -> bool;
    /// Whether the system says that `button` is down.
    fn came(&mut self, button: u8) -> bool;
    /// Has the `InputInjector` put `button` in. Returns once it is in, or no
    /// longer is expected to be. With `blind` its state says nothing: it is
    /// given all of that time.
    fn inject(&mut self, button: u8, down: bool, blind: bool) -> Went;
}

/// What the `InputInjector` of this process was used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Presses {
    /// Where the cursor was put last, and whether that moved it since the
    /// last press. A move of the PC's own mouse is not seen: the press after
    /// it takes `SendInput`'s time.
    at: Option<(i32, i32)>,
    moved: bool,
    /// The buttons it takes to be down, a bit each.
    down: u8,
    /// Those of them whose press was not seen to come. Every press goes in
    /// with `SendInput` until it is, at its release at the latest.
    unseen: u8,
    /// Those of them let go of another way: their presses go in with
    /// `SendInput` until the release of one goes in with it.
    spent: u8,
    /// It failed, or a button never was seen to come: every press goes in
    /// with `SendInput` from now on, and only what it still holds is let go
    /// of with it. Where a release is what comes late, the next press may
    /// pass it, and is let go of by it.
    off: bool,
}

impl Presses {
    pub const NONE: Presses = Presses {
        at: None,
        moved: false,
        down: 0,
        unseen: 0,
        spent: 0,
        off: false,
    };

    /// Puts `n` inputs in, in order, each given by `kind`: how many went in.
    /// Ends where `SendInput` did not take all it was given.
    pub fn put<W: Ways>(&mut self, n: usize, kind: impl Fn(usize) -> Kind, ways: &mut W) -> usize {
        let mut from = 0;
        for i in 0..n {
            let (button, down) = match kind(i) {
                Kind::Move(x, y) => {
                    self.moved |= self.at.replace((x, y)) != Some((x, y));
                    continue;
                }
                Kind::Button { button, down } => (button, down),
                Kind::Other => continue,
            };
            if !self.fits(button, down) {
                continue;
            }
            // What came before has to be in for the button to be looked at.
            let sent = ways.send(from..i);
            from += sent;
            if from < i {
                return from;
            }
            let bit = 1 << button;
            let late = !down && self.unseen & !self.spent & bit != 0;
            if late && ways.reaches() && ways.came(button) {
                // Late only: no reason to do without it.
                self.unseen &= !bit;
            }
            // Its release goes the way of the press, which it cannot pass
            // there, should that still come.
            let blind = late && self.unseen & bit != 0;
            // Nor is a release seen to come of a button that is up, as the
            // system may have it once another desktop had the input: what
            // comes next would pass it.
            let told = |ways: &mut W| match down {
                true => ways.tells(button),
                false => ways.came(button),
            };
            if !blind && !(ways.reaches() && told(ways)) {
                self.give_up(bit);
                continue;
            }
            let went = ways.inject(button, down, blind);
            self.unseen &= !bit;
            // Not in, or not seen to be, as the input goes elsewhere since, it
            // says nothing of the ones to come.
            let gone = went != Went::In && !ways.reaches();
            self.off |= !gone && (went == Went::Refused || (!down && went != Went::In));
            self.off |= blind;
            if went == Went::Refused {
                // Where the input goes elsewhere the call does nothing: it
                // takes the button to be what it was before. Else that is
                // not known, and it is off.
                if !(down && gone) {
                    self.down |= bit;
                    self.spent |= bit;
                }
                continue;
            }
            if down {
                self.down |= bit;
                self.unseen |= if went == Went::Unseen { bit } else { 0 };
                self.spent |= if gone { bit } else { 0 };
            } else {
                self.down &= !bit;
                self.spent &= !bit;
                if went == Went::Unseen && !blind {
                    // It is down still: let go of with what comes next.
                    continue;
                }
            }
            from = i + 1;
        }
        from + if from < n { ways.send(from..n) } else { 0 }
    }

    /// Whether the button is one for the `InputInjector`.
    fn fits(&mut self, button: u8, down: bool) -> bool {
        let bit = 1 << button;
        if !down {
            return self.down & bit != 0 && (self.spent & bit == 0 || !self.off);
        }
        // Pressed again without a release: that went another way.
        self.give_up(bit);
        std::mem::take(&mut self.moved) && !self.off && !self.doubts() && self.spent & bit == 0
    }

    /// Whether a press is still to be seen to come.
    fn doubts(&self) -> bool {
        self.unseen & !self.spent != 0
    }

    /// Those of `buttons` it holds are let go of another way. A press of
    /// theirs that was not seen to come will not be any more.
    fn give_up(&mut self, buttons: u8) {
        self.off |= self.unseen & !self.spent & buttons != 0;
        self.spent |= self.down & buttons;
    }

    /// The input goes to another process, comes from it, or ends: what is
    /// held is let go of with `SendInput`, here or there. A press that comes
    /// only after that stays down, which nothing here can tell.
    pub fn handed_over(&mut self) {
        self.give_up(u8::MAX);
    }

    /// As a new `InputInjector` of this process finds them.
    pub fn again(mut self) -> Presses {
        self.give_up(u8::MAX);
        Presses {
            at: None,
            moved: true,
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A system with an `InputInjector` as measured.
    #[derive(Default)]
    struct Fake {
        inputs: Vec<Kind>,
        /// What the hooks got, and how: true with the `InputInjector`.
        came: Vec<(Kind, bool)>,
        /// The buttons that are down, and those it takes to be, for each of
        /// two processes: the one at it now is `who`.
        down: u8,
        minds: [u8; 2],
        who: usize,
        /// Its calls fail, and nothing goes in.
        dead: bool,
        /// Input goes elsewhere, or will as the next button is taken, which
        /// is not seen to come then.
        away: bool,
        leaves: bool,
        /// Its calls fail while input goes elsewhere.
        shut: bool,
        /// A hook takes these buttons for itself: they never are down.
        eaten: u8,
        /// The next button it takes comes only this many inputs later, or as
        /// it is given the time.
        late: usize,
        on_the_way: Option<(Kind, usize)>,
        /// The next release it takes, of a press that was seen, never comes.
        loses: bool,
        lost: u32,
        /// How many releases of each button were late.
        late_releases: [usize; 8],
        /// The buttons pressed since a release of theirs that is on its way.
        again: u8,
        /// How many times a late release let go of the press after its own.
        cut_short: u32,
        /// `SendInput` takes so many more.
        takes: Option<usize>,
        /// Inputs it dropped without a word.
        dropped: usize,
    }

    impl Fake {
        fn comes(&mut self, k: Kind, injected: bool) {
            if let Kind::Button { button, down } = k
                && self.eaten >> button & 1 == 0
            {
                let bit = 1 << button;
                self.again = if down && !injected {
                    self.again | bit
                } else {
                    self.again & !bit
                };
                self.down = if down {
                    self.down | bit
                } else {
                    self.down & !bit
                };
            }
            self.came.push((k, injected));
        }

        fn late_one_comes(&mut self) {
            if let Some((k, _)) = self.on_the_way.take() {
                if let Kind::Button { button, down } = k {
                    self.cut_short += u32::from(!down && self.again >> button & 1 == 1);
                }
                self.comes(k, true);
            }
        }
    }

    impl Ways for Fake {
        fn send(&mut self, range: Range<usize>) -> usize {
            let n = range.len().min(self.takes.unwrap_or(usize::MAX));
            if let Some(t) = &mut self.takes {
                *t -= n;
            }
            for i in range.take(n) {
                match &mut self.on_the_way {
                    Some((_, 0)) => self.late_one_comes(),
                    Some((_, after)) => *after -= 1,
                    None => {}
                }
                self.comes(self.inputs[i], false);
            }
            n
        }

        fn reaches(&mut self) -> bool {
            !self.away
        }

        fn tells(&mut self, button: u8) -> bool {
            self.down >> button & 1 == 0
        }

        fn came(&mut self, button: u8) -> bool {
            self.down >> button & 1 == 1
        }

        fn inject(&mut self, button: u8, down: bool, blind: bool) -> Went {
            // One after the other, whatever each takes.
            self.late_one_comes();
            if self.shut {
                self.away |= std::mem::take(&mut self.leaves);
            }
            if self.dead || (self.shut && self.away) {
                return Went::Refused;
            }
            let bit = 1 << button;
            if (self.minds[self.who] & bit != 0) == down {
                self.dropped += 1;
                return Went::Unseen;
            }
            self.minds[self.who] ^= bit;
            let k = Kind::Button { button, down };
            if !down && !blind && self.down & bit == 0 {
                // It is up already, so nothing says when this comes.
                self.on_the_way = Some((k, 1));
                return Went::In;
            }
            if self.loses && !down && !blind && self.down & bit != 0 {
                self.loses = false;
                self.lost += 1;
                return Went::Unseen;
            }
            if std::mem::take(&mut self.leaves) {
                self.away = true;
                self.comes(k, true);
                return Went::Unseen;
            }
            let late = std::mem::take(&mut self.late);
            if late > 0 && !blind {
                self.on_the_way = Some((k, late));
                self.late_releases[usize::from(button)] += usize::from(!down);
                return Went::Unseen;
            }
            self.comes(k, true);
            if !blind && (self.down & bit != 0) == down {
                Went::In
            } else {
                Went::Unseen
            }
        }
    }

    const fn button(button: u8, down: bool) -> Kind {
        Kind::Button { button, down }
    }

    /// Puts `inputs` in at once; how each went in.
    fn put(p: &mut Presses, f: &mut Fake, inputs: &[Kind]) -> Vec<bool> {
        f.inputs = inputs.to_vec();
        let before = f.came.len();
        assert_eq!(p.put(inputs.len(), |i| inputs[i], f), inputs.len());
        let came = &f.came[before..];
        assert_eq!(came.iter().map(|c| c.0).collect::<Vec<_>>(), inputs);
        came.iter().map(|c| c.1).collect()
    }

    #[test]
    fn a_press_after_a_move_and_its_release_are_injected_and_nothing_else_is() {
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        let click = [button(0, true), button(0, false)];
        let went = put(&mut p, &mut f, &[Kind::Move(5, 5), click[0], click[1]]);
        assert_eq!(went, [false, true, true]);
        // The second click of a double click, also with the place it is at.
        let again = [Kind::Move(5, 5), click[0], Kind::Other, click[1]];
        assert_eq!(put(&mut p, &mut f, &again), [false; 4]);
        // A drag, and another button during it.
        let drag = [
            Kind::Move(6, 5),
            click[0],
            Kind::Move(7, 5),
            button(4, true),
            button(4, false),
            Kind::Other,
            click[1],
        ];
        let went = put(&mut p, &mut f, &drag);
        assert_eq!(went, [false, true, false, true, true, false, true]);
        assert_eq!((f.minds, f.dropped), ([0; 2], 0));
    }

    #[test]
    fn a_button_let_go_of_another_way_is_pressed_with_it_after_one_more_click() {
        const CLICK: [Kind; 2] = [button(0, true), button(0, false)];
        let click = |x| [Kind::Move(x, x), CLICK[0], CLICK[1]];
        // Let go of by the other process: this one hears nothing of it.
        let left = || {
            let (mut p, mut f) = (Presses::NONE, Fake::default());
            put(&mut p, &mut f, &[Kind::Move(1, 1), CLICK[0]]);
            p.handed_over();
            f.down = 0;
            (p, f)
        };
        let (mut p, mut f) = left();
        // Another button is as ever.
        let other = [Kind::Move(2, 2), button(1, true), button(1, false)];
        assert_eq!(put(&mut p, &mut f, &other), [false, true, true]);
        assert_eq!(put(&mut p, &mut f, &click(3)), [false, false, true]);
        assert_eq!(put(&mut p, &mut f, &click(4)), [false, true, true]);
        assert_eq!((f.down, f.minds, f.dropped), (0, [0; 2], 0));

        // As much for an injector made anew.
        let (p, mut f) = left();
        let mut p = p.again();
        assert_eq!(put(&mut p, &mut f, &click(3)), [false, false, true]);
        assert_eq!(put(&mut p, &mut f, &click(4)), [false, true, true]);

        // Where the press is not to be seen its release goes the same way:
        // it waits for a click where it is.
        let (mut p, mut f) = left();
        f.away = true;
        assert_eq!(put(&mut p, &mut f, &click(3)), [false; 3]);
        f.away = false;
        f.eaten = 1;
        assert_eq!(put(&mut p, &mut f, &click(4)), [false; 3]);
        f.eaten = 0;
        assert_eq!(put(&mut p, &mut f, &click(5)), [false, false, true]);
        assert_eq!((f.down, f.minds, f.dropped), (0, [0; 2], 0));

        // Its release does not come: let go of with SendInput, as from then.
        let (mut p, mut f) = left();
        f.loses = true;
        assert_eq!(put(&mut p, &mut f, &click(3)), [false; 3]);
        assert_eq!((f.down, f.lost), (0, 1));
        assert_eq!(put(&mut p, &mut f, &click(4)), [false; 3]);

        // Handed over and still held here: its own release will do.
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        put(&mut p, &mut f, &[Kind::Move(1, 1), CLICK[0]]);
        p.handed_over();
        assert_eq!(put(&mut p, &mut f, &[CLICK[1]]), [true]);
        assert_eq!(put(&mut p, &mut f, &click(4)), [false, true, true]);
    }

    #[test]
    fn a_press_that_fails_goes_in_with_sendinput_as_every_one_after_it() {
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        f.dead = true;
        let click = [Kind::Move(2, 2), button(0, true), button(0, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false; 3]);
        f.dead = false;
        let next = [Kind::Move(3, 3), button(1, true), button(1, false)];
        assert_eq!(put(&mut p, &mut f, &next), [false; 3]);
        assert!(p.again().off);

        // It works again by the release: that goes the way of the press.
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        f.dead = true;
        put(&mut p, &mut f, &[Kind::Move(1, 1), button(0, true)]);
        f.dead = false;
        assert_eq!(put(&mut p, &mut f, &[button(0, false)]), [false]);
        assert_eq!((f.down, f.dropped), (0, 0));

        // A release that fails.
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        put(&mut p, &mut f, &[Kind::Move(1, 1), button(0, true)]);
        f.dead = true;
        assert_eq!(put(&mut p, &mut f, &[button(0, false)]), [false]);
        assert_eq!(f.down, 0);
    }

    #[test]
    fn a_click_a_hook_takes_for_itself_comes_to_it_once() {
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        f.eaten = 1 << 3;
        let click = [button(3, true), button(3, false)];
        let went = put(&mut p, &mut f, &[Kind::Move(1, 1), click[0], click[1]]);
        assert_eq!(went, [false, true, true]);
        let went = put(&mut p, &mut f, &[Kind::Move(2, 2), click[0], click[1]]);
        assert_eq!(went, [false; 3]);
        assert_eq!((f.down, f.minds, f.dropped), (0, [0; 2], 0));
    }

    #[test]
    fn a_press_that_comes_late_comes_once_and_before_its_release() {
        for late in 1..5 {
            let (mut p, mut f) = (Presses::NONE, Fake::default());
            // Held while it is not seen to come: let go of the way it went.
            f.late = late;
            f.inputs = vec![
                Kind::Move(1, 1),
                button(0, true),
                Kind::Move(2, 1),
                button(1, true),
                button(1, false),
                button(0, false),
                Kind::Move(3, 1),
                button(0, true),
                button(0, false),
            ];
            let inputs = f.inputs.clone();
            assert_eq!(p.put(inputs.len(), |i| inputs[i], &mut f), inputs.len());
            let left = |all: &mut dyn Iterator<Item = Kind>| -> Vec<Kind> {
                all.filter(|k| matches!(k, Kind::Button { button: 0, .. }))
                    .collect()
            };
            let want = left(&mut inputs.iter().copied());
            assert_eq!(left(&mut f.came.iter().map(|c| c.0)), want, "{late}");
            assert_eq!(f.came.len(), inputs.len());
            assert_eq!((f.down, f.minds, f.dropped), (0, [0; 2], 0));
        }
    }

    #[test]
    fn a_press_that_came_late_is_no_reason_to_do_without() {
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        f.late = 1;
        f.inputs = vec![
            Kind::Move(1, 1),
            button(0, true),
            // Meanwhile another one goes in with SendInput.
            Kind::Move(2, 1),
            button(1, true),
            button(1, false),
            button(0, false),
        ];
        let inputs = f.inputs.clone();
        assert_eq!(p.put(inputs.len(), |i| inputs[i], &mut f), inputs.len());
        let of = |b: u8| -> Vec<(bool, bool)> {
            let its = f.came.iter().filter_map(|&(k, how)| match k {
                Kind::Button { button, down } if button == b => Some((down, how)),
                _ => None,
            });
            its.collect()
        };
        assert_eq!(of(0), [(true, true), (false, true)]);
        assert_eq!(of(1), [(true, false), (false, false)]);
        let click = [Kind::Move(3, 3), button(0, true), button(0, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false, true, true]);
        assert_eq!((f.down, f.minds, f.dropped), (0, [0; 2], 0));

        // Handed over before it was seen: it stays off.
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        f.eaten = 1;
        put(&mut p, &mut f, &[Kind::Move(1, 1), button(0, true)]);
        p.handed_over();
        put(&mut p, &mut f, &[button(0, false)]);
        let click = [Kind::Move(3, 3), button(1, true), button(1, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false; 3]);
    }

    #[test]
    fn a_release_that_does_not_come_goes_in_with_sendinput_too() {
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        put(&mut p, &mut f, &[Kind::Move(1, 1), button(0, true)]);
        f.loses = true;
        assert_eq!(
            put(&mut p, &mut f, &[button(0, false), Kind::Other]),
            [false; 2]
        );
        let next = [Kind::Move(2, 2), button(0, true), button(0, false)];
        assert_eq!(put(&mut p, &mut f, &next), [false; 3]);
        assert_eq!((f.down, f.minds, f.dropped, f.lost), (0, [0; 2], 0, 1));

        // Late, it comes twice, and none stays down.
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        put(&mut p, &mut f, &[Kind::Move(1, 1), button(0, true)]);
        f.late = 1;
        put(&mut p, &mut f, &[button(0, false)]);
        assert_eq!(f.down, 0);
        f.late_one_comes();
        let ups = f.came.iter().filter(|c| c.0 == button(0, false)).count();
        assert_eq!((f.down, ups), (0, 2));
    }

    #[test]
    fn a_button_not_seen_as_the_input_went_elsewhere_is_no_reason_to_stop() {
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        f.leaves = true;
        let click = [Kind::Move(1, 1), button(0, true), button(0, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false, true, false]);
        f.away = false;
        let click = [Kind::Move(2, 2), button(1, true), button(1, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false, true, true]);
        assert!(!p.off && f.dropped == 0);

        // The call fails then.
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        (f.leaves, f.shut) = (true, true);
        let click = [Kind::Move(1, 1), button(0, true), button(0, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false; 3]);
        f.away = false;
        let click = [Kind::Move(2, 2), button(1, true), button(1, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false, true, true]);
        assert_eq!((p.off, f.down, f.minds, f.dropped), (false, 0, [0; 2], 0));
        // It did nothing: that button is as ever too.
        let click = [Kind::Move(3, 3), button(0, true), button(0, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false, true, true]);
        // Of a release that fails it holds the button still.
        put(&mut p, &mut f, &[Kind::Move(4, 4), button(0, true)]);
        f.leaves = true;
        assert_eq!(put(&mut p, &mut f, &[button(0, false)]), [false]);
        f.away = false;
        let click = [Kind::Move(5, 5), button(0, true), button(0, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false, false, true]);
        let click = [Kind::Move(6, 6), button(0, true), button(0, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false, true, true]);
        assert_eq!((p.off, f.down, f.minds, f.dropped), (false, 0, [0; 2], 0));
    }

    #[test]
    fn where_input_goes_elsewhere_buttons_go_in_with_sendinput() {
        let (mut p, mut f) = (Presses::NONE, Fake::default());
        f.away = true;
        let click = [Kind::Move(1, 1), button(0, true), button(0, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false; 3]);
        f.away = false;
        put(&mut p, &mut f, &[Kind::Move(2, 2), button(0, true)]);
        f.away = true;
        assert_eq!(put(&mut p, &mut f, &[button(0, false)]), [false]);
        f.away = false;
        assert_eq!(put(&mut p, &mut f, &click), [false, false, true]);
        // Up by the release, as after the lock screen: what comes next does
        // not pass it.
        put(&mut p, &mut f, &[Kind::Move(3, 3), button(1, true)]);
        f.down = 0;
        let went = put(&mut p, &mut f, &[button(1, false), Kind::Other]);
        assert_eq!(went, [false; 2]);
        let click = [Kind::Move(4, 4), button(1, true), button(1, false)];
        assert_eq!(put(&mut p, &mut f, &click), [false, false, true]);
        assert_eq!((p.off, f.down, f.minds, f.dropped), (false, 0, [0; 2], 0));
    }

    #[test]
    fn inputs_end_where_sendinput_takes_no_more() {
        let inputs = [Kind::Move(1, 1), Kind::Other, button(0, true), Kind::Other];
        for (takes, went) in [(0, 0), (1, 1), (2, 3), (3, 4)] {
            let mut f = Fake {
                inputs: inputs.to_vec(),
                takes: Some(takes),
                ..Fake::default()
            };
            let mut p = Presses::NONE;
            assert_eq!(p.put(4, |i| inputs[i], &mut f), went, "{takes}");
            assert_eq!(f.came.len(), went);
        }
    }

    /// Any order of moves, buttons, handovers from one process to the other
    /// and back, desktops that switch while inputs go in, an injector that
    /// fails, buttons a hook takes, those that come late, releases that never
    /// do and a process that hung and puts in what is out of date: the hooks
    /// get each press once, and each release but a late one, which comes
    /// twice; none stays down, and none goes the way it would be dropped.
    /// Each button is in order unless a release of it was late (see `off`),
    /// and everything where nothing was.
    #[test]
    fn whatever_comes_goes_in_once_and_in_order() {
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let (mut injected, mut unseen, mut eaten, mut late) = (0, 0, 0, 0);
        let (mut lost, mut twice, mut cut_short) = (0, 0, 0);
        let (mut turns, mut switched, mut stale, mut back) = (0, 0, 0, 0);
        for round in 0..16000 {
            let mut f = Fake::default();
            // The user's client and the input helper.
            let mut both = [Presses::NONE; 2];
            // What it is to be like, one thing at a time and all at once.
            let [hooks, lates, losses, two] = [1, 2, 4, 8].map(|bit| round & bit != 0);
            let mut held = 0u8;
            let mut all = Vec::new();
            for step in 0..41 {
                // Between clicks: a hook takes all of one, or nothing.
                let takes = (next(8) == 0).then_some(next(32) as u8);
                if let Some(takes) = takes
                    && hooks
                    && held == 0
                    && f.on_the_way.is_none()
                {
                    f.eaten = takes;
                    eaten += 1;
                }
                if lates && next(8) == 0 {
                    f.late = 1 + next(4) as usize;
                }
                f.loses |= losses && next(8) == 0;
                f.shut = two && next(2) == 0;
                let mut inputs = Vec::new();
                for _ in 0..next(6) {
                    inputs.push(match next(5) {
                        0 => Kind::Other,
                        1 => Kind::Move(next(3) as i32, 0),
                        _ => {
                            let b = next(5) as u8;
                            held ^= 1 << b;
                            button(b, held >> b & 1 == 1)
                        }
                    });
                }
                if step == 40 {
                    for b in (0..5).filter(|b| held >> b & 1 == 1) {
                        inputs.push(button(b, false));
                    }
                    held = 0;
                }
                f.inputs.clone_from(&inputs);
                let switches = two && next(8) == 0;
                f.takes = switches.then_some(next(4) as usize);
                let p = &mut both[f.who];
                let owed = p.spent;
                let went = p.put(inputs.len(), |i| inputs[i], &mut f);
                back += (owed & !p.spent).count_ones();
                f.takes = None;
                if went < inputs.len() {
                    // The rest goes in where the input goes now, as the
                    // input helper does it (`win::Injector::send`).
                    assert!(switches);
                    f.late_one_comes();
                    p.handed_over();
                    assert_eq!(f.send(went..inputs.len()), inputs.len() - went);
                    switched += 1;
                }
                all.extend(inputs);
                assert_eq!(f.dropped, 0);
                unseen += u32::from(p.unseen != 0);
                late += u32::from(f.on_the_way.is_some());
                let change = next(40);
                if change < 3 || (two && change < 11) {
                    // By then what is late came: see `handed_over`.
                    f.late_one_comes();
                }
                match change {
                    0 => p.handed_over(),
                    // The other process lets go of all, this one forgets it.
                    1 => {
                        p.handed_over();
                        for b in (0..5).filter(|b| held >> b & 1 == 1) {
                            all.push(button(b, false));
                            f.comes(button(b, false), false);
                        }
                        held = 0;
                    }
                    2 => *p = p.again(),
                    3 => {
                        f.away = !f.away;
                        // The system may take all to be up after that.
                        f.down &= [0, u8::MAX][next(2) as usize];
                    }
                    4 => f.dead = true,
                    // The other one takes the input over, with what is held.
                    5..8 if two => {
                        both.iter_mut().for_each(Presses::handed_over);
                        f.who ^= 1;
                        turns += 1;
                    }
                    // The one the input was taken from goes on after it hung:
                    // it puts in what it had, and lets go of that as it hears.
                    8..11 if two => {
                        let b = next(5) as u8;
                        if held >> b & 1 == 0 {
                            f.who ^= 1;
                            let old = &mut both[f.who];
                            for inputs in [
                                vec![Kind::Move(9, step), button(b, true)],
                                vec![button(b, false)],
                            ] {
                                f.inputs.clone_from(&inputs);
                                let n = inputs.len();
                                assert_eq!(old.put(n, |i| inputs[i], &mut f), n);
                                f.late_one_comes();
                                old.handed_over();
                                all.extend(inputs);
                            }
                            f.who ^= 1;
                            stale += 1;
                        }
                    }
                    _ => {}
                }
            }
            f.late_one_comes();
            assert_eq!(f.down, 0, "stays down");
            let came: Vec<Kind> = f.came.iter().map(|c| c.0).collect();
            let again: usize = f.late_releases.iter().sum();
            assert_eq!(came.len(), all.len() + again);
            // Each lets go of one press at most.
            assert!(f.cut_short as usize <= again);
            lost += f.lost;
            twice += again;
            cut_short += f.cut_short;
            if !lates {
                assert_eq!(came, all);
            }
            for b in 0..5 {
                let of = |all: &[Kind]| -> Vec<bool> {
                    let downs = all.iter().filter_map(|k| match k {
                        Kind::Button { button, down } if *button == b => Some(*down),
                        _ => None,
                    });
                    downs.collect()
                };
                let (mut came, mut want) = (of(&came), of(&all));
                let again = f.late_releases[usize::from(b)];
                if again > 0 {
                    want.extend(vec![false; again]);
                    came.sort();
                    want.sort();
                }
                assert_eq!(came, want, "{b}");
            }
            injected += f.came.iter().filter(|c| c.1).count();
        }
        let seen = (injected, unseen, eaten, late, lost, twice, cut_short);
        assert!(injected > 10_000, "{seen:?}");
        assert!(unseen > 500 && eaten > 500 && late > 500, "{seen:?}");
        assert!(lost > 500 && twice > 300 && cut_short > 0, "{seen:?}");
        let seen = (turns, switched, stale, back);
        assert!(turns > 500 && switched > 500, "{seen:?}");
        assert!(stale > 500 && back > 500, "{seen:?}");
    }
}
