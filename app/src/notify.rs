//! Desktop notifications about file copies, in the settings' language: a
//! copy or drag not sent and why, one coming in and how far it is, one
//! received and ready to paste, one that failed and why, a drag called off.
//! Also some that do not depend on `notify`: the server or client waits for
//! the Accessibility permission on macOS, the other side runs a Floe of
//! another protocol version, and on a Windows client without the input
//! helper, a window above the user's integrity level drops the input.
//!
//! The file copy says what happened as a [`Notice`] (see
//! `clip::files::notice`); a thread of its own here turns it into a
//! notification, so the copy's threads never wait for the desktop. One
//! notification stands for the copies coming in: where the system can,
//! progress updates it in place and the end replaces it; elsewhere it shows
//! at the start and at the end only (see [`OnScreen`]). Copies coming in at
//! once share it, which says how many items they hold, how many of those
//! are in and how much of their size, and its cancel button calls all of
//! them off (see [`Batch`]).
//! Progress is shown no more often than [`PACE`] allows (`PACE_LINUX` on
//! Linux). Copies that fail one after the other for the same reason are
//! told in one notification, which says how many there were (see
//! [`COALESCE`]). `notify = off` in the settings turns them off.
//!
//! Linux sends them to `org.freedesktop.Notifications` on the session bus,
//! Windows shows them as toasts (balloons of the tray icon where toasts
//! cannot be shown), macOS through the notification center when Floe runs
//! from Floe.app and the user allows it, else through `osascript`.

use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use clip::files::list::OFFER_MAX;
use clip::files::notice::{percent, size_text};
use clip::files::{MAX_ENTRIES, Notice, Reason, TooLarge};

use crate::i18n::Lang;

/// What the notification shows besides its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A copy coming in, this far along (percent).
    Progress(u8),
    Done,
    Failed,
}

/// What to do with the notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Show {
    /// Shows this one in place of the one before, if any.
    Note {
        title: String,
        body: String,
        kind: Kind,
        /// The copy it is about, if any. The progress of copies coming in
        /// at once, and the end that takes its place, carry the id of their
        /// notification (see [`Batch`]).
        copy: Option<u64>,
        /// For progress: the items and size, without the percent, to go
        /// beside a progress bar. Empty otherwise.
        amount: String,
        /// The failures it begins: more of them for the same reason are
        /// counted in its text ([`Show::Again`]).
        group: Option<Group>,
    },
    /// Shows `body` in place of the text of the note that began `group`'s
    /// failures: more of them came.
    Again {
        group: Group,
        title: String,
        body: String,
    },
    /// Takes the one shown away.
    Close,
}

/// Failures told in one note, as they are counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    NotSent,
    NotReceived,
}

impl Group {
    fn title(self) -> M {
        match self {
            Group::NotSent => M::NotSent,
            Group::NotReceived => M::NotReceived,
        }
    }
}

/// A notification about updates (see `update_check`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateNote {
    /// A Floe newer than this one, `version`, is out. `managed`: the
    /// command of the package manager this Floe came from, which updates it
    /// there; there is no button then.
    Out {
        version: String,
        managed: Option<String>,
    },
    /// Installing `.0` started.
    Updating(String),
    /// Floe was updated to `.0`, this one.
    Updated(String),
    /// Installing failed: why.
    Failed(crate::update::Error),
    /// The input helper runs another version than this Floe.
    HelperBehind,
    /// Updating the input helper failed: why.
    HelperFailed(crate::service::Problem),
    /// The input helper was updated, but Windows Firewall was not told to
    /// let it take the mouse's movements.
    HelperNoFirewall,
}

/// What the button of a notification about updates does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    /// Installs the newer Floe, and puts it in place of the input helper.
    Update,
    /// Puts this Floe in place of the input helper.
    Helper,
}

impl Offer {
    /// What its button hands back when pressed.
    #[cfg_attr(not(any(target_os = "linux", windows, test)), allow(dead_code))]
    pub fn arg(self) -> &'static str {
        match self {
            Offer::Update => "floe-offer-update",
            Offer::Helper => "floe-offer-helper",
        }
    }

    /// The offer whose button handed back `arg`, if any.
    #[cfg_attr(not(any(target_os = "linux", windows, test)), allow(dead_code))]
    pub fn of(arg: &str) -> Option<Offer> {
        [Offer::Update, Offer::Helper]
            .into_iter()
            .find(|o| o.arg() == arg)
    }
}

/// A notification about updates as it is shown: its title and text, the
/// offer it is about, which it takes the place of the one before about, and
/// the text of the button that takes it, if it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offered {
    pub title: String,
    pub body: String,
    pub about: Offer,
    pub button: Option<&'static str>,
    /// What a click on the notification itself does, opening the info
    /// window, says where the server shows it as a button of its own
    /// (XFCE's does; GNOME's and KDE's take the click and show no text).
    pub details: &'static str,
}

impl Show {
    /// The title, text and kind it shows, if any.
    #[cfg(any(target_os = "linux", windows, target_os = "macos", test))]
    fn text(&self) -> Option<(&str, &str, Kind)> {
        match self {
            Show::Note {
                title, body, kind, ..
            } => Some((title, body, *kind)),
            Show::Again { title, body, .. } => Some((title, body, Kind::Failed)),
            Show::Close => None,
        }
    }
}

/// How often the progress of a copy is shown: first `first` after the copy
/// started, then no sooner than `gap` after the last update, and only when
/// it moved on by `step` percent or more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pace {
    pub first: Duration,
    pub gap: Duration,
    pub step: u8,
}

/// Once a second: Windows toasts update one notification in place. A macOS
/// banner or a Windows balloon would be a new one each time (staying in the
/// notification list), so there only the first is shown, at the start (see
/// [`OnScreen`]).
pub const PACE: Pace = Pace {
    first: Duration::from_secs(1),
    gap: Duration::from_secs(1),
    step: 1,
};

/// Linux: a second after the start, then every 3 seconds. Each update of a
/// notification takes its buttons away and puts new ones in (GNOME Shell),
/// so a press of the cancel button that an update falls into is lost; the
/// fewer updates, the fewer lost.
#[cfg(any(target_os = "linux", test))]
pub const PACE_LINUX: Pace = Pace {
    first: Duration::from_secs(1),
    gap: Duration::from_secs(3),
    step: 1,
};

/// A copy coming in, as last told.
#[derive(Debug, Clone, Copy)]
struct Coming {
    id: u64,
    items: usize,
    got: u64,
    total: u64,
    /// When its progress was told last.
    heard: Instant,
    /// It came in whole: it still counts in the progress of the copies it
    /// came with, and in the note that ends them.
    done: bool,
    /// Came in whole for a paste that read it while it came.
    pasted: bool,
    /// Came in whole for a drop, which shows it.
    dropped: bool,
}

/// The copies of a [`Batch`] that came in for the clipboard, together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Got {
    copies: usize,
    items: usize,
    total: u64,
    /// A paste read every one of them while it came.
    pasted: bool,
}

/// What came in for the clipboard of `copies`, if anything did.
fn came_in(copies: &[Coming]) -> Option<Got> {
    let mut g = Got {
        copies: 0,
        items: 0,
        total: 0,
        pasted: true,
    };
    for c in copies.iter().filter(|c| c.done && !c.dropped) {
        g.copies += 1;
        g.items += c.items;
        g.total += c.total;
        g.pasted &= c.pasted;
    }
    (g.copies > 0).then_some(g)
}

/// What the progress of copies coming in at once showed last, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shown {
    pct: u8,
    at: Instant,
    /// How many items it counted, and how many of them were in.
    items: usize,
    done: usize,
}

/// The copies coming in at once, from the first until none of them is
/// coming in any more: one notification, with their items and their
/// progress together. Three files dragged one after the other, say, or a
/// copy while a drag still comes. The items are counted, not the copies (a
/// drag of two files is two, as the user sees them), in the text beside
/// the bar, which is all a Windows toast shows of progress. Its cancel
/// button calls all of them off: it stands for all of them, and names none
/// of them alone.
#[derive(Debug, Clone)]
struct Batch {
    /// The notification's own: the id of the copy it began with, kept
    /// while that copy is in and the others still come.
    id: u64,
    started: Instant,
    shown: Option<Shown>,
    copies: Vec<Coming>,
}

/// What became of the copies coming in at once as one of them ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    /// It was not one of them.
    Out,
    /// Others still come.
    Going,
    /// It was the last: what of them came in for the clipboard is told in
    /// their place.
    Over {
        id: u64,
        shown: bool,
        got: Option<Got>,
    },
}

/// A copy that came in whole: what it holds, as its end says, and how it
/// was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Arrived {
    items: usize,
    total: u64,
    pasted: bool,
    dropped: bool,
}

/// How long a copy coming in counts among those coming in at once while
/// nothing of it is heard: one whose end was not heard (notifications
/// turned off meanwhile) does not keep their notification for ever.
const HOLD: Duration = Duration::from_secs(10);
/// A failure for the same reason as the one before it, less than this
/// after it, is not told in a note of its own (many copies failing at once,
/// the connection lost, say), unless its own progress was on screen: the
/// note told for the first says how many there were.
const COALESCE: Duration = Duration::from_secs(3);
/// How often that note's count is updated at most: as often as the progress
/// of a copy on Linux (`PACE_LINUX`). Where an update pops the note up
/// again (macOS, Windows balloons), the same.
const RECOUNT: Duration = Duration::from_secs(3);

/// Failures for one reason told in one note.
#[derive(Debug, Clone)]
struct Run {
    why: Reason,
    /// When the last one came.
    last: Instant,
    /// How many came.
    count: u64,
    /// How many the note says, and since when.
    told: u64,
    told_at: Instant,
}

impl Run {
    fn new(why: &Reason, now: Instant) -> Run {
        Run {
            why: why.clone(),
            last: now,
            count: 1,
            told: 1,
            told_at: now,
        }
    }

    /// When its note is to say a count it does not say yet.
    fn due(&self) -> Option<Instant> {
        (self.count > self.told).then(|| self.told_at + RECOUNT)
    }
}

/// The most characters of a client's name a notification shows.
const NAME_MAX: usize = 64;

/// Something told is not told again until it was not seen for this long.
const TOLD_QUIET: Duration = Duration::from_secs(60 * 60);
/// The most a [`Limiter`] lets through in [`TOLD_SPAN`], whatever it is about.
const TOLD_MOST: usize = 3;
const TOLD_SPAN: Duration = Duration::from_secs(60);
/// The most a [`Limiter`] remembers, and so lets through in [`TOLD_QUIET`]:
/// while it is full nothing new is told.
const TOLD_KEPT: usize = 64;

/// `ip` as a [`Limiter`] counts it: an IPv6 address by its /64, in which one
/// computer can take any address.
fn network(ip: std::net::IpAddr) -> String {
    match ip.to_canonical() {
        std::net::IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            format!("{a:x}:{b:x}:{c:x}:{d:x}::/64")
        }
        v4 => v4.to_string(),
    }
}

/// Bounds the notifications other computers on the network can cause.
#[derive(Debug, Default)]
pub struct Limiter {
    /// What was told, and when it was last seen.
    told: Vec<(String, Instant)>,
    /// When something was told within [`TOLD_SPAN`].
    recent: Vec<Instant>,
}

impl Limiter {
    /// Whether to tell of `m` at `now`. By the address alone: the version
    /// is what the peer says before it proves it knows the secret. The tray
    /// and the windows show a mismatch that is not told all the same.
    pub fn mismatch(&mut self, m: &proto::status::Mismatch, now: Instant) -> bool {
        match m.peer.parse() {
            Ok(ip) => self.tell(&network(ip), now),
            Err(_) => self.tell(&m.peer, now),
        }
    }

    /// Whether to tell of `t` at `now`: once for each address a name goes
    /// to, so two computers of one name taking turns are not told on and on.
    pub fn takeover(&mut self, t: &server::Takeover, now: Instant) -> bool {
        self.tell(
            &format!("{} {}", network(t.to), t.name.to_ascii_lowercase()),
            now,
        )
    }

    /// Whether to tell of `what`, seen at `now`. What is held back for
    /// [`TOLD_MOST`] or [`TOLD_KEPT`] is not remembered, so it is told when
    /// seen later.
    fn tell(&mut self, what: &str, now: Instant) -> bool {
        self.told
            .retain(|(_, seen)| now.saturating_duration_since(*seen) < TOLD_QUIET);
        if let Some((_, seen)) = self.told.iter_mut().find(|(w, _)| w == what) {
            *seen = now;
            return false;
        }
        self.recent
            .retain(|at| now.saturating_duration_since(*at) < TOLD_SPAN);
        if self.recent.len() >= TOLD_MOST || self.told.len() >= TOLD_KEPT {
            return false;
        }
        self.recent.push(now);
        self.told.push((what.to_owned(), now));
        true
    }
}

/// Turns notices into what to show.
pub struct Planner {
    lang: Lang,
    pace: Pace,
    /// The copies coming in, if any.
    batch: Option<Batch>,
    /// The copies not sent told in one note last.
    not_sent: Option<Run>,
    /// The same for those not received.
    not_received: Option<Run>,
    /// What to show after what [`Planner::plan`] returned: see
    /// [`Planner::queued`].
    queued: Vec<Show>,
}

/// Whether a failure for `why` at `now` is one more of `run`; counts it
/// there if so, else it begins a run of its own.
fn repeats(run: &mut Option<Run>, why: &Reason, now: Instant) -> bool {
    match run {
        Some(r) if r.why == *why && now.saturating_duration_since(r.last) < COALESCE => {
            r.last = now;
            r.count += 1;
            true
        }
        _ => {
            *run = Some(Run::new(why, now));
            false
        }
    }
}

impl Planner {
    pub fn new(lang: Lang, pace: Pace) -> Planner {
        Planner {
            lang,
            pace,
            batch: None,
            not_sent: None,
            not_received: None,
            queued: Vec::new(),
        }
    }

    /// What to show after what [`Planner::plan`] returned last, in this
    /// order: a copy that failed as the last of copies coming in at once
    /// ended, beside the note of those that came in.
    pub fn queued(&mut self) -> Vec<Show> {
        std::mem::take(&mut self.queued)
    }

    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// Notifications were turned off: the copies coming in are told no more.
    /// Their progress on screen goes, as nothing would take it away.
    fn turned_off(&mut self) -> Option<Show> {
        let shown = self.batch.take()?.shown.is_some();
        shown.then_some(Show::Close)
    }

    /// Takes copy `id` out of the copies coming in: received (`in_whole`),
    /// it still counts in their progress until they are all in.
    fn ended(&mut self, id: u64, in_whole: Option<Arrived>) -> Left {
        let Some(b) = &mut self.batch else {
            return Left::Out;
        };
        let Some(i) = b.copies.iter().position(|c| c.id == id && !c.done) else {
            return Left::Out;
        };
        if let Some(a) = in_whole {
            let c = &mut b.copies[i];
            c.done = true;
            c.items = a.items;
            c.total = a.total;
            c.got = a.total;
            c.pasted = a.pasted;
            c.dropped = a.dropped;
        } else {
            b.copies.remove(i);
        }
        if b.copies.iter().any(|c| !c.done) {
            return Left::Going;
        }
        let over = Left::Over {
            id: b.id,
            shown: b.shown.is_some(),
            got: came_in(&b.copies),
        };
        self.batch = None;
        over
    }

    /// The copies that the cancel button of notification `id` calls off:
    /// all those coming in when it is theirs, else copy `id`.
    pub fn called_off(&self, id: u64) -> Vec<u64> {
        match &self.batch {
            Some(b) if b.id == id => b.copies.iter().filter(|c| !c.done).map(|c| c.id).collect(),
            _ => vec![id],
        }
    }

    /// The text of the button that calls off a copy coming in.
    pub fn cancel_text(&self) -> &'static str {
        M::Cancel.text(self.lang)
    }

    /// The other side runs a Floe of another protocol version.
    pub fn version(&self, m: &proto::status::Mismatch) -> Show {
        let (title, body) = crate::peer_version::notice(m, self.lang);
        Show::Note {
            title,
            body,
            kind: Kind::Failed,
            copy: None,
            amount: String::new(),
            group: None,
        }
    }

    /// The client's server proved a key other than the one it was paired
    /// with.
    pub fn server_changed(&self) -> Show {
        Show::Note {
            title: M::ServerChanged.text(self.lang).to_owned(),
            body: M::ServerChangedBody.text(self.lang).to_owned(),
            kind: Kind::Failed,
            copy: None,
            amount: String::new(),
            group: None,
        }
    }

    /// A window above the user's integrity level drops the input injected
    /// on this Windows client, and the input helper is off.
    pub fn input_dropped(&self) -> Show {
        Show::Note {
            title: M::InputDropped.text(self.lang).to_owned(),
            body: M::InputDroppedBody.text(self.lang).to_owned(),
            kind: Kind::Failed,
            copy: None,
            amount: String::new(),
            group: None,
        }
    }

    /// A window above the user's integrity level in front keeps the mouse
    /// from this Windows server, which holds the cursor at a client's
    /// border.
    pub fn cross_unseen(&self) -> Show {
        Show::Note {
            title: M::CrossUnseen.text(self.lang).to_owned(),
            body: M::CrossUnseenBody.text(self.lang).to_owned(),
            kind: Kind::Failed,
            copy: None,
            amount: String::new(),
            group: None,
        }
    }

    /// This computer's session is used from another computer: the server
    /// or client moves no input until that ends.
    pub fn remote_session(&self) -> Show {
        Show::Note {
            title: M::RemoteSession.text(self.lang).to_owned(),
            body: M::RemoteSessionBody.text(self.lang).to_owned(),
            kind: Kind::Failed,
            copy: None,
            amount: String::new(),
            group: None,
        }
    }

    /// A client's connection was closed for one from another address, of
    /// the same name or of another in its place.
    pub fn taken_over(&self, t: &server::Takeover) -> Show {
        let shown = |name| proto::plain(name, NAME_MAX);
        let (name, old_name) = (shown(&t.name), shown(&t.old_name));
        let (from, to) = (t.from.to_string(), t.to.to_string());
        let with = [
            ("{b}", &*from),
            ("{k}", &*to),
            ("{a}", &*name),
            ("{n}", &*old_name),
        ];
        let (title, body) = if t.name.eq_ignore_ascii_case(&t.old_name) {
            (M::TakenOver, M::TakenOverBody)
        } else {
            (M::PushedOut, M::PushedOutBody)
        };
        Show::Note {
            title: fill(title.text(self.lang), &with),
            body: fill(body.text(self.lang), &with),
            kind: Kind::Failed,
            copy: None,
            amount: String::new(),
            group: None,
        }
    }

    /// The server or client waits for the Accessibility permission.
    pub fn permission(&self) -> Show {
        Show::Note {
            title: M::NeedsAccess.text(self.lang).to_owned(),
            body: M::NeedsAccessBody.text(self.lang).to_owned(),
            kind: Kind::Failed,
            copy: None,
            amount: String::new(),
            group: None,
        }
    }

    /// What a notification about updates says, and its button.
    pub fn update_note(&self, n: &UpdateNote) -> Offered {
        let t = |m: M| m.text(self.lang);
        let (title, body, about, button) = match n {
            UpdateNote::Out { version, managed } => {
                let title = fill(t(M::UpdateOut), &[("{a}", version)]);
                match managed {
                    Some(command) => (
                        title,
                        fill(t(M::UpdateManagedBody), &[("{b}", command)]),
                        Offer::Update,
                        false,
                    ),
                    None => (
                        title,
                        fill(t(M::UpdateOutBody), &[("{b}", env!("CARGO_PKG_VERSION"))]),
                        Offer::Update,
                        true,
                    ),
                }
            }
            UpdateNote::Updating(version) => (
                fill(t(M::Updating), &[("{a}", version)]),
                t(M::UpdatingBody).to_owned(),
                Offer::Update,
                false,
            ),
            UpdateNote::Updated(version) => (
                fill(t(M::Updated), &[("{a}", version)]),
                String::new(),
                Offer::Update,
                false,
            ),
            UpdateNote::Failed(e) => (
                t(M::UpdateFailed).to_owned(),
                crate::error_text::update(e, self.lang),
                Offer::Update,
                false,
            ),
            UpdateNote::HelperBehind => (
                t(M::HelperBehind).to_owned(),
                t(M::HelperBehindBody).to_owned(),
                Offer::Helper,
                true,
            ),
            UpdateNote::HelperFailed(p) => (
                t(M::HelperFailed).to_owned(),
                crate::settings_ui::helper_problem(p, self.lang),
                Offer::Helper,
                false,
            ),
            UpdateNote::HelperNoFirewall => (
                t(M::HelperNoFirewall).to_owned(),
                crate::settings_ui::helper_problem(&crate::service::Problem::NoFirewall, self.lang),
                Offer::Helper,
                false,
            ),
        };
        Offered {
            title,
            body,
            about,
            button: button.then(|| t(M::UpdateButton)),
            details: crate::settings_ui::info_title(self.lang),
        }
    }

    fn note(&self, title: M, body: String, kind: Kind, copy: Option<u64>) -> Option<Show> {
        Some(Show::Note {
            title: title.text(self.lang).to_owned(),
            body,
            kind,
            copy,
            amount: String::new(),
            group: None,
        })
    }

    /// The note of what came in for the clipboard of copies coming in at
    /// once, `g`, in place of their progress (notification `copy`).
    fn got_note(&self, g: Got, copy: u64) -> Option<Show> {
        let lang = self.lang;
        let what = items_text(g.items, lang);
        // Pasted while they came: in where they were pasted, not to be
        // pasted again.
        let text = if g.pasted {
            M::PastedBody
        } else {
            M::ReceivedBody
        };
        let body = fill(
            text.text(lang),
            &[
                ("{a}", &what),
                ("{b}", &size_text(g.total)),
                ("{k}", paste_key(lang)),
            ],
        );
        self.note(M::Received, body, Kind::Done, Some(copy))
    }

    /// The note of a copy not received for `why`, as notification `copy`:
    /// `shown`, it is the last whose progress was on screen and is told in
    /// its place, the failures after it counted there. A copy called off
    /// that was not needs no word.
    fn not_received(
        &mut self,
        why: &Reason,
        shown: bool,
        copy: Option<u64>,
        now: Instant,
    ) -> Option<Show> {
        if *why == Reason::CalledOff && !shown {
            return None;
        }
        if shown {
            self.not_received = Some(Run::new(why, now));
        } else if repeats(&mut self.not_received, why, now) {
            return None;
        }
        self.first(Group::NotReceived, why, copy)
    }

    /// The note that begins `group`'s failures, for `why`.
    fn first(&self, group: Group, why: &Reason, copy: Option<u64>) -> Option<Show> {
        Some(Show::Note {
            title: group.title().text(self.lang).to_owned(),
            body: reason_text(why, self.lang),
            kind: Kind::Failed,
            copy,
            amount: String::new(),
            group: Some(group),
        })
    }

    /// When a note of failures is to say how many there were by now, if it
    /// is to: see [`Planner::recount`].
    pub fn due(&self) -> Option<Instant> {
        [&self.not_sent, &self.not_received]
            .into_iter()
            .filter_map(|r| r.as_ref()?.due())
            .min()
    }

    /// What updates the notes of failures whose count is due at `now`:
    /// more of them came since they last said, [`RECOUNT`] ago or longer.
    pub fn recount(&mut self, now: Instant) -> Vec<Show> {
        let lang = self.lang;
        let mut out = Vec::new();
        for (group, run) in [
            (Group::NotSent, &mut self.not_sent),
            (Group::NotReceived, &mut self.not_received),
        ] {
            let Some(r) = run.as_mut().filter(|r| r.due().is_some_and(|at| at <= now)) else {
                continue;
            };
            r.told = r.count;
            r.told_at = now;
            out.push(Show::Again {
                group,
                title: group.title().text(lang).to_owned(),
                body: fill(
                    M::Times.text(lang),
                    &[
                        ("{n}", &r.count.to_string()),
                        ("{a}", &reason_text(&r.why, lang)),
                    ],
                ),
            });
        }
        out
    }

    /// What `n`, at `now`, shows, if anything.
    pub fn plan(&mut self, n: &Notice, now: Instant) -> Option<Show> {
        let lang = self.lang;
        match n {
            Notice::NotSent { why } => {
                if repeats(&mut self.not_sent, why, now) {
                    return None;
                }
                self.first(Group::NotSent, why, None)
            }
            Notice::Receiving {
                id,
                items,
                got,
                total,
            } => {
                let heard = Coming {
                    id: *id,
                    items: *items,
                    got: *got,
                    total: *total,
                    heard: now,
                    done: false,
                    pasted: false,
                    dropped: false,
                };
                if let Some(b) = &mut self.batch {
                    b.copies.retain(|c| {
                        c.id == *id || c.done || now.saturating_duration_since(c.heard) < HOLD
                    });
                    // Those still coming went quiet: the next ones begin
                    // anew, after the note of those that came in.
                    if !b.copies.iter().any(|c| c.id == *id || !c.done) {
                        let ended = came_in(&b.copies).map(|g| (g, b.id));
                        self.batch = None;
                        if let Some(note) = ended.and_then(|(g, b)| self.got_note(g, b)) {
                            self.queued.push(note);
                        }
                    }
                }
                let b = self.batch.get_or_insert_with(|| Batch {
                    id: *id,
                    started: now,
                    shown: None,
                    copies: Vec::new(),
                });
                match b.copies.iter_mut().find(|c| c.id == *id) {
                    Some(c) => *c = heard,
                    None => b.copies.push(heard),
                }
                let (items, got, total) = b.copies.iter().fold((0, 0, 0), |(i, g, t), c| {
                    (i + c.items, g + c.got, t + c.total)
                });
                let done: usize = b.copies.iter().filter(|c| c.done).map(|c| c.items).sum();
                let pct = percent(got, total);
                let due = match b.shown {
                    None => now.saturating_duration_since(b.started) >= self.pace.first,
                    Some(s) => {
                        now.saturating_duration_since(s.at) >= self.pace.gap
                            && (pct >= s.pct.saturating_add(self.pace.step)
                                || (items, done) != (s.items, s.done))
                    }
                };
                if !due || got == 0 {
                    return None;
                }
                b.shown = Some(Shown {
                    pct,
                    at: now,
                    items,
                    done,
                });
                let what = match done {
                    0 => items_text(items, lang),
                    k => fill(
                        if k == 1 { M::ItemsInOne } else { M::ItemsIn }.text(lang),
                        &[("{n}", &items.to_string()), ("{k}", &k.to_string())],
                    ),
                };
                let size = fill(
                    M::SizeOf.text(lang),
                    &[("{a}", &size_text(got)), ("{b}", &size_text(total))],
                );
                Some(Show::Note {
                    title: M::Receiving.text(lang).to_owned(),
                    body: fill(
                        M::Progress.text(lang),
                        &[("{a}", &what), ("{b}", &size), ("{n}", &pct.to_string())],
                    ),
                    kind: Kind::Progress(pct),
                    copy: Some(b.id),
                    amount: fill(M::Amount.text(lang), &[("{a}", &what), ("{b}", &size)]),
                    group: None,
                })
            }
            Notice::Received {
                id,
                items,
                total,
                dropped,
                pasted,
            } => {
                let arrived = Arrived {
                    items: *items,
                    total: *total,
                    pasted: *pasted,
                    dropped: *dropped,
                };
                match self.ended(*id, Some(arrived)) {
                    // One in while others still come counts in their
                    // progress, and in the note that ends them.
                    Left::Going => None,
                    // The last of the copies: the note of all that came in
                    // takes the place of their progress.
                    Left::Over {
                        id: b,
                        got: Some(g),
                        ..
                    } => self.got_note(g, b),
                    // Dropped, all of them: the drop shows them; only the
                    // progress goes.
                    Left::Over {
                        shown, got: None, ..
                    } => shown.then_some(Show::Close),
                    Left::Out if *dropped => None,
                    Left::Out => self.got_note(
                        Got {
                            copies: 1,
                            items: *items,
                            total: *total,
                            pasted: *pasted,
                        },
                        *id,
                    ),
                }
            }
            Notice::NotReceived { id, why } => {
                let called_off = *why == Reason::CalledOff;
                match self.ended(*id, None) {
                    // The last of copies of which some came in: those are
                    // told in their place, and this one on its own beside.
                    Left::Over {
                        id: b,
                        got: Some(g),
                        ..
                    } => {
                        let note = self.got_note(g, b);
                        if let Some(failed) = self.not_received(why, false, None, now) {
                            self.queued.push(failed);
                        }
                        note
                    }
                    // The last of copies on screen. When the failure is
                    // one more of those just told (the connection lost,
                    // say), their note counts it and the progress goes.
                    Left::Over { shown: true, .. }
                        if !called_off && repeats(&mut self.not_received, why, now) =>
                    {
                        Some(Show::Close)
                    }
                    Left::Over {
                        id: b, shown: true, ..
                    } => self.not_received(why, true, Some(b), now),
                    // One among others still coming is told on its own,
                    // beside their progress. A copy called off (a newer
                    // one, the other computer, or the cancel button of
                    // copies coming in at once) needs no word.
                    Left::Going => self.not_received(why, false, None, now),
                    Left::Over { .. } | Left::Out => self.not_received(why, false, Some(*id), now),
                }
            }
            Notice::DragCalledOff { id, why } => self.note(
                M::DragCalledOff,
                reason_text(why, lang),
                Kind::Failed,
                Some(*id),
            ),
            Notice::Renamed { renamed, left_out } => {
                let mut body = Vec::new();
                for (n, one, many) in [
                    (renamed, M::RenamedOne, M::RenamedBody),
                    (left_out, M::LeftOutOne, M::LeftOutBody),
                ] {
                    if *n > 0 {
                        body.push(counted(*n, one, many, lang));
                    }
                }
                let kind = if *left_out > 0 {
                    Kind::Failed
                } else {
                    Kind::Done
                };
                self.note(M::Renamed, body.join(" "), kind, None)
            }
            Notice::TooLarge(what) => {
                let title = match what {
                    TooLarge::Picture => M::PictureNotSent,
                    TooLarge::Formatting => M::FormattingNotSent,
                    TooLarge::Copy => M::CopyNotSent,
                };
                let body = fill(
                    M::CopyMax.text(lang),
                    &[("{a}", &size_text(proto::MAX_FRAME_LEN as u64))],
                );
                self.note(title, body, Kind::Failed, None)
            }
        }
    }
}

/// The texts, each in [`Lang::ALL`] order. `{a}`, `{b}`, `{n}` and `{k}`
/// are filled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum M {
    NotSent,
    Receiving,
    Received,
    NotReceived,
    DragCalledOff,
    Progress,
    Amount,
    ReceivedBody,
    PastedBody,
    ItemOne,
    ItemMany,
    TooMany,
    ListTooLarge,
    Renamed,
    RenamedOne,
    RenamedBody,
    LeftOutOne,
    LeftOutBody,
    PictureNotSent,
    FormattingNotSent,
    CopyNotSent,
    CopyMax,
    NoSpace,
    OverLimit,
    NoChannel,
    NoClipboard,
    Checksum,
    Lost,
    Damaged,
    Timeout,
    CalledOff,
    Quit,
    ItemsInOne,
    ItemsIn,
    SizeOf,
    Times,
    NeedsAccess,
    NeedsAccessBody,
    ServerChanged,
    ServerChangedBody,
    InputDropped,
    InputDroppedBody,
    CrossUnseen,
    CrossUnseenBody,
    RemoteSession,
    RemoteSessionBody,
    TakenOver,
    TakenOverBody,
    PushedOut,
    PushedOutBody,
    Cancel,
    UpdateOut,
    UpdateOutBody,
    UpdateManagedBody,
    UpdateButton,
    Updating,
    UpdatingBody,
    UpdateFailed,
    HelperBehind,
    HelperBehindBody,
    HelperFailed,
    HelperNoFirewall,
    UpdateTo,
    Updated,
}

impl M {
    fn all(self) -> [&'static str; 8] {
        match self {
            M::UpdateOut => [
                "Floe {a} is out",
                "Floe {a} 버전이 나왔습니다",
                "Floe {a} が公開されました",
                "Floe {a} 已发布",
                "Floe {a} 已發布",
                "Floe {a} ist erschienen",
                "Floe {a} est disponible",
                "Floe {a} ya está disponible",
            ],
            M::UpdateOutBody => [
                "This one is {b}. Update now, or later from About Floe in the tray.",
                "지금 쓰는 버전은 {b}입니다. 지금 업데이트하거나, 나중에 트레이의 Floe 정보에서 업데이트하세요.",
                "今のバージョンは {b} です。今すぐ、または後でトレイの「Floe について」からアップデートしてください。",
                "当前版本为 {b}。可以立即更新，也可以稍后在托盘的“关于 Floe”中更新。",
                "目前版本為 {b}。可以立即更新，也可以稍後在系統匣的「關於 Floe」中更新。",
                "Diese ist {b}. Jetzt aktualisieren oder später über „Über Floe“ im Infobereich.",
                "Celle-ci est la {b}. Mettez à jour maintenant, ou plus tard depuis « À propos de Floe » dans la zone de notification.",
                "Esta es la {b}. Actualice ahora o más tarde desde \"Acerca de Floe\" en la bandeja.",
            ],
            M::UpdateManagedBody => [
                "Update it with the package manager it was installed with: {b}",
                "Floe를 설치한 패키지 관리자로 업데이트하세요: {b}",
                "Floe をインストールしたパッケージマネージャーでアップデートしてください: {b}",
                "请用安装 Floe 的包管理器更新：{b}",
                "請用安裝 Floe 的套件管理員更新：{b}",
                "Aktualisieren Sie es mit dem Paketmanager, mit dem es installiert wurde: {b}",
                "Mettez-le à jour avec le gestionnaire de paquets qui l'a installé : {b}",
                "Actualícelo con el gestor de paquetes con el que se instaló: {b}",
            ],
            M::UpdateTo => [
                "Update to Floe {a}",
                "Floe {a} 버전으로 업데이트",
                "Floe {a} にアップデート",
                "更新到 Floe {a}",
                "更新到 Floe {a}",
                "Auf Floe {a} aktualisieren",
                "Mettre à jour vers Floe {a}",
                "Actualizar a Floe {a}",
            ],
            M::Updated => [
                "Floe was updated to {a}",
                "Floe를 {a} 버전으로 업데이트했습니다",
                "Floe を {a} にアップデートしました",
                "已将 Floe 更新到 {a}",
                "已將 Floe 更新到 {a}",
                "Floe wurde auf {a} aktualisiert",
                "Floe a été mis à jour vers la {a}",
                "Floe se actualizó a la {a}",
            ],
            M::UpdateButton => [
                "Update",
                "업데이트",
                "アップデート",
                "更新",
                "更新",
                "Aktualisieren",
                "Mettre à jour",
                "Actualizar",
            ],
            M::Updating => [
                "Updating Floe to {a}",
                "Floe를 {a} 버전으로 업데이트하는 중",
                "Floe を {a} にアップデートしています",
                "正在将 Floe 更新到 {a}",
                "正在將 Floe 更新到 {a}",
                "Floe wird auf {a} aktualisiert",
                "Mise à jour de Floe vers la {a}",
                "Actualizando Floe a la {a}",
            ],
            M::UpdatingBody => [
                "Floe starts again once it is done.",
                "끝나면 Floe가 다시 시작합니다.",
                "終わると Floe が再起動します。",
                "完成后 Floe 会重新启动。",
                "完成後 Floe 會重新啟動。",
                "Danach startet Floe neu.",
                "Floe redémarre une fois la mise à jour faite.",
                "Floe se reinicia al terminar.",
            ],
            M::UpdateFailed => [
                "Floe was not updated",
                "Floe를 업데이트하지 못했습니다",
                "Floe をアップデートできませんでした",
                "Floe 未能更新",
                "Floe 未能更新",
                "Floe wurde nicht aktualisiert",
                "Floe n'a pas été mis à jour",
                "Floe no se actualizó",
            ],
            M::HelperBehind => [
                "The input helper runs another version than Floe",
                "입력 도우미가 Floe와 다른 버전입니다",
                "入力ヘルパーが Floe と別のバージョンです",
                "输入助手与 Floe 的版本不同",
                "輸入助手與 Floe 的版本不同",
                "Der Eingabehelfer hat eine andere Version als Floe",
                "L'assistant de saisie n'a pas la même version que Floe",
                "El asistente de entrada tiene otra versión que Floe",
            ],
            M::HelperBehindBody => [
                "Update it to this Floe. Windows asks for administrator approval once.",
                "이 Floe와 같은 버전으로 업데이트하세요. Windows가 관리자 승인을 한 번 묻습니다.",
                "この Floe と同じバージョンにアップデートしてください。Windows が管理者の承認を一度求めます。",
                "请将其更新为与此 Floe 相同的版本。Windows 会请求一次管理员批准。",
                "請將其更新為與此 Floe 相同的版本。Windows 會請求一次系統管理員核准。",
                "Aktualisieren Sie ihn auf dieses Floe. Windows fragt einmal nach Administratorzustimmung.",
                "Mettez-le à jour vers ce Floe. Windows demande une fois l'accord d'un administrateur.",
                "Actualícelo a este Floe. Windows pide una vez la aprobación de un administrador.",
            ],
            M::HelperFailed => [
                "The input helper was not updated",
                "입력 도우미를 업데이트하지 못했습니다",
                "入力ヘルパーをアップデートできませんでした",
                "输入助手未能更新",
                "輸入助手未能更新",
                "Der Eingabehelfer wurde nicht aktualisiert",
                "L'assistant de saisie n'a pas été mis à jour",
                "El asistente de entrada no se actualizó",
            ],
            M::HelperNoFirewall => [
                "The input helper was updated, but Windows Firewall does not let it through",
                "입력 도우미를 업데이트했지만 Windows 방화벽에서 허용하지 못했습니다",
                "入力ヘルパーをアップデートしましたが、Windows ファイアウォールで許可できませんでした",
                "输入助手已更新，但未能在 Windows 防火墙中放行",
                "輸入助手已更新，但未能在 Windows 防火牆中放行",
                "Der Eingabehelfer wurde aktualisiert, aber die Windows-Firewall lässt ihn nicht durch",
                "L'assistant de saisie a été mis à jour, mais le pare-feu Windows ne le laisse pas passer",
                "El asistente de entrada se actualizó, pero el Firewall de Windows no lo deja pasar",
            ],
            M::NeedsAccess => [
                "Floe is waiting for Accessibility",
                "Floe가 손쉬운 사용 권한을 기다립니다",
                "Floe はアクセシビリティの許可を待っています",
                "Floe 正在等待辅助功能权限",
                "Floe 正在等待輔助使用權限",
                "Floe wartet auf Bedienungshilfen",
                "Floe attend l'autorisation Accessibilité",
                "Floe espera el permiso de Accesibilidad",
            ],
            M::NeedsAccessBody => [
                "Allow Floe under System Settings > Privacy & Security > Accessibility. It goes on by itself once allowed.",
                "시스템 설정 > 개인정보 보호 및 보안 > 손쉬운 사용에서 Floe를 허용하세요. 허용하면 저절로 이어서 동작합니다.",
                "システム設定 > プライバシーとセキュリティ > アクセシビリティで Floe を許可してください。許可すると自動で動き出します。",
                "请在“系统设置 > 隐私与安全性 > 辅助功能”中允许 Floe。允许后会自动继续运行。",
                "請在「系統設定 > 隱私權與安全性 > 輔助使用」中允許 Floe。允許後會自動繼續執行。",
                "Erlauben Sie Floe unter Systemeinstellungen > Datenschutz & Sicherheit > Bedienungshilfen. Danach läuft Floe von selbst weiter.",
                "Autorisez Floe dans Réglages Système > Confidentialité et sécurité > Accessibilité. Floe reprend tout seul une fois autorisé.",
                "Permita Floe en Ajustes del Sistema > Privacidad y seguridad > Accesibilidad. Continúa solo en cuanto lo permita.",
            ],
            M::ServerChanged => [
                "The server's identity changed: pair again",
                "서버의 신원이 바뀌었습니다(다시 짝 맺기 필요)",
                "サーバーの身元が変わりました(ペアリングし直してください)",
                "服务器的身份已更改(需要重新配对)",
                "伺服器的身分已變更(需要重新配對)",
                "Die Identität des Servers hat sich geändert: neu koppeln",
                "L'identité du serveur a changé : appairez à nouveau",
                "La identidad del servidor cambió: vuelva a emparejar",
            ],
            M::ServerChangedBody => [
                "Floe does not connect to it. If the server was set up again, copy the pairing string in its settings window and paste it here. If not, another computer may be answering in its place.",
                "Floe가 연결하지 않습니다. 서버를 다시 설치했다면 서버 설정 창의 페어링에서 복사해 여기에 붙여 넣으세요. 그렇지 않다면 다른 컴퓨터가 서버인 척하고 있을 수 있습니다.",
                "Floe は接続しません。サーバーを入れ直したなら、その設定画面のペアリングでコピーしてここに貼り付けてください。そうでなければ、ほかのコンピューターがサーバーになりすましている可能性があります。",
                "Floe 不会连接它。如果重新安装了服务器，请在服务器设置窗口的配对处复制，再粘贴到这里。否则，可能有别的电脑在冒充服务器。",
                "Floe 不會連線到它。如果重新安裝了伺服器，請在伺服器設定視窗的配對處複製，再貼到這裡。否則，可能有別的電腦在冒充伺服器。",
                "Floe verbindet sich nicht damit. Wurde der Server neu eingerichtet, kopieren Sie die Kopplung in seinem Einstellungsfenster und fügen Sie sie hier ein. Sonst antwortet vielleicht ein anderer Computer an seiner Stelle.",
                "Floe ne s'y connecte pas. Si le serveur a été réinstallé, copiez l'appairage dans sa fenêtre de réglages et collez-le ici. Sinon, un autre ordinateur répond peut-être à sa place.",
                "Floe no se conecta a él. Si el servidor se instaló de nuevo, copie el emparejamiento en su ventana de ajustes y péguelo aquí. Si no, puede que otro equipo responda en su lugar.",
            ],
            M::InputDropped => [
                "An administrator's window is in front: Floe cannot type there",
                "관리자 권한 창이 앞에 있어 Floe로 입력할 수 없습니다",
                "管理者権限のウィンドウが前面にあるため、Floe で入力できません",
                "管理员权限的窗口在最前面，Floe 无法在此输入",
                "系統管理員權限的視窗在最前面，Floe 無法在此輸入",
                "Ein Fenster mit Administratorrechten ist vorne: Floe kann dort nicht eingeben",
                "Une fenêtre administrateur est au premier plan : Floe ne peut pas y saisir",
                "Hay una ventana de administrador al frente: Floe no puede escribir en ella",
            ],
            M::InputDroppedBody => [
                "Windows keeps the server's mouse and keyboard out of windows run as administrator, such as installers and the Windows Security prompt. To reach them too, turn on \"Also on the lock screen and UAC prompts\" in Floe's settings.",
                "Windows는 설치 프로그램이나 Windows 보안 창처럼 관리자 권한으로 도는 창에 서버의 마우스와 키보드가 닿지 못하게 합니다. 이런 창도 조작하려면 Floe 설정에서 \"잠금 화면과 UAC 창에서도 조작\"을 켜세요.",
                "Windows は、インストーラーや Windows セキュリティの画面のように管理者権限で動くウィンドウに、サーバーのマウスとキーボードを届かせません。こうしたウィンドウも操作するには、Floe の設定で「ロック画面と UAC でも操作」をオンにしてください。",
                "Windows 不让服务器的鼠标和键盘作用于以管理员权限运行的窗口，例如安装程序和 Windows 安全中心窗口。要操作这些窗口，请在 Floe 设置中打开“也可操作锁屏和 UAC 窗口”。",
                "Windows 不讓伺服器的滑鼠和鍵盤作用於以系統管理員權限執行的視窗，例如安裝程式和 Windows 安全性視窗。要操作這些視窗，請在 Floe 設定中開啟「也可操作鎖定畫面和 UAC 視窗」。",
                "Windows lässt die Maus und Tastatur des Servers nicht in Fenster, die mit Administratorrechten laufen, etwa Installationsprogramme und die Windows-Sicherheitsabfrage. Um auch diese zu bedienen, schalten Sie in den Einstellungen von Floe \"Auch Sperrbildschirm und UAC-Abfragen bedienen\" ein.",
                "Windows empêche la souris et le clavier du serveur d'agir dans les fenêtres lancées en administrateur, comme les programmes d'installation et l'invite Sécurité Windows. Pour les atteindre aussi, activez « Aussi sur l'écran de verrouillage et les invites UAC » dans les réglages de Floe.",
                "Windows no deja que el ratón y el teclado del servidor lleguen a las ventanas que se ejecutan como administrador, como los instaladores y el aviso de Seguridad de Windows. Para llegar también a ellas, active \"También en la pantalla de bloqueo y los avisos de UAC\" en los ajustes de Floe.",
            ],
            M::CrossUnseen => [
                "An administrator's window is in front: the cursor cannot go to the other computer",
                "관리자 권한 창이 앞에 있어 커서를 다른 컴퓨터로 옮길 수 없습니다",
                "管理者権限のウィンドウが前面にあるため、カーソルを別のコンピューターへ移せません",
                "管理员权限的窗口在最前面，无法将光标移到另一台电脑",
                "系統管理員權限的視窗在最前面，無法將游標移到另一台電腦",
                "Ein Fenster mit Administratorrechten ist vorne: Der Mauszeiger kann nicht zum anderen Computer",
                "Une fenêtre administrateur est au premier plan : le curseur ne peut pas passer à l'autre ordinateur",
                "Hay una ventana de administrador al frente: el cursor no puede pasar al otro equipo",
            ],
            M::CrossUnseenBody => [
                "While a window run as administrator, such as Task Manager, is in front, Windows keeps the mouse and keyboard from Floe. Click another window, then move the cursor to the other computer again, or turn on \"Also while a window run as administrator is in front\" in Floe's settings.",
                "작업 관리자처럼 관리자 권한으로 도는 창이 앞에 있는 동안 Windows는 Floe가 마우스와 키보드를 보지 못하게 합니다. 다른 창을 클릭한 뒤 커서를 다시 다른 컴퓨터로 옮기거나, Floe 설정에서 \"관리자 권한 창이 앞에 있을 때도 조작\"을 켜세요.",
                "タスク マネージャーのように管理者権限で動くウィンドウが前面にある間、Windows は Floe にマウスとキーボードを見せません。ほかのウィンドウをクリックしてから、もう一度カーソルを別のコンピューターへ移すか、Floe の設定で「管理者として実行中のウィンドウが前面にあるときも操作」をオンにしてください。",
                "当任务管理器等以管理员权限运行的窗口在最前面时，Windows 不让 Floe 读取鼠标和键盘。请先点击其他窗口，再把光标移到另一台电脑；或在 Floe 设置中打开“以管理员身份运行的窗口在前台时也可操作”。",
                "當工作管理員等以系統管理員權限執行的視窗在最前面時，Windows 不讓 Floe 讀取滑鼠和鍵盤。請先按一下其他視窗，再把游標移到另一台電腦；或在 Floe 設定中開啟「以系統管理員身分執行的視窗在前景時也可操作」。",
                "Solange ein Fenster mit Administratorrechten wie der Task-Manager vorne ist, hält Windows Maus und Tastatur von Floe fern. Klicken Sie ein anderes Fenster an und bewegen Sie den Mauszeiger dann erneut zum anderen Computer, oder schalten Sie in den Floe-Einstellungen „Auch wenn ein Fenster mit Administratorrechten im Vordergrund ist“ ein.",
                "Tant qu'une fenêtre lancée en administrateur, comme le Gestionnaire des tâches, est au premier plan, Windows empêche Floe de lire la souris et le clavier. Cliquez sur une autre fenêtre, puis amenez de nouveau le curseur vers l'autre ordinateur, ou activez « Aussi quand une fenêtre lancée en administrateur est au premier plan » dans les réglages de Floe.",
                "Mientras una ventana que se ejecuta como administrador, como el Administrador de tareas, está al frente, Windows no deja que Floe lea el ratón y el teclado. Haga clic en otra ventana y vuelva a llevar el cursor al otro equipo, o active \"También cuando hay una ventana ejecutada como administrador al frente\" en los ajustes de Floe.",
            ],
            M::RemoteSession => [
                "Floe is paused while this computer is used remotely",
                "원격으로 접속돼 있어 Floe를 잠시 멈췄습니다",
                "リモート接続中のため Floe を一時停止しました",
                "正在远程连接，Floe 已暂停",
                "正在遠端連線，Floe 已暫停",
                "Floe pausiert, solange dieser Computer aus der Ferne benutzt wird",
                "Floe est en pause pendant que cet ordinateur est utilisé à distance",
                "Floe está en pausa mientras este equipo se usa de forma remota",
            ],
            M::RemoteSessionBody => [
                "While someone is connected to this computer by remote desktop or screen sharing, Floe does not pass the mouse and keyboard to or from other computers. It picks up again on its own once the remote connection ends.",
                "원격 데스크톱이나 화면 공유로 이 컴퓨터에 접속해 있는 동안에는 Floe가 다른 컴퓨터와 마우스·키보드를 주고받지 않습니다. 원격 접속이 끝나면 저절로 다시 이어집니다.",
                "リモート デスクトップや画面共有でこのコンピューターに接続している間、Floe はほかのコンピューターとマウスとキーボードをやり取りしません。リモート接続が終わると自動で再開します。",
                "通过远程桌面或屏幕共享连接到这台电脑期间，Floe 不会在这台电脑和其他电脑之间传递鼠标和键盘。远程连接结束后会自动恢复。",
                "透過遠端桌面或螢幕共用連線到這台電腦期間，Floe 不會在這台電腦與其他電腦之間傳遞滑鼠和鍵盤。遠端連線結束後會自動恢復。",
                "Solange jemand per Remotedesktop oder Bildschirmfreigabe mit diesem Computer verbunden ist, gibt Floe Maus und Tastatur weder an andere Computer weiter noch nimmt es sie von dort an. Sobald die Fernverbindung endet, geht es von selbst weiter.",
                "Tant que quelqu'un est connecté à cet ordinateur par bureau à distance ou partage d'écran, Floe ne transmet ni ne reçoit la souris et le clavier des autres ordinateurs. Il reprend tout seul dès que la connexion à distance se termine.",
                "Mientras alguien esté conectado a este equipo por escritorio remoto o pantalla compartida, Floe no pasa el ratón y el teclado a otros equipos ni los recibe de ellos. Se reanuda solo cuando termina la conexión remota.",
            ],
            M::TakenOver => [
                "Client {a} is now connected from another address",
                "클라이언트 {a}의 접속 주소가 바뀌었습니다",
                "クライアント {a} の接続元アドレスが変わりました",
                "客户端 {a} 的连接地址已变更",
                "用戶端 {a} 的連線位址已變更",
                "Client {a} ist jetzt von einer anderen Adresse verbunden",
                "Le client {a} est maintenant connecté depuis une autre adresse",
                "El cliente {a} está conectado ahora desde otra dirección",
            ],
            M::TakenOverBody => [
                "While {b} was connected as {a}, {k} connected with the same name. Floe closed the connection from {b} and now uses the one from {k}.",
                "{b}에서 {a}(으)로 접속해 있는 동안 {k}에서 같은 이름으로 접속했습니다. Floe는 {b}의 연결을 닫고 이제 {k}의 연결을 씁니다.",
                "{b} が {a} として接続している間に、{k} が同じ名前で接続しました。Floe は {b} の接続を閉じ、{k} の接続を使っています。",
                "{b} 以 {a} 的名称连接期间，{k} 用相同的名称连接了。Floe 已关闭来自 {b} 的连接，现在使用来自 {k} 的连接。",
                "{b} 以 {a} 的名稱連線期間，{k} 用相同的名稱連線了。Floe 已關閉來自 {b} 的連線，現在使用來自 {k} 的連線。",
                "Während {b} als {a} verbunden war, hat sich {k} mit demselben Namen verbunden. Floe hat die Verbindung von {b} geschlossen und verwendet jetzt die von {k}.",
                "Alors que {b} était connecté sous le nom {a}, {k} s'est connecté avec le même nom. Floe a fermé la connexion depuis {b} et utilise maintenant celle depuis {k}.",
                "Mientras {b} estaba conectado como {a}, {k} se conectó con el mismo nombre. Floe cerró la conexión desde {b} y ahora usa la de {k}.",
            ],
            M::PushedOut => [
                "Client {a} took the place of client {n}",
                "클라이언트 {n}의 자리에 {a}(이)가 들어왔습니다",
                "クライアント {n} の位置にクライアント {a} が入りました",
                "客户端 {a} 取代了客户端 {n} 的位置",
                "用戶端 {a} 取代了用戶端 {n} 的位置",
                "Client {a} hat den Platz von Client {n} übernommen",
                "Le client {a} a pris la place du client {n}",
                "El cliente {a} ocupó el lugar del cliente {n}",
            ],
            M::PushedOutBody => [
                "While {n} was connected from {b}, {a} connected from {k}. The screen layout has one place for both, so Floe closed the connection of {n} and now uses the one of {a}.",
                "{b}에서 {n}(으)로 접속해 있는 동안 {k}에서 {a}(으)로 접속했습니다. 화면 배치에서 두 컴퓨터의 자리가 같아, Floe는 {n}의 연결을 닫고 이제 {a}의 연결을 씁니다.",
                "{n} が {b} から接続している間に、{a} が {k} から接続しました。画面の配置では両方が同じ位置になるため、Floe は {n} の接続を閉じ、{a} の接続を使っています。",
                "{n} 从 {b} 连接期间，{a} 从 {k} 连接了。两者在屏幕布局中是同一个位置，因此 Floe 已关闭 {n} 的连接，现在使用 {a} 的连接。",
                "{n} 從 {b} 連線期間，{a} 從 {k} 連線了。兩者在螢幕配置中是同一個位置，因此 Floe 已關閉 {n} 的連線，現在使用 {a} 的連線。",
                "Während {n} von {b} verbunden war, hat sich {a} von {k} verbunden. In der Bildschirmanordnung gibt es für beide nur einen Platz. Floe hat deshalb die Verbindung von {n} geschlossen und verwendet jetzt die von {a}.",
                "Alors que {n} était connecté depuis {b}, {a} s'est connecté depuis {k}. La disposition des écrans n'a qu'une place pour les deux : Floe a donc fermé la connexion de {n} et utilise maintenant celle de {a}.",
                "Mientras {n} estaba conectado desde {b}, {a} se conectó desde {k}. La disposición de pantallas tiene un solo lugar para los dos, así que Floe cerró la conexión de {n} y ahora usa la de {a}.",
            ],
            M::NotSent => [
                "Files not sent",
                "파일을 보내지 않았습니다",
                "ファイルを送信しませんでした",
                "文件未发送",
                "檔案未傳送",
                "Dateien nicht gesendet",
                "Fichiers non envoyés",
                "Archivos no enviados",
            ],
            M::Receiving => [
                "Receiving files",
                "파일 받는 중",
                "ファイルを受信中",
                "正在接收文件",
                "正在接收檔案",
                "Dateien werden empfangen",
                "Réception de fichiers",
                "Recibiendo archivos",
            ],
            M::Received => [
                "Files received",
                "파일을 받았습니다",
                "ファイルを受信しました",
                "文件已接收",
                "檔案已接收",
                "Dateien empfangen",
                "Fichiers reçus",
                "Archivos recibidos",
            ],
            M::NotReceived => [
                "Files not received",
                "파일을 받지 못했습니다",
                "ファイルを受信できませんでした",
                "文件未接收",
                "檔案未接收",
                "Dateien nicht empfangen",
                "Fichiers non reçus",
                "Archivos no recibidos",
            ],
            M::DragCalledOff => [
                "Drag called off",
                "끌어 놓기를 취소했습니다",
                "ドラッグを取り消しました",
                "拖放已取消",
                "拖放已取消",
                "Ziehen abgebrochen",
                "Glisser-déposer annulé",
                "Arrastre cancelado",
            ],
            M::Progress => [
                "{a}, {b}: {n}%",
                "{a}, {b}: {n}%",
                "{a}、{b}: {n}%",
                "{a}，{b}：{n}%",
                "{a}，{b}：{n}%",
                "{a}, {b}: {n} %",
                "{a}, {b} : {n} %",
                "{a}, {b}: {n} %",
            ],
            M::Amount => [
                "{a}, {b}",
                "{a}, {b}",
                "{a}、{b}",
                "{a}，{b}",
                "{a}，{b}",
                "{a}, {b}",
                "{a}, {b}",
                "{a}, {b}",
            ],
            M::ReceivedBody => [
                "{a}, {b}. Paste with {k} or in a file manager.",
                "{a}, {b}. {k} 또는 파일 관리자에서 붙여 넣으세요.",
                "{a}、{b}。{k} かファイルマネージャーで貼り付けてください。",
                "{a}，{b}。按 {k} 或在文件管理器中粘贴。",
                "{a}，{b}。按 {k} 或在檔案管理員中貼上。",
                "{a}, {b}. Mit {k} oder im Dateimanager einfügen.",
                "{a}, {b}. Collez avec {k} ou dans un gestionnaire de fichiers.",
                "{a}, {b}. Pega con {k} o en un gestor de archivos.",
            ],
            M::PastedBody => [
                "{a}, {b}. Pasted where you pasted them.",
                "{a}, {b}. 붙여 넣은 곳에 들어갔습니다.",
                "{a}、{b}。貼り付けた場所に入りました。",
                "{a}，{b}。已粘贴到粘贴的位置。",
                "{a}，{b}。已貼上到貼上的位置。",
                "{a}, {b}. Dort eingefügt, wo Sie sie eingefügt haben.",
                "{a}, {b}. Collés là où vous les avez collés.",
                "{a}, {b}. Pegados donde los pegó.",
            ],
            M::ItemOne => [
                "1 item",
                "항목 1개",
                "1 項目",
                "1 项",
                "1 項",
                "1 Element",
                "1 élément",
                "1 elemento",
            ],
            M::ItemMany => [
                "{n} items",
                "항목 {n}개",
                "{n} 項目",
                "{n} 项",
                "{n} 項",
                "{n} Elemente",
                "{n} éléments",
                "{n} elementos",
            ],
            M::TooMany => [
                "More than {n} files and folders in one copy.",
                "한 번에 복사할 수 있는 파일과 폴더 {n}개를 넘습니다.",
                "1 回のコピーの上限 {n} 個のファイルとフォルダーを超えています。",
                "一次复制的文件和文件夹超过了 {n} 个。",
                "一次複製的檔案和資料夾超過了 {n} 個。",
                "Mehr als {n} Dateien und Ordner in einer Kopie.",
                "Plus de {n} fichiers et dossiers dans une copie.",
                "Más de {n} archivos y carpetas en una copia.",
            ],
            M::ListTooLarge => [
                "The names of the files and folders in one copy add up to more than {a}.",
                "한 번에 복사하는 파일과 폴더 이름의 합이 {a}를 넘습니다.",
                "1 回のコピーのファイル名とフォルダー名の合計が {a} を超えています。",
                "一次复制的文件和文件夹名称合计超过了 {a}。",
                "一次複製的檔案和資料夾名稱合計超過了 {a}。",
                "Die Namen der Dateien und Ordner einer Kopie sind zusammen länger als {a}.",
                "Les noms des fichiers et dossiers d'une copie dépassent {a} au total.",
                "Los nombres de los archivos y carpetas de una copia superan {a} en total.",
            ],
            M::Renamed => [
                "Some file names were changed",
                "일부 파일 이름을 바꿨습니다",
                "一部のファイル名を変更しました",
                "部分文件名已更改",
                "部分檔案名稱已變更",
                "Einige Dateinamen wurden geändert",
                "Certains noms de fichiers ont été modifiés",
                "Se cambiaron algunos nombres de archivo",
            ],
            M::RenamedOne => [
                "1 item was renamed to fit the computer receiving it.",
                "받는 컴퓨터에 맞게 항목 1개의 이름을 바꿨습니다.",
                "受け取るコンピューターに合わせて 1 項目の名前を変更しました。",
                "为适应接收的计算机，已重命名 1 项。",
                "為配合接收的電腦，已重新命名 1 項。",
                "1 Element wurde für den empfangenden Computer umbenannt.",
                "1 élément a été renommé pour l'ordinateur qui le reçoit.",
                "Se renombró 1 elemento para el equipo que lo recibe.",
            ],
            M::RenamedBody => [
                "{n} items were renamed to fit the computer receiving them.",
                "받는 컴퓨터에 맞게 항목 {n}개의 이름을 바꿨습니다.",
                "受け取るコンピューターに合わせて {n} 項目の名前を変更しました。",
                "为适应接收的计算机，已重命名 {n} 项。",
                "為配合接收的電腦，已重新命名 {n} 項。",
                "{n} Elemente wurden für den empfangenden Computer umbenannt.",
                "{n} éléments ont été renommés pour l'ordinateur qui les reçoit.",
                "Se renombraron {n} elementos para el equipo que los recibe.",
            ],
            M::LeftOutOne => [
                "1 item was left out: its name is too long to send.",
                "이름이 너무 길어 보낼 수 없는 항목 1개는 뺐습니다.",
                "名前が長すぎて送れない 1 項目を除きました。",
                "有 1 项名称过长，无法发送，已略过。",
                "有 1 項名稱過長，無法傳送，已略過。",
                "1 Element wurde ausgelassen: Sein Name ist zu lang zum Senden.",
                "1 élément a été omis : son nom est trop long pour être envoyé.",
                "Se omitió 1 elemento: su nombre es demasiado largo para enviarlo.",
            ],
            M::LeftOutBody => [
                "{n} items were left out: their names are too long to send.",
                "이름이 너무 길어 보낼 수 없는 항목 {n}개는 뺐습니다.",
                "名前が長すぎて送れない {n} 項目を除きました。",
                "有 {n} 项名称过长，无法发送，已略过。",
                "有 {n} 項名稱過長，無法傳送，已略過。",
                "{n} Elemente wurden ausgelassen: Ihre Namen sind zu lang zum Senden.",
                "{n} éléments ont été omis : leurs noms sont trop longs pour être envoyés.",
                "Se omitieron {n} elementos: sus nombres son demasiado largos para enviarlos.",
            ],
            M::PictureNotSent => [
                "The copied picture was not sent",
                "복사한 그림을 보내지 않았습니다",
                "コピーした画像を送信しませんでした",
                "复制的图片未发送",
                "複製的圖片未傳送",
                "Das kopierte Bild wurde nicht gesendet",
                "L'image copiée n'a pas été envoyée",
                "La imagen copiada no se envió",
            ],
            M::FormattingNotSent => [
                "The copied text was sent without its formatting",
                "복사한 글을 서식 없이 보냈습니다",
                "コピーしたテキストを書式なしで送信しました",
                "复制的文本已发送，但不含格式",
                "複製的文字已傳送，但不含格式",
                "Der kopierte Text wurde ohne Formatierung gesendet",
                "Le texte copié a été envoyé sans sa mise en forme",
                "El texto copiado se envió sin su formato",
            ],
            M::CopyNotSent => [
                "The copy was not sent",
                "복사한 내용을 보내지 않았습니다",
                "コピーした内容を送信しませんでした",
                "复制的内容未发送",
                "複製的內容未傳送",
                "Die Kopie wurde nicht gesendet",
                "La copie n'a pas été envoyée",
                "La copia no se envió",
            ],
            M::CopyMax => [
                "It is too large: other than files, one copy can hold up to {a}.",
                "너무 큽니다. 파일이 아닌 것은 한 번에 {a}까지 보낼 수 있습니다.",
                "大きすぎます。ファイル以外は 1 回のコピーで {a} まで送信できます。",
                "内容过大：除文件外，一次复制最多可发送 {a}。",
                "內容過大：除檔案外，一次複製最多可傳送 {a}。",
                "Zu groß: Außer Dateien fasst eine Kopie höchstens {a}.",
                "Trop volumineux : hors fichiers, une copie peut contenir jusqu'à {a}.",
                "Es demasiado grande: salvo archivos, una copia admite hasta {a}.",
            ],
            M::NoSpace => [
                "Not enough disk space: needs {a}, {b} free.",
                "디스크 공간이 부족합니다: {a} 필요, {b} 남음.",
                "ディスクの空きが足りません: {a} 必要、空き {b}。",
                "磁盘空间不足：需要 {a}，可用 {b}。",
                "磁碟空間不足：需要 {a}，可用 {b}。",
                "Nicht genug Speicherplatz: {a} nötig, {b} frei.",
                "Pas assez d'espace disque : {a} nécessaires, {b} libres.",
                "No hay espacio suficiente en el disco: se necesitan {a}, hay {b} libres.",
            ],
            M::OverLimit => [
                "{a} is over the limit of {b} (max_copy_size).",
                "{a}로 한도 {b}(max_copy_size)를 넘습니다.",
                "{a} は上限の {b} (max_copy_size) を超えています。",
                "{a} 超过了 {b} 的上限（max_copy_size）。",
                "{a} 超過了 {b} 的上限（max_copy_size）。",
                "{a} ist über der Grenze von {b} (max_copy_size).",
                "{a} dépasse la limite de {b} (max_copy_size).",
                "{a} supera el límite de {b} (max_copy_size).",
            ],
            M::NoChannel => [
                "No file connection to the other computer.",
                "상대 컴퓨터와 파일 연결이 없습니다.",
                "相手のコンピューターとのファイル接続がありません。",
                "与另一台电脑之间没有文件连接。",
                "與另一台電腦之間沒有檔案連線。",
                "Keine Dateiverbindung zum anderen Computer.",
                "Aucune connexion de fichiers avec l'autre ordinateur.",
                "No hay conexión de archivos con el otro equipo.",
            ],
            M::NoClipboard => [
                "Floe cannot use the clipboard on this computer, so files copied on the other computer cannot be pasted here.",
                "이 컴퓨터에서는 Floe가 클립보드를 쓸 수 없어, 다른 컴퓨터에서 복사한 파일을 여기에 붙여 넣을 수 없습니다.",
                "このコンピューターでは Floe がクリップボードを使えないため、ほかのコンピューターでコピーしたファイルをここに貼り付けられません。",
                "Floe 无法使用这台电脑的剪贴板，因此无法在这里粘贴在另一台电脑上复制的文件。",
                "Floe 無法使用這台電腦的剪貼簿，因此無法在這裡貼上在另一台電腦上複製的檔案。",
                "Floe kann die Zwischenablage auf diesem Computer nicht nutzen, daher lassen sich auf dem anderen Computer kopierte Dateien hier nicht einfügen.",
                "Floe ne peut pas utiliser le presse-papiers de cet ordinateur : les fichiers copiés sur l'autre ordinateur ne peuvent donc pas être collés ici.",
                "Floe no puede usar el portapapeles de este equipo, así que los archivos copiados en el otro equipo no se pueden pegar aquí.",
            ],
            M::Checksum => [
                "The SHA-256 checksum did not match.",
                "SHA-256 체크섬이 맞지 않습니다.",
                "SHA-256 チェックサムが一致しませんでした。",
                "SHA-256 校验和不匹配。",
                "SHA-256 總和檢查碼不符。",
                "Die SHA-256-Prüfsumme stimmte nicht.",
                "La somme de contrôle SHA-256 ne correspond pas.",
                "La suma de comprobación SHA-256 no coincide.",
            ],
            M::Lost => [
                "The connection was lost.",
                "연결이 끊겼습니다.",
                "接続が切れました。",
                "连接已断开。",
                "連線已中斷。",
                "Die Verbindung wurde getrennt.",
                "La connexion a été perdue.",
                "Se perdió la conexión.",
            ],
            M::Damaged => [
                "The data arrived damaged on the network, so the copy stopped. Check the connection between the two computers (network driver, VPN).",
                "네트워크에서 데이터가 손상되어 복사를 멈췄습니다. 두 컴퓨터 사이 연결(네트워크 드라이버, VPN)을 확인하세요.",
                "ネットワーク上でデータが壊れたため、コピーを止めました。2 台の間の接続(ネットワーク ドライバー、VPN)を確認してください。",
                "数据在网络上传输时损坏,复制已停止。请检查两台电脑之间的连接(网卡驱动、VPN)。",
                "資料在網路上傳輸時損壞,已停止複製。請檢查兩台電腦之間的連線(網路驅動程式、VPN)。",
                "Die Daten kamen im Netzwerk beschädigt an, die Kopie wurde angehalten. Prüfen Sie die Verbindung zwischen den beiden Computern (Netzwerktreiber, VPN).",
                "Les données sont arrivées abîmées par le réseau : la copie s'est arrêtée. Vérifiez la connexion entre les deux ordinateurs (pilote réseau, VPN).",
                "Los datos llegaron dañados por la red, así que la copia se detuvo. Revise la conexión entre los dos equipos (controlador de red, VPN).",
            ],
            M::Timeout => [
                "No part of the files came for {n} s.",
                "{n}초 동안 파일이 한 조각도 오지 않았습니다.",
                "{n} 秒間、ファイルのデータが少しも届きませんでした。",
                "{n} 秒内没有收到任何文件数据。",
                "{n} 秒內沒有收到任何檔案資料。",
                "{n} s lang kam kein Teil der Dateien an.",
                "Aucune partie des fichiers n'est arrivée pendant {n} s.",
                "No llegó ninguna parte de los archivos durante {n} s.",
            ],
            M::Cancel => [
                "Cancel",
                "취소",
                "キャンセル",
                "取消",
                "取消",
                "Abbrechen",
                "Annuler",
                "Cancelar",
            ],
            M::Quit => [
                "Floe was quit on this computer.",
                "이 컴퓨터에서 Floe를 종료했습니다.",
                "このコンピューターで Floe を終了しました。",
                "已在这台电脑上退出 Floe。",
                "已在這台電腦上結束 Floe。",
                "Floe wurde auf diesem Computer beendet.",
                "Floe a été quitté sur cet ordinateur.",
                "Floe se cerró en este equipo.",
            ],
            M::ItemsInOne => [
                "1 of {n} items in",
                "항목 {n}개 중 1개 받음",
                "{n} 項目中 1 項目を受信済み",
                "已接收 1/{n} 项",
                "已接收 1/{n} 項",
                "1 von {n} Elementen empfangen",
                "1 élément reçu sur {n}",
                "1 de {n} elementos recibidos",
            ],
            M::ItemsIn => [
                "{k} of {n} items in",
                "항목 {n}개 중 {k}개 받음",
                "{n} 項目中 {k} 項目を受信済み",
                "已接收 {k}/{n} 项",
                "已接收 {k}/{n} 項",
                "{k} von {n} Elementen empfangen",
                "{k} éléments reçus sur {n}",
                "{k} de {n} elementos recibidos",
            ],
            M::SizeOf => [
                "{a} of {b}",
                "{b} 중 {a}",
                "{a} / {b}",
                "{a} / {b}",
                "{a} / {b}",
                "{a} von {b}",
                "{a} sur {b}",
                "{a} de {b}",
            ],
            M::Times => [
                "{n} copies: {a}",
                "복사 {n}개: {a}",
                "コピー {n} 件: {a}",
                "{n} 次复制：{a}",
                "{n} 次複製：{a}",
                "{n} Kopien: {a}",
                "{n} copies : {a}",
                "{n} copias: {a}",
            ],
            M::CalledOff => [
                "Called off.",
                "취소되었습니다.",
                "取り消されました。",
                "已取消。",
                "已取消。",
                "Abgebrochen.",
                "Annulé.",
                "Cancelado.",
            ],
        }
    }

    fn text(self, lang: Lang) -> &'static str {
        let i = Lang::ALL.iter().position(|l| *l == lang).unwrap_or(0);
        self.all()[i]
    }
}

/// `template` with each placeholder replaced; what looks like one in what
/// takes its place is left as it is.
fn fill(template: &str, with: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(c) = rest.chars().next() {
        let len = match with.iter().find(|(k, _)| rest.starts_with(k)) {
            Some((k, v)) => {
                out.push_str(v);
                k.len()
            }
            None => {
                out.push(c);
                c.len_utf8()
            }
        };
        rest = &rest[len..];
    }
    out
}

fn items_text(n: usize, lang: Lang) -> String {
    counted(n, M::ItemOne, M::ItemMany, lang)
}

/// `one` for 1, else `many` with `{n}` filled in.
fn counted(n: usize, one: M, many: M, lang: Lang) -> String {
    if n == 1 {
        one.text(lang).to_owned()
    } else {
        fill(many.text(lang), &[("{n}", &n.to_string())])
    }
}

/// The paste key as the keyboard says it.
fn paste_key(lang: Lang) -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘V"
    } else if lang == Lang::De {
        "Strg+V"
    } else {
        "Ctrl+V"
    }
}

/// Why, for the user. What the system said stays as it said it.
pub fn reason_text(why: &Reason, lang: Lang) -> String {
    let t = |m: M| m.text(lang).to_owned();
    match why {
        Reason::TooMany => fill(M::TooMany.text(lang), &[("{n}", &MAX_ENTRIES.to_string())]),
        Reason::ListTooLarge => fill(
            M::ListTooLarge.text(lang),
            &[("{a}", &size_text(OFFER_MAX as u64))],
        ),
        Reason::NoSpace { needs, free } => fill(
            M::NoSpace.text(lang),
            &[("{a}", &size_text(*needs)), ("{b}", &size_text(*free))],
        ),
        Reason::OverLimit { size, limit } => fill(
            M::OverLimit.text(lang),
            &[("{a}", &size_text(*size)), ("{b}", &size_text(*limit))],
        ),
        Reason::NoChannel => t(M::NoChannel),
        Reason::NoClipboard => t(M::NoClipboard),
        Reason::Checksum => t(M::Checksum),
        Reason::ConnectionLost => t(M::Lost),
        Reason::Damaged => t(M::Damaged),
        Reason::Timeout { secs } => fill(M::Timeout.text(lang), &[("{n}", &secs.to_string())]),
        Reason::Quit => t(M::Quit),
        Reason::CalledOff => t(M::CalledOff),
        Reason::CopiesAtOnce
        | Reason::EntriesAtOnce
        | Reason::NamesAtOnce
        | Reason::NothingToSend
        | Reason::AdminInFront
        | Reason::Failed(_) => crate::error_text::copy_reason(why, lang),
    }
}

/// The copy whose notification `s` has a button to call it off: the
/// progress of a copy coming in.
#[cfg(any(target_os = "linux", windows, target_os = "macos", test))]
pub fn cancel_of(s: &Show) -> Option<u64> {
    match s {
        Show::Note {
            kind: Kind::Progress(_),
            copy,
            ..
        } => *copy,
        _ => None,
    }
}

/// What the cancel button of copy `id` hands back when pressed.
#[cfg(any(target_os = "linux", windows, target_os = "macos", test))]
pub fn cancel_arg(id: u64) -> String {
    format!("{CANCEL}{id:016x}")
}

/// The copy a pressed button's `arg` calls off, if it is a cancel button
/// ([`cancel_arg`]).
#[cfg(any(target_os = "linux", windows, target_os = "macos", test))]
pub fn cancel_id(arg: &str) -> Option<u64> {
    let hex = arg.strip_prefix(CANCEL)?;
    if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

#[cfg(any(target_os = "linux", windows, target_os = "macos", test))]
const CANCEL: &str = "floe-cancel-";

/// What the cancel button of the notification of copy `id` (its
/// [`Show::Note`]'s `copy`) does: calls off the copies it stands for.
pub type OnCancel = std::sync::Arc<dyn Fn(u64) + Send + Sync>;

/// What the notification thread is told.
enum Msg {
    Notice(Notice),
    Settings {
        on: bool,
        lang: Lang,
    },
    Permission,
    Version(proto::status::Mismatch),
    ServerChanged,
    InputDropped,
    CrossUnseen,
    RemoteSession,
    TakenOver(server::Takeover),
    /// A notification about updates.
    Update(UpdateNote),
    /// A notification about updates; whether it was shown is told on the
    /// sender.
    UpdateShown(UpdateNote, Sender<bool>),
    /// A note of its own (title, text), told on the sender once shown.
    #[cfg_attr(windows, allow(dead_code))]
    Said(String, String, Sender<()>),
    /// The cancel button of copy `id`'s notification was pressed.
    Cancel(u64),
}

static TO_THREAD: Mutex<Option<Sender<Msg>>> = Mutex::new(None);

/// What the button of a notification about updates does ([`on_offer`]).
type OnOffer = std::sync::Arc<dyn Fn(Offer) + Send + Sync>;
static ON_OFFER: std::sync::OnceLock<OnOffer> = std::sync::OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts the notification thread and makes it the reporter of the file
/// copy; once per process.
pub fn start() {
    let mut slot = lock(&TO_THREAD);
    if slot.is_some() {
        return;
    }
    let (tx, rx) = mpsc::channel();
    // Through the thread, which knows the copies the notification stands
    // for.
    let pressed = tx.clone();
    let on_cancel: OnCancel = std::sync::Arc::new(move |id| {
        let _ = pressed.send(Msg::Cancel(id));
    });
    let spawned = thread::Builder::new()
        .name("notify".into())
        .spawn(move || run(rx, backend::open(on_cancel), clip::files::cancel_copy));
    if let Err(e) = spawned {
        eprintln!("floe: no notifications: {e}");
        return;
    }
    let to = tx.clone();
    clip::files::report_to(Some(std::sync::Arc::new(move |n: &Notice| {
        let _ = to.send(Msg::Notice(n.clone()));
    })));
    *slot = Some(tx);
}

/// Reads the settings file again: `notify`, the language,
/// `max_copy_size` for copies received from now on, and
/// `swap_control_command` and `reverse_wheel` for the keys and wheel moves
/// a client posts from now on, and how the cursor goes from a server to the
/// other screens.
pub fn apply_settings() {
    let cfg = crate::config::path()
        .and_then(|p| crate::config::load_keeping_secret(&p).ok())
        .map(|(c, _)| c)
        .unwrap_or_default();
    clip::files::space::set_max_copy(cfg.max_copy_size);
    client::set_swap_control_command(cfg.swap_control_command.unwrap_or(false));
    client::set_reverse_wheel(cfg.reverse_wheel.unwrap_or(false));
    server::set_crossing(cfg.crossing());
    let lang = cfg
        .language
        .as_deref()
        .and_then(Lang::from_code)
        .unwrap_or_else(crate::i18n::detect);
    let on = cfg.notify.unwrap_or(true);
    if let Some(tx) = lock(&TO_THREAD).as_ref() {
        let _ = tx.send(Msg::Settings { on, lang });
    }
}

/// Says that the server or client waits for the Accessibility permission,
/// whatever `notify` is: without the permission it does nothing at all.
pub fn permission_missing() {
    if let Some(tx) = lock(&TO_THREAD).as_ref() {
        let _ = tx.send(Msg::Permission);
    }
}

/// Says that the other side runs a Floe of another protocol version,
/// whatever `notify` is: nothing gets through until one is updated.
pub fn version_mismatch(m: proto::status::Mismatch) {
    if let Some(tx) = lock(&TO_THREAD).as_ref() {
        let _ = tx.send(Msg::Version(m));
    }
}

/// Says that the client's server proved another key than the one it was
/// paired with, whatever `notify` is: the client does not connect until it
/// is paired again.
pub fn server_changed() {
    if let Some(tx) = lock(&TO_THREAD).as_ref() {
        let _ = tx.send(Msg::ServerChanged);
    }
}

/// Says that a window above the user's integrity level drops the input
/// injected on this Windows client and how to reach it, whatever `notify`
/// is: the input stops with nothing else to say why.
pub fn input_dropped() {
    if let Some(tx) = lock(&TO_THREAD).as_ref() {
        let _ = tx.send(Msg::InputDropped);
    }
}

/// Says that a window above the user's integrity level in front keeps the
/// mouse from this Windows server, so the cursor does not go over to the
/// client at the border, whatever `notify` is: nothing else says why.
pub fn cross_unseen() {
    if let Some(tx) = lock(&TO_THREAD).as_ref() {
        let _ = tx.send(Msg::CrossUnseen);
    }
}

/// Says that this computer's session is used from another computer, so
/// Floe moves no input to or from other computers until that ends,
/// whatever `notify` is: nothing else says why.
pub fn remote_session() {
    if let Some(tx) = lock(&TO_THREAD).as_ref() {
        let _ = tx.send(Msg::RemoteSession);
    }
}

/// Says that a client's connection was closed for one of the same name
/// from another address, whatever `notify` is: the cursor goes to that
/// computer from now on.
pub fn taken_over(t: server::Takeover) {
    if let Some(tx) = lock(&TO_THREAD).as_ref() {
        let _ = tx.send(Msg::TakenOver(t));
    }
}

/// Tells of updates ([`UpdateNote`]), whatever `notify` is: the settings
/// turn off looking for them, and what that finds, with `update_check`.
pub fn update(n: UpdateNote) {
    if let Some(tx) = lock(&TO_THREAD).as_ref() {
        let _ = tx.send(Msg::Update(n));
    }
}

/// Says that Floe was updated to `version`, whatever `notify` and
/// `update_check` are: it is what came of an update the user asked for.
/// Waits until it is shown; false when it could not be (no notification
/// service yet, say).
pub fn updated(version: String) -> bool {
    let (done, shown) = mpsc::channel();
    let Some(tx) = lock(&TO_THREAD).clone() else {
        return false;
    };
    tx.send(Msg::UpdateShown(UpdateNote::Updated(version), done))
        .is_ok()
        && shown.recv().unwrap_or(false)
}

/// The text of the tray's entry that updates to Floe `version`, in `lang`.
pub fn update_entry(version: &str, lang: Lang) -> String {
    fill(M::UpdateTo.text(lang), &[("{a}", version)])
}

/// Has the button of a notification about updates call `f` with its
/// offer; once per process.
pub fn on_offer(f: impl Fn(Offer) + Send + Sync + 'static) {
    let _ = ON_OFFER.set(std::sync::Arc::new(f));
}

/// The button of a notification about updates offering `o` was pressed.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn offer_pressed(o: Offer) {
    eprintln!("floe: {} pressed", o.arg());
    match ON_OFFER.get() {
        Some(f) => f(o),
        None => tray::open_info(),
    }
}

/// Longest wait for a notification told just before the process ends to
/// be shown.
#[cfg(not(windows))]
const SHOWN_WAIT: Duration = Duration::from_secs(5);

/// Says that a window of Floe could not open (`title`, `body`), whatever
/// `notify` is, and waits a moment at most for it to be shown: the process
/// ends next. On Windows a message box says it instead.
#[cfg(not(windows))]
pub fn window_not_opened(title: String, body: String) {
    start();
    let (done, shown) = mpsc::channel();
    let Some(tx) = lock(&TO_THREAD).clone() else {
        return;
    };
    if tx.send(Msg::Said(title, body, done)).is_ok() {
        let _ = shown.recv_timeout(SHOWN_WAIT);
    }
}

/// Shows notifications on one system.
pub trait Backend {
    /// Shows `s`; with a button reading `cancel` where the system can show
    /// one and [`cancel_of`] says so.
    fn show(&mut self, s: &Show, cancel: &str);

    /// How often the progress of a copy is shown.
    fn pace(&self) -> Pace {
        PACE
    }

    /// Shows a notification about updates, with its button where the
    /// system can show one; in place of the one before with the same
    /// button, if any. Without one here, a note. False when it was not
    /// shown and may be later.
    fn offer(&mut self, o: &Offered) -> bool {
        self.show(&plain(o), "");
        true
    }
}

/// `o` as a note without its button.
#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
fn plain(o: &Offered) -> Show {
    Show::Note {
        title: o.title.clone(),
        body: o.body.clone(),
        kind: Kind::Done,
        copy: None,
        amount: String::new(),
        group: None,
    }
}

/// Shows what `rx` brings through `backend`; `cancel` calls a copy coming in
/// off.
fn run(rx: Receiver<Msg>, mut backend: Box<dyn Backend>, cancel: impl Fn(u64)) {
    let mut planner = Planner::new(crate::i18n::detect(), backend.pace());
    let mut on = true;
    loop {
        // Woken when a count of failures is due as well.
        let m = match planner.due() {
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(m) => Some(m),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            },
        };
        match m {
            None => {}
            Some(Msg::Settings { on: o, lang }) => {
                on = o;
                planner.set_lang(lang);
                if !on && let Some(s) = planner.turned_off() {
                    backend.show(&s, planner.cancel_text());
                }
            }
            Some(Msg::Notice(n)) if on => {
                if let Some(s) = planner.plan(&n, Instant::now()) {
                    backend.show(&s, planner.cancel_text());
                }
                for s in planner.queued() {
                    backend.show(&s, planner.cancel_text());
                }
            }
            Some(Msg::Notice(_)) => {}
            Some(Msg::Permission) => backend.show(&planner.permission(), planner.cancel_text()),
            Some(Msg::Version(m)) => backend.show(&planner.version(&m), planner.cancel_text()),
            Some(Msg::ServerChanged) => {
                backend.show(&planner.server_changed(), planner.cancel_text())
            }
            Some(Msg::InputDropped) => {
                backend.show(&planner.input_dropped(), planner.cancel_text())
            }
            Some(Msg::CrossUnseen) => backend.show(&planner.cross_unseen(), planner.cancel_text()),
            Some(Msg::RemoteSession) => {
                backend.show(&planner.remote_session(), planner.cancel_text())
            }
            Some(Msg::TakenOver(t)) => backend.show(&planner.taken_over(&t), planner.cancel_text()),
            Some(Msg::Update(n)) => {
                backend.offer(&planner.update_note(&n));
            }
            Some(Msg::UpdateShown(n, done)) => {
                let _ = done.send(backend.offer(&planner.update_note(&n)));
            }
            Some(Msg::Said(title, body, done)) => {
                let s = Show::Note {
                    title,
                    body,
                    kind: Kind::Failed,
                    copy: None,
                    amount: String::new(),
                    group: None,
                };
                backend.show(&s, planner.cancel_text());
                let _ = done.send(());
            }
            Some(Msg::Cancel(id)) => {
                for copy in planner.called_off(id) {
                    cancel(copy);
                }
            }
        }
        for s in planner.recount(Instant::now()) {
            if on {
                backend.show(&s, planner.cancel_text());
            }
        }
    }
}

/// What a backend that shows one notification per copy does.
#[cfg(any(windows, target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    /// Shows a new notification, for this copy if any.
    New(Option<u64>),
    /// Updates the progress of this copy's notification in place.
    Update(u64),
    /// Shows the end of this copy in place of its progress.
    Replace(u64),
    /// Takes this copy's notification away.
    Remove(u64),
    /// Shows the count of `group`'s failures in place of the text of the
    /// note that began them.
    Again(Group),
}

/// The copy whose progress is on screen, for a backend that shows one
/// notification per copy.
#[cfg(any(windows, target_os = "macos", test))]
#[derive(Debug, Default)]
pub struct OnScreen(Option<u64>);

#[cfg(any(windows, target_os = "macos", test))]
impl OnScreen {
    /// What to do to show `s`. `in_place`: a notification can be updated
    /// and replaced (Windows toasts), so a copy's progress is updated and
    /// its end takes the progress's place. Otherwise each one is new and
    /// stays in the notification list (macOS banners, Windows balloons): a
    /// copy's progress is shown once, at its start, and its end once more.
    pub fn calls(&mut self, s: &Show, in_place: bool) -> Vec<Call> {
        match s {
            Show::Close => self.0.take().map(Call::Remove).into_iter().collect(),
            Show::Again { group, .. } => vec![Call::Again(*group)],
            Show::Note {
                kind: Kind::Progress(_),
                copy: Some(c),
                ..
            } if self.0 == Some(*c) => {
                if in_place {
                    vec![Call::Update(*c)]
                } else {
                    Vec::new()
                }
            }
            Show::Note {
                kind: Kind::Progress(_),
                copy,
                ..
            } => {
                let mut out = Vec::new();
                // A copy that went without its end shown: its progress
                // would stay in the list.
                if let (true, Some(old)) = (in_place, self.0) {
                    out.push(Call::Remove(old));
                }
                self.0 = *copy;
                out.push(Call::New(*copy));
                out
            }
            Show::Note { copy: Some(c), .. } if self.0 == Some(*c) => {
                self.0 = None;
                vec![if in_place {
                    Call::Replace(*c)
                } else {
                    Call::New(Some(*c))
                }]
            }
            Show::Note { copy, .. } => vec![Call::New(*copy)],
        }
    }

    /// The copy whose progress is on screen, if any.
    #[cfg(any(windows, test))]
    pub fn progress(&self) -> Option<u64> {
        self.0
    }
}

/// The copy whose progress toast is on screen, written down in a file so
/// that the next run takes the toast away when this one ends without doing
/// so (killed): Windows keeps a toast in the notification list after its
/// program is gone. The tag of a copy's toast is its id.
#[cfg(any(windows, test))]
struct LeftToast {
    path: Option<std::path::PathBuf>,
    noted: Option<u64>,
}

#[cfg(any(windows, test))]
impl LeftToast {
    fn new(path: Option<std::path::PathBuf>) -> LeftToast {
        LeftToast { path, noted: None }
    }

    /// The copy whose progress a run before left, written down; the file
    /// goes.
    fn take_left(&self) -> Option<u64> {
        let path = self.path.as_ref()?;
        let text = std::fs::read_to_string(path).ok()?;
        let _ = std::fs::remove_file(path);
        let t = text.trim();
        if t.len() != 16 {
            return None;
        }
        u64::from_str_radix(t, 16).ok()
    }

    /// Writes down that the progress of `on` is on screen, or that none
    /// is, when that changed.
    fn note(&mut self, on: Option<u64>) {
        if on == self.noted {
            return;
        }
        self.noted = on;
        let Some(path) = &self.path else {
            return;
        };
        let r = match on {
            Some(copy) => path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(path, format!("{copy:016x}\n"))),
            None => match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        if let Err(e) = r {
            eprintln!("floe: notifications: {}: {e}", path.display());
        }
    }
}

/// `s` as XML text, in an element or a quoted attribute.
#[cfg(any(windows, test))]
fn xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// The XML of a Windows toast. Progress has a bar whose value and status
/// (`progressValue`, `progressStatus`) are filled in from the toast's data,
/// so that it can be updated in place, and makes no sound; with `cancel`,
/// the text and copy of a button that calls the copy off. The button
/// activates in the foreground: the toast's `Activated` hears it while Floe
/// runs, and nothing is registered to start Floe for it. With `bound`, the
/// text of an end is filled in from the data (`noteBody`) too, so that a
/// count of failures can update it.
#[cfg(any(windows, test))]
fn toast_xml(
    title: &str,
    body: &str,
    kind: Kind,
    cancel: Option<(&str, u64)>,
    bound: bool,
) -> String {
    let title = xml_text(title);
    match kind {
        Kind::Progress(_) => format!(
            "<toast><visual><binding template=\"ToastGeneric\"><text>{title}</text>\
             <progress value=\"{{progressValue}}\" status=\"{{progressStatus}}\"/>\
             </binding></visual>{}<audio silent=\"true\"/></toast>",
            cancel.map_or_else(String::new, |(text, id)| format!(
                "<actions><action content=\"{}\" arguments=\"{}\" \
                 activationType=\"foreground\"/></actions>",
                xml_text(text),
                cancel_arg(id)
            ))
        ),
        Kind::Done | Kind::Failed => format!(
            "<toast><visual><binding template=\"ToastGeneric\"><text>{title}</text>\
             <text>{}</text></binding></visual></toast>",
            if bound {
                format!("{{{TOAST_BODY}}}")
            } else {
                xml_text(body)
            }
        ),
    }
}

/// The XML of a Windows toast about updates: with `button`, the text of a
/// button that takes the offer `about`. As the cancel button of a copy, it
/// activates in the foreground, heard by the toast's `Activated` while Floe
/// runs; a click elsewhere on the toast hands back [`OFFER_OPEN`].
#[cfg(any(windows, test))]
fn offer_xml(title: &str, body: &str, about: Offer, button: Option<&str>) -> String {
    format!(
        "<toast launch=\"{OFFER_OPEN}\" activationType=\"foreground\"><visual>\
         <binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding>\
         </visual>{}</toast>",
        xml_text(title),
        xml_text(body),
        button.map_or_else(String::new, |text| format!(
            "<actions><action content=\"{}\" arguments=\"{}\" \
             activationType=\"foreground\"/></actions>",
            xml_text(text),
            about.arg()
        ))
    )
}

/// What a click on a Windows toast about updates, not on its button, hands
/// back: it opens the info window, which offers the update too.
#[cfg(any(windows, test))]
const OFFER_OPEN: &str = "floe-offer-open";

/// What a press on a notification about updates does: its button's offer
/// is taken, a click elsewhere on it opens the info window. `None` when
/// `arg` is neither.
#[cfg(any(windows, test))]
fn offer_press(arg: &str) -> Option<Option<Offer>> {
    match Offer::of(arg) {
        Some(o) => Some(Some(o)),
        None if arg == OFFER_OPEN => Some(None),
        None => None,
    }
}

/// Takes `press` ([`offer_press`]).
#[cfg(any(target_os = "linux", windows))]
fn take_press(press: Option<Offer>) {
    match press {
        Some(o) => offer_pressed(o),
        None => tray::open_info(),
    }
}

/// The name of the text of a toast's data that fills in its text.
#[cfg(any(windows, test))]
const TOAST_BODY: &str = "noteBody";

/// The value of a toast's progress bar, 0 to 1.
#[cfg(any(windows, test))]
fn toast_value(pct: u8) -> String {
    format!("{:.2}", f64::from(pct.min(100)) / 100.0)
}

/// The name Windows shows Floe's toasts under, in the registry and for the
/// process: the name `floe install` gives the Start menu entry and the
/// login entry.
#[cfg(any(windows, test))]
pub const APP_USER_MODEL_ID: &str = "Floe";

/// The icon of Floe's toasts: the one `floe install` leaves (`installed`),
/// else one next to the program (`beside`), whichever is a file first.
#[cfg(any(windows, test))]
fn toast_icon(
    installed: std::path::PathBuf,
    beside: Option<std::path::PathBuf>,
    is_file: impl Fn(&std::path::Path) -> bool,
) -> Option<std::path::PathBuf> {
    std::iter::once(installed)
        .chain(beside)
        .find(|p| is_file(p))
}

/// Makes [`APP_USER_MODEL_ID`] the process's, before any window opens.
#[cfg(windows)]
pub fn set_app_id() {
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    use windows::core::HSTRING;
    // SAFETY: the string lives through the call.
    if let Err(e) =
        unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(APP_USER_MODEL_ID)) }
    {
        eprintln!("floe: no app id for the process: {e}");
    }
}

#[cfg(target_os = "linux")]
mod backend {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use proto::bus::{Connection, Proxy};
    use zbus::Variant;
    use zbus::connection::Builder;

    use super::{
        Backend, Group, Kind, Offer, Offered, OnCancel, PACE_LINUX, Pace, Show, cancel_arg,
        cancel_id, cancel_of, lock, take_press,
    };

    const DEST: &str = "org.freedesktop.Notifications";
    const PATH: &str = "/org/freedesktop/Notifications";

    /// Urgencies of the specification.
    pub(super) const LOW: u8 = 0;
    pub(super) const NORMAL: u8 = 1;

    /// The reason of `NotificationClosed` when the user closed it.
    const DISMISSED: u32 = 2;

    /// The name of xfce4-notifyd in `GetServerInformation`.
    pub(super) const XFCE: &str = "Xfce Notify Daemon";

    /// How long a call to the server may take: one that hangs would hold
    /// up every notice after it.
    const ANSWER: Duration = Duration::from_secs(5);

    /// What the server is, asked once per connection.
    #[derive(Debug, Clone, Copy)]
    struct Server {
        /// It shows buttons.
        actions: bool,
        /// GNOME Shell: see [`steps`].
        gnome: bool,
        /// It shows the text beside a progress bar (`value`). xfce4-notifyd
        /// shows the bar alone, without the title, the text or the buttons:
        /// there the percent is in the text only.
        bar: bool,
        /// It reads the text as markup (`body-markup`): see [`body_text`].
        markup: bool,
    }

    /// Where the progress of a copy, or a note of failures, stands with the
    /// server.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Slot {
        /// On screen as notification of this id.
        Shown(u32),
        /// The server closed it on its own (it expired): the next update is
        /// a new one, as an update of a closed one shows nothing on KDE
        /// Plasma.
        Expired,
        /// The user closed it: no more of it until the copy ends (or the
        /// failures).
        Dismissed,
    }

    /// `org.freedesktop.Notifications`, connected to on the first notice.
    pub struct Bus {
        conn: Option<Connection>,
        /// The copy whose progress is shown, and where it stands.
        progress: Option<(u64, Slot)>,
        /// The notes of failures counted, and where they stand.
        runs: Vec<(Group, Slot)>,
        /// A failure was logged already.
        failed: bool,
        server: Option<Server>,
        /// What a cancel button does.
        on_cancel: OnCancel,
        /// The id of the notification on screen with a cancel button; 0 for
        /// none. The only one whose button is answered.
        button: Arc<AtomicU32>,
        /// The ids of the progress and the notes of failures on screen: the
        /// only ones whose closing is heard.
        watch: Arc<Mutex<Vec<u32>>>,
        /// Their closing, heard: the id and the reason.
        closed: Arc<Mutex<Vec<(u32, u32)>>>,
        /// The id of the progress on screen written down in [`left_path`];
        /// 0 for none.
        noted: u32,
        /// The notifications about updates shown, one per offer, and their
        /// ids: their buttons are answered.
        offers: Arc<Mutex<Vec<(Offer, u32)>>>,
    }

    pub fn open(on_cancel: OnCancel) -> Box<dyn Backend + Send> {
        let mut bus = Bus {
            conn: None,
            progress: None,
            runs: Vec::new(),
            failed: false,
            server: None,
            on_cancel,
            button: Arc::default(),
            watch: Arc::default(),
            closed: Arc::default(),
            noted: 0,
            offers: Arc::default(),
        };
        bus.close_left();
        Box::new(bus)
    }

    /// Where the progress on screen is written down, so that the next run
    /// closes it when this one ends without doing so (killed): in the
    /// user's runtime folder, which goes with the session.
    fn left_path() -> Option<std::path::PathBuf> {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .map(|d| d.join("floe-notice"))
    }

    /// What tells notification `id` apart from any other: the bus, the
    /// server's name on it, and the id. A server numbers its notifications
    /// anew each time it starts, and so does one on another bus.
    pub(super) fn left_line(bus: &str, owner: &str, id: u32) -> String {
        format!("{bus} {owner} {id}\n")
    }

    /// The notification `text` ([`left_line`]) wrote down, when it is of the
    /// server `owner` on the bus `bus`.
    pub(super) fn left_id(text: &str, bus: &str, owner: &str) -> Option<u32> {
        let mut words = text.split_whitespace();
        let (b, o, id) = (words.next()?, words.next()?, words.next()?);
        if b != bus || o != owner || words.next().is_some() {
            return None;
        }
        id.parse().ok().filter(|&id| id != 0)
    }

    /// The bus `conn` is on and the name of the server on it.
    fn whose(conn: &Connection) -> Option<(String, String)> {
        const BUS: &str = "org.freedesktop.DBus";
        const BUS_PATH: &str = "/org/freedesktop/DBus";
        let bus = conn
            .call_method(Some(BUS), BUS_PATH, Some(BUS), "GetId", &())
            .and_then(|m| m.body().deserialize::<String>())
            .ok()?;
        let owner = conn
            .call_method(Some(BUS), BUS_PATH, Some(BUS), "GetNameOwner", &(DEST,))
            .and_then(|m| m.body().deserialize::<String>())
            .ok()?;
        Some((bus, owner))
    }

    /// One call to the server.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Step {
        /// `Notify` with this urgency, in place of notification `replaces`;
        /// 0 for a new one.
        Notify { replaces: u32, urgency: u8 },
        /// `Notify` again in place of the one just shown, the same with low
        /// urgency.
        Lower,
        /// `CloseNotification`.
        Close(u32),
    }

    /// The calls that show `s`, with `progress` (see [`Bus::progress`]) and,
    /// for [`Show::Again`], where the note it updates stands (`run`).
    ///
    /// A copy's progress is one notification, updated in place. Anything
    /// else is a new one: the end of the copy takes the place of its
    /// progress, which is closed. GNOME Shell pops up a banner for a new
    /// notification, but for one updated in place only when the one before
    /// popped up and was not low urgency (`acknowledged` and `urgency` in
    /// its notificationDaemon.js and messageTray.js), and then again on
    /// each update. So there the progress pops up once, at normal urgency,
    /// and is lowered at once, before an update can pop it up again; other
    /// servers get low urgency for progress as before.
    ///
    /// A note of failures is updated in place with their count; on GNOME
    /// Shell at low urgency, so that each update does not pop it up again.
    /// Once closed by the server, the count is a new one at low urgency;
    /// once closed by the user, no more of it.
    pub(super) fn steps(
        progress: Option<(u64, Slot)>,
        run: Option<Slot>,
        s: &Show,
        gnome: bool,
    ) -> Vec<Step> {
        let new = |urgency| Step::Notify {
            replaces: 0,
            urgency,
        };
        let shown = |p: Option<(u64, Slot)>| match p {
            Some((_, Slot::Shown(id))) => Some(Step::Close(id)),
            _ => None,
        };
        let mut out = Vec::new();
        match s {
            Show::Close => out.extend(shown(progress)),
            Show::Again { .. } => match run {
                Some(Slot::Shown(id)) => out.push(Step::Notify {
                    replaces: id,
                    urgency: if gnome { LOW } else { NORMAL },
                }),
                Some(Slot::Expired) => out.push(new(LOW)),
                Some(Slot::Dismissed) | None => {}
            },
            Show::Note {
                kind: Kind::Progress(_),
                copy: Some(c),
                ..
            } => match progress {
                Some((was, slot)) if was == *c => match slot {
                    Slot::Shown(id) => out.push(Step::Notify {
                        replaces: id,
                        urgency: LOW,
                    }),
                    Slot::Expired => out.push(new(LOW)),
                    Slot::Dismissed => {}
                },
                old => {
                    // A copy that went without its end shown: its progress
                    // would stay.
                    out.extend(shown(old));
                    if gnome {
                        out.extend([new(NORMAL), Step::Lower]);
                    } else {
                        out.push(new(LOW));
                    }
                }
            },
            Show::Note { kind, copy, .. } => {
                // The end of the copy whose progress is on screen.
                out.extend(shown(progress.filter(|(was, _)| *copy == Some(*was))));
                out.push(new(if matches!(kind, Kind::Progress(_)) {
                    LOW
                } else {
                    NORMAL
                }));
            }
        }
        out
    }

    /// `progress` once the server said that notification `id` was closed
    /// for `reason` (`NotificationClosed`).
    pub(super) fn closed(
        progress: Option<(u64, Slot)>,
        id: u32,
        reason: u32,
    ) -> Option<(u64, Slot)> {
        progress.map(|(c, slot)| (c, slot_closed(slot, id, reason)))
    }

    /// `slot` once the server said that notification `id` was closed for
    /// `reason`.
    pub(super) fn slot_closed(slot: Slot, id: u32, reason: u32) -> Slot {
        match slot {
            Slot::Shown(shown) if id != 0 && id == shown => {
                if reason == DISMISSED {
                    Slot::Dismissed
                } else {
                    Slot::Expired
                }
            }
            s => s,
        }
    }

    /// Whether a server with these capabilities (`GetCapabilities`) shows
    /// buttons.
    pub(super) fn has_actions(caps: &[String]) -> bool {
        caps.iter().any(|c| c == "actions")
    }

    /// Whether a server with these capabilities reads the text as markup.
    pub(super) fn has_markup(caps: &[String]) -> bool {
        caps.iter().any(|c| c == "body-markup")
    }

    /// `body` as the server is to show it: with `markup`, its `&`, `<` and
    /// `>` escaped, so that a file name the peer chose is shown as it is
    /// and not read as markup (a link, say).
    pub(super) fn body_text(body: &str, markup: bool) -> std::borrow::Cow<'_, str> {
        if !markup || !body.contains(['&', '<', '>']) {
            return body.into();
        }
        let mut out = String::with_capacity(body.len() + 16);
        for c in body.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                c => out.push(c),
            }
        }
        out.into()
    }

    /// The copy that `ActionInvoked` of notification `id` with `key` calls
    /// off, when it is the cancel button of the notification `shown` (see
    /// [`Bus::button`]); other programs' notifications go by.
    /// What the press of `key` on notification `id` does if it is one about
    /// updates of `offers`: its button's offer is taken, a click elsewhere
    /// on it (the specification's `default`) opens the info window.
    pub(super) fn offer_pressed_on(
        id: u32,
        key: &str,
        offers: &[(Offer, u32)],
    ) -> Option<Option<Offer>> {
        let (about, _) = offers.iter().find(|(_, i)| id != 0 && *i == id)?;
        match key {
            "default" => Some(None),
            k => Offer::of(k).filter(|o| o == about).map(Some),
        }
    }

    pub(super) fn pressed(id: u32, key: &str, shown: u32) -> Option<u64> {
        if id == 0 || id != shown {
            return None;
        }
        cancel_id(key)
    }

    /// Whether the call failed with no answer in time ([`ANSWER`]).
    fn unanswered(e: &zbus::Error) -> bool {
        matches!(e, zbus::Error::InputOutput(e) if e.kind() == std::io::ErrorKind::TimedOut)
    }

    impl Bus {
        /// Closes the progress a run before left on screen ([`left_path`]).
        fn close_left(&mut self) {
            let Some(path) = left_path() else {
                return;
            };
            let Ok(text) = std::fs::read_to_string(&path) else {
                return;
            };
            let _ = std::fs::remove_file(&path);
            let Some(conn) = self.conn() else {
                return;
            };
            let Some(id) = whose(&conn).and_then(|(bus, owner)| left_id(&text, &bus, &owner))
            else {
                return;
            };
            eprintln!("floe: notifications: closing the progress left by a run gone");
            // An error only says that it is gone already.
            let _ = conn.call_method(Some(DEST), PATH, Some(DEST), "CloseNotification", &(id,));
        }

        /// Writes down the progress on screen, or that none is
        /// ([`left_path`]), when that changed.
        fn note_progress(&mut self, conn: &Connection) {
            let on = match self.progress {
                Some((_, Slot::Shown(id))) => id,
                _ => 0,
            };
            if on == self.noted {
                return;
            }
            self.noted = on;
            let Some(path) = left_path() else {
                return;
            };
            let r = if on == 0 {
                match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                }
            } else if let Some((bus, owner)) = whose(conn) {
                std::fs::write(&path, left_line(&bus, &owner, on))
            } else {
                Ok(())
            };
            if let Err(e) = r {
                eprintln!("floe: notifications: {}: {e}", path.display());
            }
        }

        fn fail(&mut self, e: impl std::fmt::Display) {
            if !self.failed {
                eprintln!("floe: notifications: {e}");
            }
            self.failed = true;
            // Closed, so that its listener ends with it; the next
            // connection has one of its own.
            if let Some(c) = self.conn.take() {
                let _ = c.close();
            }
            self.server = None;
            self.button.store(0, Ordering::SeqCst);
        }

        fn conn(&mut self) -> Option<Connection> {
            if self.conn.is_none() {
                match Connection::open(Builder::session().method_timeout(ANSWER)) {
                    Ok(c) => self.conn = Some(c),
                    Err(e) => self.fail(e),
                }
            }
            self.conn.clone()
        }

        /// What the server on `conn` is; starts listening to it the first
        /// time.
        fn server(&mut self, conn: &Connection) -> Server {
            if let Some(s) = self.server {
                return s;
            }
            let caps = conn
                .call_method(Some(DEST), PATH, Some(DEST), "GetCapabilities", &())
                .and_then(|m| m.body().deserialize::<Vec<String>>());
            let mut actions = caps.as_deref().is_ok_and(has_actions);
            // Escaped too when the server could not be asked: a stray
            // `&amp;` is better than a name read as markup.
            let markup = caps.as_deref().map_or(true, has_markup);
            if let Err(e) = self.listen(conn) {
                eprintln!("floe: notifications without buttons: {e}");
                actions = false;
            }
            let name = conn
                .call_method(Some(DEST), PATH, Some(DEST), "GetServerInformation", &())
                .and_then(|m| m.body().deserialize::<(String, String, String, String)>())
                .map(|(name, ..)| name)
                .unwrap_or_default();
            let s = Server {
                actions,
                gnome: name == "gnome-shell",
                bar: name != XFCE,
                markup,
            };
            self.server = Some(s);
            s
        }

        /// Hears `ActionInvoked` and `NotificationClosed` on `conn` from now
        /// on, on a thread of its own, until the connection ends.
        fn listen(&self, conn: &Connection) -> Result<(), String> {
            let proxy = Proxy::new(conn, DEST, PATH, DEST).map_err(|e| e.to_string())?;
            let signals = proxy.receive_all_signals().map_err(|e| e.to_string())?;
            let (button, on_cancel) = (self.button.clone(), self.on_cancel.clone());
            let (watch, closed) = (self.watch.clone(), self.closed.clone());
            let offers = self.offers.clone();
            thread::Builder::new()
                .name("notify-actions".into())
                .spawn(move || {
                    let _proxy = proxy;
                    for m in signals {
                        let header = m.header();
                        match header.member().map(|m| m.as_str()) {
                            Some("ActionInvoked") => {
                                let Ok((id, key)) = m.body().deserialize::<(u32, String)>() else {
                                    continue;
                                };
                                let offer = offer_pressed_on(id, &key, &lock(&offers));
                                if let Some(press) = offer {
                                    take_press(press);
                                } else if let Some(copy) =
                                    pressed(id, &key, button.load(Ordering::SeqCst))
                                {
                                    eprintln!("floe: copy {copy:016x}: cancel pressed");
                                    on_cancel(copy);
                                }
                            }
                            Some("NotificationClosed") => {
                                let Ok((id, reason)) = m.body().deserialize::<(u32, u32)>() else {
                                    continue;
                                };
                                if id != 0 && lock(&watch).contains(&id) {
                                    lock(&closed).push((id, reason));
                                }
                            }
                            _ => {}
                        }
                    }
                })
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
    }

    /// The arguments of `Notify`, as the specification names them; with
    /// `action`, the key and text of a button; with `bar`, progress as a
    /// bar besides the text.
    pub(super) fn notify_args<'a>(
        replaces_id: u32,
        title: &'a str,
        body: &'a str,
        kind: Kind,
        urgency: u8,
        bar: bool,
        action: Option<(&'a str, &'a str)>,
    ) -> (
        &'static str,
        u32,
        &'static str,
        &'a str,
        &'a str,
        Vec<&'a str>,
        HashMap<&'static str, Variant<'static>>,
        i32,
    ) {
        let mut hints = HashMap::new();
        let category = match kind {
            Kind::Progress(pct) => {
                hints.insert("transient", Variant::from(true));
                hints.insert("suppress-sound", Variant::from(true));
                if bar {
                    hints.insert("value", Variant::from(i32::from(pct)));
                }
                "transfer"
            }
            Kind::Done => "transfer.complete",
            Kind::Failed => "transfer.error",
        };
        hints.insert("category", Variant::from(category));
        hints.insert("urgency", Variant::from(urgency));
        hints.insert("desktop-entry", Variant::from(crate::settings_ui::APP_ID));
        let actions = action.map_or_else(Vec::new, |(key, text)| vec![key, text]);
        ("Floe", replaces_id, "", title, body, actions, hints, -1)
    }

    impl Backend for Bus {
        fn show(&mut self, s: &Show, cancel: &str) {
            let Some(conn) = self.conn() else {
                return;
            };
            let server = self.server(&conn);
            let gone = std::mem::take(&mut *lock(&self.closed));
            for (id, reason) in gone {
                self.progress = closed(self.progress, id, reason);
                for (_, slot) in &mut self.runs {
                    *slot = slot_closed(*slot, id, reason);
                }
            }
            let key = cancel_of(s).filter(|_| server.actions).map(cancel_arg);
            let action = key.as_deref().map(|k| (k, cancel));
            let notify = |replaces: u32, urgency: u8| {
                let Some((title, body, kind)) = s.text() else {
                    return Ok(replaces);
                };
                let body = body_text(body, server.markup);
                conn.call_method(
                    Some(DEST),
                    PATH,
                    Some(DEST),
                    "Notify",
                    &notify_args(replaces, title, &body, kind, urgency, server.bar, action),
                )
                .and_then(|m| m.body().deserialize::<u32>())
            };
            let group = match s {
                Show::Note { group, .. } => *group,
                Show::Again { group, .. } => Some(*group),
                Show::Close => None,
            };
            let run = group.and_then(|g| self.runs.iter().find(|(r, _)| *r == g).map(|r| r.1));
            let steps = steps(self.progress, run, s, server.gnome);
            let (mut id, mut r) = (0, Ok(()));
            for step in &steps {
                r = match *step {
                    Step::Close(old) => {
                        self.progress = None;
                        self.button.store(0, Ordering::SeqCst);
                        // An error only says that it is gone already (the
                        // specification).
                        let _ = conn.call_method(
                            Some(DEST),
                            PATH,
                            Some(DEST),
                            "CloseNotification",
                            &(old,),
                        );
                        Ok(())
                    }
                    Step::Notify { replaces, urgency } => notify(replaces, urgency).map(|n| id = n),
                    Step::Lower => notify(id, LOW).map(|n| id = n),
                };
                if r.is_err() {
                    break;
                }
            }
            if r.is_ok()
                && !steps.is_empty()
                && let Show::Note {
                    kind: Kind::Progress(_),
                    copy: Some(c),
                    ..
                } = s
            {
                self.progress = Some((*c, Slot::Shown(id)));
                let shown = if key.is_some() { id } else { 0 };
                self.button.store(shown, Ordering::SeqCst);
            }
            if let Some(g) = group {
                let notified = r.is_ok() && steps.iter().any(|s| matches!(s, Step::Notify { .. }));
                if notified || matches!(s, Show::Note { .. }) {
                    self.runs.retain(|(r, _)| *r != g);
                }
                if notified {
                    self.runs.push((g, Slot::Shown(id)));
                }
            }
            *lock(&self.watch) = self
                .progress
                .iter()
                .map(|p| p.1)
                .chain(self.runs.iter().map(|r| r.1))
                .filter_map(|slot| match slot {
                    Slot::Shown(id) => Some(id),
                    _ => None,
                })
                .collect();
            self.note_progress(&conn);
            match r {
                Ok(()) => self.failed = false,
                Err(e) => self.fail(e),
            }
        }

        fn pace(&self) -> Pace {
            PACE_LINUX
        }

        fn offer(&mut self, o: &Offered) -> bool {
            let Some(conn) = self.conn() else {
                return false;
            };
            // Asked first: the bus keeps a `Notify` for a server still
            // starting (at login), which shows it after the wait for its
            // answer is over, and once more when it is sent again.
            if self.server.is_none()
                && let Err(e) =
                    conn.call_method(Some(DEST), PATH, Some(DEST), "GetCapabilities", &())
                && unanswered(&e)
            {
                self.fail(e);
                return false;
            }
            let server = self.server(&conn);
            let replaces = lock(&self.offers)
                .iter()
                .find(|(a, _)| *a == o.about)
                .map_or(0, |x| x.1);
            let actions = match o.button {
                Some(text) if server.actions => vec!["default", o.details, o.about.arg(), text],
                _ => Vec::new(),
            };
            let mut hints: HashMap<&str, Variant> = HashMap::new();
            hints.insert("urgency", Variant::from(NORMAL));
            hints.insert("desktop-entry", Variant::from(crate::settings_ui::APP_ID));
            let body = body_text(&o.body, server.markup);
            let r = conn
                .call_method(
                    Some(DEST),
                    PATH,
                    Some(DEST),
                    "Notify",
                    &(
                        "Floe",
                        replaces,
                        "",
                        o.title.as_str(),
                        body.as_ref(),
                        actions,
                        hints,
                        -1i32,
                    ),
                )
                .and_then(|m| m.body().deserialize::<u32>());
            match r {
                Ok(id) => {
                    let mut offers = lock(&self.offers);
                    offers.retain(|(a, _)| *a != o.about);
                    offers.push((o.about, id));
                    drop(offers);
                    self.failed = false;
                    true
                }
                Err(e) => {
                    // A server that answered before has it, and is slow.
                    let has_it = unanswered(&e);
                    self.fail(e);
                    has_it
                }
            }
        }
    }
}

#[cfg(windows)]
mod backend {
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{
        NotificationData, NotificationUpdateResult, ToastActivatedEventArgs, ToastNotification,
        ToastNotificationManager, ToastNotifier,
    };
    use windows::Win32::Foundation::{E_FAIL, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegSetValueExW,
    };
    use windows::core::{HSTRING, IInspectable, Interface, PCWSTR, Ref};

    use super::{
        APP_USER_MODEL_ID, Backend, Call, Group, Kind, LeftToast, Offer, Offered, OnCancel,
        OnScreen, Show, TOAST_BODY, cancel_id, cancel_of, offer_press, offer_xml, take_press,
        toast_icon, toast_value, toast_xml,
    };

    /// The group of a copy's toast; its tag is the copy's id.
    const GROUP: &str = "files";
    /// The group of a toast about updates; its tag is its offer's.
    const OFFERS: &str = "updates";

    /// Toasts, or balloons of the tray icon where toasts cannot be shown.
    pub struct Windows {
        toasts: Option<Toasts>,
        screen: OnScreen,
        left: LeftToast,
    }

    pub fn open(on_cancel: OnCancel) -> Box<dyn Backend + Send> {
        let toasts = Toasts::open(on_cancel)
            .map_err(|e| eprintln!("floe: no toasts, notifications go to the tray icon: {e}"))
            .ok();
        let left = LeftToast::new(left_path());
        if let Some(copy) = left.take_left() {
            eprintln!("floe: notifications: taking away the progress left by a run gone");
            // An error only says that it is gone already.
            let _ = ToastNotificationManager::History().and_then(|h| {
                h.RemoveGroupedTagWithId(
                    &tag(copy),
                    &HSTRING::from(GROUP),
                    &HSTRING::from(APP_USER_MODEL_ID),
                )
            });
        }
        Box::new(Windows {
            toasts,
            screen: OnScreen::default(),
            left,
        })
    }

    /// Where the progress toast on screen is written down ([`LeftToast`]):
    /// `%LOCALAPPDATA%\floe\floe-notice`, beside the copies received.
    fn left_path() -> Option<std::path::PathBuf> {
        std::env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .map(|d| d.join("floe").join("floe-notice"))
    }

    struct Toasts {
        notifier: ToastNotifier,
        /// What a toast's cancel button does.
        on_cancel: OnCancel,
        /// The toast with a cancel button on screen and its copy, kept so
        /// that its `Activated` is heard.
        held: Option<(u64, ToastNotification)>,
        /// Of the last progress data; Windows drops data older than shown.
        seq: u32,
        /// The notes of failures counted, and their tags.
        runs: Vec<(Group, HSTRING)>,
        /// For the tags of toasts about no copy.
        notes: u64,
        /// An update or removal failed and was logged.
        failed: bool,
        /// The toasts about updates shown, kept so that their `Activated`
        /// is heard: one per offer.
        offers: Vec<(Offer, ToastNotification)>,
    }

    fn tag(copy: u64) -> HSTRING {
        HSTRING::from(format!("{copy:016x}"))
    }

    /// What updating a toast came to, as an error when Windows failed to.
    /// Not found is none: the user took the toast away from the list.
    pub(super) fn updated(r: NotificationUpdateResult) -> windows::core::Result<()> {
        if r == NotificationUpdateResult::Failed {
            return Err(windows::core::Error::new(
                E_FAIL,
                "Windows did not update the toast",
            ));
        }
        Ok(())
    }

    /// Names [`APP_USER_MODEL_ID`] for Windows, which shows no toast of a
    /// program it does not know: `HKCU\Software\Classes\AppUserModelId\Floe`
    /// with the name shown and, when there is one, the icon (see
    /// [`toast_icon`]).
    fn register() -> Result<(), String> {
        let key = format!(r"Software\Classes\AppUserModelId\{APP_USER_MODEL_ID}");
        let icon = toast_icon(
            crate::install::icon(),
            proto::exe::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("floe.ico"))),
            |p| p.is_file(),
        );
        let mut h = HKEY::default();
        // SAFETY: the strings live through the calls; `h` is closed below.
        let r = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key.as_str()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut h,
                None,
            )
        };
        if r != ERROR_SUCCESS {
            return Err(format!("registry key {key}: {r:?}"));
        }
        let set = |name: &str, value: &str| {
            let bytes: Vec<u8> = value
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect();
            // SAFETY: `h` is open; the name and data live through the call.
            let r = unsafe { RegSetValueExW(h, &HSTRING::from(name), None, REG_SZ, Some(&bytes)) };
            if r == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(format!("registry value {name}: {r:?}"))
            }
        };
        let mut r = set("DisplayName", "Floe");
        if let (Ok(()), Some(icon)) = (&r, icon) {
            r = set("IconUri", &icon.to_string_lossy());
        }
        // SAFETY: opened above, closed once.
        unsafe {
            let _ = RegCloseKey(h);
        }
        r
    }

    /// Calls `on_cancel` for the copy whose cancel button `args` (of
    /// `Activated`) says was pressed; a click elsewhere on the toast does
    /// nothing.
    fn activated(on_cancel: &OnCancel, args: &Ref<IInspectable>) {
        let arg = args
            .as_ref()
            .and_then(|a| a.cast::<ToastActivatedEventArgs>().ok())
            .and_then(|a| a.Arguments().ok());
        if let Some(id) = arg.and_then(|a| cancel_id(&a.to_string_lossy())) {
            eprintln!("floe: copy {id:016x}: cancel pressed");
            on_cancel(id);
        }
    }

    /// Takes the offer of the toast about updates whose button `args` (of
    /// `Activated`) says was pressed, or opens the info window for a click
    /// elsewhere on it.
    fn offer_activated(args: &Ref<IInspectable>) {
        let arg = args
            .as_ref()
            .and_then(|a| a.cast::<ToastActivatedEventArgs>().ok())
            .and_then(|a| a.Arguments().ok());
        if let Some(press) = arg.and_then(|a| offer_press(&a.to_string_lossy())) {
            take_press(press);
        }
    }

    impl Toasts {
        fn open(on_cancel: OnCancel) -> Result<Toasts, String> {
            register()?;
            let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(
                APP_USER_MODEL_ID,
            ))
            .map_err(|e| e.to_string())?;
            Ok(Toasts {
                notifier,
                on_cancel,
                held: None,
                seq: 0,
                runs: Vec::new(),
                notes: 0,
                failed: false,
                offers: Vec::new(),
            })
        }

        /// Shows a toast about updates in place of the one about the same
        /// offer, if any.
        fn offer(&mut self, o: &Offered) -> windows::core::Result<()> {
            let xml = XmlDocument::new()?;
            xml.LoadXml(&HSTRING::from(offer_xml(
                &o.title, &o.body, o.about, o.button,
            )))?;
            let toast = ToastNotification::CreateToastNotification(&xml)?;
            toast.SetTag(&HSTRING::from(o.about.arg()))?;
            toast.SetGroup(&HSTRING::from(OFFERS))?;
            toast.Activated(&TypedEventHandler::new(
                move |_: Ref<ToastNotification>, args: Ref<IInspectable>| {
                    offer_activated(&args);
                    Ok(())
                },
            ))?;
            self.offers.retain(|(a, _)| *a != o.about);
            self.offers.push((o.about, toast.clone()));
            self.notifier.Show(&toast)
        }

        /// The data of a progress toast: the bar's value and status.
        fn data(&mut self, pct: u8, amount: &str) -> windows::core::Result<NotificationData> {
            let data = NotificationData::new()?;
            let values = data.Values()?;
            values.Insert(
                &HSTRING::from("progressValue"),
                &HSTRING::from(toast_value(pct)),
            )?;
            values.Insert(&HSTRING::from("progressStatus"), &HSTRING::from(amount))?;
            self.seq = self.seq.wrapping_add(1);
            data.SetSequenceNumber(self.seq)?;
            Ok(data)
        }

        /// The data of a note of failures: its text.
        fn text_data(&mut self, body: &str) -> windows::core::Result<NotificationData> {
            let data = NotificationData::new()?;
            data.Values()?
                .Insert(&HSTRING::from(TOAST_BODY), &HSTRING::from(body))?;
            self.seq = self.seq.wrapping_add(1);
            data.SetSequenceNumber(self.seq)?;
            Ok(data)
        }

        fn show(&mut self, s: &Show, copy: Option<u64>, cancel: &str) -> windows::core::Result<()> {
            let Show::Note {
                title,
                body,
                kind,
                amount,
                group,
                ..
            } = s
            else {
                return Ok(());
            };
            let button = cancel_of(s).filter(|c| copy == Some(*c));
            let xml = XmlDocument::new()?;
            xml.LoadXml(&HSTRING::from(toast_xml(
                title,
                body,
                *kind,
                button.map(|c| (cancel, c)),
                group.is_some(),
            )))?;
            let toast = ToastNotification::CreateToastNotification(&xml)?;
            // Every toast has a tag, to be taken away by: its copy's, or
            // one of its own. A note of failures is updated by it.
            let tag = copy.map(tag).unwrap_or_else(|| {
                self.notes += 1;
                HSTRING::from(format!("note-{}", self.notes))
            });
            toast.SetTag(&tag)?;
            toast.SetGroup(&HSTRING::from(GROUP))?;
            if let Kind::Progress(pct) = kind {
                toast.SetData(&self.data(*pct, amount)?)?;
            }
            if let Some(g) = *group {
                toast.SetData(&self.text_data(body)?)?;
                self.runs.retain(|(r, _)| *r != g);
                self.runs.push((g, tag));
            }
            if let Some(c) = button {
                let on_cancel = self.on_cancel.clone();
                toast.Activated(&TypedEventHandler::new(
                    move |_: Ref<ToastNotification>, args: Ref<IInspectable>| {
                        activated(&on_cancel, &args);
                        Ok(())
                    },
                ))?;
                self.held = Some((c, toast.clone()));
            } else if copy.is_some() && self.held.as_ref().map(|h| h.0) == copy {
                self.held = None;
            }
            self.notifier.Show(&toast)
        }

        fn update(&mut self, s: &Show, copy: u64) -> windows::core::Result<()> {
            let Show::Note {
                kind: Kind::Progress(pct),
                amount,
                ..
            } = s
            else {
                return Ok(());
            };
            let data = self.data(*pct, amount)?;
            // Not found: taken away from the list by the user; the end
            // still shows.
            updated(self.notifier.UpdateWithTagAndGroup(
                &data,
                &tag(copy),
                &HSTRING::from(GROUP),
            )?)
        }

        /// Puts the count of `group`'s failures (`s`) in the text of the
        /// note that began them.
        fn again(&mut self, s: &Show, group: Group) -> windows::core::Result<()> {
            let Show::Again { body, .. } = s else {
                return Ok(());
            };
            let Some(tag) = self
                .runs
                .iter()
                .find(|(r, _)| *r == group)
                .map(|r| r.1.clone())
            else {
                return Ok(());
            };
            let data = self.text_data(body)?;
            // Not found: taken away from the list by the user; no more of
            // it.
            updated(
                self.notifier
                    .UpdateWithTagAndGroup(&data, &tag, &HSTRING::from(GROUP))?,
            )
        }

        fn remove(&mut self, copy: u64) -> windows::core::Result<()> {
            if self.held.as_ref().map(|h| h.0) == Some(copy) {
                self.held = None;
            }
            ToastNotificationManager::History()?.RemoveGroupedTagWithId(
                &tag(copy),
                &HSTRING::from(GROUP),
                &HSTRING::from(APP_USER_MODEL_ID),
            )
        }

        /// Does `call`; an error of a toast shown means none can be.
        fn call(&mut self, call: Call, s: &Show, cancel: &str) -> Result<(), String> {
            let (r, fatal) = match call {
                Call::New(copy) => (self.show(s, copy, cancel), true),
                Call::Replace(copy) => (self.show(s, Some(copy), cancel), true),
                Call::Update(copy) => (self.update(s, copy), false),
                Call::Remove(copy) => (self.remove(copy), false),
                Call::Again(group) => (self.again(s, group), false),
            };
            match r {
                Ok(()) => Ok(()),
                Err(e) if fatal => Err(e.to_string()),
                Err(e) => {
                    if !self.failed {
                        eprintln!("floe: toast not updated: {e}");
                    }
                    self.failed = true;
                    Ok(())
                }
            }
        }
    }

    /// A balloon in place of the one before, if any: a count of failures
    /// is shown again.
    fn balloon(call: Call, s: &Show) {
        if let Call::Remove(_) = call {
            tray::balloon("", "", false, false);
            return;
        }
        if let Call::Update(_) = call {
            return;
        }
        let Some((title, body, kind)) = s.text() else {
            return;
        };
        let progress = matches!(kind, Kind::Progress(_));
        if !tray::balloon(title, body, kind == Kind::Failed, progress) {
            eprintln!("floe: notification not shown (no tray icon): {title}: {body}");
        }
    }

    impl Backend for Windows {
        fn show(&mut self, s: &Show, cancel: &str) {
            let in_place = self.toasts.is_some();
            for call in self.screen.calls(s, in_place) {
                if let Some(t) = &mut self.toasts {
                    match t.call(call, s, cancel) {
                        Ok(()) => continue,
                        Err(e) => {
                            eprintln!(
                                "floe: no toasts from now on, notifications go to the tray icon: {e}"
                            );
                            self.toasts = None;
                        }
                    }
                }
                balloon(call, s);
            }
            let on = self.toasts.as_ref().and(self.screen.progress());
            self.left.note(on);
        }

        fn offer(&mut self, o: &Offered) -> bool {
            if let Some(t) = &mut self.toasts {
                match t.offer(o) {
                    Ok(()) => return true,
                    Err(e) => {
                        eprintln!(
                            "floe: no toasts from now on, notifications go to the tray icon: {e}"
                        );
                        self.toasts = None;
                    }
                }
            }
            let shown = tray::balloon(&o.title, &o.body, false, false);
            if !shown {
                eprintln!(
                    "floe: notification not shown (no tray icon): {}: {}",
                    o.title, o.body
                );
            }
            shown
        }
    }
}

#[cfg(target_os = "macos")]
mod backend {
    use std::time::{Duration, Instant};

    use super::{Backend, Call, Group, Offered, OnCancel, OnScreen, Show, cancel_of, plain};

    /// How long a notification about updates waits for the notification
    /// center to say whether Floe's are allowed: at once when the user
    /// answered before.
    const ASK_WAIT: Duration = Duration::from_secs(3);

    /// Run from Floe.app, the notification center (`center`): a copy's
    /// progress comes with a button that calls the copy off. Elsewhere, or
    /// until the user allows Floe's notifications, `osascript -e 'display
    /// notification ...'`. Neither is updated in place: a copy shows one
    /// notification at its start and one at its end, which in the
    /// notification center takes the place of the first. A count of
    /// failures takes the place of the note that began them in the
    /// notification center; through `osascript` it would be one more in the
    /// list each time, so it is not shown there.
    pub struct Mac {
        screen: OnScreen,
        center: Option<center::Center>,
        /// The notes of failures counted, and their identifiers.
        runs: Vec<(Group, String)>,
        /// When the center was asked.
        opened: Instant,
    }

    pub fn open(on_cancel: OnCancel) -> Box<dyn Backend + Send> {
        // The button in the system's language until the settings say.
        let cancel = super::Planner::new(crate::i18n::detect(), super::PACE).cancel_text();
        Box::new(Mac {
            screen: OnScreen::default(),
            center: center::open(on_cancel, cancel),
            runs: Vec::new(),
            opened: Instant::now(),
        })
    }

    /// `s` as an AppleScript string literal.
    pub(super) fn quoted(s: &str) -> String {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }

    fn script(title: &str, body: &str) {
        let script = format!(
            "display notification {} with title {}",
            quoted(body),
            quoted(title)
        );
        let r = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .status();
        if let Err(e) = r {
            eprintln!("floe: notification not shown: {e}");
        }
    }

    impl Backend for Mac {
        fn show(&mut self, s: &Show, cancel: &str) {
            let calls = self.screen.calls(s, false);
            let mut center = self.center.as_mut().filter(|c| c.allowed());
            // Registered before a copy's progress needs it: the center takes
            // a moment to know a new category.
            if let Some(c) = center.as_deref_mut() {
                c.register(cancel);
            }
            let Some((title, body, _)) = s.text() else {
                if let Some(c) = center {
                    for call in calls {
                        if let Call::Remove(copy) = call {
                            c.remove(copy);
                        }
                    }
                }
                return;
            };
            let group = match s {
                Show::Note { group, .. } => *group,
                _ => None,
            };
            for call in calls {
                match (call, center.as_deref_mut()) {
                    (Call::New(copy), Some(c)) => {
                        let button = cancel_of(s).is_some().then_some(cancel);
                        let id = c.post(title, body, copy, button);
                        if let Some(g) = group {
                            self.runs.retain(|(r, _)| *r != g);
                            self.runs.push((g, id));
                        }
                    }
                    (Call::New(_), None) => script(title, body),
                    (Call::Again(g), Some(c)) => {
                        if let Some((_, id)) = self.runs.iter().find(|(r, _)| *r == g) {
                            c.post_as(id, title, body, None);
                        }
                    }
                    _ => {}
                }
            }
        }

        fn offer(&mut self, o: &Offered) -> bool {
            // Only just started: the center has not answered yet. Nothing
            // but an update done is told this early, and that is told again.
            if self.center.as_ref().is_some_and(|c| c.asking()) && self.opened.elapsed() < ASK_WAIT
            {
                return false;
            }
            self.show(&plain(o), "");
            true
        }
    }

    /// `UNUserNotificationCenter`, through the Objective-C runtime. It is
    /// only there for a program in an app bundle (outside one, asking for it
    /// ends the process), so only Floe.app asks.
    mod center {
        use std::ffi::{CStr, CString, c_char, c_void};
        use std::sync::OnceLock;
        use std::sync::atomic::{AtomicU8, Ordering};

        type Id = *mut c_void;
        type Sel = *mut c_void;

        /// Opaque structures only used by address.
        #[repr(C)]
        struct Opaque {
            _private: [u8; 0],
        }

        #[link(name = "objc")]
        unsafe extern "C" {
            fn objc_getClass(name: *const c_char) -> Id;
            fn sel_registerName(name: *const c_char) -> Sel;
            fn objc_msgSend();
            fn objc_allocateClassPair(superclass: Id, name: *const c_char, extra: usize) -> Id;
            fn objc_registerClassPair(class: Id);
            fn class_addMethod(
                class: Id,
                name: Sel,
                imp: *const c_void,
                types: *const c_char,
            ) -> u8;
            fn objc_getProtocol(name: *const c_char) -> *mut c_void;
            fn class_addProtocol(class: Id, protocol: *mut c_void) -> u8;
            fn objc_autoreleasePoolPush() -> *mut c_void;
            fn objc_autoreleasePoolPop(pool: *mut c_void);
        }

        // Linked for the classes used by name (NSString, NSBundle, ...).
        #[link(name = "Foundation", kind = "framework")]
        unsafe extern "C" {}

        // libclosure and dyld, in libSystem.
        unsafe extern "C" {
            static _NSConcreteGlobalBlock: Opaque;
            fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
        }

        /// Loaded when Floe.app runs, not linked: a program alone never
        /// touches it.
        const FRAMEWORK: &CStr =
            c"/System/Library/Frameworks/UserNotifications.framework/UserNotifications";
        const RTLD_LAZY: i32 = 1;
        /// The category of a copy's progress, with the cancel button.
        const CATEGORY: &CStr = c"io.github.jollaman999.floe.copy";
        const CANCEL_ACTION: &CStr = c"cancel";
        /// UNAuthorizationOptionAlert.
        const ALERT: usize = 1 << 2;
        /// UNNotificationActionOptionDestructive: the button shows in red.
        const DESTRUCTIVE: usize = 1 << 1;
        /// UNNotificationPresentationOptionAlert, List and Banner: shown
        /// while Floe is the active program too (Alert before macOS 11).
        const PRESENT: usize = (1 << 2) | (1 << 3) | (1 << 4);

        /// Whether the user allows Floe's notifications: asking, yes, no.
        static ALLOWED: AtomicU8 = AtomicU8::new(ASKING);
        const ASKING: u8 = 0;
        const YES: u8 = 1;
        const NO: u8 = 2;
        /// What the cancel button does, given the copy's id.
        static ON_CANCEL: OnceLock<super::OnCancel> = OnceLock::new();

        /// `objc_msgSend` with the signature of the method called. The
        /// runtime entry point has none of its own and must be called
        /// through the right one.
        macro_rules! msg {
            ($ret:ty; $obj:expr, $sel:expr $(, $arg:expr => $t:ty)*) => {{
                let f: unsafe extern "C" fn(Id, Sel $(, $t)*) -> $ret =
                    std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
                f($obj, sel($sel) $(, $arg)*)
            }};
        }

        /// # Safety
        /// Calls into the Objective-C runtime.
        unsafe fn sel(name: &CStr) -> Sel {
            unsafe { sel_registerName(name.as_ptr()) }
        }

        /// # Safety
        /// Calls into the Objective-C runtime.
        unsafe fn class(name: &CStr) -> Id {
            unsafe { objc_getClass(name.as_ptr()) }
        }

        /// An autorelease pool for the calls made while it lives.
        struct Pool(*mut c_void);

        impl Pool {
            fn new() -> Pool {
                // SAFETY: popped on drop, on the same thread.
                Pool(unsafe { objc_autoreleasePoolPush() })
            }
        }

        impl Drop for Pool {
            fn drop(&mut self) {
                // SAFETY: pushed by `Pool::new`.
                unsafe { objc_autoreleasePoolPop(self.0) }
            }
        }

        /// An autoreleased `NSString` of `s`, without its NULs.
        ///
        /// # Safety
        /// Calls into Foundation; keep a pool alive around it.
        unsafe fn ns_string(s: &str) -> Id {
            let c = CString::new(s.replace('\0', "")).unwrap_or_default();
            unsafe {
                msg!(Id; class(c"NSString"), c"stringWithUTF8String:", c.as_ptr() => *const c_char)
            }
        }

        /// The text of the `NSString` `s`.
        ///
        /// # Safety
        /// Calls into Foundation; `s` is an `NSString` or nil.
        unsafe fn text(s: Id) -> String {
            if s.is_null() {
                return String::new();
            }
            unsafe {
                let p = msg!(*const c_char; s, c"UTF8String");
                if p.is_null() {
                    return String::new();
                }
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }

        /// A block literal (the clang Blocks ABI) that captures nothing,
        /// so it lives for good and copying it gives itself.
        #[repr(C)]
        struct Block {
            isa: *const Opaque,
            flags: i32,
            reserved: i32,
            invoke: *const c_void,
            descriptor: *const Descriptor,
        }

        /// The descriptor of a [`Block`], with its signature.
        #[repr(C)]
        struct Descriptor {
            reserved: usize,
            size: usize,
            signature: *const c_char,
        }

        // SAFETY: never changed; they point to statics only.
        unsafe impl Sync for Block {}
        unsafe impl Sync for Descriptor {}

        const BLOCK_IS_GLOBAL: i32 = 1 << 28;
        const BLOCK_HAS_SIGNATURE: i32 = 1 << 30;

        /// The header every block starts with: how a block passed in is
        /// called.
        #[repr(C)]
        struct BlockHeader {
            isa: *const c_void,
            flags: i32,
            reserved: i32,
            invoke: *const c_void,
        }

        /// `void (^)(BOOL granted, NSError *error)`: the answer to the
        /// request for permission.
        static AUTHORIZED: Block = Block {
            isa: &raw const _NSConcreteGlobalBlock,
            flags: BLOCK_IS_GLOBAL | BLOCK_HAS_SIGNATURE,
            reserved: 0,
            invoke: authorized as unsafe extern "C" fn(*const Block, u8, Id) as *const c_void,
            descriptor: &AUTHORIZED_DESCRIPTOR,
        };
        static AUTHORIZED_DESCRIPTOR: Descriptor = Descriptor {
            reserved: 0,
            size: size_of::<Block>(),
            signature: c"v20@?0B8@12".as_ptr(),
        };

        /// `void (^)(NSSet *categories)`: the categories registered.
        static CATEGORIES: Block = Block {
            isa: &raw const _NSConcreteGlobalBlock,
            flags: BLOCK_IS_GLOBAL | BLOCK_HAS_SIGNATURE,
            reserved: 0,
            invoke: categories as unsafe extern "C" fn(*const Block, Id) as *const c_void,
            descriptor: &CATEGORIES_DESCRIPTOR,
        };
        static CATEGORIES_DESCRIPTOR: Descriptor = Descriptor {
            reserved: 0,
            size: size_of::<Block>(),
            signature: c"v16@?0@8".as_ptr(),
        };

        unsafe extern "C" fn authorized(_block: *const Block, granted: u8, error: Id) {
            let _pool = Pool::new();
            if granted != 0 {
                ALLOWED.store(YES, Ordering::Release);
                eprintln!("floe: notifications allowed");
                return;
            }
            ALLOWED.store(NO, Ordering::Release);
            // SAFETY: an NSError or nil.
            let why = if error.is_null() {
                String::new()
            } else {
                unsafe { text(msg!(Id; error, c"localizedDescription")) }
            };
            eprintln!(
                "floe: notifications not allowed{}: shown through osascript",
                if why.is_empty() {
                    why
                } else {
                    format!(" ({why})")
                }
            );
        }

        unsafe extern "C" fn categories(_block: *const Block, set: Id) {
            let _pool = Pool::new();
            // SAFETY: an NSSet.
            let n = if set.is_null() {
                0
            } else {
                unsafe { msg!(usize; set, c"count") }
            };
            eprintln!("floe: notification categories registered: {n}");
        }

        /// `userNotificationCenter:didReceiveNotificationResponse:
        /// withCompletionHandler:`: the user pressed the cancel button of a
        /// copy's notification (or the notification itself).
        unsafe extern "C" fn did_receive(
            _this: Id,
            _sel: Sel,
            _center: Id,
            response: Id,
            done: *const BlockHeader,
        ) {
            let _pool = Pool::new();
            // SAFETY: a UNNotificationResponse.
            let (action, id) = unsafe {
                let action = text(msg!(Id; response, c"actionIdentifier"));
                let note = msg!(Id; response, c"notification");
                let request = msg!(Id; note, c"request");
                (action, text(msg!(Id; request, c"identifier")))
            };
            if action.as_bytes() == CANCEL_ACTION.to_bytes()
                && let Some(copy) = super::super::cancel_id(&id)
                && let Some(f) = ON_CANCEL.get()
            {
                f(copy);
            }
            // SAFETY: the `void (^)(void)` the center passes.
            unsafe { call_done(done, None) };
        }

        /// `userNotificationCenter:willPresentNotification:
        /// withCompletionHandler:`: shown while Floe is the active program
        /// too, as when it is not.
        unsafe extern "C" fn will_present(
            _this: Id,
            _sel: Sel,
            _center: Id,
            _note: Id,
            done: *const BlockHeader,
        ) {
            // SAFETY: the `void (^)(UNNotificationPresentationOptions)` the
            // center passes.
            unsafe { call_done(done, Some(PRESENT)) };
        }

        /// Calls the completion handler `done`, with `options` when it
        /// takes them.
        ///
        /// # Safety
        /// `done` is a block of that signature, or null.
        unsafe fn call_done(done: *const BlockHeader, options: Option<usize>) {
            if done.is_null() {
                return;
            }
            unsafe {
                let invoke = (*done).invoke;
                match options {
                    None => {
                        let f: unsafe extern "C" fn(*const BlockHeader) =
                            std::mem::transmute(invoke);
                        f(done)
                    }
                    Some(o) => {
                        let f: unsafe extern "C" fn(*const BlockHeader, usize) =
                            std::mem::transmute(invoke);
                        f(done, o)
                    }
                }
            }
        }

        /// The delegate that hears the buttons; made once.
        ///
        /// # Safety
        /// Calls into the Objective-C runtime.
        unsafe fn delegate() -> Option<Id> {
            unsafe {
                let cls = objc_allocateClassPair(
                    class(c"NSObject"),
                    c"FloeNotificationDelegate".as_ptr(),
                    0,
                );
                if cls.is_null() {
                    return None;
                }
                let receive: unsafe extern "C" fn(Id, Sel, Id, Id, *const BlockHeader) =
                    did_receive;
                let present: unsafe extern "C" fn(Id, Sel, Id, Id, *const BlockHeader) =
                    will_present;
                class_addMethod(
                    cls,
                    sel(c"userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:"),
                    receive as *const c_void,
                    c"v@:@@@?".as_ptr(),
                );
                class_addMethod(
                    cls,
                    sel(c"userNotificationCenter:willPresentNotification:withCompletionHandler:"),
                    present as *const c_void,
                    c"v@:@@@?".as_ptr(),
                );
                let protocol = objc_getProtocol(c"UNUserNotificationCenterDelegate".as_ptr());
                if !protocol.is_null() {
                    class_addProtocol(cls, protocol);
                }
                objc_registerClassPair(cls);
                let obj = msg!(Id; msg!(Id; cls, c"alloc"), c"init");
                (!obj.is_null()).then_some(obj)
            }
        }

        /// The notification center of Floe.app.
        pub struct Center {
            center: Id,
            /// The text of the cancel button as registered.
            button: String,
            /// For the identifiers of notifications about no copy.
            count: u64,
        }

        // SAFETY: the notification center may be used from any thread; this
        // one is used from the notification thread only.
        unsafe impl Send for Center {}

        /// The notification center, when this program runs from Floe.app:
        /// it asks the user once to allow Floe's notifications, and the
        /// cancel button, reading `cancel`, calls `on_cancel` with the
        /// copy's id.
        pub fn open(on_cancel: super::OnCancel, cancel: &str) -> Option<Center> {
            crate::install::running_bundle()?;
            let _pool = Pool::new();
            // SAFETY: Foundation and UserNotifications calls with their
            // arguments; the center is asked for only once the process is
            // known to have a bundle.
            unsafe {
                let bundle = msg!(Id; class(c"NSBundle"), c"mainBundle");
                if bundle.is_null() || msg!(Id; bundle, c"bundleIdentifier").is_null() {
                    return None;
                }
                if dlopen(FRAMEWORK.as_ptr(), RTLD_LAZY).is_null() {
                    eprintln!(
                        "floe: no UserNotifications framework: notifications through osascript"
                    );
                    return None;
                }
                let cls = class(c"UNUserNotificationCenter");
                if cls.is_null() {
                    return None;
                }
                let center = msg!(Id; cls, c"currentNotificationCenter");
                if center.is_null() {
                    return None;
                }
                let center = msg!(Id; center, c"retain");
                let _ = ON_CANCEL.set(on_cancel);
                // Kept for good: the center holds its delegate weakly.
                if let Some(d) = delegate() {
                    msg!((); center, c"setDelegate:", d => Id);
                }
                eprintln!("floe: notifications from Floe.app; asking to show them");
                msg!((); center, c"requestAuthorizationWithOptions:completionHandler:",
                    ALERT => usize, &raw const AUTHORIZED => *const Block);
                let mut c = Center {
                    center,
                    button: String::new(),
                    count: 0,
                };
                c.register(cancel);
                Some(c)
            }
        }

        impl Center {
            /// Whether the user allows Floe's notifications.
            pub fn allowed(&self) -> bool {
                ALLOWED.load(Ordering::Acquire) == YES
            }

            /// Whether the user, or the center, has yet to say so.
            pub fn asking(&self) -> bool {
                ALLOWED.load(Ordering::Acquire) == ASKING
            }

            /// Registers the category of a copy's progress with a cancel
            /// button reading `button`, unless it is registered so.
            pub fn register(&mut self, button: &str) {
                if self.button == button {
                    return;
                }
                let _pool = Pool::new();
                // SAFETY: UserNotifications calls with their arguments.
                unsafe {
                    let action = msg!(Id; class(c"UNNotificationAction"),
                        c"actionWithIdentifier:title:options:",
                        ns_string(&CANCEL_ACTION.to_string_lossy()) => Id,
                        ns_string(button) => Id,
                        DESTRUCTIVE => usize);
                    let actions = msg!(Id; class(c"NSArray"), c"arrayWithObject:", action => Id);
                    let none = msg!(Id; class(c"NSArray"), c"array");
                    let category = msg!(Id; class(c"UNNotificationCategory"),
                        c"categoryWithIdentifier:actions:intentIdentifiers:options:",
                        ns_string(&CATEGORY.to_string_lossy()) => Id,
                        actions => Id,
                        none => Id,
                        0usize => usize);
                    let set = msg!(Id; class(c"NSSet"), c"setWithObject:", category => Id);
                    msg!((); self.center, c"setNotificationCategories:", set => Id);
                    msg!((); self.center, c"getNotificationCategoriesWithCompletionHandler:",
                        &raw const CATEGORIES => *const Block);
                }
                self.button = button.to_string();
            }

            /// Shows `title` and `body`, for copy `copy` if any: in place
            /// of that copy's notification, and with a cancel button
            /// reading `button` if any. Returns its identifier.
            pub fn post(
                &mut self,
                title: &str,
                body: &str,
                copy: Option<u64>,
                button: Option<&str>,
            ) -> String {
                // A copy's notifications share the identifier the cancel
                // button hands back: the end takes the progress's place.
                let id = match copy {
                    Some(c) => super::super::cancel_arg(c),
                    None => {
                        self.count += 1;
                        format!("floe-note-{}", self.count)
                    }
                };
                self.post_as(&id, title, body, button);
                id
            }

            /// Shows `title` and `body` as notification `id`, in place of
            /// the one of that identifier if any.
            pub fn post_as(&mut self, id: &str, title: &str, body: &str, button: Option<&str>) {
                let _pool = Pool::new();
                if let Some(b) = button {
                    self.register(b);
                }
                // SAFETY: UserNotifications calls with their arguments.
                unsafe {
                    let content = msg!(Id; msg!(Id; class(c"UNMutableNotificationContent"), c"alloc"), c"init");
                    if content.is_null() {
                        return;
                    }
                    msg!((); content, c"setTitle:", ns_string(title) => Id);
                    msg!((); content, c"setBody:", ns_string(body) => Id);
                    if button.is_some() {
                        msg!((); content, c"setCategoryIdentifier:",
                            ns_string(&CATEGORY.to_string_lossy()) => Id);
                    }
                    let request = msg!(Id; class(c"UNNotificationRequest"),
                        c"requestWithIdentifier:content:trigger:",
                        ns_string(id) => Id,
                        content => Id,
                        std::ptr::null_mut::<c_void>() => Id);
                    msg!((); content, c"release");
                    msg!((); self.center, c"addNotificationRequest:withCompletionHandler:",
                        request => Id, std::ptr::null::<Block>() => *const Block);
                }
            }

            /// Takes copy `copy`'s notification away.
            pub fn remove(&mut self, copy: u64) {
                let _pool = Pool::new();
                // SAFETY: UserNotifications calls with their arguments.
                unsafe {
                    let ids = msg!(Id; class(c"NSArray"), c"arrayWithObject:",
                        ns_string(&super::super::cancel_arg(copy)) => Id);
                    msg!((); self.center, c"removeDeliveredNotificationsWithIdentifiers:", ids => Id);
                }
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
mod backend {
    use super::{Backend, OnCancel, Show};

    struct Log;

    pub fn open(_: OnCancel) -> Box<dyn Backend + Send> {
        Box::new(Log)
    }

    impl Backend for Log {
        fn show(&mut self, s: &Show, _: &str) {
            if let Show::Note { title, body, .. } | Show::Again { title, body, .. } = s {
                eprintln!("floe: {title}: {body}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::collections::HashMap;
    #[cfg(target_os = "linux")]
    use std::sync::Arc;

    #[cfg(target_os = "linux")]
    use proto::bus::{Connection, block_on};

    const ID: u64 = 0xab;

    fn receiving(got: u64, total: u64) -> Notice {
        Notice::Receiving {
            id: ID,
            items: 3,
            got,
            total,
        }
    }

    fn body(s: Option<Show>) -> Option<String> {
        match s {
            Some(Show::Note { body, .. }) => Some(body),
            _ => None,
        }
    }

    #[test]
    fn progress_is_shown_once_a_second_and_after_a_step_at_most() {
        let t0 = Instant::now();
        let s = |ms: u64| t0 + Duration::from_millis(ms);
        let gib = 1u64 << 30;
        let mut p = Planner::new(
            Lang::En,
            Pace {
                first: Duration::from_secs(1),
                gap: Duration::from_secs(1),
                step: 10,
            },
        );
        assert_eq!(
            p.plan(&receiving(0, 10 * gib), s(0)),
            None,
            "not at the start"
        );
        assert_eq!(
            p.plan(&receiving(gib / 2, 10 * gib), s(500)),
            None,
            "not within the first second"
        );
        assert_eq!(
            p.plan(&receiving(gib, 10 * gib), s(1000)),
            Some(Show::Note {
                title: "Receiving files".into(),
                body: "3 items, 1.0 GiB of 10.0 GiB: 10%".into(),
                kind: Kind::Progress(10),
                copy: Some(ID),
                amount: "3 items, 1.0 GiB of 10.0 GiB".into(),
                group: None,
            })
        );
        // Half a second after the last one: not shown, though a step on.
        assert_eq!(p.plan(&receiving(2 * gib, 10 * gib), s(1500)), None);
        // A second after it but less than a step further on: not shown.
        assert_eq!(p.plan(&receiving(gib + gib / 2, 10 * gib), s(2000)), None);
        assert_eq!(
            body(p.plan(&receiving(2 * gib, 10 * gib), s(2100))).as_deref(),
            Some("3 items, 2.0 GiB of 10.0 GiB: 20%")
        );
        // Past 4 GiB the percent is right.
        assert_eq!(
            body(p.plan(&receiving(9 * gib, 10 * gib), s(4000))).as_deref(),
            Some("3 items, 9.0 GiB of 10.0 GiB: 90%")
        );

        // The same, step 1 (Windows): every second.
        let mut p = Planner::new(Lang::En, PACE);
        p.plan(&receiving(0, 100), s(0));
        let shown: Vec<u64> = (1..=10u64)
            .filter(|i| p.plan(&receiving(*i * 9, 100), s(*i * 400)).is_some())
            .collect();
        // Updates at 1.2 s, 2.4 s, 3.6 s: a second apart at least.
        assert_eq!(shown, [3, 6, 9]);

        // Linux: the first a second after the start, then 3 seconds apart.
        let mut p = Planner::new(Lang::En, PACE_LINUX);
        p.plan(&receiving(0, 100), s(0));
        let shown: Vec<u64> = (1..=20u64)
            .filter(|i| p.plan(&receiving(*i * 4, 100), s(*i * 400)).is_some())
            .collect();
        // At 1.2 s, 4.4 s, 7.6 s.
        assert_eq!(shown, [3, 11, 19]);
    }

    #[test]
    fn the_end_of_a_copy_replaces_its_progress() {
        let t0 = Instant::now();
        let mut p = Planner::new(Lang::En, PACE_LINUX);
        p.plan(&receiving(0, 2000), t0);
        assert!(
            p.plan(&receiving(1000, 2000), t0 + Duration::from_secs(1))
                .is_some()
        );
        let done = Notice::Received {
            id: ID,
            items: 1,
            total: 2000,
            dropped: false,
            pasted: false,
        };
        assert_eq!(
            p.plan(&done, t0 + Duration::from_secs(2)),
            Some(Show::Note {
                title: "Files received".into(),
                body: format!(
                    "1 item, 2.0 KiB. Paste with {} or in a file manager.",
                    paste_key(Lang::En)
                ),
                kind: Kind::Done,
                copy: Some(ID),
                amount: String::new(),
                group: None,
            })
        );
        // Pasted while it came: in there, nothing more to paste.
        let pasted = Notice::Received {
            id: ID,
            items: 1,
            total: 2000,
            dropped: false,
            pasted: true,
        };
        assert_eq!(
            body(p.plan(&pasted, t0 + Duration::from_secs(2))).as_deref(),
            Some("1 item, 2.0 KiB. Pasted where you pasted them.")
        );
        // Dropped by a drag: the progress goes, nothing else.
        p.plan(&receiving(0, 2000), t0);
        p.plan(&receiving(1000, 2000), t0 + Duration::from_secs(1));
        let dropped = Notice::Received {
            id: ID,
            items: 1,
            total: 2000,
            dropped: true,
            pasted: false,
        };
        assert_eq!(
            p.plan(&dropped, t0 + Duration::from_secs(2)),
            Some(Show::Close)
        );
        assert_eq!(p.plan(&dropped, t0 + Duration::from_secs(3)), None);
        // Called off: said only when its progress was on screen.
        let off = Notice::NotReceived {
            id: ID,
            why: Reason::CalledOff,
        };
        assert_eq!(p.plan(&off, t0), None);
        p.plan(&receiving(0, 2000), t0);
        p.plan(&receiving(1000, 2000), t0 + Duration::from_secs(1));
        assert_eq!(
            body(p.plan(&off, t0 + Duration::from_secs(2))).as_deref(),
            Some("Called off.")
        );
    }

    fn of(id: u64, got: u64) -> Notice {
        Notice::Receiving {
            id,
            items: 1,
            got,
            total: 100,
        }
    }

    fn received(id: u64, dropped: bool) -> Notice {
        Notice::Received {
            id,
            items: 1,
            total: 100,
            dropped,
            pasted: false,
        }
    }

    fn copy_of(s: Option<Show>) -> Option<Option<u64>> {
        match s {
            Some(Show::Note { copy, .. }) => Some(copy),
            _ => None,
        }
    }

    #[test]
    fn copies_coming_in_at_once_share_one_progress() {
        let t0 = Instant::now();
        let s = |ms: u64| t0 + Duration::from_millis(ms);
        let (a, b, c) = (ID, ID + 1, ID + 2);
        // Three files dragged one after the other.
        let mut p = Planner::new(Lang::En, PACE);
        assert_eq!(p.plan(&of(a, 0), s(0)), None);
        assert_eq!(p.plan(&of(b, 0), s(100)), None);
        assert_eq!(p.plan(&of(c, 0), s(200)), None);
        assert_eq!(
            p.plan(&of(b, 30), s(1000)),
            Some(Show::Note {
                title: "Receiving files".into(),
                body: "3 items, 30 B of 300 B: 10%".into(),
                kind: Kind::Progress(10),
                copy: Some(a),
                amount: "3 items, 30 B of 300 B".into(),
                group: None,
            })
        );
        assert_eq!(p.plan(&of(c, 60), s(1500)), None, "within a second");
        assert_eq!(
            body(p.plan(&of(a, 90), s(2000))).as_deref(),
            Some("3 items, 180 B of 300 B: 60%"),
            "all of them together"
        );
        // One in: counted as in, the progress stays theirs.
        assert_eq!(p.plan(&received(a, true), s(2100)), None);
        let next = p.plan(&of(b, 90), s(3000));
        assert_eq!(
            body(next.clone()).as_deref(),
            Some("1 of 3 items in, 250 B of 300 B: 83%")
        );
        assert_eq!(copy_of(next), Some(Some(a)));
        assert_eq!(p.plan(&received(c, true), s(3100)), None);
        // The last in: the progress goes.
        assert_eq!(p.plan(&received(b, true), s(3200)), Some(Show::Close));
        assert_eq!(p.plan(&received(b, true), s(3300)), None);
        // The next begin anew.
        let d = ID + 3;
        assert_eq!(p.plan(&of(d, 10), s(4000)), None);
        assert_eq!(
            body(p.plan(&of(d, 50), s(5000))).as_deref(),
            Some("1 item, 50 B of 100 B: 50%")
        );

        // The count changing shows though the percent stays.
        let mut p = Planner::new(Lang::En, PACE);
        p.plan(&of(a, 0), s(0));
        assert!(p.plan(&of(a, 50), s(1000)).is_some());
        p.plan(&of(b, 50), s(1100));
        assert_eq!(
            body(p.plan(&of(a, 50), s(2000))).as_deref(),
            Some("2 items, 100 B of 200 B: 50%")
        );

        // In the settings' language.
        let mut p = Planner::new(Lang::Ko, PACE);
        p.plan(&of(a, 0), s(0));
        p.plan(&of(b, 0), s(10));
        assert!(p.plan(&of(a, 50), s(1000)).is_some());
        p.plan(&received(a, true), s(1100));
        assert_eq!(
            body(p.plan(&of(b, 50), s(2000))).as_deref(),
            Some("항목 2개 중 1개 받음, 200 B 중 150 B: 75%")
        );
    }

    #[test]
    fn an_end_among_copies_coming_in_at_once_leaves_their_progress_in_place() {
        let t0 = Instant::now();
        let s = |ms: u64| t0 + Duration::from_millis(ms);
        let (a, b) = (ID, ID + 1);
        let start = |p: &mut Planner| {
            p.plan(&of(a, 0), s(0));
            p.plan(&of(b, 0), s(10));
            assert_eq!(copy_of(p.plan(&of(a, 50), s(1000))), Some(Some(a)));
        };
        // For the clipboard: the first in counts in their progress, and
        // the last says all of them in the progress's place.
        let mut p = Planner::new(Lang::En, PACE);
        start(&mut p);
        assert_eq!(p.plan(&received(a, false), s(1100)), None);
        let last = p.plan(&received(b, false), s(1200));
        assert!(
            matches!(&last, Some(Show::Note { title, kind: Kind::Done, .. })
            if title == "Files received")
        );
        assert_eq!(
            body(last.clone()).as_deref(),
            Some(
                format!(
                    "2 items, 200 B. Paste with {} or in a file manager.",
                    paste_key(Lang::En)
                )
                .as_str()
            )
        );
        assert_eq!(copy_of(last), Some(Some(a)));
        assert!(p.queued().is_empty());

        // The last failing: those in are told in the progress's place, the
        // failure on its own after it.
        let mut p = Planner::new(Lang::En, PACE);
        start(&mut p);
        assert_eq!(p.plan(&received(a, false), s(1100)), None);
        let lost = Notice::NotReceived {
            id: b,
            why: Reason::ConnectionLost,
        };
        let last = p.plan(&lost, s(1200));
        assert_eq!(
            body(last.clone()).as_deref(),
            Some(
                format!(
                    "1 item, 100 B. Paste with {} or in a file manager.",
                    paste_key(Lang::En)
                )
                .as_str()
            )
        );
        assert_eq!(copy_of(last), Some(Some(a)));
        let after = p.queued();
        assert!(matches!(
            after.as_slice(),
            [Show::Note {
                group: Some(Group::NotReceived),
                copy: None,
                ..
            }]
        ));
        assert!(p.queued().is_empty(), "once");

        // A failure among them is told on its own; the others' progress
        // goes on, without it.
        let mut p = Planner::new(Lang::En, PACE);
        start(&mut p);
        let sum = Notice::NotReceived {
            id: a,
            why: Reason::Checksum,
        };
        let failed = p.plan(&sum, s(1100));
        assert!(matches!(
            &failed,
            Some(Show::Note {
                group: Some(Group::NotReceived),
                ..
            })
        ));
        assert_eq!(copy_of(failed), Some(None));
        let next = p.plan(&of(b, 70), s(2000));
        assert_eq!(
            body(next.clone()).as_deref(),
            Some("1 item, 70 B of 100 B: 70%")
        );
        assert_eq!(copy_of(next), Some(Some(a)));

        // Before their progress shows, a failure is a note of its own.
        let mut p = Planner::new(Lang::En, PACE);
        p.plan(&of(a, 0), s(0));
        p.plan(&of(b, 0), s(10));
        assert_eq!(copy_of(p.plan(&sum, s(100))), Some(None));
    }

    #[test]
    fn copies_pasted_while_they_came_at_once_end_in_one_note() {
        let t0 = Instant::now();
        let s = |ms: u64| t0 + Duration::from_millis(ms);
        let (a, b, c) = (ID, ID + 1, ID + 2);
        let pasted = |id| Notice::Received {
            id,
            items: 1,
            total: 100,
            dropped: false,
            pasted: true,
        };
        let mut p = Planner::new(Lang::Ko, PACE);
        for (i, id) in [a, b, c].into_iter().enumerate() {
            p.plan(&of(id, 0), s(10 * i as u64));
        }
        assert_eq!(copy_of(p.plan(&of(a, 30), s(1000))), Some(Some(a)));
        // The first two in say nothing of their own.
        assert_eq!(p.plan(&pasted(b), s(1100)), None);
        assert_eq!(p.plan(&pasted(a), s(1200)), None);
        assert!(p.queued().is_empty());
        let last = p.plan(&pasted(c), s(1300));
        assert_eq!(
            body(last.clone()).as_deref(),
            Some("항목 3개, 300 B. 붙여 넣은 곳에 들어갔습니다.")
        );
        assert_eq!(copy_of(last), Some(Some(a)), "in the progress's place");
        assert!(p.queued().is_empty());

        // On a toast backend: the end replaces the progress, nothing more.
        let mut on = OnScreen::default();
        let mut p = Planner::new(Lang::En, PACE);
        let mut calls = Vec::new();
        let mut show = |p: &mut Planner, n: Notice, at| {
            for sh in p.plan(&n, s(at)).into_iter().chain(p.queued()) {
                calls.extend(on.calls(&sh, true));
            }
        };
        for (i, id) in [a, b, c].into_iter().enumerate() {
            show(&mut p, of(id, 0), 10 * i as u64);
        }
        show(&mut p, of(a, 30), 1000);
        show(&mut p, pasted(b), 1100);
        show(&mut p, pasted(a), 1200);
        show(&mut p, pasted(c), 1300);
        assert_eq!(calls, [Call::New(Some(a)), Call::Replace(a)]);

        // Copies gone quiet with some in: those are told before the next
        // ones begin.
        let mut p = Planner::new(Lang::En, PACE);
        p.plan(&of(a, 0), s(0));
        p.plan(&of(b, 0), s(10));
        assert!(p.plan(&of(a, 20), s(1000)).is_some());
        assert_eq!(p.plan(&pasted(a), s(1100)), None);
        let later = 1100 + HOLD.as_millis() as u64 + 1;
        assert_eq!(p.plan(&of(c, 0), s(later)), None, "starts over");
        let told = p.queued();
        assert_eq!(told.len(), 1);
        assert_eq!(
            body(told.into_iter().next()).as_deref(),
            Some("1 item, 100 B. Pasted where you pasted them.")
        );
    }

    #[test]
    fn the_cancel_button_of_copies_coming_in_at_once_calls_off_all_of_them() {
        let t0 = Instant::now();
        let s = |ms: u64| t0 + Duration::from_millis(ms);
        let (a, b, c) = (ID, ID + 1, ID + 2);
        let mut p = Planner::new(Lang::En, PACE);
        for (i, id) in [a, b, c].into_iter().enumerate() {
            p.plan(&of(id, 0), s(10 * i as u64));
        }
        assert!(p.plan(&of(a, 30), s(1000)).is_some());
        assert_eq!(p.called_off(a), [a, b, c]);
        p.plan(&received(a, true), s(1100));
        assert_eq!(p.called_off(a), [b, c], "not the one in");
        assert_eq!(p.called_off(b), [b], "not theirs: that copy alone");
        // Called off: no word until the last, which takes the progress's
        // place.
        let off = |id| Notice::NotReceived {
            id,
            why: Reason::CalledOff,
        };
        assert_eq!(p.plan(&off(b), s(1200)), None);
        let last = p.plan(&off(c), s(1201));
        assert_eq!(body(last.clone()).as_deref(), Some("Called off."));
        assert_eq!(copy_of(last), Some(Some(a)));
        assert_eq!(p.called_off(a), [a], "over");

        // The thread calls each off when the button is pressed.
        struct Nowhere;
        impl Backend for Nowhere {
            fn show(&mut self, _: &Show, _: &str) {}
        }
        let (tx, rx) = mpsc::channel();
        for id in [a, b, c] {
            tx.send(Msg::Notice(of(id, 0))).unwrap();
        }
        tx.send(Msg::Notice(received(b, true))).unwrap();
        tx.send(Msg::Cancel(a)).unwrap();
        tx.send(Msg::Cancel(ID + 9)).unwrap();
        drop(tx);
        let called = Mutex::new(Vec::new());
        run(rx, Box::new(Nowhere), |id| lock(&called).push(id));
        assert_eq!(*lock(&called), [a, c, ID + 9]);
    }

    #[test]
    fn notifications_turned_off_take_the_progress_away() {
        struct Seen(std::sync::Arc<Mutex<Vec<Show>>>);
        impl Backend for Seen {
            fn show(&mut self, s: &Show, _: &str) {
                lock(&self.0).push(s.clone());
            }
            fn pace(&self) -> Pace {
                Pace {
                    first: Duration::ZERO,
                    ..PACE
                }
            }
        }
        let off = || Msg::Settings {
            on: false,
            lang: Lang::En,
        };
        let shown = |msgs: Vec<Msg>| {
            let (tx, rx) = mpsc::channel();
            for m in msgs {
                tx.send(m).unwrap();
            }
            drop(tx);
            let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
            run(rx, Box::new(Seen(seen.clone())), |_| {});
            let seen = lock(&seen);
            seen.iter()
                .map(|s| matches!(s, Show::Close))
                .collect::<Vec<_>>()
        };
        let coming = || {
            Msg::Notice(Notice::Receiving {
                id: ID,
                items: 1,
                got: 50,
                total: 100,
            })
        };
        assert_eq!(shown(vec![coming(), off(), off()]), [false, true]);
        assert!(shown(vec![off(), coming()]).is_empty(), "nothing on screen");
    }

    #[test]
    fn copies_gone_quiet_leave_the_progress_to_those_still_heard() {
        let t0 = Instant::now();
        let s = |ms: u64| t0 + Duration::from_millis(ms);
        let (a, b) = (ID, ID + 1);
        let hold = HOLD.as_millis() as u64;
        let mut p = Planner::new(Lang::En, PACE);
        p.plan(&of(a, 0), s(0));
        p.plan(&of(b, 0), s(10));
        assert!(p.plan(&of(a, 20), s(1000)).is_some());
        // `a` heard no more: counted no more.
        assert_eq!(
            body(p.plan(&of(b, 50), s(1000 + hold))).as_deref(),
            Some("1 item, 50 B of 100 B: 50%")
        );
        assert_eq!(p.called_off(a), [b]);
        // All gone quiet: the next one begins anew.
        let c = ID + 2;
        let later = 1000 + 2 * hold;
        assert_eq!(p.plan(&of(c, 10), s(later)), None, "starts over");
        assert_eq!(copy_of(p.plan(&of(c, 30), s(later + 1000))), Some(Some(c)));
    }

    #[test]
    fn many_copies_at_once_are_counted_in_one_progress_and_fail_in_one_note() {
        let t0 = Instant::now();
        let s = |ms: u64| t0 + Duration::from_millis(ms);
        let mut p = Planner::new(Lang::En, PACE);
        p.plan(&of(ID, 0), s(0));
        for i in 1..=5 {
            assert_eq!(p.plan(&of(ID + i, 0), s(10 * i)), None);
        }
        assert_eq!(
            body(p.plan(&of(ID, 30), s(1000))).as_deref(),
            Some("6 items, 30 B of 600 B: 5%")
        );
        // One of them in: counted so.
        assert_eq!(p.plan(&received(ID + 1, true), s(1100)), None);
        assert_eq!(
            body(p.plan(&of(ID, 60), s(2100))).as_deref(),
            Some("1 of 6 items in, 160 B of 600 B: 26%")
        );
        // The connection goes: told once, and the progress goes.
        let lost = |id| Notice::NotReceived {
            id,
            why: Reason::ConnectionLost,
        };
        let told: Vec<Show> = [ID + 3, ID, ID + 2, ID + 4, ID + 5]
            .iter()
            .enumerate()
            .filter_map(|(i, id)| p.plan(&lost(*id), s(3000 + i as u64)))
            .collect();
        assert_eq!(told.len(), 2, "one note for five: {told:?}");
        assert!(matches!(&told[0], Show::Note { body, copy: None, .. }
            if body == "The connection was lost."));
        assert_eq!(told[1], Show::Close);
        // Later, or for another reason, it is told again.
        assert!(
            p.plan(&lost(ID + 9), s(3000 + COALESCE.as_millis() as u64 + 10))
                .is_some()
        );
        let quit = Notice::NotReceived {
            id: ID + 10,
            why: Reason::Quit,
        };
        assert_eq!(
            body(p.plan(&quit, s(9000))).as_deref(),
            Some("Floe was quit on this computer.")
        );
        let not_sent = Notice::NotSent {
            why: Reason::ConnectionLost,
        };
        assert!(p.plan(&not_sent, s(9000)).is_some());
        assert_eq!(p.plan(&not_sent, s(9100)), None);
    }

    fn coming(id: u64, items: usize, got: u64, total: u64) -> Notice {
        Notice::Receiving {
            id,
            items,
            got,
            total,
        }
    }

    fn came(id: u64, items: usize, total: u64) -> Notice {
        Notice::Received {
            id,
            items,
            total,
            dropped: false,
            pasted: false,
        }
    }

    fn pasted_note(what: &str) -> String {
        format!(
            "{what}. Paste with {} or in a file manager.",
            paste_key(Lang::En)
        )
    }

    #[test]
    fn copies_coming_in_at_once_add_up_only_those_still_among_them() {
        let t0 = Instant::now();
        let s = |ms: u64| t0 + Duration::from_millis(ms);
        let hold = HOLD.as_millis() as u64;
        let (a, b, c, d) = (ID, ID + 1, ID + 2, ID + 3);

        // One in, a small one of two items in at once among them, and one
        // more after: their items counted, the three in among them.
        let seen = |lang| {
            let mut p = Planner::new(lang, PACE);
            p.plan(&coming(a, 1, 0, 100), s(0));
            p.plan(&coming(b, 1, 0, 300), s(10));
            assert!(p.plan(&coming(a, 1, 50, 100), s(1000)).is_some());
            p.plan(&coming(c, 2, 0, 20), s(1100));
            assert_eq!(p.plan(&came(c, 2, 20), s(1100)), None);
            assert_eq!(p.plan(&came(a, 1, 100), s(1500)), None);
            p.plan(&coming(d, 1, 0, 500), s(1600));
            body(p.plan(&coming(b, 1, 150, 300), s(2000)))
        };
        assert_eq!(
            seen(Lang::En).as_deref(),
            Some("3 of 5 items in, 270 B of 920 B: 29%")
        );
        assert_eq!(
            seen(Lang::Ko).as_deref(),
            Some("항목 5개 중 3개 받음, 920 B 중 270 B: 29%")
        );

        // One item in, in a language that says it in the singular.
        let mut p = Planner::new(Lang::Fr, PACE);
        p.plan(&coming(a, 1, 0, 100), s(0));
        p.plan(&coming(b, 2, 0, 200), s(10));
        assert!(p.plan(&coming(a, 1, 50, 100), s(1000)).is_some());
        assert_eq!(p.plan(&came(a, 1, 100), s(1100)), None);
        assert_eq!(
            body(p.plan(&coming(b, 2, 50, 200), s(2000))).as_deref(),
            Some("1 élément reçu sur 3, 150 B sur 300 B : 50 %")
        );

        // One that fails or is called off goes, with its items and size.
        let mut p = Planner::new(Lang::En, PACE);
        p.plan(&coming(a, 1, 0, 100), s(0));
        p.plan(&coming(b, 2, 0, 200), s(10));
        p.plan(&coming(c, 1, 0, 100), s(20));
        assert_eq!(
            body(p.plan(&coming(a, 1, 50, 100), s(1000))).as_deref(),
            Some("4 items, 50 B of 400 B: 12%")
        );
        let refused = Notice::NotReceived {
            id: b,
            why: Reason::NoSpace {
                needs: 300,
                free: 0,
            },
        };
        assert!(p.plan(&refused, s(1100)).is_some(), "told on its own");
        assert_eq!(
            body(p.plan(&coming(c, 1, 50, 100), s(2000))).as_deref(),
            Some("2 items, 100 B of 200 B: 50%")
        );
        let off = Notice::NotReceived {
            id: c,
            why: Reason::CalledOff,
        };
        assert_eq!(p.plan(&off, s(2100)), None);
        assert_eq!(
            body(p.plan(&coming(a, 1, 70, 100), s(3000))).as_deref(),
            Some("1 item, 70 B of 100 B: 70%")
        );
        assert_eq!(p.called_off(a), [a]);

        // One gone quiet goes; heard again, it is back.
        let mut p = Planner::new(Lang::En, PACE);
        p.plan(&coming(a, 1, 0, 100), s(0));
        p.plan(&coming(b, 1, 0, 100), s(10));
        assert!(p.plan(&coming(a, 1, 20, 100), s(1000)).is_some());
        assert_eq!(
            body(p.plan(&coming(a, 1, 60, 100), s(1000 + hold))).as_deref(),
            Some("1 item, 60 B of 100 B: 60%")
        );
        assert_eq!(
            body(p.plan(&coming(b, 1, 40, 100), s(2000 + hold))).as_deref(),
            Some("2 items, 100 B of 200 B: 50%")
        );
        assert_eq!(p.plan(&came(a, 1, 100), s(2100 + hold)), None);
        assert_eq!(
            body(p.plan(&came(b, 1, 100), s(2200 + hold))).as_deref(),
            Some(pasted_note("2 items, 200 B").as_str())
        );

        // One whose end says other items than its progress: the end's.
        let mut p = Planner::new(Lang::En, PACE);
        p.plan(&coming(a, 3, 0, 300), s(0));
        p.plan(&coming(b, 1, 0, 100), s(10));
        assert_eq!(
            body(p.plan(&coming(a, 3, 150, 300), s(1000))).as_deref(),
            Some("4 items, 150 B of 400 B: 37%")
        );
        assert_eq!(p.plan(&came(a, 2, 250), s(1100)), None);
        assert_eq!(
            body(p.plan(&coming(b, 1, 50, 100), s(2000))).as_deref(),
            Some("2 of 3 items in, 300 B of 350 B: 85%")
        );
        assert_eq!(
            body(p.plan(&came(b, 1, 100), s(2100))).as_deref(),
            Some(pasted_note("3 items, 350 B").as_str())
        );

        // The sender started again: those cut off go, the one in is told,
        // and the next copy begins anew.
        let mut p = Planner::new(Lang::En, PACE);
        p.plan(&coming(a, 1, 0, 100), s(0));
        p.plan(&coming(b, 1, 0, 100), s(10));
        p.plan(&coming(c, 1, 0, 100), s(20));
        assert!(p.plan(&coming(a, 1, 50, 100), s(1000)).is_some());
        assert_eq!(p.plan(&came(a, 1, 100), s(1100)), None);
        let lost = |id| Notice::NotReceived {
            id,
            why: Reason::ConnectionLost,
        };
        assert!(p.plan(&lost(b), s(1200)).is_some(), "told on its own");
        let last = p.plan(&lost(c), s(1200));
        assert_eq!(
            body(last.clone()).as_deref(),
            Some(pasted_note("1 item, 100 B").as_str())
        );
        assert_eq!(copy_of(last), Some(Some(a)));
        assert!(p.queued().is_empty(), "the loss told once");
        assert_eq!(p.plan(&coming(d, 1, 0, 100), s(3000)), None);
        let next = p.plan(&coming(d, 1, 50, 100), s(4000));
        assert_eq!(
            body(next.clone()).as_deref(),
            Some("1 item, 50 B of 100 B: 50%")
        );
        assert_eq!(copy_of(next), Some(Some(d)));
    }

    /// Drives `p` as the notification thread does: each of `notices` at
    /// its time, and a count of failures whenever one is due. What it
    /// shows, and when.
    fn drive(p: &mut Planner, notices: &[(Instant, Notice)]) -> Vec<(Instant, Show)> {
        let mut out = Vec::new();
        let due = |p: &mut Planner, until: Instant, out: &mut Vec<(Instant, Show)>| {
            while let Some(at) = p.due().filter(|at| *at <= until) {
                out.extend(p.recount(at).into_iter().map(|s| (at, s)));
            }
        };
        for (at, n) in notices {
            due(p, *at, &mut out);
            out.extend(p.plan(n, *at).map(|s| (*at, s)));
            out.extend(p.recount(*at).into_iter().map(|s| (*at, s)));
        }
        if let Some((last, _)) = notices.last() {
            due(p, *last + Duration::from_secs(3600), &mut out);
        }
        out
    }

    /// The counts said by `shows` after the first note, which they are to
    /// begin with.
    fn counts(shows: &[(Instant, Show)], group: Group) -> Vec<(Instant, u64)> {
        let Some((_, Show::Note { group: g, .. })) = shows.first() else {
            panic!("no note first: {shows:?}");
        };
        assert_eq!(*g, Some(group));
        shows[1..]
            .iter()
            .map(|(at, s)| match s {
                Show::Again { group: g, body, .. } if *g == group => {
                    let n = body.split(' ').next().unwrap().parse().unwrap();
                    (*at, n)
                }
                other => panic!("not a count: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn failures_for_one_reason_are_counted_in_their_first_note() {
        let t0 = Instant::now();
        let why = Reason::CopiesAtOnce;
        let refused = |i: u64| Notice::NotReceived {
            id: ID + i,
            why: why.clone(),
        };
        // 300 at once, 10 ms apart: the note at once, as before, and the
        // count once it is due.
        let mut p = Planner::new(Lang::En, PACE);
        let notices: Vec<_> = (0..300)
            .map(|i| (t0 + Duration::from_millis(10 * i), refused(i)))
            .collect();
        let shows = drive(&mut p, &notices);
        assert_eq!(
            shows[0],
            (
                t0,
                Show::Note {
                    title: "Files not received".into(),
                    body: "256 copies are coming in already.".into(),
                    kind: Kind::Failed,
                    copy: Some(ID),
                    amount: String::new(),
                    group: Some(Group::NotReceived),
                }
            )
        );
        assert_eq!(counts(&shows, Group::NotReceived), [(t0 + RECOUNT, 300)]);
        assert_eq!(
            shows[1].1,
            Show::Again {
                group: Group::NotReceived,
                title: "Files not received".into(),
                body: "300 copies: 256 copies are coming in already.".into(),
            }
        );

        // 300, 2 s apart: one note whose count goes up, no more often than
        // RECOUNT, to all of them.
        let mut p = Planner::new(Lang::En, PACE);
        let notices: Vec<_> = (0..300)
            .map(|i| (t0 + Duration::from_secs(2 * i), refused(i)))
            .collect();
        let shows = drive(&mut p, &notices);
        let counts = counts(&shows, Group::NotReceived);
        assert!((190..=200).contains(&counts.len()), "{}", counts.len());
        assert_eq!(counts.last().map(|c| c.1), Some(300));
        for w in counts.windows(2) {
            assert!(w[1].1 > w[0].1, "{w:?}");
            assert!(w[1].0 - w[0].0 >= RECOUNT, "{w:?}");
        }
        assert!(counts[0].0 - t0 >= RECOUNT);

        // In the settings' language; one alone says no count.
        let mut p = Planner::new(Lang::Ko, PACE);
        let shows = drive(
            &mut p,
            &[(t0, refused(0)), (t0 + Duration::from_secs(1), refused(1))],
        );
        assert!(
            matches!(&shows[1].1, Show::Again { body, .. }
                if body == "복사 2개: 이미 256개의 복사를 받고 있습니다."),
            "{shows:?}"
        );
        let mut p = Planner::new(Lang::En, PACE);
        assert_eq!(drive(&mut p, &[(t0, refused(0))]).len(), 1);
        assert_eq!(p.due(), None);
    }

    #[test]
    fn copies_not_sent_and_not_received_are_counted_apart() {
        let t0 = Instant::now();
        let s = |ms: u64| t0 + Duration::from_millis(ms);
        let not_sent = Notice::NotSent {
            why: Reason::NoChannel,
        };
        let lost = |id| Notice::NotReceived {
            id,
            why: Reason::ConnectionLost,
        };
        let mut p = Planner::new(Lang::En, PACE);
        let shows = drive(
            &mut p,
            &[
                (s(0), not_sent.clone()),
                (s(10), lost(ID)),
                (s(20), not_sent.clone()),
                (s(30), lost(ID + 1)),
                (s(40), lost(ID + 2)),
            ],
        );
        let groups: Vec<_> = shows
            .iter()
            .map(|(_, s)| match s {
                Show::Note { group, copy, .. } => (*group, *copy, String::new()),
                Show::Again { group, body, .. } => (Some(*group), None, body.clone()),
                Show::Close => (None, None, String::new()),
            })
            .collect();
        assert_eq!(
            groups,
            [
                (Some(Group::NotSent), None, String::new()),
                (Some(Group::NotReceived), Some(ID), String::new()),
                (
                    Some(Group::NotSent),
                    None,
                    "2 copies: No file connection to the other computer.".into()
                ),
                (
                    Some(Group::NotReceived),
                    None,
                    "3 copies: The connection was lost.".into()
                ),
            ]
        );
        // Another reason begins a note of its own, and is counted there.
        let mut p = Planner::new(Lang::En, PACE);
        let other = |id| Notice::NotReceived {
            id,
            why: Reason::Checksum,
        };
        let shows = drive(
            &mut p,
            &[
                (s(0), lost(ID)),
                (s(10), other(ID + 1)),
                (s(20), other(ID + 2)),
            ],
        );
        assert_eq!(shows.len(), 3, "{shows:?}");
        assert!(
            matches!(&shows[2].1, Show::Again { body, .. } if body.starts_with("2 copies: The SHA-256"))
        );
    }

    #[test]
    fn failures_of_copies_on_screen_are_counted_in_one_note_and_their_progress_goes() {
        let t0 = Instant::now();
        let s = |ms: u64| t0 + Duration::from_millis(ms);
        let of = |id: u64, got: u64| Notice::Receiving {
            id,
            items: 1,
            got,
            total: 100,
        };
        let lost = |id| Notice::NotReceived {
            id,
            why: Reason::ConnectionLost,
        };
        let mut p = Planner::new(Lang::En, PACE);
        let shows = drive(
            &mut p,
            &[
                (s(0), of(ID, 0)),
                (s(10), of(ID + 1, 0)),
                (s(1000), of(ID, 30)),
                (s(1500), lost(ID)),
                (s(1501), lost(ID + 1)),
            ],
        );
        let bodies: Vec<_> = shows
            .iter()
            .map(|(_, s)| match s {
                Show::Note {
                    body, copy, group, ..
                } => (body.clone(), *copy, *group),
                Show::Again { body, group, .. } => (body.clone(), None, Some(*group)),
                Show::Close => (String::new(), None, None),
            })
            .collect();
        assert_eq!(
            bodies[1..],
            [
                (
                    "The connection was lost.".into(),
                    None,
                    Some(Group::NotReceived)
                ),
                (String::new(), None, None),
                (
                    "2 copies: The connection was lost.".into(),
                    None,
                    Some(Group::NotReceived)
                ),
            ]
        );
        // One alone on screen is told in its place.
        let mut p = Planner::new(Lang::En, PACE);
        let shows = drive(
            &mut p,
            &[
                (s(0), of(ID, 0)),
                (s(1000), of(ID, 30)),
                (s(1500), lost(ID)),
            ],
        );
        assert!(
            matches!(&shows[1].1, Show::Note { copy: Some(c), group: Some(Group::NotReceived), .. }
            if *c == ID),
            "{shows:?}"
        );
    }

    #[test]
    fn every_text_is_there_in_every_language_with_its_blanks() {
        let all = [
            M::NotSent,
            M::Receiving,
            M::Received,
            M::NotReceived,
            M::DragCalledOff,
            M::Progress,
            M::Amount,
            M::ReceivedBody,
            M::PastedBody,
            M::ItemOne,
            M::ItemMany,
            M::TooMany,
            M::ListTooLarge,
            M::Renamed,
            M::RenamedOne,
            M::RenamedBody,
            M::LeftOutOne,
            M::LeftOutBody,
            M::PictureNotSent,
            M::FormattingNotSent,
            M::CopyNotSent,
            M::CopyMax,
            M::NoSpace,
            M::OverLimit,
            M::NoChannel,
            M::NoClipboard,
            M::Checksum,
            M::Lost,
            M::Damaged,
            M::Timeout,
            M::CalledOff,
            M::Quit,
            M::ItemsInOne,
            M::ItemsIn,
            M::SizeOf,
            M::Times,
            M::NeedsAccess,
            M::NeedsAccessBody,
            M::ServerChanged,
            M::ServerChangedBody,
            M::InputDropped,
            M::InputDroppedBody,
            M::CrossUnseen,
            M::CrossUnseenBody,
            M::RemoteSession,
            M::RemoteSessionBody,
            M::TakenOver,
            M::TakenOverBody,
            M::PushedOut,
            M::PushedOutBody,
            M::Cancel,
            M::UpdateOut,
            M::UpdateOutBody,
            M::UpdateManagedBody,
            M::UpdateButton,
            M::Updating,
            M::UpdatingBody,
            M::UpdateFailed,
            M::HelperBehind,
            M::HelperBehindBody,
            M::HelperFailed,
            M::HelperNoFirewall,
            M::UpdateTo,
            M::Updated,
        ];
        for m in all {
            let en = m.text(Lang::En);
            let blanks: Vec<&str> = ["{a}", "{b}", "{n}", "{k}"]
                .into_iter()
                .filter(|b| en.contains(b))
                .collect();
            for l in Lang::ALL {
                let t = m.text(l);
                assert!(!t.is_empty(), "{m:?} {l:?}");
                assert!(!t.contains('\u{2014}'), "{m:?} {l:?}: em dash");
                for b in &blanks {
                    assert!(t.contains(b), "{m:?} {l:?} lacks {b}");
                }
            }
        }
    }

    #[test]
    fn the_permission_notice_is_in_the_settings_language() {
        let mut p = Planner::new(Lang::En, PACE);
        p.set_lang(Lang::Ko);
        assert_eq!(
            p.permission(),
            Show::Note {
                title: "Floe가 손쉬운 사용 권한을 기다립니다".into(),
                body: "시스템 설정 > 개인정보 보호 및 보안 > 손쉬운 사용에서 Floe를 허용하세요. 허용하면 저절로 이어서 동작합니다.".into(),
                kind: Kind::Failed,
                copy: None,
                amount: String::new(),
                group: None,
            }
        );
    }

    #[test]
    fn the_cross_unseen_notice_is_in_the_settings_language() {
        let mut p = Planner::new(Lang::En, PACE);
        p.set_lang(Lang::Ko);
        let Show::Note {
            title, body, kind, ..
        } = p.cross_unseen()
        else {
            panic!("not a note");
        };
        assert_eq!(
            title,
            "관리자 권한 창이 앞에 있어 커서를 다른 컴퓨터로 옮길 수 없습니다"
        );
        assert!(body.starts_with("작업 관리자처럼"), "{body}");
        assert_eq!(kind, Kind::Failed);
    }

    #[test]
    fn the_remote_session_notice_is_in_the_settings_language() {
        let mut p = Planner::new(Lang::En, PACE);
        p.set_lang(Lang::Ko);
        let Show::Note {
            title, body, kind, ..
        } = p.remote_session()
        else {
            panic!("not a note");
        };
        assert_eq!(title, "원격으로 접속돼 있어 Floe를 잠시 멈췄습니다");
        assert!(body.starts_with("원격 데스크톱이나 화면 공유로"), "{body}");
        assert_eq!(kind, Kind::Failed);
        p.set_lang(Lang::De);
        let Show::Note { title, .. } = p.remote_session() else {
            panic!("not a note");
        };
        assert_eq!(
            title,
            "Floe pausiert, solange dieser Computer aus der Ferne benutzt wird"
        );
    }

    #[test]
    fn a_client_taken_over_is_told_with_both_addresses() {
        let mut p = Planner::new(Lang::En, PACE);
        let mut t = server::Takeover {
            name: "desk".into(),
            old_name: "Desk".into(),
            from: "10.0.0.2".parse().unwrap(),
            to: "10.0.0.3".parse().unwrap(),
        };
        let told = |p: &Planner, t: &server::Takeover| match p.taken_over(t) {
            Show::Note { title, body, .. } => (title, body),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            told(&p, &t),
            (
                "Client desk is now connected from another address".into(),
                "While 10.0.0.2 was connected as desk, 10.0.0.3 connected with the same name. \
                 Floe closed the connection from 10.0.0.2 and now uses the one from 10.0.0.3."
                    .into()
            )
        );
        for lang in Lang::ALL {
            p.set_lang(lang);
            let (title, body) = told(&p, &t);
            assert!(!title.contains('{') && !body.contains('{'), "{lang:?}");
        }
        // A name is shown as it is, on one line and not without end.
        p.set_lang(Lang::En);
        t.name = format!("{{b}}\n{}", "x".repeat(500));
        t.old_name = t.name.clone();
        let (title, _) = told(&p, &t);
        assert!(title.starts_with("Client {b} xxx"), "{title}");
        assert!(title.len() < 120, "{title}");
    }

    #[test]
    fn a_client_pushed_out_by_one_of_another_name_is_told_with_both_names() {
        let mut p = Planner::new(Lang::En, PACE);
        let mut t = server::Takeover {
            name: "tablet".into(),
            old_name: "desk".into(),
            from: "10.0.0.2".parse().unwrap(),
            to: "10.0.0.3".parse().unwrap(),
        };
        let told = |p: &Planner, t: &server::Takeover| match p.taken_over(t) {
            Show::Note { title, body, .. } => (title, body),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            told(&p, &t),
            (
                "Client tablet took the place of client desk".into(),
                "While desk was connected from 10.0.0.2, tablet connected from 10.0.0.3. The \
                 screen layout has one place for both, so Floe closed the connection of \
                 desk and now uses the one of tablet."
                    .into()
            )
        );
        for lang in Lang::ALL {
            p.set_lang(lang);
            let (title, body) = told(&p, &t);
            assert!(!title.contains('{') && !body.contains('{'), "{lang:?}");
            for name in ["desk", "tablet"] {
                assert!(title.contains(name) && body.contains(name), "{lang:?}");
            }
        }
        // A name is not taken for a blank, and turns no text around.
        p.set_lang(Lang::En);
        t.old_name = "{a}\u{202e}x".into();
        t.name = "{n}".into();
        assert_eq!(told(&p, &t).0, "Client {n} took the place of client {a} x");
    }

    /// A mismatch of the peer at 10.0.`net`.`host`.
    fn differs(net: u8, host: u8, theirs: u16) -> proto::status::Mismatch {
        proto::status::Mismatch {
            peer: format!("10.0.{net}.{host}"),
            theirs,
        }
    }

    #[test]
    fn one_computer_saying_version_after_version_is_told_once() {
        let mut l = Limiter::default();
        let t0 = Instant::now();
        let s = Duration::from_secs;
        assert!(l.mismatch(&differs(0, 2, 5), t0));
        let more = (0..600).filter(|&i| l.mismatch(&differs(0, 2, i as u16), t0 + s(i)));
        assert_eq!(more.count(), 0);
        // Another one is told all the same, once.
        assert!(l.mismatch(&differs(0, 3, 5), t0 + s(600)));
        assert!(!l.mismatch(&differs(0, 3, 5), t0 + s(601)));
        // Not seen for a while, it is told again.
        let later = t0 + s(599) + TOLD_QUIET;
        assert!(!l.mismatch(&differs(0, 2, 5), later - s(1)));
        assert!(l.mismatch(&differs(0, 2, 5), later + TOLD_QUIET));
    }

    #[test]
    fn many_addresses_are_told_a_few_a_minute_and_remembered_up_to_a_bound() {
        let mut l = Limiter::default();
        let t0 = Instant::now();
        let flood = (0..=255).filter(|&h| l.mismatch(&differs(1, h, 5), t0));
        assert_eq!(flood.count(), TOLD_MOST);
        // One held back by the bound is told when it is seen after it.
        assert!(!l.mismatch(&differs(0, 2, 5), t0 + TOLD_SPAN / 2));
        assert!(l.mismatch(&differs(0, 2, 5), t0 + TOLD_SPAN));
        for i in 0..200u32 {
            l.mismatch(&differs(2, i as u8, 5), t0 + TOLD_SPAN * (2 + i / 8));
            assert!(l.told.len() <= TOLD_KEPT && l.recent.len() <= TOLD_MOST);
        }
        assert_eq!(l.told.len(), TOLD_KEPT);
    }

    #[test]
    fn a_hundred_addresses_for_hours_are_told_within_the_bound_and_a_real_one_once() {
        let t0 = Instant::now();
        let hours = 6 * 60 * 60;
        // One a second of `who(second)`, and a computer already there that
        // tries every few seconds: when the first were told, and how often
        // the computer was.
        let run = |who: &dyn Fn(u64) -> String| {
            let mut l = Limiter::default();
            let (mut told, mut real) = (Vec::new(), 0);
            for i in 0..hours {
                let now = t0 + Duration::from_secs(i);
                if i % 7 == 0 && l.mismatch(&differs(0, 9, 5), now) {
                    real += 1;
                }
                let m = proto::status::Mismatch {
                    peer: who(i),
                    theirs: i as u16,
                };
                if l.mismatch(&m, now) {
                    told.push(i);
                }
            }
            (told, real)
        };
        let in_an_hour = |told: &[u64]| {
            told.iter()
                .map(|&a| told.iter().filter(|&&b| (a..a + 3600).contains(&b)).count())
                .max()
        };
        // The same hundred over and over: none is told twice.
        let (told, real) = run(&|i| format!("2001:db8:0:{:x}::1", i % 100));
        assert_eq!((told.len(), real), (TOLD_KEPT - 1, 1));
        // A new one every time: as many again only as the first are forgotten.
        let (told, real) = run(&|i| format!("2001:db8:{:x}:{:x}::1", i >> 8, i & 0xff));
        assert!(
            in_an_hour(&told) <= Some(TOLD_KEPT),
            "{:?}",
            in_an_hour(&told)
        );
        assert_eq!(real, 1);
        // A hundred of one /64 are one, and so are both ways to write IPv4.
        let (told, real) = run(&|i| format!("2001:db8::{:x}", i % 100));
        assert_eq!((told.len(), real), (1, 1));
        let (told, _) = run(&|i| ["10.0.0.9", "::ffff:10.0.0.9"][i as usize % 2].into());
        assert_eq!(told.len(), 0);
    }

    #[test]
    fn two_computers_of_one_name_are_told_once_each() {
        let mut l = Limiter::default();
        let t0 = Instant::now();
        let ip = |h: u64| std::net::IpAddr::from([10, 0, 0, 2 + (h % 2) as u8]);
        let told = (0..100).filter(|&i| {
            let t = server::Takeover {
                name: if i % 3 == 0 { "Desk" } else { "desk" }.into(),
                old_name: "desk".into(),
                from: ip(i),
                to: ip(i + 1),
            };
            l.takeover(&t, t0 + Duration::from_secs(i))
        });
        assert_eq!(told.count(), 2);
    }

    #[test]
    fn the_version_notice_is_in_the_settings_language() {
        let mut p = Planner::new(Lang::En, PACE);
        p.set_lang(Lang::Ko);
        let m = proto::status::Mismatch {
            peer: "10.0.0.2".into(),
            theirs: 5,
        };
        match p.version(&m) {
            Show::Note {
                title, body, kind, ..
            } => {
                assert_eq!(title, "Floe 버전이 다릅니다");
                assert!(body.ends_with("상대 컴퓨터를 업데이트하세요."), "{body}");
                assert_eq!(kind, Kind::Failed);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_changed_server_is_told_in_the_settings_language() {
        let mut p = Planner::new(Lang::En, PACE);
        p.set_lang(Lang::Ko);
        let Show::Note {
            title, kind, copy, ..
        } = p.server_changed()
        else {
            panic!("not a note");
        };
        assert_eq!(title, "서버의 신원이 바뀌었습니다(다시 짝 맺기 필요)");
        assert_eq!((kind, copy), (Kind::Failed, None));
    }

    #[test]
    fn dropped_input_is_told_with_the_setting_in_the_settings_language() {
        let mut p = Planner::new(Lang::En, PACE);
        p.set_lang(Lang::Ko);
        let Show::Note {
            title,
            body,
            kind,
            copy,
            ..
        } = p.input_dropped()
        else {
            panic!("not a note");
        };
        assert_eq!(
            title,
            "관리자 권한 창이 앞에 있어 Floe로 입력할 수 없습니다"
        );
        assert!(body.contains("\"잠금 화면과 UAC 창에서도 조작\""), "{body}");
        assert_eq!((kind, copy), (Kind::Failed, None));
    }

    #[test]
    fn a_copy_refused_here_for_room_or_size_is_told_without_progress_shown() {
        let gib = 1u64 << 30;
        for why in [
            Reason::NoSpace {
                needs: 6 * gib,
                free: 2 * gib,
            },
            Reason::OverLimit {
                size: 65 * gib,
                limit: 64 * gib,
            },
        ] {
            // Refused at the offer: no progress was ever on screen.
            let mut p = Planner::new(Lang::En, PACE);
            let r = p.plan(
                &Notice::NotReceived {
                    id: ID,
                    why: why.clone(),
                },
                Instant::now(),
            );
            assert_eq!(
                r,
                Some(Show::Note {
                    title: M::NotReceived.text(Lang::En).to_owned(),
                    body: reason_text(&why, Lang::En),
                    kind: Kind::Failed,
                    copy: Some(ID),
                    amount: String::new(),
                    group: Some(Group::NotReceived),
                }),
                "{why:?}"
            );
        }
    }

    #[test]
    fn reasons_read_in_the_settings_language() {
        let gib = 1u64 << 30;
        let space = Reason::NoSpace {
            needs: 6 * gib,
            free: 2 * gib,
        };
        assert_eq!(
            reason_text(&space, Lang::En),
            "Not enough disk space: needs 6.0 GiB, 2.0 GiB free."
        );
        assert_eq!(
            reason_text(&space, Lang::Ko),
            "디스크 공간이 부족합니다: 6.0 GiB 필요, 2.0 GiB 남음."
        );
        assert_eq!(
            reason_text(&Reason::TooMany, Lang::En),
            "More than 100000 files and folders in one copy."
        );
        assert_eq!(
            reason_text(&Reason::ListTooLarge, Lang::Ko),
            "한 번에 복사하는 파일과 폴더 이름의 합이 64.0 MiB를 넘습니다."
        );
        assert_eq!(
            reason_text(
                &Reason::OverLimit {
                    size: 65 * gib,
                    limit: 64 * gib
                },
                Lang::De
            ),
            "65.0 GiB ist über der Grenze von 64.0 GiB (max_copy_size)."
        );
        assert_eq!(
            reason_text(&Reason::Checksum, Lang::Ja),
            "SHA-256 チェックサムが一致しませんでした。"
        );
        assert_eq!(
            reason_text(&Reason::Timeout { secs: 60 }, Lang::Fr),
            "Aucune partie des fichiers n'est arrivée pendant 60 s."
        );
        assert_eq!(
            reason_text(&Reason::Timeout { secs: 30 }, Lang::Ko),
            "30초 동안 파일이 한 조각도 오지 않았습니다."
        );
        let fire = || "disk on fire (os error 5)".to_string();
        assert_eq!(
            reason_text(
                &Reason::Failed(clip::files::Fault::Writing("a.txt".into(), fire())),
                Lang::Es
            ),
            "No se pudo escribir \"a.txt\": disk on fire (os error 5)."
        );
        assert_eq!(
            reason_text(&Reason::CopiesAtOnce, Lang::Ko),
            "이미 256개의 복사를 받고 있습니다."
        );
        // A reason the copy code said as text: in words when it is its own.
        assert_eq!(
            reason_text(
                &Reason::Failed(clip::files::Fault::Said("called off".into())),
                Lang::De
            ),
            reason_text(&Reason::CalledOff, Lang::De)
        );

        let mut p = Planner::new(Lang::Ko, PACE);
        let r = p.plan(
            &Notice::Received {
                id: 1,
                items: 3,
                total: 5 * gib,
                dropped: false,
                pasted: false,
            },
            Instant::now(),
        );
        assert_eq!(
            r,
            Some(Show::Note {
                title: "파일을 받았습니다".into(),
                body: format!(
                    "항목 3개, 5.0 GiB. {} 또는 파일 관리자에서 붙여 넣으세요.",
                    paste_key(Lang::Ko)
                ),
                kind: Kind::Done,
                copy: Some(1),
                amount: String::new(),
                group: None,
            })
        );
        assert_eq!(
            body(p.plan(
                &Notice::NotSent {
                    why: Reason::NoChannel
                },
                Instant::now()
            ))
            .as_deref(),
            Some("상대 컴퓨터와 파일 연결이 없습니다.")
        );
    }

    fn note(kind: Kind, copy: Option<u64>) -> Show {
        Show::Note {
            title: "t".into(),
            body: "b".into(),
            kind,
            copy,
            amount: String::new(),
            group: None,
        }
    }

    /// The note that begins a count of failures of copies not received.
    #[cfg(target_os = "linux")]
    fn first_note(copy: u64) -> Show {
        Show::Note {
            title: "t".into(),
            body: "b".into(),
            kind: Kind::Failed,
            copy: Some(copy),
            amount: String::new(),
            group: Some(Group::NotReceived),
        }
    }

    #[test]
    fn the_progress_toast_on_screen_is_written_down_for_the_next_run() {
        let dir = std::env::temp_dir().join(format!("floe-left-toast-{}", std::process::id()));
        let path = dir.join("floe").join("floe-notice");
        let mut o = OnScreen::default();
        let mut left = LeftToast::new(Some(path.clone()));
        let mut show = |o: &mut OnScreen, s: Show| {
            o.calls(&s, true);
            left.note(o.progress());
        };
        show(&mut o, note(Kind::Progress(1), Some(ID)));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "00000000000000ab\n"
        );
        show(&mut o, note(Kind::Progress(2), Some(ID)));
        show(&mut o, note(Kind::Failed, None));
        assert!(path.exists(), "the progress is still on screen");
        // Its end takes its place: nothing for the next run to take away.
        show(&mut o, note(Kind::Done, Some(ID)));
        assert!(!path.exists());
        assert_eq!(LeftToast::new(Some(path.clone())).take_left(), None);

        // Killed while another copy's progress shows.
        show(&mut o, note(Kind::Progress(1), Some(ID + 1)));
        let next = LeftToast::new(Some(path.clone()));
        assert_eq!(next.take_left(), Some(ID + 1));
        assert!(!path.exists(), "taken once");
        assert_eq!(next.take_left(), None);

        // Dropped by a drag: the progress goes.
        let mut left = LeftToast::new(Some(path.clone()));
        o = OnScreen::default();
        o.calls(&note(Kind::Progress(1), Some(ID)), true);
        left.note(o.progress());
        o.calls(&Show::Close, true);
        left.note(o.progress());
        assert!(!path.exists());

        for bad in ["", "ab", "00000000000000ab0", "000000000000000g"] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(left.take_left(), None, "{bad:?}");
            assert!(!path.exists(), "{bad:?}");
        }
        assert_eq!(LeftToast::new(None).take_left(), None);
        let _ = std::fs::remove_dir(dir.join("floe"));
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn a_toast_is_updated_in_place_and_replaced_by_the_end() {
        let (a, b) = (Some(ID), Some(ID + 1));
        let mut o = OnScreen::default();
        assert_eq!(o.calls(&note(Kind::Progress(1), a), true), [Call::New(a)]);
        assert_eq!(
            o.calls(&note(Kind::Progress(2), a), true),
            [Call::Update(ID)]
        );
        assert_eq!(
            o.calls(&note(Kind::Progress(3), a), true),
            [Call::Update(ID)]
        );
        assert_eq!(o.calls(&note(Kind::Done, a), true), [Call::Replace(ID)]);
        // The end of a copy whose progress was never shown: a new one.
        assert_eq!(o.calls(&note(Kind::Failed, b), true), [Call::New(b)]);
        // Not about a copy: a new one, the progress on screen stays.
        o.calls(&note(Kind::Progress(1), a), true);
        assert_eq!(o.calls(&note(Kind::Failed, None), true), [Call::New(None)]);
        assert_eq!(
            o.calls(&note(Kind::Progress(4), a), true),
            [Call::Update(ID)]
        );
        // Another copy's progress takes the place of one left without its
        // end.
        assert_eq!(
            o.calls(&note(Kind::Progress(1), b), true),
            [Call::Remove(ID), Call::New(b)]
        );
        assert_eq!(
            o.calls(&note(Kind::Failed, b), true),
            [Call::Replace(ID + 1)]
        );
        // Dropped by a drag: the progress goes.
        o.calls(&note(Kind::Progress(1), a), true);
        assert_eq!(o.calls(&Show::Close, true), [Call::Remove(ID)]);
        assert_eq!(o.calls(&Show::Close, true), []);
    }

    /// The toasts left in the notification list after `calls`, as Windows
    /// keeps them: one shown with the tag of a copy takes the place of the
    /// one with that tag.
    fn left(list: &mut Vec<(Option<u64>, String)>, calls: &[Call], s: &Show) {
        let title = match s {
            Show::Note { title, .. } | Show::Again { title, .. } => title.clone(),
            Show::Close => String::new(),
        };
        for call in calls {
            match *call {
                Call::New(None) => list.push((None, title.clone())),
                Call::New(Some(c)) | Call::Replace(c) => {
                    list.retain(|(t, _)| *t != Some(c));
                    list.push((Some(c), title.clone()));
                }
                Call::Update(_) | Call::Again(_) => {}
                Call::Remove(c) => list.retain(|(t, _)| *t != Some(c)),
            }
        }
    }

    #[test]
    fn a_drag_called_off_leaves_one_toast_with_what_came_last() {
        let t0 = Instant::now();
        let s = |secs: u64| t0 + Duration::from_secs(secs);
        let off = Notice::DragCalledOff {
            id: ID,
            why: Reason::CalledOff,
        };
        let lost = Notice::NotReceived {
            id: ID,
            why: Reason::ConnectionLost,
        };
        let called_off = Notice::NotReceived {
            id: ID,
            why: Reason::CalledOff,
        };
        for (after, last) in [
            (vec![off.clone(), called_off.clone()], "Files not received"),
            (vec![called_off, off.clone()], "Drag called off"),
            (vec![off.clone(), lost], "Files not received"),
            (vec![off], "Drag called off"),
        ] {
            let mut p = Planner::new(Lang::En, PACE);
            let mut o = OnScreen::default();
            let mut list = Vec::new();
            let mut notices = vec![receiving(0, 2000), receiving(1000, 2000)];
            notices.extend(after.iter().cloned());
            for (i, n) in notices.iter().enumerate() {
                if let Some(show) = p.plan(n, s(i as u64)) {
                    let calls = o.calls(&show, true);
                    left(&mut list, &calls, &show);
                }
            }
            assert_eq!(list, [(Some(ID), last.to_owned())], "{after:?}");
        }
    }

    #[test]
    fn toasts_take_the_installed_icon_else_the_one_beside_the_program() {
        use std::path::{Path, PathBuf};
        let installed = PathBuf::from(r"C:\Users\u\AppData\Local\floe\floe.ico");
        let beside = PathBuf::from(r"C:\Users\u\Downloads\floe.ico");
        let icon = |there: &[&PathBuf], beside: Option<PathBuf>| {
            toast_icon(installed.clone(), beside, |p: &Path| {
                there.iter().any(|t| t.as_path() == p)
            })
        };
        assert_eq!(
            icon(&[&installed, &beside], Some(beside.clone())),
            Some(installed.clone())
        );
        assert_eq!(icon(&[&beside], Some(beside.clone())), Some(beside.clone()));
        assert_eq!(icon(&[&installed], None), Some(installed.clone()));
        assert_eq!(icon(&[], Some(beside.clone())), None);
    }

    #[test]
    fn a_banner_shows_the_start_and_the_end_of_a_copy_only() {
        let a = Some(ID);
        let mut o = OnScreen::default();
        assert_eq!(o.calls(&note(Kind::Progress(1), a), false), [Call::New(a)]);
        for pct in [2, 50, 99] {
            assert_eq!(o.calls(&note(Kind::Progress(pct), a), false), []);
        }
        assert_eq!(o.calls(&note(Kind::Done, a), false), [Call::New(a)]);
        // A newer copy's start: the old one is not taken away.
        o.calls(&note(Kind::Progress(1), a), false);
        assert_eq!(
            o.calls(&note(Kind::Progress(1), Some(ID + 1)), false),
            [Call::New(Some(ID + 1))]
        );
        // A balloon can be taken away; a macOS banner ignores it.
        assert_eq!(o.calls(&Show::Close, false), [Call::Remove(ID + 1)]);
    }

    #[test]
    fn an_update_toast_has_its_button_only_when_it_offers_one() {
        let xml = offer_xml(
            "Floe 9.9.9 is out",
            "a <b> & c",
            Offer::Update,
            Some("Update"),
        );
        assert!(xml.contains("<text>a &lt;b&gt; &amp; c</text>"), "{xml}");
        assert!(
            xml.contains("content=\"Update\" arguments=\"floe-offer-update\""),
            "{xml}"
        );
        assert!(xml.contains(&format!("launch=\"{OFFER_OPEN}\"")), "{xml}");
        let helper = offer_xml("t", "b", Offer::Helper, Some("Update"));
        assert!(
            helper.contains("arguments=\"floe-offer-helper\""),
            "{helper}"
        );
        let plain = offer_xml("t", "b", Offer::Update, None);
        assert!(!plain.contains("<actions>"), "{plain}");
        // Every XML parser takes it: the elements close in order.
        for x in [&xml, &helper, &plain] {
            assert!(x.starts_with("<toast ") && x.ends_with("</toast>"), "{x}");
        }
    }

    #[test]
    fn an_update_button_hands_back_its_offer_and_a_click_opens_the_info_window() {
        for o in [Offer::Update, Offer::Helper] {
            assert_eq!(Offer::of(o.arg()), Some(o));
            assert_eq!(offer_press(o.arg()), Some(Some(o)));
        }
        assert_eq!(offer_press(OFFER_OPEN), Some(None));
        assert_eq!(offer_press(""), None);
        assert_eq!(offer_press(&cancel_arg(7)), None, "a cancel button");
        assert_eq!(Offer::of("floe-offer-"), None);
        // Nor is a cancel button taken for one.
        assert_eq!(cancel_id(Offer::Update.arg()), None);
    }

    #[test]
    fn notes_about_updates_take_the_place_of_those_about_the_same_offer() {
        let p = Planner::new(Lang::En, PACE);
        let about = |n: UpdateNote| p.update_note(&n).about;
        assert_eq!(about(UpdateNote::Updating("9.9.9".into())), Offer::Update);
        assert_eq!(
            about(UpdateNote::Failed(crate::update::Error::NoTag)),
            Offer::Update
        );
        assert_eq!(about(UpdateNote::HelperBehind), Offer::Helper);
        assert_eq!(
            about(UpdateNote::HelperFailed(crate::service::Problem::Declined)),
            Offer::Helper
        );
        let unwalled = p.update_note(&UpdateNote::HelperNoFirewall);
        assert_eq!(unwalled.about, Offer::Helper);
        assert_eq!(
            unwalled.title,
            "The input helper was updated, but Windows Firewall does not let it through"
        );
        assert!(
            unwalled.body.starts_with("The input helper runs"),
            "{}",
            unwalled.body
        );
        assert_eq!(unwalled.button, None);
        let behind = p.update_note(&UpdateNote::HelperBehind);
        assert_eq!(behind.button, Some("Update"));
        assert_eq!(behind.details, "About Floe");
        let updating = p.update_note(&UpdateNote::Updating("9.9.9".into()));
        assert_eq!(updating.title, "Updating Floe to 9.9.9");
        assert_eq!(updating.button, None);
        let updated = p.update_note(&UpdateNote::Updated("9.9.9".into()));
        assert_eq!(updated.title, "Floe was updated to 9.9.9");
        assert_eq!(updated.about, Offer::Update);
        assert_eq!(updated.button, None);
        assert_eq!(
            Planner::new(Lang::Ko, PACE)
                .update_note(&UpdateNote::Updated("9.9.9".into()))
                .title,
            "Floe를 9.9.9 버전으로 업데이트했습니다"
        );
        assert_eq!(
            update_entry("9.9.9", Lang::Ko),
            "Floe 9.9.9 버전으로 업데이트"
        );
        assert_eq!(update_entry("9.9.9", Lang::En), "Update to Floe 9.9.9");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_answers_only_the_buttons_of_its_own_update_notifications() {
        let offers = [(Offer::Update, 12), (Offer::Helper, 13)];
        assert_eq!(
            backend::offer_pressed_on(12, Offer::Update.arg(), &offers),
            Some(Some(Offer::Update))
        );
        assert_eq!(
            backend::offer_pressed_on(13, Offer::Helper.arg(), &offers),
            Some(Some(Offer::Helper))
        );
        assert_eq!(
            backend::offer_pressed_on(12, "default", &offers),
            Some(None),
            "a click on it"
        );
        // Another notification's, or the other offer's key on this one.
        assert_eq!(
            backend::offer_pressed_on(14, Offer::Update.arg(), &offers),
            None
        );
        assert_eq!(
            backend::offer_pressed_on(12, Offer::Helper.arg(), &offers),
            None
        );
        assert_eq!(
            backend::offer_pressed_on(0, "default", &[(Offer::Update, 0)]),
            None
        );
        assert_eq!(
            backend::offer_pressed_on(12, &cancel_arg(12), &offers),
            None
        );
    }

    #[test]
    fn toast_xml_escapes_its_text() {
        assert_eq!(
            toast_xml(
                "a & b",
                "x < y \"q\" 'z' 파일 > 1",
                Kind::Failed,
                None,
                false
            ),
            "<toast><visual><binding template=\"ToastGeneric\"><text>a &amp; b</text>\
             <text>x &lt; y &quot;q&quot; &apos;z&apos; 파일 &gt; 1</text></binding></visual></toast>"
        );
        assert_eq!(
            toast_xml(
                "파일 받는 중 <&>",
                "ignored",
                Kind::Progress(5),
                None,
                false
            ),
            "<toast><visual><binding template=\"ToastGeneric\"><text>파일 받는 중 &lt;&amp;&gt;</text>\
             <progress value=\"{progressValue}\" status=\"{progressStatus}\"/>\
             </binding></visual><audio silent=\"true\"/></toast>"
        );
        assert_eq!(
            toast_xml("t", "b", Kind::Progress(5), Some(("A <b>", 0xab)), false),
            "<toast><visual><binding template=\"ToastGeneric\"><text>t</text>\
             <progress value=\"{progressValue}\" status=\"{progressStatus}\"/>\
             </binding></visual><actions><action content=\"A &lt;b&gt;\" \
             arguments=\"floe-cancel-00000000000000ab\" activationType=\"foreground\"/>\
             </actions><audio silent=\"true\"/></toast>"
        );
        // Only progress has a button.
        assert_eq!(
            toast_xml("t", "b", Kind::Failed, Some(("x", 1)), false),
            toast_xml("t", "b", Kind::Failed, None, false)
        );
        assert_eq!(xml_text("&amp;"), "&amp;amp;");
        assert_eq!(toast_value(0), "0.00");
        assert_eq!(toast_value(37), "0.37");
        assert_eq!(toast_value(100), "1.00");
        assert_eq!(toast_value(200), "1.00");
    }

    #[test]
    fn a_count_of_failures_updates_their_note_wherever_it_is() {
        let again = Show::Again {
            group: Group::NotSent,
            title: "t".into(),
            body: "2 copies: b".into(),
        };
        for in_place in [true, false] {
            let mut o = OnScreen::default();
            o.calls(&note(Kind::Progress(1), Some(ID)), in_place);
            assert_eq!(o.calls(&again, in_place), [Call::Again(Group::NotSent)]);
            // The progress on screen stays.
            assert_eq!(o.calls(&Show::Close, in_place), [Call::Remove(ID)]);
        }
        // A toast of failures takes its text from its data.
        let xml = toast_xml("t", "a < b", Kind::Failed, None, true);
        assert!(xml.contains("<text>{noteBody}</text>"), "{xml}");
        assert!(!xml.contains("a &lt; b"), "{xml}");
    }

    #[test]
    fn only_the_progress_of_a_copy_has_a_cancel_button() {
        assert_eq!(cancel_of(&note(Kind::Progress(3), Some(ID))), Some(ID));
        assert_eq!(cancel_of(&note(Kind::Progress(3), None)), None);
        assert_eq!(cancel_of(&note(Kind::Done, Some(ID))), None);
        assert_eq!(cancel_of(&note(Kind::Failed, Some(ID))), None);
        assert_eq!(cancel_of(&Show::Close), None);
        let mut p = Planner::new(Lang::Ko, PACE);
        assert_eq!(p.cancel_text(), "취소");
        p.set_lang(Lang::De);
        assert_eq!(p.cancel_text(), "Abbrechen");
    }

    #[test]
    fn a_cancel_button_hands_back_its_copy() {
        for id in [0, 1, ID, u64::MAX] {
            assert_eq!(cancel_id(&cancel_arg(id)), Some(id));
        }
        assert_eq!(cancel_arg(ID), "floe-cancel-00000000000000ab");
        assert_eq!(cancel_id("floe-cancel-00000000000000AB"), Some(ID));
        for not in [
            "",
            "default",
            "floe-cancel-",
            "floe-cancel-ab",
            "floe-cancel-+000000000000000ab",
            "floe-cancel-+00000000000000a",
            "floe-cancel-00000000000000abc",
            "floe-cancel-0000000000000zab",
            "other-cancel-00000000000000ab",
        ] {
            assert_eq!(cancel_id(not), None, "{not:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_escapes_the_text_for_a_server_that_reads_markup() {
        let why = Reason::Failed(clip::files::Fault::Name(clip::files::NameFault::Char {
            name: "<a href=\"https://x\">a&b</a>.txt".into(),
            ch: '\u{202e}',
        }));
        let body = reason_text(&why, Lang::En);
        assert_eq!(
            backend::body_text(&body, true),
            "\"&lt;a href=\\\"https://x\\\"&gt;a&amp;b&lt;/a&gt;.txt\": the character \\u{202e} is not allowed."
        );
        assert_eq!(backend::body_text(&body, false), body);
        assert_eq!(backend::body_text("12 MB of 3 GB", true), "12 MB of 3 GB");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_shows_the_button_where_the_server_can_and_answers_only_its_own() {
        let caps = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(backend::has_actions(&caps(&[
            "body",
            "actions",
            "persistence"
        ])));
        assert!(!backend::has_actions(&caps(&["body", "body-markup"])));
        assert!(!backend::has_actions(&[]));
        assert!(backend::has_markup(&caps(&["body", "body-markup"])));
        assert!(!backend::has_markup(&caps(&["body", "actions"])));

        let key = cancel_arg(ID);
        assert_eq!(backend::pressed(7, &key, 7), Some(ID));
        assert_eq!(backend::pressed(7, &key, 8), None, "another notification");
        assert_eq!(backend::pressed(7, &key, 0), None, "none with a button");
        assert_eq!(backend::pressed(0, &key, 0), None);
        assert_eq!(backend::pressed(7, "default", 7), None, "not the button");

        let (.., actions, hints, _) = backend::notify_args(
            0,
            "t",
            "b",
            Kind::Progress(1),
            backend::LOW,
            true,
            Some((&key, "취소")),
        );
        assert_eq!(actions, [key.as_str(), "취소"]);
        assert_eq!(hints["urgency"], zbus::Variant::from(backend::LOW));
        assert_eq!(hints["suppress-sound"], zbus::Variant::from(true));
        assert_eq!(hints["value"], zbus::Variant::from(1i32));
        // No bar (xfce4-notifyd): the percent is in the text only.
        let (.., hints, _) =
            backend::notify_args(0, "t", "b", Kind::Progress(1), backend::LOW, false, None);
        assert!(!hints.contains_key("value"));
        let (.., actions, hints, _) =
            backend::notify_args(0, "t", "b", Kind::Done, backend::NORMAL, true, None);
        assert!(actions.is_empty());
        assert_eq!(hints["urgency"], zbus::Variant::from(backend::NORMAL));
        assert!(!hints.contains_key("suppress-sound"));
        assert!(!hints.contains_key("value"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_pops_a_copy_up_once_and_its_end_anew() {
        use backend::{LOW, NORMAL, Slot, Step, steps};
        let n = |replaces, urgency| Step::Notify { replaces, urgency };
        let progress = |copy| note(Kind::Progress(5), Some(copy));
        let (a, b) = (ID, ID + 1);
        let on = |c, id| Some((c, Slot::Shown(id)));

        // GNOME Shell: a banner at normal urgency, lowered at once; updates
        // in place at low urgency.
        assert_eq!(
            steps(None, None, &progress(a), true),
            [n(0, NORMAL), Step::Lower]
        );
        assert_eq!(steps(on(a, 7), None, &progress(a), true), [n(7, LOW)]);
        // Elsewhere low urgency, as before.
        assert_eq!(steps(None, None, &progress(a), false), [n(0, LOW)]);
        assert_eq!(steps(on(a, 7), None, &progress(a), false), [n(7, LOW)]);

        // Another copy: the progress left from the one before goes.
        assert_eq!(
            steps(on(a, 7), None, &progress(b), true),
            [Step::Close(7), n(0, NORMAL), Step::Lower]
        );

        // The end of the copy takes the place of its progress, as a new
        // notification that GNOME Shell pops up.
        for kind in [Kind::Done, Kind::Failed] {
            for gnome in [true, false] {
                assert_eq!(
                    steps(on(a, 7), None, &note(kind, Some(a)), gnome),
                    [Step::Close(7), n(0, NORMAL)]
                );
            }
        }
        // Not the copy coming in: its progress stays.
        assert_eq!(
            steps(on(a, 7), None, &note(Kind::Failed, Some(b)), true),
            [n(0, NORMAL)]
        );
        assert_eq!(
            steps(on(a, 7), None, &note(Kind::Failed, None), true),
            [n(0, NORMAL)]
        );
        assert_eq!(
            steps(None, None, &note(Kind::Done, Some(a)), true),
            [n(0, NORMAL)]
        );

        assert_eq!(steps(on(a, 7), None, &Show::Close, true), [Step::Close(7)]);
        assert_eq!(steps(None, None, &Show::Close, true), []);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_closes_only_the_progress_a_run_before_left_with_the_same_server() {
        use backend::{left_id, left_line};
        let line = left_line("b1", ":1.42", 7);
        assert_eq!(left_id(&line, "b1", ":1.42"), Some(7));
        assert_eq!(
            left_id(&line, "b1", ":1.43"),
            None,
            "the server started again"
        );
        assert_eq!(left_id(&line, "b2", ":1.42"), None, "another session's bus");
        assert_eq!(left_id(&left_line("b1", ":1.42", 0), "b1", ":1.42"), None);
        for bad in ["", "b1 :1.42", "b1 :1.42 x", "b1 :1.42 7 8"] {
            assert_eq!(left_id(bad, "b1", ":1.42"), None, "{bad:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_counts_failures_in_place_of_their_note() {
        use backend::{LOW, NORMAL, Slot, Step, steps};
        let n = |replaces, urgency| Step::Notify { replaces, urgency };
        let again = Show::Again {
            group: Group::NotReceived,
            title: "t".into(),
            body: "2 copies: b".into(),
        };
        let progress = Some((ID, Slot::Shown(3)));
        // In place; on GNOME Shell quietly, so that it does not pop up
        // again on each count. The progress on screen stays.
        let shown = Some(Slot::Shown(7));
        assert_eq!(steps(progress, shown, &again, true), [n(7, LOW)]);
        assert_eq!(steps(progress, shown, &again, false), [n(7, NORMAL)]);
        // Closed by the server: a new one, quietly.
        for gnome in [true, false] {
            assert_eq!(steps(None, Some(Slot::Expired), &again, gnome), [n(0, LOW)]);
            // Closed by the user, or never shown: no more of it.
            assert_eq!(steps(None, Some(Slot::Dismissed), &again, gnome), []);
            assert_eq!(steps(None, None, &again, gnome), []);
        }
        // The note that begins them shows as any other.
        let first = first_note(ID + 1);
        assert_eq!(steps(progress, shown, &first, true), [n(0, NORMAL)]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_shows_a_closed_progress_anew_unless_the_user_closed_it() {
        use backend::{LOW, NORMAL, Slot, Step, closed, steps};
        let n = |replaces, urgency| Step::Notify { replaces, urgency };
        let progress = |copy| note(Kind::Progress(5), Some(copy));
        let (a, b) = (ID, ID + 1);
        let on = Some((a, Slot::Shown(7)));

        // Expired (1), closed by a call (3) or for no reason given (4): the
        // next update is a new notification, quietly.
        for reason in [1, 3, 4] {
            let p = closed(on, 7, reason);
            assert_eq!(p, Some((a, Slot::Expired)), "{reason}");
            assert_eq!(steps(p, None, &progress(a), true), [n(0, LOW)]);
            assert_eq!(steps(p, None, &progress(a), false), [n(0, LOW)]);
            // Nothing to close at its end.
            assert_eq!(
                steps(p, None, &note(Kind::Done, Some(a)), true),
                [n(0, NORMAL)]
            );
            assert_eq!(steps(p, None, &Show::Close, true), []);
        }
        // Closed by the user: no more progress of that copy; its end shows.
        let p = closed(on, 7, 2);
        assert_eq!(p, Some((a, Slot::Dismissed)));
        assert_eq!(steps(p, None, &progress(a), true), []);
        assert_eq!(
            steps(p, None, &note(Kind::Failed, Some(a)), true),
            [n(0, NORMAL)]
        );
        // The next copy pops up again.
        assert_eq!(
            steps(p, None, &progress(b), true),
            [n(0, NORMAL), Step::Lower]
        );

        // Another notification closed: nothing changes.
        assert_eq!(closed(on, 8, 1), on);
        assert_eq!(closed(on, 0, 1), on);
        assert_eq!(backend::slot_closed(Slot::Shown(7), 8, 2), Slot::Shown(7));
        assert_eq!(backend::slot_closed(Slot::Shown(7), 7, 2), Slot::Dismissed);
        assert_eq!(backend::slot_closed(Slot::Shown(7), 7, 1), Slot::Expired);
        assert_eq!(closed(None, 7, 1), None);
    }

    /// A stand-in `org.freedesktop.Notifications` that keeps what it is
    /// asked; it answers to `GetServerInformation` with `name`.
    #[cfg(target_os = "linux")]
    struct FakeServer {
        name: &'static str,
        next: u32,
        /// `Notify`: replaces, urgency, with a `value` hint, the id answered.
        notified: Arc<Mutex<Vec<(u32, u8, bool, u32)>>>,
        closed: Arc<Mutex<Vec<u32>>>,
    }

    #[cfg(target_os = "linux")]
    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl FakeServer {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &mut self,
            _app: String,
            replaces: u32,
            _icon: String,
            _title: String,
            _body: String,
            _actions: Vec<String>,
            hints: HashMap<String, zbus::OwnedVariant>,
            _timeout: i32,
        ) -> u32 {
            // As KDE Plasma: the id asked to be replaced is answered, closed
            // or not.
            let id = if replaces != 0 {
                replaces
            } else {
                self.next += 1;
                self.next
            };
            let urgency = hints
                .get("urgency")
                .and_then(|v| u8::try_from(v.clone()).ok())
                .unwrap_or(9);
            lock(&self.notified).push((replaces, urgency, hints.contains_key("value"), id));
            id
        }

        fn close_notification(&mut self, id: u32) {
            lock(&self.closed).push(id);
        }

        fn get_capabilities(&self) -> Vec<String> {
            vec!["actions".into(), "body".into()]
        }

        fn get_server_information(&self) -> (String, String, String, String) {
            (self.name.into(), "test".into(), "1".into(), "1.2".into())
        }
    }

    /// A stand-in `org.freedesktop.Notifications` that hangs: the first
    /// call holds up all that come after it.
    #[cfg(target_os = "linux")]
    struct DeafServer;

    #[cfg(target_os = "linux")]
    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl DeafServer {
        fn get_capabilities(&self) -> Vec<String> {
            thread::sleep(Duration::from_secs(120));
            Vec::new()
        }
    }

    /// A notification server that does not answer holds a notice up for
    /// the calls' time limit, not for ever. Needs a session bus of its own;
    /// run with `dbus-run-session -- cargo test -p floe -- --ignored
    /// a_server_that_does_not_answer`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a session bus without a notification server"]
    fn a_server_that_does_not_answer_holds_up_no_notice_for_long() {
        let conn = Connection::open(
            zbus::connection::Builder::session()
                .name("org.freedesktop.Notifications")
                .serve_at("/org/freedesktop/Notifications", DeafServer),
        )
        .unwrap();
        let mut bus = backend::open(Arc::new(|_| {}));
        let started = Instant::now();
        bus.show(&note(Kind::Done, Some(ID)), "Cancel");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(30), "took {took:?}");
        drop(bus);
        drop(conn);
    }

    /// Floe against stand-in servers named as GNOME Shell, KDE Plasma and
    /// xfce4-notifyd: what it asks of each, and that a progress the server
    /// closed is shown anew. Needs a session bus of its own; run with
    /// `dbus-run-session -- cargo test -p floe -- --ignored
    /// linux_talks_to_each_server`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a session bus without a notification server"]
    fn linux_talks_to_each_server() {
        use backend::{LOW, NORMAL};
        const DEST: &str = "org.freedesktop.Notifications";
        const PATH: &str = "/org/freedesktop/Notifications";
        let progress = |pct| Show::Note {
            title: "Receiving files".into(),
            body: format!("1 item, 1.0 GiB: {pct}%"),
            kind: Kind::Progress(pct),
            copy: Some(ID),
            amount: "1 item, 1.0 GiB".into(),
            group: None,
        };
        let done = note(Kind::Done, Some(ID));
        let first = first_note(ID + 1);
        let again = |n: u64| Show::Again {
            group: Group::NotReceived,
            title: "Files not received".into(),
            body: format!("{n} copies: b"),
        };
        let serve = |name| {
            let notified = Arc::new(Mutex::new(Vec::new()));
            let closed = Arc::new(Mutex::new(Vec::new()));
            let fake = FakeServer {
                name,
                next: 0,
                notified: notified.clone(),
                closed: closed.clone(),
            };
            let conn = Connection::open(
                zbus::connection::Builder::session()
                    .name(DEST)
                    .serve_at(PATH, fake),
            )
            .unwrap();
            (conn, notified, closed)
        };
        let calls = |n: &Arc<Mutex<Vec<(u32, u8, bool, u32)>>>| std::mem::take(&mut *lock(n));
        let wait = || thread::sleep(Duration::from_millis(300));

        // GNOME Shell: up once at normal urgency, lowered, then updated.
        let (conn, notified, closed) = serve("gnome-shell");
        let mut bus = backend::open(Arc::new(|_| {}));
        bus.show(&progress(10), "Cancel");
        bus.show(&progress(20), "Cancel");
        assert_eq!(
            calls(&notified),
            [(0, NORMAL, true, 1), (1, LOW, true, 1), (1, LOW, true, 1)]
        );
        bus.show(&done, "Cancel");
        assert_eq!(calls(&notified), [(0, NORMAL, false, 2)]);
        assert_eq!(*lock(&closed), [1]);
        // Failures counted in their note, quietly.
        bus.show(&first, "Cancel");
        bus.show(&again(2), "Cancel");
        assert_eq!(
            calls(&notified),
            [(0, NORMAL, false, 3), (3, LOW, false, 3)]
        );
        drop(bus);
        block_on(conn.inner().release_name(DEST)).unwrap();
        drop(conn);
        wait();

        // KDE Plasma: low urgency; a progress it closed on its own (expired)
        // comes back as a new one, one the user closed does not.
        let (conn, notified, closed) = serve("Plasma");
        let mut bus = backend::open(Arc::new(|_| {}));
        bus.show(&progress(10), "Cancel");
        assert_eq!(calls(&notified), [(0, LOW, true, 1)]);
        let gone = |id: u32, reason: u32| {
            block_on(conn.inner().emit_signal(
                None::<&str>,
                PATH,
                DEST,
                "NotificationClosed",
                &(id, reason),
            ))
            .unwrap();
            wait();
        };
        gone(1, 1);
        bus.show(&progress(20), "Cancel");
        bus.show(&progress(30), "Cancel");
        assert_eq!(calls(&notified), [(0, LOW, true, 2), (2, LOW, true, 2)]);
        // Another notification closed: the progress goes on in place.
        gone(9, 1);
        bus.show(&progress(40), "Cancel");
        assert_eq!(calls(&notified), [(2, LOW, true, 2)]);
        gone(2, 2);
        bus.show(&progress(50), "Cancel");
        assert_eq!(calls(&notified), []);
        bus.show(&done, "Cancel");
        assert_eq!(calls(&notified), [(0, NORMAL, false, 3)]);
        assert!(lock(&closed).is_empty(), "nothing left to close");
        // Failures counted in their note: in place while it is on screen,
        // a new one once it expired, none once the user closed it.
        bus.show(&first, "Cancel");
        bus.show(&again(2), "Cancel");
        assert_eq!(
            calls(&notified),
            [(0, NORMAL, false, 4), (4, NORMAL, false, 4)]
        );
        gone(4, 1);
        bus.show(&again(3), "Cancel");
        bus.show(&again(4), "Cancel");
        assert_eq!(
            calls(&notified),
            [(0, LOW, false, 5), (5, NORMAL, false, 5)]
        );
        gone(5, 2);
        bus.show(&again(5), "Cancel");
        assert_eq!(calls(&notified), []);
        // The next run of them begins anew.
        bus.show(&first, "Cancel");
        assert_eq!(calls(&notified), [(0, NORMAL, false, 6)]);
        drop(bus);
        block_on(conn.inner().release_name(DEST)).unwrap();
        drop(conn);
        wait();

        // xfce4-notifyd: no bar, or it shows nothing else.
        let (_conn, notified, _closed) = serve(backend::XFCE);
        let mut bus = backend::open(Arc::new(|_| {}));
        bus.show(&progress(10), "Cancel");
        bus.show(&progress(20), "Cancel");
        assert_eq!(calls(&notified), [(0, LOW, false, 1), (1, LOW, false, 1)]);
    }

    #[test]
    fn progress_says_its_amount_apart_for_a_bar() {
        let t0 = Instant::now();
        let mut p = Planner::new(Lang::ZhCn, PACE);
        p.plan(&receiving(0, 2048), t0);
        let Some(Show::Note { amount, body, .. }) =
            p.plan(&receiving(1024, 2048), t0 + Duration::from_secs(1))
        else {
            panic!("no progress");
        };
        assert_eq!(amount, "3 项，1.0 KiB / 2.0 KiB");
        assert_eq!(body, "3 项，1.0 KiB / 2.0 KiB：50%");
    }

    /// Sends real notifications to the session bus: the ones a copy of
    /// 3 items, 5 GiB makes, in English and Korean. For a throwaway
    /// session with a notification daemon (see the report of this change);
    /// run with `--ignored`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a session bus with a notification daemon"]
    fn real_notifications_go_to_the_session_bus() {
        let mut bus = backend::open(std::sync::Arc::new(|_| {}));
        let gib = 1u64 << 30;
        for lang in [Lang::En, Lang::Ko] {
            let t0 = Instant::now();
            let mut p = Planner::new(lang, PACE);
            let mut shows = Vec::new();
            let notices = [
                receiving(0, 5 * gib),
                receiving(gib, 5 * gib),
                receiving(3 * gib, 5 * gib),
                Notice::Received {
                    id: ID,
                    items: 3,
                    total: 5 * gib,
                    dropped: false,
                    pasted: false,
                },
                Notice::NotSent {
                    why: Reason::NoSpace {
                        needs: 6 * gib,
                        free: 2 * gib,
                    },
                },
            ];
            for (i, n) in notices.iter().enumerate() {
                if let Some(s) = p.plan(n, t0 + Duration::from_secs(i as u64 * 2)) {
                    bus.show(&s, p.cancel_text());
                    shows.push(s);
                }
            }
            assert_eq!(shows.len(), 4, "{shows:?}");
        }
    }

    /// The notification thread with this desktop's notifications: 266
    /// copies refused one after the other, 30 ms apart, as many as a sender
    /// offering empty copies without end gets refused past the 256 coming
    /// in at once. One notification says so, and its count goes up every 3
    /// seconds to 266. In the language of `LANG`. For a throwaway session
    /// with a notification daemon (see the report of this change); run with
    /// `--ignored`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a session bus with a notification daemon"]
    fn real_refusals_are_counted_in_one_notification() {
        let (tx, rx) = mpsc::channel();
        let notify = thread::spawn(move || run(rx, backend::open(Arc::new(|_| {})), |_| {}));
        let why = Reason::CopiesAtOnce;
        for id in 1..=266 {
            let n = Notice::NotReceived {
                id,
                why: why.clone(),
            };
            tx.send(Msg::Notice(n)).unwrap();
            thread::sleep(Duration::from_millis(30));
        }
        thread::sleep(RECOUNT + Duration::from_secs(1));
        drop(tx);
        notify.join().unwrap();
    }

    /// A notification that fails connects the bus again: the cancel button
    /// of the next one is heard on the new connection, once. For a
    /// stand-in server whose first `Notify` fails (see the report of this
    /// change); run with `--ignored`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a stand-in notification daemon whose first Notify fails"]
    fn a_cancel_button_is_heard_after_the_bus_is_connected_again() {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let mut bus = backend::open(std::sync::Arc::new(move |id| {
            let _ = lock(&tx).send(id);
        }));
        let t0 = Instant::now();
        let mut p = Planner::new(Lang::En, PACE);
        p.plan(&receiving(0, 3000), t0);
        let first = p
            .plan(&receiving(1000, 3000), t0 + Duration::from_secs(1))
            .unwrap();
        bus.show(&first, p.cancel_text());
        let next = p
            .plan(&receiving(2000, 3000), t0 + Duration::from_secs(2))
            .unwrap();
        bus.show(&next, p.cancel_text());
        // The listener of the connection that failed has ended.
        let listeners = || {
            std::fs::read_dir("/proc/self/task")
                .unwrap()
                .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
                .filter(|c| c.trim() == "notify-actions")
                .count()
        };
        let t1 = Instant::now();
        while listeners() != 1 && t1.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(listeners(), 1);
        assert_eq!(rx.recv_timeout(Duration::from_secs(60)), Ok(ID));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "pressed once"
        );
    }

    /// Shows the progress of a copy and waits a minute for its cancel
    /// button to be pressed: by hand, or on Linux by a stand-in server that
    /// presses it (see the report of this change); run with `--ignored`.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    #[ignore = "needs a desktop whose notifications have buttons"]
    fn a_pressed_cancel_button_calls_off_its_copy() {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let mut bus = backend::open(std::sync::Arc::new(move |id| {
            let _ = lock(&tx).send(id);
        }));
        let t0 = Instant::now();
        let mut p = Planner::new(Lang::Ko, PACE);
        p.plan(&receiving(0, 2000), t0);
        let s = p
            .plan(&receiving(1000, 2000), t0 + Duration::from_secs(1))
            .unwrap();
        bus.show(&s, p.cancel_text());
        let pressed = rx.recv_timeout(Duration::from_secs(60));
        assert_eq!(pressed, Ok(ID));
        // Called off: the same place says so, without a button.
        let off = Notice::NotReceived {
            id: ID,
            why: Reason::CalledOff,
        };
        let s = p.plan(&off, t0 + Duration::from_secs(2)).unwrap();
        bus.show(&s, p.cancel_text());
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "pressed once"
        );
    }

    #[test]
    fn a_copy_too_large_to_send_says_what_did_not_go_and_how_much_can() {
        let mut p = Planner::new(Lang::En, PACE);
        for (what, title) in [
            (TooLarge::Picture, "The copied picture was not sent"),
            (
                TooLarge::Formatting,
                "The copied text was sent without its formatting",
            ),
            (TooLarge::Copy, "The copy was not sent"),
        ] {
            assert_eq!(
                p.plan(&Notice::TooLarge(what), Instant::now()),
                Some(Show::Note {
                    title: title.into(),
                    body: "It is too large: other than files, one copy can hold up to 16.0 MiB."
                        .into(),
                    kind: Kind::Failed,
                    copy: None,
                    amount: String::new(),
                    group: None,
                })
            );
        }
    }

    #[test]
    fn renamed_and_left_out_items_are_told_apart() {
        let mut p = Planner::new(Lang::Ko, PACE);
        let r = p.plan(
            &Notice::Renamed {
                renamed: 3,
                left_out: 0,
            },
            Instant::now(),
        );
        assert_eq!(
            r,
            Some(Show::Note {
                title: "일부 파일 이름을 바꿨습니다".into(),
                body: "받는 컴퓨터에 맞게 항목 3개의 이름을 바꿨습니다.".into(),
                kind: Kind::Done,
                copy: None,
                amount: String::new(),
                group: None,
            })
        );
        p.set_lang(Lang::En);
        let r = p.plan(
            &Notice::Renamed {
                renamed: 2,
                left_out: 2,
            },
            Instant::now(),
        );
        assert_eq!(
            body(r.clone()).as_deref(),
            Some(
                "2 items were renamed to fit the computer receiving them. 2 items were left out: their names are too long to send."
            )
        );
        assert!(matches!(
            r,
            Some(Show::Note {
                kind: Kind::Failed,
                ..
            })
        ));
        let r = p.plan(
            &Notice::Renamed {
                renamed: 0,
                left_out: 4,
            },
            Instant::now(),
        );
        assert_eq!(
            body(r).as_deref(),
            Some("4 items were left out: their names are too long to send.")
        );
        // One item in the singular, in each language that has one.
        let one = Notice::Renamed {
            renamed: 1,
            left_out: 1,
        };
        for (lang, want) in [
            (
                Lang::En,
                "1 item was renamed to fit the computer receiving it. 1 item was left out: its name is too long to send.",
            ),
            (
                Lang::De,
                "1 Element wurde für den empfangenden Computer umbenannt. 1 Element wurde ausgelassen: Sein Name ist zu lang zum Senden.",
            ),
            (
                Lang::Fr,
                "1 élément a été renommé pour l'ordinateur qui le reçoit. 1 élément a été omis : son nom est trop long pour être envoyé.",
            ),
            (
                Lang::Es,
                "Se renombró 1 elemento para el equipo que lo recibe. Se omitió 1 elemento: su nombre es demasiado largo para enviarlo.",
            ),
        ] {
            p.set_lang(lang);
            assert_eq!(body(p.plan(&one, Instant::now())).as_deref(), Some(want));
        }
    }

    #[test]
    fn a_copy_refused_for_no_clipboard_says_it_cannot_be_pasted_here() {
        let mut p = Planner::new(Lang::En, PACE);
        let r = p.plan(
            &Notice::NotReceived {
                id: 7,
                why: Reason::NoClipboard,
            },
            Instant::now(),
        );
        assert_eq!(
            r,
            Some(Show::Note {
                title: "Files not received".into(),
                body: "Floe cannot use the clipboard on this computer, so files copied on the other computer cannot be pasted here.".into(),
                kind: Kind::Failed,
                copy: Some(7),
                amount: String::new(),
                group: Some(Group::NotReceived),
            })
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_toast_windows_failed_to_update_is_an_error_and_one_taken_away_is_not() {
        use windows::UI::Notifications::NotificationUpdateResult;

        assert!(backend::updated(NotificationUpdateResult::Succeeded).is_ok());
        assert!(
            backend::updated(NotificationUpdateResult::NotificationNotFound).is_ok(),
            "taken away by the user"
        );
        assert!(backend::updated(NotificationUpdateResult::Failed).is_err());
    }

    /// The notification thread with Windows toasts: three files dragged one
    /// after the other come in at once and show in one toast, which counts
    /// them and says how far they are together; once all are in, it goes.
    /// In a Windows session, with a `LOCALAPPDATA` of the test's own (the
    /// toast on screen is written down there); run with `--ignored`. It
    /// takes its toasts away.
    #[cfg(windows)]
    #[test]
    #[ignore = "shows toasts in the Windows session"]
    fn real_copies_at_once_show_in_one_toast() {
        use windows::UI::Notifications::ToastNotificationManager;
        use windows::core::HSTRING;

        let base = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
            & 0x0000_ffff_ffff_ff00;
        let (a, b, c) = (base | 1, base | 2, base | 3);
        let tags: Vec<String> = [a, b, c].iter().map(|id| format!("{id:016x}")).collect();
        // The toasts of these copies in the list: tag, bar value, status.
        let seen = || -> Vec<(String, String, String)> {
            let list = ToastNotificationManager::History()
                .and_then(|h| h.GetHistoryWithId(&HSTRING::from(APP_USER_MODEL_ID)))
                .unwrap();
            (0..list.Size().unwrap())
                .filter_map(|i| {
                    let t = list.GetAt(i).ok()?;
                    let tag = t.Tag().ok()?.to_string_lossy();
                    if !tags.contains(&tag) {
                        return None;
                    }
                    let values = t.Data().ok().and_then(|d| d.Values().ok());
                    let get = |k: &str| {
                        values
                            .as_ref()
                            .and_then(|v| v.Lookup(&HSTRING::from(k)).ok())
                            .map(|v| v.to_string_lossy())
                            .unwrap_or_default()
                    };
                    Some((tag, get("progressValue"), get("progressStatus")))
                })
                .collect()
        };
        let mib = 1u64 << 20;
        let of = |id: u64, got: u64| {
            Msg::Notice(Notice::Receiving {
                id,
                items: 1,
                got,
                total: 100 * mib,
            })
        };
        let dropped = |id: u64| {
            Msg::Notice(Notice::Received {
                id,
                items: 1,
                total: 100 * mib,
                dropped: true,
                pasted: false,
            })
        };
        let wait = || thread::sleep(Duration::from_millis(300));
        let (tx, rx) = mpsc::channel();
        let notify = thread::spawn(move || {
            run(rx, backend::open(std::sync::Arc::new(|_| {})), |_| {});
        });
        tx.send(Msg::Settings {
            on: true,
            lang: Lang::Ko,
        })
        .unwrap();
        for id in [a, b, c] {
            tx.send(of(id, 0)).unwrap();
            wait();
        }
        for step in 1..=10 {
            for id in [a, b, c] {
                tx.send(of(id, step * 3 * mib)).unwrap();
            }
            wait();
        }
        let three = seen();
        tx.send(dropped(a)).unwrap();
        for step in 11..=20 {
            for id in [b, c] {
                tx.send(of(id, step * 3 * mib)).unwrap();
            }
            wait();
        }
        let two = seen();
        tx.send(dropped(b)).unwrap();
        tx.send(dropped(c)).unwrap();
        drop(tx);
        notify.join().unwrap();
        thread::sleep(Duration::from_millis(500));
        let none = seen();
        eprintln!("three at once: {three:?}\none in: {two:?}\nall in: {none:?}");
        if let Ok(h) = ToastNotificationManager::History() {
            for t in &tags {
                let _ = h.RemoveGroupedTagWithId(
                    &HSTRING::from(t.as_str()),
                    &HSTRING::from("files"),
                    &HSTRING::from(APP_USER_MODEL_ID),
                );
            }
        }
        assert_eq!(three.len(), 1, "one toast: {three:?}");
        assert_eq!(three[0].0, tags[0]);
        assert!(
            three[0].2.starts_with("복사 3개, 항목 3개, 300.0 MiB"),
            "{three:?}"
        );
        assert_eq!(two.len(), 1, "still one toast: {two:?}");
        assert_eq!(two[0].0, tags[0]);
        assert!(none.is_empty(), "gone once all are in: {none:?}");
    }
}
