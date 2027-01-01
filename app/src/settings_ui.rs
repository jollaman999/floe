//! The settings window (`floe settings`): edits floe.conf with egui. The
//! client's place next to the server's screen is set by dragging a box, as in
//! Synergy's screen layout.
//!
//! The form and how it goes into the file do not need a window, so they are
//! kept apart from the drawing code and tested on their own. Config keys and
//! errors, which come from `config` and the command line too, stay in English.

mod keys;
mod tabs;
mod watch;

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clip::files::list::composed;
use eframe::egui;
use server::{Align, Side};

use crate::config::{self, Config, CrossMode};
use crate::error_text::E;
use crate::layout::{self, Of, Placement, Rect, Screen};
use crate::{glass, layout_conf};
use tabs::{Tab, section};
use watch::{Around, Clock, LOOK_EVERY, Wants, Watch};

/// How many screen layout profiles the settings window makes at most.
pub const MAX_PROFILES: usize = 20;

/// The application name eframe runs the window under.
pub const TITLE: &str = "Floe settings";
/// The name the window gives the desktop (Wayland app id, X11 class).
pub const APP_ID: &str = "floe";

/// How long the "Saved" notice stays after a save, and how long it then takes
/// to fade out.
const SAVED_SHOWN: Duration = Duration::from_millis(2000);
const SAVED_FADE: Duration = Duration::from_millis(400);
/// How long the notice of what install, uninstall or the input helper did
/// stays when it went, and when it failed: long enough to be read.
const DONE_SHOWN: Duration = Duration::from_millis(2500);
const FAILED_SHOWN: Duration = Duration::from_millis(6000);

/// Why the input helper was not turned on or off, given the settings
/// or updated, in `lang`. What Windows itself said stays as it said it.
pub(crate) fn helper_problem(p: &crate::service::Problem, lang: Lang) -> String {
    use crate::service::Problem;
    match p {
        Problem::Declined => T::HelperDeclined.text(lang).to_string(),
        Problem::NoSettings => T::HelperNoSettings.text(lang).to_string(),
        Problem::NoServerKey => T::HelperNoKey.text(lang).to_string(),
        Problem::Failed(_) => T::HelperFailed
            .text(lang)
            .replace("{log}", &crate::service::log_path().display().to_string()),
        Problem::NotWindows => E::HelperNotWindows.text(lang).to_string(),
        Problem::NoProgram(e) => E::HelperNoProgram.fill(lang, e, ""),
        Problem::CannotAsk(e) => E::HelperCannotAsk.fill(lang, e, ""),
        Problem::NotStarted => E::HelperNotStarted.text(lang).to_string(),
        Problem::NoFolder => E::HelperNoFolder.text(lang).to_string(),
        Problem::NoFirewall => E::HelperFirewall.text(lang).to_string(),
        Problem::NotReleased => E::HelperNotReleased.text(lang).to_string(),
        Problem::NotInstalled => E::HelperNotInstalled.text(lang).to_string(),
        Problem::BadFolder => {
            let dir = crate::service::data_dir().display().to_string();
            E::HelperBadFolder.fill(lang, &dir, "")
        }
    }
}

/// What the line under the input helper's checkbox says of `gap` in
/// `lang`, the helper's `version` filled in, and the button that mends it.
fn gap_text(gap: crate::service::Gap, version: Option<&str>, lang: Lang) -> (String, &'static str) {
    use crate::service::Gap;
    let (why, button) = match gap {
        Gap::NotInstalled => (T::HelperNotInstalled, T::Install),
        Gap::Declined => (T::HelperDeclinedOff, T::InstallAgain),
        Gap::BadFolder => (T::HelperBadFolder, T::InstallAgain),
        Gap::Stopped => (T::HelperStopped, T::InstallAgain),
        // No button mends it here ([`mended_here`]).
        Gap::OtherKey => (T::HelperOtherKey, T::InstallAgain),
        Gap::OtherVersion => (T::HelperOtherVersion, T::Update),
        Gap::StillOn => (T::HelperStillOn, T::Uninstall),
    };
    let why = match (gap, version) {
        (Gap::OtherVersion, None) => T::HelperUnknownVersion.text(lang).to_string(),
        (_, v) => why.text(lang).replace("{version}", v.unwrap_or_default()),
    };
    (why, button.text(lang))
}

/// Whether the button of `gap` ([`gap_text`]) mends it: not when the server
/// is to forget the input helper it knows.
fn mended_here(gap: crate::service::Gap) -> bool {
    gap != crate::service::Gap::OtherKey
}

/// Whether the Install card's Update shows, as its main button is `floe`
/// ([`install_status`]), and whether the input helper's does, its gap being
/// `helper`: while both are behind, the one of Floe alone, which puts the
/// helper in place too.
fn updates_shown(floe: Option<T>, helper: Option<crate::service::Gap>) -> (bool, bool) {
    let floe = floe == Some(T::Update);
    (
        floe,
        helper == Some(crate::service::Gap::OtherVersion) && !floe,
    )
}

/// That `n` file copies in progress would be cut off, in `lang`.
fn copies_cut_text(n: usize, lang: Lang) -> String {
    if n == 1 {
        T::CopiesCutOne.text(lang).to_string()
    } else {
        T::CopiesCutMany.text(lang).replace("{n}", &n.to_string())
    }
}

/// The file copies going (`going`) that saving the form would cut off,
/// with what to ask: those of a server or client running here (`running`)
/// as the other `role`, which starts again as this one ([`Ask::Role`]), or
/// as this one when the form changes settings it reads only as it starts
/// (`reruns`), so it runs again ([`Ask::Apply`]). `None` when none would be.
fn copies_cut(
    running: Option<&str>,
    role: Role,
    reruns: bool,
    going: usize,
) -> Option<(Ask, usize)> {
    let role = match role {
        Role::Server => "server",
        Role::Client => "client",
    };
    let running = running.filter(|_| going > 0)?;
    if running != role {
        Some((Ask::Role, going))
    } else if reruns {
        Some((Ask::Apply, going))
    } else {
        None
    }
}

/// What would cut off the file copies going, asked first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    /// Saving another role: the running one starts again as that.
    Role,
    /// Saving settings the running one reads only as it starts: it runs
    /// again.
    Apply,
    /// Install again: the running one quits for the program put in place.
    InstallAgain,
    /// Uninstall: the running one quits.
    Uninstall,
    /// Remove the profile in use and its layout, which cannot be had back.
    RemoveProfile,
    /// Install a newer release: the running one starts again with it.
    Update,
}

/// What a thread of its own ([`SettingsApp::start_job`]) did for a button
/// that waits: for administrator approval, or for the running one to quit.
enum Did {
    /// What Install says it did, and whether something in it failed.
    Installed(String, bool),
    Uninstalled(Result<(), crate::install::Error>),
    /// The input helper turned on; `was_on`: it was on already.
    HelperOn {
        was_on: bool,
        said: Result<(), crate::service::Problem>,
    },
    HelperOff {
        was_on: bool,
        said: Result<(), crate::service::Problem>,
    },
    /// The input helper given the settings; `None`: it had them.
    HelperGiven(Option<Result<(), crate::service::Problem>>),
}

/// What the name field under the profile list is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileEdit {
    /// A new profile with the layout in use.
    Add,
    /// Another name for the profile in use.
    Rename,
}

/// Over the window: that `n` file copies in progress would be cut off,
/// when any, then `question`. `Some(true)` once `yes` is pressed,
/// `Some(false)` for Cancel, `None` until one is.
fn ask_cut(ctx: &egui::Context, lang: Lang, n: usize, question: &str, yes: &str) -> Option<bool> {
    let mut answer = None;
    let shown = egui::Modal::new(egui::Id::NULL.with("floe-copies-cut")).show(ctx, |ui| {
        ui.set_max_width((ctx.content_rect().width() - 80.0).clamp(120.0, 440.0));
        let text = if n > 0 {
            format!("{}\n{question}", copies_cut_text(n, lang))
        } else {
            question.to_string()
        };
        ui.add(egui::Label::new(egui::RichText::new(text).strong()).wrap());
        ui.add_space(8.0);
        button_row(ui, |ui| {
            if glass::button(ui, T::Cancel.text(lang), false).clicked() {
                answer = Some(false);
            }
            if glass::button(ui, yes, true).clicked() {
                answer = Some(true);
            }
        });
    });
    // Esc calls it off, and does not close the window under it.
    if answer.is_none()
        && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        answer = Some(false);
    }
    drop(shown);
    answer
}

/// What the input helper waits for, done as soon as nothing is typed: its
/// UAC prompt takes the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelperDue {
    /// The settings it is given changed.
    Give,
    /// Floe was started from this window, which turns it on.
    TurnOn,
}

/// Whether the input helper is given other settings for `new` than for
/// `old` (see service.rs).
fn helper_settings_differ(old: &Form, new: &Form) -> bool {
    let given = |f: &Form| match f.role {
        Role::Server => None,
        Role::Client => Some((f.server.clone(), f.secret.clone(), f.name.clone())),
    };
    given(old) != given(new)
}

/// How strongly the "Saved" notice shows `elapsed` after the save, 1 down to 0.
fn saved_opacity(elapsed: Duration) -> f32 {
    fade(elapsed, SAVED_SHOWN)
}

/// How strongly a notice shown for `shown` and then fading out over
/// [`SAVED_FADE`] shows `elapsed` after it came, 1 down to 0.
fn fade(elapsed: Duration, shown: Duration) -> f32 {
    let fading = elapsed.saturating_sub(shown);
    (1.0 - fading.as_secs_f32() / SAVED_FADE.as_secs_f32()).max(0.0)
}

/// What install, update, uninstall, starting Floe or the input helper did,
/// shown for a moment over the window: whether it failed, and when.
#[derive(Debug, Clone, PartialEq)]
struct Toast {
    text: String,
    failed: bool,
    at: Instant,
}

impl Toast {
    /// How long it stays before it fades out.
    fn shown_for(&self) -> Duration {
        if self.failed {
            FAILED_SHOWN
        } else {
            DONE_SHOWN
        }
    }

    /// How strongly it shows now, 1 down to 0.
    fn opacity(&self) -> f32 {
        fade(self.at.elapsed(), self.shown_for())
    }
}

pub use crate::i18n::Lang;

/// The texts of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum T {
    WindowTitle,
    SectionRole,
    RoleServer,
    RoleClient,
    RoleSummary,
    SectionPairing,
    SecretSummary,
    Show,
    Hide,
    New,
    Copy,
    Copied,
    SectionLayout,
    LayoutHelp,
    BigOpen,
    BigClose,
    ThisComputer,
    Monitor,
    Primary,
    ClientSizeNote,
    MonitorsAsOneNote,
    SideSummary,
    AlignSummary,
    ScreensSummary,
    NewName,
    Add,
    Remove,
    Rename,
    RenameDone,
    Cancel,
    SelectedSummary,
    OfSummary,
    Unplaced,
    Proportional,
    Top,
    Center,
    Bottom,
    Left,
    Right,
    OffsetSummary,
    OffsetUnused,
    MonitorSummary,
    WholeDesktop,
    NotHere,
    SplitSummary,
    SplitNone,
    SplitAt,
    SplitLeftRight,
    SplitTopBottom,
    SplitOneMonitor,
    SplitNoPlace,
    SplitTaken,
    InWayLeft,
    InWayRight,
    InWayAbove,
    InWayBelow,
    MonitorHere,
    NotConnected,
    AttachSide,
    NextToMonitor,
    AddNextToThis,
    AddClient,
    SectionConnection,
    ListenSummary,
    ServerSummary,
    ClientNameSummary,
    Close,
    Saved,
    FileChanged,
    LoadFile,
    KeepMine,
    NotRunning,
    ConnectionNote,
    Connected,
    Last,
    WaitingClient,
    ConnectingTo,
    Quit,
    Cut,
    Paste,
    Update,
    UpToDate,
    Checking,
    InstallVersion,
    UpdateAvailable,
    Installing,
    Updated,
    UpdatedMac,
    InfoTitle,
    SectionProgram,
    SectionRunning,
    Version,
    License,
    Source,
    State,
    SectionInstall,
    StartAtLogin,
    UpdateCheck,
    Hourly,
    Every6h,
    Every12h,
    Daily,
    Weekly,
    Install,
    Uninstall,
    InstallDone,
    UninstallDone,
    InstallAgain,
    StartedNow,
    AlreadyRunning,
    RunningAs,
    NotStarted,
    InstalledVersion,
    InstalledDeb,
    InstalledRpm,
    InstalledSystem,
    InstalledWith,
    OtherInstalled,
    NewerInstalled,
    NotInstalled,
    RunningServer,
    RunningClient,
    NotRunningHere,
    HintInstall,
    HintStart,
    InstalledUnknown,
    HintUnknown,
    Start,
    VersionUnknown,
    ThemeSummary,
    ThemeLight,
    ThemeDark,
    LanguageSummary,
    SystemLanguage,
    SectionFiles,
    NotifyOn,
    NotifySummary,
    MaxCopySummary,
    SwapControlCommand,
    SwapControlCommandSummary,
    ReverseWheel,
    ReverseWheelSummary,
    ServerChanged,
    Tagline,
    FailRefused,
    FailTimedOut,
    FailUnreachable,
    FailClosed,
    FailSecret,
    FailNotFloe,
    Details,
    SecureDesktop,
    SecureDesktopNote,
    KnownHelpers,
    ForgetHelper,
    ServerHelper,
    ServerHelperNote,
    HelperOldSettings,
    TryAgain,
    Helper,
    HelperDeclined,
    HelperNoSettings,
    HelperNoKey,
    HelperFailed,
    HelperNotInstalled,
    HelperDeclinedOff,
    HelperBadFolder,
    HelperStopped,
    HelperOtherKey,
    HelperOtherVersion,
    HelperUnknownVersion,
    HelperStillOn,
    HelperWithFloe,
    NewerAsk,
    NewerAskUnknown,
    RunOnce,
    HelperOn,
    CopiesCutOne,
    CopiesCutMany,
    AskRole,
    AskInstallAgain,
    AskUninstall,
    AskUpdate,
    AskApply,
    ApplyNow,
    Change,
    CannotConnect,
    WhyRefused,
    WhyTimedOut,
    WhyUnreachable,
    WhyClosed,
    WhySecret,
    WhyNotFloe,
    WhyServerChanged,
    NameRequired,
    NameMade,
    NameServer,
    NameTaken,
    NameTakenCase,
    Profile,
    ProfileDefault,
    ProfileNumbered,
    ProfileName,
    ProfileHelp,
    ProfileAddHelp,
    AskRemoveProfile,
    ProfileTaken,
    ProfileNameMade,
    ProfilesFull,
    TabScreens,
    TabCross,
    TabFiles,
    TabInput,
    TabUpdates,
    NeedsALook,
    ServerAddress,
    ClientName,
    SectionSelected,
    AtTheEdge,
    CrossHow,
    CrossFree,
    CrossHeld,
    CrossHotkey,
    HeldKey,
    HeldNote,
    OwnKeys,
    OwnCombo,
    SectionHotkey,
    NextScreen,
    NextScreenNote,
    NoHotkey,
    Clear,
    PressKeys,
    HoldAModifier,
    HotkeyMissing,
    HeldUnknown,
    HeldModifiersOnly,
    HotkeyOnClientOnly,
    HotkeyAsks,
    SectionInput,
    MaxCopy,
    SectionWindow,
    ThemeSystem,
    CheckNow,
    PleaseWait,
    InstallNew,
    Downloading,
    CheckEvery,
}

impl T {
    fn text(self, lang: Lang) -> &'static str {
        use T::*;
        let (en, ko) = match self {
            WindowTitle => ("Floe settings", "Floe 설정"),
            SectionRole => ("This computer", "이 컴퓨터"),
            RoleServer => ("Server", "서버"),
            RoleClient => ("Client", "클라이언트"),
            RoleSummary => (
                "The server has the mouse; the cursor crosses over to a client. Shows its settings.",
                "서버는 마우스가 있는 쪽, 클라이언트는 커서가 넘어가는 쪽입니다. 그 설정을 보여 줍니다.",
            ),
            SectionPairing => ("Pairing", "페어링"),
            SecretSummary => (
                "Press New on the server and Copy, then paste it on each client. Made on the server, it also names the server's key, so a client takes no other computer for it.",
                "서버에서 새로 만들기를 누르고 복사해 각 클라이언트에 붙여 넣습니다. 서버에서 만든 것에는 서버의 키도 적혀 있어, 클라이언트가 다른 컴퓨터를 서버로 착각하지 않습니다.",
            ),
            Show => ("Show", "보기"),
            Hide => ("Hide", "숨기기"),
            New => ("New", "새로 만들기"),
            Copy => ("Copy", "복사"),
            Copied => ("Copied", "복사함"),
            SectionLayout => ("Screen layout", "화면 배치"),
            LayoutHelp => (
                "Drag the client next to the edge of this computer's screen the cursor leaves through.",
                "클라이언트 칸을 끌어서, 커서가 넘어갈 이 컴퓨터 화면 가장자리 옆에 놓으세요.",
            ),
            BigOpen => ("Larger view", "크게 보기"),
            BigClose => ("Close the larger view", "큰 창 닫기"),
            ThisComputer => ("This computer", "이 컴퓨터"),
            Monitor => ("Monitor {n}", "모니터 {n}"),
            Primary => ("primary", "주 모니터"),
            ClientSizeNote => (
                "The client is drawn as large as the monitor it is next to; its real size is known once it connects.",
                "클라이언트 칸은 붙인 모니터 크기로 그립니다. 실제 크기는 연결할 때 알 수 있습니다.",
            ),
            MonitorsAsOneNote => (
                "The monitors could not be read, so they are shown as one.",
                "모니터 목록을 읽지 못해 모니터를 하나로 보여 줍니다.",
            ),
            SideSummary => (
                "Edge of this screen the client is behind",
                "클라이언트가 이 화면의 어느 쪽에 붙는지",
            ),
            AlignSummary => (
                "How the client's edge lines up with this one",
                "맞닿은 두 가장자리를 어떻게 맞출지",
            ),
            ScreensSummary => (
                "Add a client screen by name; drag it next to this computer or another client",
                "이름을 넣어 클라이언트 칸을 추가합니다. 이 컴퓨터나 다른 클라이언트 옆에 끌어다 놓으세요",
            ),
            NewName => ("name", "이름"),
            Add => ("Add", "추가"),
            Remove => ("Remove", "삭제"),
            Rename => ("Edit name", "이름 수정"),
            RenameDone => ("Done editing", "수정 완료"),
            Cancel => ("Cancel", "취소"),
            SelectedSummary => (
                "The screen the rows below are about (click a box)",
                "아래 줄이 다루는 칸 (칸을 누르면 바뀜)",
            ),
            OfSummary => ("What it is attached to", "붙어 있는 대상"),
            Unplaced => ("Not attached to anything shown", "붙을 대상이 없는 칸"),
            Proportional => ("Proportional", "비례"),
            Top => ("Top", "위"),
            Center => ("Center", "가운데"),
            Bottom => ("Bottom", "아래"),
            Left => ("Left", "왼쪽"),
            Right => ("Right", "오른쪽"),
            OffsetSummary => (
                "Pixels moved along the edge: drag the client or type",
                "가장자리를 따라 옮긴 픽셀 수: 칸을 끌거나 직접 입력",
            ),
            OffsetUnused => ("Not used with proportional", "비례에서는 쓰지 않음"),
            MonitorSummary => (
                "The monitor the client is next to",
                "클라이언트를 붙인 모니터",
            ),
            WholeDesktop => ("Whole desktop", "데스크톱 전체"),
            NotHere => ("not on this computer", "이 컴퓨터에 없음"),
            SplitSummary => (
                "The client's monitors cut in two: one part on each side of this computer's screen",
                "클라이언트 모니터를 둘로 나눠 이 컴퓨터 화면 양쪽에 붙입니다",
            ),
            SplitNone => ("Do not split", "나누지 않음"),
            SplitAt => ("At place {n}", "{n}번째 자리에서"),
            SplitLeftRight => ("Left {a} | right {b}", "왼쪽 {a} | 오른쪽 {b}"),
            SplitTopBottom => ("Above {a} | below {b}", "위 {a} | 아래 {b}"),
            SplitOneMonitor => (
                "One monitor: it cannot be split",
                "모니터가 한 대라 나눌 수 없습니다",
            ),
            SplitNoPlace => (
                "No place to cut without crossing a monitor",
                "모니터를 가로지르지 않고 자를 곳이 없습니다",
            ),
            SplitTaken => ("No room: {what}", "나눌 수 없습니다: {what}"),
            InWayLeft => ("{what} on the left", "왼쪽에 {what} 있음"),
            InWayRight => ("{what} on the right", "오른쪽에 {what} 있음"),
            InWayAbove => ("{what} above", "위에 {what} 있음"),
            InWayBelow => ("{what} below", "아래에 {what} 있음"),
            MonitorHere => ("this computer's monitor {n}", "이 컴퓨터의 모니터 {n}"),
            NotConnected => ("not connected", "연결 안 됨"),
            AttachSide => ("Side", "붙는 쪽"),
            NextToMonitor => ("Next to monitor", "어느 모니터 옆"),
            AddNextToThis => ("Add a client next to this", "이 옆에 클라이언트 추가"),
            AddClient => ("Add a client", "클라이언트 추가"),
            SectionConnection => ("Connection", "연결"),
            ListenSummary => (
                "Port the server takes connections on (TCP and UDP)",
                "서버가 연결을 받는 포트 (TCP·UDP)",
            ),
            ServerSummary => (
                "The server, HOST or HOST:PORT",
                "서버 주소, HOST 또는 HOST:PORT",
            ),
            ClientNameSummary => (
                "This computer's name; the server places its screen by it. Empty: the host name",
                "이 컴퓨터의 이름. 서버는 이 이름으로 화면 자리를 찾습니다. 비우면 호스트 이름",
            ),
            Close => ("Close", "닫기"),
            Saved => ("Saved", "저장함"),
            FileChanged => (
                "The settings file was changed outside this window. Your changes here are not saved yet.",
                "설정 파일이 이 창 밖에서 바뀌었습니다. 이 창에서 고친 것은 아직 저장하지 않았습니다.",
            ),
            LoadFile => ("Load the file", "파일 내용 불러오기"),
            KeepMine => ("Save mine over it", "내 것으로 덮어쓰기"),
            NotRunning => (
                "No floe server or client is running",
                "실행 중인 floe server·client 가 없습니다",
            ),
            ConnectionNote => (
                "The server and the client both use TCP and UDP on this port: allow incoming TCP and UDP on the server and outgoing on the client.",
                "서버와 클라이언트 모두 이 포트의 TCP 와 UDP 를 씁니다. 서버는 들어오는 TCP·UDP 를, 클라이언트는 나가는 TCP·UDP 를 허용해야 합니다.",
            ),
            LanguageSummary => ("Language of this window", "이 창의 언어"),
            Connected => ("Connected", "연결됨"),
            Last => ("last", "마지막"),
            WaitingClient => ("Waiting for the client", "클라이언트를 기다리는 중"),
            ConnectingTo => ("Connecting to", "연결하는 중:"),
            Quit => ("Quit", "종료"),
            Cut => ("Cut", "잘라내기"),
            Paste => ("Paste", "붙여넣기"),
            Update => ("Update", "업데이트"),
            UpToDate => ("Up to date", "최신 버전입니다"),
            Checking => ("Checking…", "확인하는 중…"),
            InstallVersion => ("Install", "설치"),
            UpdateAvailable => ("{version} available", "{version} 버전이 나왔습니다"),
            Installing => ("Installing…", "설치하는 중…"),
            Updated => (
                "Updated: running Floe starts again",
                "업데이트함: 실행 중인 Floe 가 다시 시작합니다",
            ),
            UpdatedMac => (
                "Updated: running Floe starts again. macOS may ask once more to allow \
                 Accessibility and notifications",
                "업데이트함: 실행 중인 Floe 가 다시 시작합니다. macOS 가 손쉬운 사용과 \
                 알림 허용을 한 번 더 물을 수 있습니다",
            ),
            InfoTitle => ("About Floe", "Floe 정보"),
            SectionProgram => ("Program", "프로그램"),
            SectionRunning => ("Running now", "지금 실행 중"),
            Version => ("Version", "버전"),
            License => ("License", "라이선스"),
            Source => ("Source", "소스"),
            State => ("State", "상태"),
            SectionInstall => ("Install", "설치"),
            StartAtLogin => ("Start at login", "로그인할 때 시작"),
            UpdateCheck => ("Check for updates automatically", "업데이트 자동 확인"),
            Hourly => ("Every hour", "1시간마다"),
            Every6h => ("Every 6 hours", "6시간마다"),
            Every12h => ("Every 12 hours", "12시간마다"),
            Daily => ("Every day", "하루마다"),
            Weekly => ("Every week", "1주마다"),
            Install => ("Install", "설치"),
            Uninstall => ("Uninstall", "삭제"),
            InstallDone => ("Installed", "설치함"),
            UninstallDone => ("Uninstalled", "삭제함"),
            InstallAgain => ("Install again", "다시 설치"),
            StartedNow => ("Started", "실행함"),
            AlreadyRunning => (
                "Already running; not started again",
                "이미 실행 중이라 다시 시작하지 않음",
            ),
            RunningAs => (
                "Not started: Floe already runs here as {role}; quit it in the tray first",
                "시작하지 않음: 이 컴퓨터에서 Floe 가 이미 {role}(으)로 실행 중입니다. 먼저 트레이에서 종료하세요",
            ),
            NotStarted => ("Not started: {e}", "시작하지 못함: {e}"),
            InstalledVersion => ("Installed {version}", "설치됨 {version}"),
            InstalledDeb => (
                "Installed from the .deb package {version}",
                "deb 패키지로 설치됨 {version}",
            ),
            InstalledRpm => (
                "Installed from the .rpm package {version}",
                "rpm 패키지로 설치됨 {version}",
            ),
            InstalledSystem => (
                "Installed by the system package manager {version}",
                "시스템 패키지 관리자로 설치됨 {version}",
            ),
            InstalledWith => (
                "Installed with {by} {version}",
                "{by}(으)로 설치됨 {version}",
            ),
            OtherInstalled => (
                "The installed Floe is another version: {version}",
                "설치된 Floe 가 다른 버전입니다: {version}",
            ),
            NewerInstalled => (
                "A newer version is installed: {version}",
                "더 새 버전이 설치되어 있습니다: {version}",
            ),
            NotInstalled => ("Not installed", "설치 안 됨"),
            RunningServer => ("Running as server", "서버로 실행 중"),
            RunningClient => ("Running as client", "클라이언트로 실행 중"),
            NotRunningHere => ("Not running", "실행 중 아님"),
            HintInstall => (
                "Press {button} to keep Floe on this computer and start it at every login.",
                "{button}를 누르면 Floe 를 이 컴퓨터에 두고 로그인할 때마다 시작합니다.",
            ),
            HintStart => (
                "Press {button} to start Floe.",
                "{button}를 누르면 Floe 를 시작합니다.",
            ),
            InstalledUnknown => ("Installed, version unknown", "설치됨, 버전 알 수 없음"),
            HintUnknown => (
                "Press {button} to bring it to this version.",
                "{button}를 누르면 이 버전으로 맞춥니다.",
            ),
            Start => ("Start", "시작"),
            VersionUnknown => ("Version unknown", "버전 알 수 없음"),
            ThemeSummary => (
                "Light or dark, here and in About Floe",
                "이 창과 Floe 정보 창을 밝게 또는 어둡게 표시합니다",
            ),
            ThemeLight => ("Light", "밝게"),
            ThemeDark => ("Dark", "어둡게"),
            SystemLanguage => ("As the system", "시스템 설정 따르기"),
            SectionFiles => ("File copy", "파일 복사"),
            NotifyOn => ("Show notifications", "알림 표시"),
            NotifySummary => (
                "Desktop notifications when copied or dragged files are refused, come in (with progress) or fail.",
                "복사하거나 끌어 온 파일을 거부했을 때, 받는 동안(진행률)과 받았을 때, 실패했을 때 데스크톱 알림을 띄웁니다.",
            ),
            MaxCopySummary => (
                "Largest copy taken from the other computer, such as 64G. Empty: as much as the disk has room for, keeping 1 GiB or 5 % free.",
                "상대 컴퓨터에서 받을 가장 큰 복사 크기, 예: 64G. 비우면 디스크 여유만큼 받고 1 GiB 또는 5 %는 남겨 둡니다.",
            ),
            SwapControlCommand => ("Swap Control and Command", "Control 과 Command 바꾸기"),
            SwapControlCommandSummary => (
                "The server's Ctrl keys act as Command here and its Windows keys as Control, so Ctrl+C and Ctrl+V copy and paste.",
                "서버의 Ctrl 키가 여기서 Command 로, Windows 키가 Control 로 동작해 Ctrl+C, Ctrl+V 로 복사하고 붙여 넣습니다.",
            ),
            ReverseWheel => ("Turn the wheel the other way", "마우스 휠 방향 반대로"),
            ReverseWheelSummary => (
                "The server's wheel scrolls the other way here, up and down and left and right.",
                "서버의 휠이 여기서 위아래, 좌우 모두 반대 방향으로 스크롤됩니다.",
            ),
            ServerChanged => (
                "The server's identity changed: pair again",
                "서버의 신원이 바뀌었습니다(다시 짝 맺기 필요)",
            ),
            Tagline => (
                "Low-latency, pixel-precise KVM built for high polling rate mice.",
                "폴링 레이트가 높은 마우스를 위해 만든, 지연이 낮고 픽셀 단위로 정확한 KVM.",
            ),
            FailRefused => (
                "Cannot connect to {peer}: no Floe server takes connections there",
                "{peer}에 연결할 수 없습니다: 그곳에서 연결을 받는 Floe 서버가 없습니다",
            ),
            FailTimedOut => (
                "Cannot connect to {peer}: no answer in time",
                "{peer}에 연결할 수 없습니다: 제시간에 응답이 없습니다",
            ),
            FailUnreachable => (
                "Cannot connect to {peer}: the network does not reach it",
                "{peer}에 연결할 수 없습니다: 네트워크로 닿지 않습니다",
            ),
            FailClosed => (
                "Cannot connect to {peer}: the connection was closed",
                "{peer}에 연결할 수 없습니다: 연결이 끊겼습니다",
            ),
            FailSecret => (
                "The secret differs from the server's: copy it from the server again",
                "비밀이 서버의 것과 다릅니다(서버에서 다시 복사 필요)",
            ),
            FailNotFloe => (
                "Cannot connect to {peer}: it is not a Floe server",
                "{peer}에 연결할 수 없습니다: Floe 서버가 아닙니다",
            ),
            Details => ("Details", "자세히"),
            SecureDesktop => (
                "Also on the lock screen and UAC prompts",
                "잠금 화면과 UAC 창에서도 조작",
            ),
            SecureDesktopNote => (
                "Runs a Floe service as SYSTEM, after asking for administrator approval. Whoever holds the pairing secret can then also answer UAC prompts, type on the lock screen of this computer and type into windows run as administrator (Windows Security, installers), even one someone opened as administrator in a standard account.",
                "관리자 승인을 받아 Floe 서비스를 SYSTEM 으로 실행합니다. 그러면 페어링 비밀을 가진 사람은 이 컴퓨터의 UAC 창에 답하고 잠금 화면에 입력할 수 있으며, 관리자 권한으로 실행된 창(Windows 보안, 설치 프로그램)에도 입력할 수 있습니다. 표준 계정에서 누군가 관리자 권한으로 열어 둔 창도 마찬가지입니다.",
            ),
            KnownHelpers => (
                "The input helpers of Windows clients this server knows, by their key. Only the helper that holds the key is taken for its client, so no other program there gets what is typed for its lock screen or an administrator's window. After Windows was set up anew on a client, forget its helper here.",
                "이 서버가 아는 Windows 클라이언트의 입력 도우미와 그 키입니다. 그 키를 가진 도우미만 그 클라이언트의 도우미로 받아, 잠금 화면이나 관리자 창에 치는 입력을 그 컴퓨터의 다른 프로그램이 받지 못하게 합니다. 클라이언트에 Windows 를 다시 설치했으면 여기서 그 도우미를 잊게 하세요.",
            ),
            ForgetHelper => ("Forget", "잊기"),
            ServerHelper => (
                "Also while a window run as administrator is in front",
                "관리자 권한 창이 앞에 있을 때도 조작",
            ),
            ServerHelperNote => (
                "Runs a Floe service as SYSTEM, after asking for administrator approval. While a window run as administrator, such as Task Manager, is in front, Windows keeps the mouse and keyboard from Floe: the service then takes the cursor over to a client and hands Floe what is typed while it is there. A program running under your account could then also read what is typed into windows run as administrator.",
                "관리자 승인을 받아 Floe 서비스를 SYSTEM 으로 실행합니다. 작업 관리자처럼 관리자 권한으로 실행된 창이 앞에 있으면 Windows 가 마우스와 키보드를 Floe 에 보여 주지 않는데, 그때 이 서비스가 커서를 클라이언트로 넘기고 커서가 거기 있는 동안 치는 입력을 Floe 에 전달합니다. 대신 이 계정으로 실행되는 프로그램도 관리자 권한 창에 치는 입력을 읽을 수 있게 됩니다.",
            ),
            HelperOldSettings => (
                "The helper still has the settings from before.",
                "도우미가 아직 이전 설정을 쓰고 있습니다.",
            ),
            TryAgain => ("Try again", "다시 시도"),
            Helper => ("Floe input helper", "Floe 입력 도우미"),
            HelperDeclined => (
                "The administrator approval was declined",
                "관리자 승인이 거절되었습니다",
            ),
            HelperNoSettings => (
                "The settings name no server or no pairing string yet",
                "설정에 아직 서버나 페어링 문자열이 없습니다",
            ),
            HelperNoKey => (
                "The server's key is not known yet: let this client connect to the server once, then try again",
                "서버의 키를 아직 모릅니다: 이 클라이언트가 서버에 한 번 연결된 뒤 다시 하세요",
            ),
            HelperFailed => (
                "It did not work; an administrator can read why in {log}",
                "되지 않았습니다. 관리자는 {log} 에서 이유를 볼 수 있습니다",
            ),
            HelperNotInstalled => (
                "Not installed yet: it needs administrator approval.",
                "아직 설치되지 않았습니다. 관리자 승인이 필요합니다.",
            ),
            HelperDeclinedOff => (
                "Off, because installing it was declined.",
                "설치를 거절해서 꺼져 있습니다.",
            ),
            HelperBadFolder => (
                "The helper's folder cannot be trusted, so it is off: install it again.",
                "도우미 폴더를 믿을 수 없어 꺼져 있습니다. 다시 설치하세요.",
            ),
            HelperStopped => ("The helper is stopped.", "도우미가 멈춰 있습니다."),
            HelperOtherKey => (
                "The server knows another helper for this computer and does not use this one: \
                 have it forget that one in the server's settings.",
                "서버가 이 컴퓨터의 다른 도우미를 기억하고 있어 이 도우미를 쓰지 않습니다. \
                 서버 설정에서 잊게 하세요.",
            ),
            HelperOtherVersion => (
                "The helper is another version: {version}",
                "도우미가 다른 버전입니다: {version}",
            ),
            HelperUnknownVersion => (
                "The helper's version is unknown; updating brings it to this one.",
                "도우미 버전을 알 수 없습니다. 업데이트하면 맞춰집니다.",
            ),
            HelperStillOn => (
                "Turned off, but the helper is still installed.",
                "꺼 두었지만 도우미가 아직 설치되어 있습니다.",
            ),
            HelperWithFloe => (
                "Updating Floe updates it too.",
                "Floe 를 업데이트하면 함께 업데이트됩니다.",
            ),
            NewerAsk => (
                "This Floe ({this}) is newer than the one installed ({installed}).",
                "설치된 Floe {installed}보다 새 버전({this})입니다.",
            ),
            NewerAskUnknown => (
                "This Floe ({this}) is newer than the one installed.",
                "설치된 Floe 보다 새 버전({this})입니다.",
            ),
            RunOnce => ("Run this time", "이번만 실행"),
            HelperOn => ("On and running", "켜져 있고 실행 중"),
            CopiesCutOne => (
                "A file copy in progress will be cut off.",
                "진행 중인 복사 1개가 끊깁니다.",
            ),
            CopiesCutMany => (
                "{n} file copies in progress will be cut off.",
                "진행 중인 복사 {n}개가 끊깁니다.",
            ),
            AskRole => ("Change the role?", "역할을 바꿀까요?"),
            AskInstallAgain => ("Install again?", "다시 설치할까요?"),
            AskUninstall => ("Uninstall?", "삭제할까요?"),
            AskUpdate => ("Install the update?", "업데이트를 설치할까요?"),
            AskApply => ("Apply the settings now?", "설정을 지금 적용할까요?"),
            ApplyNow => ("Apply", "적용"),
            Change => ("Change", "바꾸기"),
            CannotConnect => ("Cannot connect ({why})", "연결할 수 없음({why})"),
            WhyRefused => ("refused", "거부됨"),
            WhyTimedOut => ("no answer", "응답 없음"),
            WhyUnreachable => ("unreachable", "닿지 않음"),
            WhyClosed => ("closed while connecting", "연결 도중 끊김"),
            WhySecret => ("secret differs", "비밀 다름"),
            WhyNotFloe => ("not a Floe server", "Floe 서버 아님"),
            WhyServerChanged => ("server key changed", "서버 키 바뀜"),
            NameRequired => ("Type a name", "이름을 입력하세요"),
            NameMade => (
                "Use up to {max} letters, digits, -, _ or . (no spaces)",
                "글자, 숫자, -, _, . 로 {max}자까지 씁니다(띄어쓰기 없이)",
            ),
            NameServer => (
                "\"server\" is the name of this computer",
                "\"server\" 는 이 컴퓨터의 이름입니다",
            ),
            NameTaken => (
                "There is already a screen {name}",
                "{name} 화면이 이미 있습니다",
            ),
            NameTakenCase => (
                "There is already a screen {other}: upper and lower case count as the same",
                "{other} 화면이 이미 있습니다. 대문자와 소문자는 같은 이름으로 봅니다",
            ),
            Profile => ("Profile", "프로필"),
            ProfileDefault => ("Default", "기본"),
            ProfileNumbered => ("Profile {n}", "프로필 {n}"),
            ProfileName => ("profile name", "프로필 이름"),
            ProfileHelp => (
                "Saved screen layouts: the one picked is used at once",
                "저장해 둔 화면 배치입니다. 고르면 그 배치를 바로 씁니다",
            ),
            ProfileAddHelp => (
                "Save the layout as it is now as a new profile",
                "지금 배치를 새 프로필로 저장합니다",
            ),
            AskRemoveProfile => (
                "Remove the profile {name} and its screen layout?",
                "{name} 프로필과 그 화면 배치를 삭제할까요?",
            ),
            ProfileTaken => (
                "There is already a profile {name}",
                "{name} 프로필이 이미 있습니다",
            ),
            ProfileNameMade => (
                "Use up to {max} characters, without . # or =",
                ". # = 없이 {max}자까지 씁니다",
            ),
            ProfilesFull => (
                "There are {max} profiles, the most there can be: remove one to add another",
                "프로필은 {max}개까지 만들 수 있습니다. 하나를 삭제하면 다시 추가할 수 있습니다",
            ),
            TabScreens => ("Screens", "화면"),
            TabCross => ("Switching", "커서 전환"),
            TabFiles => ("Files", "파일"),
            TabInput => ("Input & files", "입력·파일"),
            TabUpdates => ("Updates", "업데이트"),
            NeedsALook => ("Needs your attention", "확인할 것이 있습니다"),
            ServerAddress => ("Server address", "서버 주소"),
            ClientName => ("Name of this computer", "이 컴퓨터의 이름"),
            SectionSelected => ("Selected screen", "선택한 화면"),
            AtTheEdge => ("At the edge of the screen", "화면 끝에서"),
            CrossHow => ("Move the cursor over", "커서 넘기기"),
            CrossFree => ("Right away", "바로"),
            CrossHeld => ("With a key held", "키를 누른 채"),
            CrossHotkey => ("By hotkey only", "핫키로만"),
            HeldKey => ("Key to hold", "누르고 있을 키"),
            HeldNote => ("Coming back needs no key", "돌아올 때는 키 없이 넘어옵니다"),
            OwnKeys => ("Custom", "직접 지정"),
            OwnCombo => ("Custom combination", "직접 지정한 조합"),
            SectionHotkey => ("Hotkey", "핫키"),
            NextScreen => ("To the next screen", "다음 화면으로"),
            NextScreenNote => (
                "Each press takes the cursor to the middle of the next screen; after the last one comes this computer",
                "누를 때마다 다음 화면 가운데로 옮기고, 마지막 화면 다음은 이 컴퓨터입니다",
            ),
            NoHotkey => ("Not set", "지정 안 함"),
            Clear => ("Clear", "지우기"),
            PressKeys => ("Press the keys, Esc cancels", "키를 누르세요, Esc는 취소"),
            HoldAModifier => (
                "Press it together with {keys}",
                "{keys} 중 하나와 함께 누르세요",
            ),
            HotkeyMissing => (
                "Without a hotkey the cursor stays on this computer: set one here",
                "핫키를 지정해야 다른 화면으로 넘어갈 수 있습니다",
            ),
            HeldUnknown => (
                "Crossing while keys are held is not possible: this desktop does not tell which keys are held",
                "이 데스크톱은 눌린 키를 알려 주지 않아 키를 누른 채 넘길 수 없습니다",
            ),
            HeldModifiersOnly => (
                "On this desktop, only {keys} can be held to cross",
                "이 데스크톱에서는 {keys} 키만 쓸 수 있습니다",
            ),
            HotkeyOnClientOnly => (
                "On this desktop, it works only while the cursor is on a client",
                "이 데스크톱에서는 커서가 클라이언트에 있을 때만 됩니다",
            ),
            HotkeyAsks => (
                "The desktop asks once whether to allow the hotkey",
                "처음 한 번 데스크톱이 핫키를 허용할지 묻습니다",
            ),
            SectionInput => ("Keyboard and mouse", "키보드와 마우스"),
            MaxCopy => ("Largest copy to receive", "한 번에 받을 최대 크기"),
            SectionWindow => ("This window", "이 창"),
            ThemeSystem => ("System", "시스템"),
            CheckNow => ("Check now", "지금 확인"),
            PleaseWait => ("Please wait", "잠시만 기다려 주세요"),
            InstallNew => ("Install {version}", "{version} 설치"),
            Downloading => (
                "Downloading {done} / {all} MB",
                "내려받는 중 {done} / {all} MB",
            ),
            CheckEvery => ("Check every", "확인 간격"),
        };
        match lang {
            Lang::En => en,
            Lang::Ko => ko,
            other => self.other(other),
        }
    }

    /// The text in a language other than English and Korean:
    /// Japanese, simplified Chinese, traditional Chinese, German, French,
    /// Spanish.
    fn other(self, lang: Lang) -> &'static str {
        use T::*;
        let [ja, zh_cn, zh_tw, de, fr, es] = match self {
            WindowTitle => [
                "Floe 設定",
                "Floe 设置",
                "Floe 設定",
                "Floe-Einstellungen",
                "Réglages de Floe",
                "Ajustes de Floe",
            ],
            SectionRole => [
                "このコンピューター",
                "这台电脑",
                "這台電腦",
                "Dieser Computer",
                "Cet ordinateur",
                "Este equipo",
            ],
            RoleServer => [
                "サーバー",
                "服务器",
                "伺服器",
                "Server",
                "Serveur",
                "Servidor",
            ],
            RoleClient => [
                "クライアント",
                "客户端",
                "用戶端",
                "Client",
                "Client",
                "Cliente",
            ],
            RoleSummary => [
                "サーバーはマウスがある側、クライアントはカーソルが移る側です。その設定を表示します。",
                "服务器是接着鼠标的一方，客户端是光标移过去的一方。显示其设置。",
                "伺服器是接著滑鼠的一方，用戶端是游標移過去的一方。顯示其設定。",
                "Der Server hat die Maus; der Zeiger wechselt zum Client. Zeigt dessen Einstellungen.",
                "Le serveur a la souris ; le curseur passe au client. Montre ses réglages.",
                "El servidor tiene el ratón; el cursor pasa al cliente. Muestra sus ajustes.",
            ],
            SectionPairing => [
                "ペアリング",
                "配对",
                "配對",
                "Kopplung",
                "Appairage",
                "Emparejamiento",
            ],
            SecretSummary => [
                "サーバーで新規作成を押してコピーし、各クライアントに貼り付けます。サーバーで作ったものにはサーバーの鍵も入っているので、クライアントがほかのコンピューターをサーバーと取り違えません。",
                "在服务器上点新建并复制，再粘贴到每台客户端。在服务器上生成的密钥还写明了服务器的密钥指纹，客户端不会把别的电脑当成服务器。",
                "在伺服器上按新建並複製，再貼到每台用戶端。在伺服器上產生的密鑰還寫明了伺服器的金鑰指紋，用戶端不會把別的電腦當成伺服器。",
                "Auf dem Server Neu und Kopieren drücken, dann auf jedem Client einfügen. Auf dem Server erzeugt, nennt es auch den Schlüssel des Servers, sodass ein Client keinen anderen Computer für ihn hält.",
                "Sur le serveur, appuyez sur Nouveau puis Copier, et collez-le sur chaque client. Créé sur le serveur, il nomme aussi la clé du serveur : un client ne prend aucun autre ordinateur pour lui.",
                "En el servidor pulse Nuevo y Copiar, y péguelo en cada cliente. Creado en el servidor, también nombra la clave del servidor, así un cliente no toma otro equipo por él.",
            ],
            Show => ["表示", "显示", "顯示", "Zeigen", "Afficher", "Mostrar"],
            Hide => ["隠す", "隐藏", "隱藏", "Verbergen", "Masquer", "Ocultar"],
            New => ["新規作成", "新建", "新建", "Neu", "Nouveau", "Nuevo"],
            Copy => ["コピー", "复制", "複製", "Kopieren", "Copier", "Copiar"],
            Copied => [
                "コピーしました",
                "已复制",
                "已複製",
                "Kopiert",
                "Copié",
                "Copiado",
            ],
            SectionLayout => [
                "画面の配置",
                "屏幕布局",
                "螢幕配置",
                "Bildschirmanordnung",
                "Disposition des écrans",
                "Disposición de pantallas",
            ],
            LayoutHelp => [
                "クライアントの枠を、カーソルが抜けるこの画面の端の横までドラッグします。",
                "把客户端方块拖到光标离开的本机屏幕边缘旁。",
                "把用戶端方塊拖到游標離開的本機螢幕邊緣旁。",
                "Den Client neben die Bildschirmkante ziehen, über die der Zeiger hinausgeht.",
                "Faites glisser le client à côté du bord de l'écran par lequel le curseur sort.",
                "Arrastra el cliente junto al borde de esta pantalla por donde sale el cursor.",
            ],
            BigOpen => [
                "大きく表示",
                "放大查看",
                "放大檢視",
                "Größer anzeigen",
                "Afficher en grand",
                "Ver en grande",
            ],
            BigClose => [
                "大きい表示を閉じる",
                "关闭大窗口",
                "關閉大視窗",
                "Große Ansicht schließen",
                "Fermer la grande vue",
                "Cerrar la vista grande",
            ],
            ThisComputer => [
                "このコンピューター",
                "本机",
                "本機",
                "Dieser Computer",
                "Cet ordinateur",
                "Este equipo",
            ],
            Monitor => [
                "モニター {n}",
                "显示器 {n}",
                "顯示器 {n}",
                "Monitor {n}",
                "Écran {n}",
                "Monitor {n}",
            ],
            Primary => [
                "メイン",
                "主显示器",
                "主顯示器",
                "Hauptmonitor",
                "principal",
                "principal",
            ],
            ClientSizeNote => [
                "クライアントは隣のモニターの大きさで描きます。実際の大きさは接続時にわかります。",
                "客户端按相邻显示器的大小绘制，实际大小在连接后才知道。",
                "用戶端按相鄰顯示器的大小繪製，實際大小在連線後才知道。",
                "Der Client wird so groß wie der Monitor daneben gezeichnet; seine echte Größe ist erst nach dem Verbinden bekannt.",
                "Le client est dessiné à la taille de l'écran voisin ; sa vraie taille est connue à la connexion.",
                "El cliente se dibuja del tamaño del monitor de al lado; su tamaño real se conoce al conectar.",
            ],
            MonitorsAsOneNote => [
                "モニターの一覧を読めなかったため、一つとして表示します。",
                "无法读取显示器列表，因此显示为一个。",
                "無法讀取顯示器清單，因此顯示為一個。",
                "Die Monitore ließen sich nicht auslesen und werden als einer gezeigt.",
                "Les écrans n'ont pas pu être lus, ils sont donc montrés comme un seul.",
                "No se pudieron leer los monitores, así que se muestran como uno.",
            ],
            SideSummary => [
                "クライアントが接するこの画面の端",
                "客户端所靠的本机屏幕边缘",
                "用戶端所靠的本機螢幕邊緣",
                "Kante dieses Bildschirms, hinter der der Client liegt",
                "Bord de cet écran derrière lequel est le client",
                "Borde de esta pantalla tras el que está el cliente",
            ],
            AlignSummary => [
                "接する端どうしをどう揃えるか",
                "客户端边缘与本机边缘的对齐方式",
                "用戶端邊緣與本機邊緣的對齊方式",
                "Wie die Kante des Clients an dieser ausgerichtet wird",
                "Alignement du bord du client sur celui-ci",
                "Cómo se alinea el borde del cliente con este",
            ],
            ScreensSummary => [
                "名前を入れてクライアントの枠を追加し、このコンピューターか別のクライアントの横にドラッグします",
                "输入名称添加客户端方块，拖到本机或其他客户端旁边",
                "輸入名稱新增用戶端方塊，拖到本機或其他用戶端旁邊",
                "Client-Bildschirm mit Namen hinzufügen und neben diesen Computer oder einen anderen Client ziehen",
                "Ajoutez un écran client par son nom ; faites-le glisser à côté de cet ordinateur ou d'un autre client",
                "Añade una pantalla de cliente por nombre y arrástrala junto a este equipo u otro cliente",
            ],
            NewName => ["名前", "名称", "名稱", "Name", "nom", "nombre"],
            Add => ["追加", "添加", "新增", "Hinzufügen", "Ajouter", "Añadir"],
            Remove => ["削除", "删除", "刪除", "Entfernen", "Supprimer", "Quitar"],
            Rename => [
                "名前を編集",
                "编辑名称",
                "編輯名稱",
                "Namen bearbeiten",
                "Modifier le nom",
                "Editar nombre",
            ],
            RenameDone => [
                "編集完了",
                "完成编辑",
                "完成編輯",
                "Bearbeiten fertig",
                "Modification terminée",
                "Edición terminada",
            ],
            Cancel => [
                "キャンセル",
                "取消",
                "取消",
                "Abbrechen",
                "Annuler",
                "Cancelar",
            ],
            SelectedSummary => [
                "下の行が扱う枠（枠をクリックで切替）",
                "下面各行对应的方块（点方块切换）",
                "下面各列對應的方塊（點方塊切換）",
                "Der Bildschirm, um den es unten geht (Kasten anklicken)",
                "L'écran dont parlent les lignes ci-dessous (cliquez une case)",
                "La pantalla de las filas de abajo (haz clic en un recuadro)",
            ],
            OfSummary => [
                "接している相手",
                "所靠的对象",
                "所靠的對象",
                "Woran er hängt",
                "Ce à quoi il est accolé",
                "A qué está unido",
            ],
            Unplaced => [
                "接する相手がない枠",
                "没有可靠对象的方块",
                "沒有可靠對象的方塊",
                "An nichts Angezeigtes angehängt",
                "Accolé à rien d'affiché",
                "No unido a nada visible",
            ],
            Proportional => [
                "比例",
                "按比例",
                "按比例",
                "Proportional",
                "Proportionnel",
                "Proporcional",
            ],
            Top => ["上", "上", "上", "Oben", "Haut", "Arriba"],
            Center => ["中央", "居中", "置中", "Mitte", "Centre", "Centro"],
            Bottom => ["下", "下", "下", "Unten", "Bas", "Abajo"],
            Left => ["左", "左", "左", "Links", "Gauche", "Izquierda"],
            Right => ["右", "右", "右", "Rechts", "Droite", "Derecha"],
            OffsetSummary => [
                "端に沿ってずらすピクセル数：枠をドラッグするか入力",
                "沿边缘移动的像素：拖动方块或输入",
                "沿邊緣移動的像素：拖動方塊或輸入",
                "Pixel entlang der Kante: Client ziehen oder eintippen",
                "Pixels de décalage le long du bord : glissez le client ou tapez",
                "Píxeles a lo largo del borde: arrastra el cliente o escribe",
            ],
            OffsetUnused => [
                "比例では使いません",
                "按比例时不使用",
                "按比例時不使用",
                "Bei proportional nicht verwendet",
                "Inutile en proportionnel",
                "No se usa con proporcional",
            ],
            MonitorSummary => [
                "クライアントが接するモニター",
                "客户端所靠的显示器",
                "用戶端所靠的顯示器",
                "Der Monitor, neben dem der Client liegt",
                "L'écran à côté duquel est le client",
                "El monitor junto al que está el cliente",
            ],
            WholeDesktop => [
                "デスクトップ全体",
                "整个桌面",
                "整個桌面",
                "Ganzer Desktop",
                "Bureau entier",
                "Escritorio completo",
            ],
            NotHere => [
                "このコンピューターにない",
                "本机上没有",
                "本機上沒有",
                "nicht an diesem Computer",
                "absent de cet ordinateur",
                "no está en este equipo",
            ],
            SplitSummary => [
                "クライアントのモニターを二つに分け、このコンピューターの画面の両側に置きます",
                "把客户端的显示器分成两部分，分别放在本机屏幕两侧",
                "把用戶端的顯示器分成兩部分，分別放在本機螢幕兩側",
                "Die Monitore des Clients in zwei Teile geteilt: je ein Teil auf jeder Seite des Bildschirms dieses Computers",
                "Les écrans du client coupés en deux : une partie de chaque côté de l'écran de cet ordinateur",
                "Los monitores del cliente partidos en dos: una parte a cada lado de la pantalla de este equipo",
            ],
            SplitNone => [
                "分けない",
                "不分开",
                "不分開",
                "Nicht teilen",
                "Ne pas répartir",
                "No dividir",
            ],
            SplitAt => [
                "{n} 番目の位置で",
                "在第 {n} 处",
                "在第 {n} 處",
                "An Stelle {n}",
                "À la place {n}",
                "En el lugar {n}",
            ],
            SplitLeftRight => [
                "左 {a} | 右 {b}",
                "左 {a} | 右 {b}",
                "左 {a} | 右 {b}",
                "Links {a} | rechts {b}",
                "À gauche {a} | à droite {b}",
                "Izquierda {a} | derecha {b}",
            ],
            SplitTopBottom => [
                "上 {a} | 下 {b}",
                "上 {a} | 下 {b}",
                "上 {a} | 下 {b}",
                "Oben {a} | unten {b}",
                "Au-dessus {a} | en dessous {b}",
                "Arriba {a} | abajo {b}",
            ],
            SplitOneMonitor => [
                "モニターが1台なので分けられません",
                "只有一台显示器，无法分开",
                "只有一台顯示器，無法分開",
                "Nur ein Monitor: nicht teilbar",
                "Un seul écran : impossible de répartir",
                "Un solo monitor: no se puede dividir",
            ],
            SplitNoPlace => [
                "モニターを横切らずに分けられる場所がありません",
                "没有不穿过显示器就能分开的位置",
                "沒有不穿過顯示器就能分開的位置",
                "Keine Stelle zum Teilen, ohne einen Monitor zu durchschneiden",
                "Aucun endroit où couper sans traverser un écran",
                "No hay dónde dividir sin cortar un monitor",
            ],
            SplitTaken => [
                "分けられません: {what}",
                "无法分开：{what}",
                "無法分開：{what}",
                "Nicht teilbar: {what}",
                "Impossible de répartir : {what}",
                "No se puede dividir: {what}",
            ],
            InWayLeft => [
                "左に {what} があります",
                "左侧有 {what}",
                "左側有 {what}",
                "links im Weg: {what}",
                "place prise à gauche : {what}",
                "sitio ocupado a la izquierda: {what}",
            ],
            InWayRight => [
                "右に {what} があります",
                "右侧有 {what}",
                "右側有 {what}",
                "rechts im Weg: {what}",
                "place prise à droite : {what}",
                "sitio ocupado a la derecha: {what}",
            ],
            InWayAbove => [
                "上に {what} があります",
                "上方有 {what}",
                "上方有 {what}",
                "oben im Weg: {what}",
                "place prise au-dessus : {what}",
                "sitio ocupado arriba: {what}",
            ],
            InWayBelow => [
                "下に {what} があります",
                "下方有 {what}",
                "下方有 {what}",
                "unten im Weg: {what}",
                "place prise en dessous : {what}",
                "sitio ocupado abajo: {what}",
            ],
            MonitorHere => [
                "このコンピューターのモニター {n}",
                "本机的显示器 {n}",
                "本機的顯示器 {n}",
                "Monitor {n} dieses Computers",
                "l'écran {n} de cet ordinateur",
                "el monitor {n} de este equipo",
            ],
            NotConnected => [
                "未接続",
                "未连接",
                "未連線",
                "nicht verbunden",
                "non connecté",
                "no conectado",
            ],
            AttachSide => ["接する側", "靠哪一侧", "靠哪一側", "Seite", "Côté", "Lado"],
            NextToMonitor => [
                "隣のモニター",
                "靠哪台显示器",
                "靠哪台顯示器",
                "Neben Monitor",
                "À côté de l'écran",
                "Junto al monitor",
            ],
            AddNextToThis => [
                "この隣にクライアントを追加",
                "在旁边添加客户端",
                "在旁邊新增用戶端",
                "Client daneben hinzufügen",
                "Ajouter un client à côté",
                "Añadir un cliente al lado",
            ],
            AddClient => [
                "クライアントを追加",
                "添加客户端",
                "新增用戶端",
                "Client hinzufügen",
                "Ajouter un client",
                "Añadir un cliente",
            ],
            SectionConnection => [
                "接続",
                "连接",
                "連線",
                "Verbindung",
                "Connexion",
                "Conexión",
            ],
            ListenSummary => [
                "サーバーが接続を受けるポート（TCP・UDP）",
                "服务器接受连接的端口（TCP·UDP）",
                "伺服器接受連線的連接埠（TCP·UDP）",
                "Port, auf dem der Server Verbindungen annimmt (TCP und UDP)",
                "Port où le serveur accepte les connexions (TCP et UDP)",
                "Puerto en el que el servidor acepta conexiones (TCP y UDP)",
            ],
            ServerSummary => [
                "サーバーのアドレス、HOST または HOST:PORT",
                "服务器地址，HOST 或 HOST:PORT",
                "伺服器位址，HOST 或 HOST:PORT",
                "Der Server, HOST oder HOST:PORT",
                "Le serveur, HOST ou HOST:PORT",
                "El servidor, HOST o HOST:PORT",
            ],
            ClientNameSummary => [
                "このコンピューターの名前。サーバーはこの名前で画面の位置を決めます。空ならホスト名",
                "本机名称，服务器按此名称安排屏幕位置。留空则用主机名",
                "本機名稱，伺服器按此名稱安排螢幕位置。留空則用主機名稱",
                "Name dieses Computers; der Server ordnet den Bildschirm danach zu. Leer: der Hostname",
                "Nom de cet ordinateur ; le serveur place son écran d'après lui. Vide : le nom d'hôte",
                "Nombre de este equipo; el servidor coloca su pantalla por él. Vacío: el nombre del host",
            ],
            ConnectionNote => [
                "サーバーとクライアントはどちらもこのポートの TCP と UDP を使います。サーバー側は受信の TCP・UDP を、クライアント側は送信の TCP・UDP を許可してください。",
                "服务器和客户端都使用此端口的 TCP 和 UDP。服务器需允许入站 TCP·UDP，客户端需允许出站 TCP·UDP。",
                "伺服器和用戶端都使用此連接埠的 TCP 和 UDP。伺服器需允許輸入 TCP·UDP，用戶端需允許輸出 TCP·UDP。",
                "Server und Client nutzen beide TCP und UDP auf diesem Port: Der Server muss eingehendes TCP und UDP zulassen, der Client ausgehendes.",
                "Le serveur et le client utilisent tous deux TCP et UDP sur ce port : le serveur doit accepter TCP et UDP entrants, le client les laisser sortir.",
                "El servidor y el cliente usan TCP y UDP en este puerto: el servidor debe permitir TCP y UDP entrantes, y el cliente los salientes.",
            ],
            SectionInstall => [
                "インストール",
                "安装",
                "安裝",
                "Installation",
                "Installation",
                "Instalación",
            ],
            UpdateCheck => [
                "アップデートを自動で確認",
                "自动检查更新",
                "自動檢查更新",
                "Automatisch nach Updates suchen",
                "Rechercher les mises à jour automatiquement",
                "Buscar actualizaciones automáticamente",
            ],
            Hourly => [
                "1 時間ごと",
                "每小时",
                "每小時",
                "Stündlich",
                "Toutes les heures",
                "Cada hora",
            ],
            Every6h => [
                "6 時間ごと",
                "每 6 小时",
                "每 6 小時",
                "Alle 6 Stunden",
                "Toutes les 6 heures",
                "Cada 6 horas",
            ],
            Every12h => [
                "12 時間ごと",
                "每 12 小时",
                "每 12 小時",
                "Alle 12 Stunden",
                "Toutes les 12 heures",
                "Cada 12 horas",
            ],
            Daily => [
                "1 日ごと",
                "每天",
                "每天",
                "Täglich",
                "Tous les jours",
                "Cada día",
            ],
            Weekly => [
                "1 週間ごと",
                "每周",
                "每週",
                "Wöchentlich",
                "Toutes les semaines",
                "Cada semana",
            ],
            StartAtLogin => [
                "ログイン時に起動",
                "登录时启动",
                "登入時啟動",
                "Beim Anmelden starten",
                "Lancer à l'ouverture de session",
                "Iniciar al iniciar sesión",
            ],
            Install => [
                "インストール",
                "安装",
                "安裝",
                "Installieren",
                "Installer",
                "Instalar",
            ],
            Uninstall => [
                "アンインストール",
                "卸载",
                "解除安裝",
                "Deinstallieren",
                "Désinstaller",
                "Desinstalar",
            ],
            InstallDone => [
                "インストールしました",
                "已安装",
                "已安裝",
                "Installiert",
                "Installé",
                "Instalado",
            ],
            UninstallDone => [
                "アンインストールしました",
                "已卸载",
                "已解除安裝",
                "Deinstalliert",
                "Désinstallé",
                "Desinstalado",
            ],
            InstallAgain => [
                "再インストール",
                "重新安装",
                "重新安裝",
                "Erneut installieren",
                "Réinstaller",
                "Reinstalar",
            ],
            StartedNow => [
                "起動しました",
                "已启动",
                "已啟動",
                "Gestartet",
                "Démarré",
                "Iniciado",
            ],
            AlreadyRunning => [
                "すでに実行中のため、もう一度は起動しません",
                "已在运行，未再次启动",
                "已在執行，未再次啟動",
                "Läuft bereits; nicht erneut gestartet",
                "Déjà en cours ; pas relancé",
                "Ya se está ejecutando; no se inició de nuevo",
            ],
            RunningAs => [
                "起動しません: Floe はすでに{role}として実行中です。先にトレイから終了してください",
                "未启动：Floe 已作为{role}在运行，请先在托盘中退出",
                "未啟動：Floe 已作為{role}在執行，請先在系統匣中結束",
                "Nicht gestartet: Floe läuft hier bereits als {role}; zuerst im Tray beenden",
                "Non démarré : Floe tourne déjà ici en tant que {role} ; quittez-le d'abord depuis la zone de notification",
                "No iniciado: Floe ya se ejecuta aquí como {role}; ciérralo primero desde la bandeja",
            ],
            NotStarted => [
                "起動できませんでした: {e}",
                "未能启动：{e}",
                "未能啟動：{e}",
                "Nicht gestartet: {e}",
                "Non démarré : {e}",
                "No iniciado: {e}",
            ],
            InstalledVersion => [
                "インストール済み {version}",
                "已安装 {version}",
                "已安裝 {version}",
                "Installiert: {version}",
                "Installé : {version}",
                "Instalado: {version}",
            ],
            InstalledDeb => [
                "deb パッケージでインストール済み {version}",
                "已通过 deb 软件包安装 {version}",
                "已透過 deb 套件安裝 {version}",
                "Als .deb-Paket installiert: {version}",
                "Installé par le paquet .deb : {version}",
                "Instalado con el paquete .deb: {version}",
            ],
            InstalledRpm => [
                "rpm パッケージでインストール済み {version}",
                "已通过 rpm 软件包安装 {version}",
                "已透過 rpm 套件安裝 {version}",
                "Als .rpm-Paket installiert: {version}",
                "Installé par le paquet .rpm : {version}",
                "Instalado con el paquete .rpm: {version}",
            ],
            InstalledSystem => [
                "システムのパッケージマネージャーでインストール済み {version}",
                "已通过系统包管理器安装 {version}",
                "已透過系統套件管理員安裝 {version}",
                "Über die Paketverwaltung des Systems installiert: {version}",
                "Installé par le gestionnaire de paquets du système : {version}",
                "Instalado con el gestor de paquetes del sistema: {version}",
            ],
            InstalledWith => [
                "{by} でインストール済み {version}",
                "已通过 {by} 安装 {version}",
                "已透過 {by} 安裝 {version}",
                "Mit {by} installiert: {version}",
                "Installé avec {by} : {version}",
                "Instalado con {by}: {version}",
            ],
            OtherInstalled => [
                "インストール済みの Floe は別のバージョンです: {version}",
                "已安装的 Floe 是另一个版本：{version}",
                "已安裝的 Floe 是另一個版本：{version}",
                "Das installierte Floe hat eine andere Version: {version}",
                "Le Floe installé est d'une autre version : {version}",
                "El Floe instalado es de otra versión: {version}",
            ],
            NewerInstalled => [
                "より新しいバージョンがインストールされています: {version}",
                "已安装更新的版本：{version}",
                "已安裝較新的版本：{version}",
                "Eine neuere Version ist installiert: {version}",
                "Une version plus récente est installée : {version}",
                "Hay una versión más reciente instalada: {version}",
            ],
            NotInstalled => [
                "未インストール",
                "未安装",
                "未安裝",
                "Nicht installiert",
                "Non installé",
                "No instalado",
            ],
            RunningServer => [
                "サーバーとして実行中",
                "正作为服务器运行",
                "正以伺服器身分執行",
                "Läuft als Server",
                "Actif en tant que serveur",
                "En ejecución como servidor",
            ],
            RunningClient => [
                "クライアントとして実行中",
                "正作为客户端运行",
                "正以用戶端身分執行",
                "Läuft als Client",
                "Actif en tant que client",
                "En ejecución como cliente",
            ],
            NotRunningHere => [
                "実行していません",
                "未运行",
                "未執行",
                "Läuft nicht",
                "Inactif",
                "No está en ejecución",
            ],
            HintInstall => [
                "{button}を押すと、Floe をこのコンピューターに置いてログインのたびに起動します。",
                "点{button}，Floe 就会装在这台电脑上，每次登录时启动。",
                "按{button}，Floe 就會裝在這台電腦上，每次登入時啟動。",
                "{button} drücken: Floe bleibt auf diesem Computer und startet bei jeder Anmeldung.",
                "Appuyez sur {button} pour garder Floe sur cet ordinateur et le lancer à chaque connexion.",
                "Pulse {button} para dejar Floe en este equipo y abrirlo en cada inicio de sesión.",
            ],
            HintStart => [
                "{button}を押すと Floe を起動します。",
                "点{button}即可启动 Floe。",
                "按{button}即可啟動 Floe。",
                "{button} drücken, um Floe zu starten.",
                "Appuyez sur {button} pour lancer Floe.",
                "Pulse {button} para iniciar Floe.",
            ],
            InstalledUnknown => [
                "インストール済み (バージョン不明)",
                "已安装（版本未知）",
                "已安裝（版本不明）",
                "Installiert, Version unbekannt",
                "Installé, version inconnue",
                "Instalado, versión desconocida",
            ],
            HintUnknown => [
                "{button}を押すと、このバージョンにそろえます。",
                "点{button}即可换成这个版本。",
                "按{button}即可換成這個版本。",
                "{button} drücken, um es auf diese Version zu bringen.",
                "Appuyez sur {button} pour passer à cette version.",
                "Pulse {button} para pasar a esta versión.",
            ],
            Start => ["起動", "启动", "啟動", "Starten", "Démarrer", "Iniciar"],
            VersionUnknown => [
                "バージョン不明",
                "版本未知",
                "版本不明",
                "Version unbekannt",
                "Version inconnue",
                "Versión desconocida",
            ],
            ThemeSummary => [
                "この画面と「Floe について」を明るく、または暗く表示します",
                "此窗口和“关于 Floe”使用浅色或深色",
                "此視窗和「關於 Floe」使用淺色或深色",
                "Hell oder dunkel, hier und in „Über Floe“",
                "Clair ou sombre, ici et dans « À propos de Floe »",
                "Claro u oscuro, aquí y en «Acerca de Floe»",
            ],
            ThemeLight => ["ライト", "浅色", "淺色", "Hell", "Clair", "Claro"],
            ThemeDark => ["ダーク", "深色", "深色", "Dunkel", "Sombre", "Oscuro"],
            InfoTitle => [
                "Floe について",
                "关于 Floe",
                "關於 Floe",
                "Über Floe",
                "À propos de Floe",
                "Acerca de Floe",
            ],
            SectionProgram => [
                "プログラム",
                "程序",
                "程式",
                "Programm",
                "Programme",
                "Programa",
            ],
            SectionRunning => [
                "実行中",
                "正在运行",
                "正在執行",
                "Läuft gerade",
                "En cours",
                "En ejecución",
            ],
            Version => [
                "バージョン",
                "版本",
                "版本",
                "Version",
                "Version",
                "Versión",
            ],
            License => [
                "ライセンス",
                "许可证",
                "授權",
                "Lizenz",
                "Licence",
                "Licencia",
            ],
            Source => [
                "ソース",
                "源代码",
                "原始碼",
                "Quelltext",
                "Source",
                "Código fuente",
            ],
            State => ["状態", "状态", "狀態", "Zustand", "État", "Estado"],
            Update => [
                "アップデート",
                "更新",
                "更新",
                "Aktualisierung",
                "Mise à jour",
                "Actualización",
            ],
            UpToDate => [
                "最新です",
                "已是最新",
                "已是最新",
                "Aktuell",
                "À jour",
                "Actualizado",
            ],
            Checking => [
                "確認中…",
                "检查中…",
                "檢查中…",
                "Wird geprüft…",
                "Vérification…",
                "Comprobando…",
            ],
            InstallVersion => [
                "インストール",
                "安装",
                "安裝",
                "Installieren",
                "Installer",
                "Instalar",
            ],
            UpdateAvailable => [
                "{version} が利用できます",
                "{version} 可用",
                "{version} 可用",
                "{version} verfügbar",
                "{version} disponible",
                "{version} disponible",
            ],
            Installing => [
                "インストール中…",
                "安装中…",
                "安裝中…",
                "Wird installiert…",
                "Installation…",
                "Instalando…",
            ],
            Updated => [
                "更新しました：Floe が再起動します",
                "已更新：Floe 将重新启动",
                "已更新：Floe 將重新啟動",
                "Aktualisiert: Floe startet neu",
                "Mis à jour : Floe redémarre",
                "Actualizado: Floe se reinicia",
            ],
            UpdatedMac => [
                "更新しました：Floe が再起動します。macOS がアクセシビリティと通知の許可をもう一度求めることがあります",
                "已更新：Floe 将重新启动。macOS 可能会再次请求辅助功能和通知权限",
                "已更新：Floe 將重新啟動。macOS 可能會再次要求輔助使用與通知權限",
                "Aktualisiert: Floe startet neu. macOS fragt eventuell noch einmal nach \
                 Bedienungshilfen und Mitteilungen",
                "Mis à jour : Floe redémarre. macOS peut redemander l'autorisation \
                 d'accessibilité et de notifications",
                "Actualizado: Floe se reinicia. macOS puede volver a pedir permiso de \
                 accesibilidad y notificaciones",
            ],
            Cut => [
                "切り取り",
                "剪切",
                "剪下",
                "Ausschneiden",
                "Couper",
                "Cortar",
            ],
            Paste => ["貼り付け", "粘贴", "貼上", "Einfügen", "Coller", "Pegar"],
            Quit => ["終了", "退出", "結束", "Beenden", "Quitter", "Salir"],
            Connected => [
                "接続済み",
                "已连接",
                "已連線",
                "Verbunden",
                "Connecté",
                "Conectado",
            ],
            Last => ["最終", "最后", "最後", "zuletzt", "dernier", "último"],
            WaitingClient => [
                "クライアントを待っています",
                "正在等待客户端",
                "正在等待用戶端",
                "Warte auf den Client",
                "En attente du client",
                "Esperando al cliente",
            ],
            ConnectingTo => [
                "接続中:",
                "正在连接:",
                "正在連線:",
                "Verbinde mit",
                "Connexion à",
                "Conectando a",
            ],
            LanguageSummary => [
                "この画面の言語",
                "此窗口的语言",
                "此視窗的語言",
                "Sprache dieses Fensters",
                "Langue de cette fenêtre",
                "Idioma de esta ventana",
            ],
            SystemLanguage => [
                "システムに合わせる",
                "跟随系统",
                "跟隨系統",
                "Wie das System",
                "Comme le système",
                "Como el sistema",
            ],
            Close => ["閉じる", "关闭", "關閉", "Schließen", "Fermer", "Cerrar"],
            Saved => [
                "保存しました",
                "已保存",
                "已儲存",
                "Gespeichert",
                "Enregistré",
                "Guardado",
            ],
            FileChanged => [
                "設定ファイルがこのウィンドウの外で変更されました。ここでの変更はまだ保存していません。",
                "设置文件已在此窗口之外被更改。此处的更改尚未保存。",
                "設定檔已在此視窗之外被變更。此處的變更尚未儲存。",
                "Die Einstellungsdatei wurde außerhalb dieses Fensters geändert. Ihre Änderungen hier sind noch nicht gespeichert.",
                "Le fichier de réglages a été modifié hors de cette fenêtre. Vos changements ici ne sont pas encore enregistrés.",
                "El archivo de ajustes cambió fuera de esta ventana. Sus cambios aquí aún no se han guardado.",
            ],
            LoadFile => [
                "ファイルを読み込む",
                "载入文件",
                "載入檔案",
                "Datei laden",
                "Charger le fichier",
                "Cargar el archivo",
            ],
            KeepMine => [
                "自分の変更で上書き",
                "用我的更改覆盖",
                "用我的變更覆寫",
                "Meine darüber speichern",
                "Enregistrer les miens par-dessus",
                "Guardar los míos encima",
            ],
            NotRunning => [
                "実行中の floe server・client はありません",
                "没有正在运行的 floe server·client",
                "沒有正在執行的 floe server·client",
                "Kein floe-Server oder -Client läuft",
                "Aucun serveur ou client floe ne tourne",
                "No hay ningún servidor ni cliente floe en marcha",
            ],
            SectionFiles => [
                "ファイルのコピー",
                "文件复制",
                "檔案複製",
                "Dateien kopieren",
                "Copie de fichiers",
                "Copia de archivos",
            ],
            NotifyOn => [
                "通知を表示",
                "显示通知",
                "顯示通知",
                "Mitteilungen anzeigen",
                "Afficher les notifications",
                "Mostrar notificaciones",
            ],
            NotifySummary => [
                "コピーまたはドラッグしたファイルが拒否されたとき、受信中(進行状況)と受信したとき、失敗したときにデスクトップ通知を表示します。",
                "复制或拖动的文件被拒绝、正在接收（含进度）、接收完成或失败时显示桌面通知。",
                "複製或拖曳的檔案被拒絕、正在接收（含進度）、接收完成或失敗時顯示桌面通知。",
                "Desktop-Mitteilungen, wenn kopierte oder gezogene Dateien abgelehnt werden, ankommen (mit Fortschritt) oder fehlschlagen.",
                "Notifications du bureau quand des fichiers copiés ou glissés sont refusés, arrivent (avec la progression) ou échouent.",
                "Notificaciones de escritorio cuando los archivos copiados o arrastrados se rechazan, llegan (con el progreso) o fallan.",
            ],
            MaxCopySummary => [
                "相手のコンピューターから受け取るコピーの上限。例: 64G。空欄ならディスクの空きの範囲で受け取り、1 GiB か 5 % は空けておきます。",
                "从另一台电脑接收的单次复制上限，如 64G。留空则只受磁盘空间限制，并保留 1 GiB 或 5% 的余量。",
                "從另一台電腦接收的單次複製上限，例如 64G。留空則只受磁碟空間限制，並保留 1 GiB 或 5% 的餘裕。",
                "Größte Kopie, die vom anderen Computer angenommen wird, etwa 64G. Leer: so viel, wie die Festplatte Platz hat; 1 GiB oder 5 % bleiben frei.",
                "Plus grosse copie acceptée de l'autre ordinateur, par exemple 64G. Vide : autant que le disque peut contenir, en gardant 1 Gio ou 5 % libres.",
                "Copia más grande que se acepta del otro equipo, por ejemplo 64G. Vacío: tanto como quepa en el disco, dejando libres 1 GiB o un 5 %.",
            ],
            SwapControlCommand => [
                "Control と Command を入れ替える",
                "交换 Control 和 Command",
                "交換 Control 和 Command",
                "Control und Command tauschen",
                "Inverser Contrôle et Commande",
                "Intercambiar Control y Comando",
            ],
            SwapControlCommandSummary => [
                "サーバーの Ctrl キーがここでは Command、Windows キーが Control として働き、Ctrl+C と Ctrl+V でコピーと貼り付けができます。",
                "服务器的 Ctrl 键在这里作为 Command，Windows 键作为 Control，因此 Ctrl+C 和 Ctrl+V 可以复制和粘贴。",
                "伺服器的 Ctrl 鍵在這裡作為 Command，Windows 鍵作為 Control，因此 Ctrl+C 和 Ctrl+V 可以複製和貼上。",
                "Die Strg-Tasten des Servers wirken hier als Command und seine Windows-Tasten als Control, sodass Strg+C und Strg+V kopieren und einfügen.",
                "Les touches Ctrl du serveur agissent ici comme Commande et ses touches Windows comme Contrôle : Ctrl+C et Ctrl+V copient et collent.",
                "Las teclas Ctrl del servidor actúan aquí como Comando y sus teclas Windows como Control, así que Ctrl+C y Ctrl+V copian y pegan.",
            ],
            ReverseWheel => [
                "ホイールの向きを逆にする",
                "反转滚轮方向",
                "反轉滾輪方向",
                "Mausrad umkehren",
                "Inverser la molette",
                "Invertir la rueda",
            ],
            ReverseWheelSummary => [
                "サーバーのホイールが、ここでは上下も左右も逆向きにスクロールします。",
                "服务器的滚轮在这里上下和左右都反向滚动。",
                "伺服器的滾輪在這裡上下和左右都反向捲動。",
                "Das Mausrad des Servers scrollt hier in die andere Richtung, auf und ab wie nach links und rechts.",
                "La molette du serveur fait défiler ici dans l'autre sens, verticalement comme horizontalement.",
                "La rueda del servidor desplaza aquí en el sentido contrario, tanto vertical como horizontalmente.",
            ],
            ServerChanged => [
                "サーバーの身元が変わりました(ペアリングし直してください)",
                "服务器的身份已更改(需要重新配对)",
                "伺服器的身分已變更(需要重新配對)",
                "Die Identität des Servers hat sich geändert: neu koppeln",
                "L'identité du serveur a changé : appairez à nouveau",
                "La identidad del servidor cambió: vuelva a emparejar",
            ],
            Tagline => [
                "ポーリングレートの高いマウスのために作った、低遅延でピクセル単位に正確な KVM。",
                "为高轮询率鼠标打造的低延迟、像素级精确的 KVM。",
                "為高輪詢率滑鼠打造的低延遲、像素級精確的 KVM。",
                "Pixelgenaues KVM mit geringer Latenz, gebaut für Mäuse mit hoher Abfragerate.",
                "KVM à faible latence et précis au pixel près, conçu pour les souris à taux d'interrogation élevé.",
                "KVM de baja latencia y precisión de píxel, hecho para ratones con alta tasa de sondeo.",
            ],
            FailRefused => [
                "{peer} に接続できません: そこで接続を受け付ける Floe サーバーがありません",
                "无法连接到 {peer}：那里没有接受连接的 Floe 服务器",
                "無法連線到 {peer}：那裡沒有接受連線的 Floe 伺服器",
                "Keine Verbindung zu {peer}: Dort nimmt kein Floe-Server Verbindungen an",
                "Connexion à {peer} impossible : aucun serveur Floe n'y accepte de connexions",
                "No se puede conectar a {peer}: ningún servidor de Floe acepta conexiones allí",
            ],
            FailTimedOut => [
                "{peer} に接続できません: 時間内に応答がありません",
                "无法连接到 {peer}：没有及时响应",
                "無法連線到 {peer}：沒有及時回應",
                "Keine Verbindung zu {peer}: keine rechtzeitige Antwort",
                "Connexion à {peer} impossible : pas de réponse à temps",
                "No se puede conectar a {peer}: no respondió a tiempo",
            ],
            FailUnreachable => [
                "{peer} に接続できません: ネットワークで届きません",
                "无法连接到 {peer}：网络无法到达",
                "無法連線到 {peer}：網路無法到達",
                "Keine Verbindung zu {peer}: im Netzwerk nicht erreichbar",
                "Connexion à {peer} impossible : le réseau ne l'atteint pas",
                "No se puede conectar a {peer}: la red no llega hasta él",
            ],
            FailClosed => [
                "{peer} に接続できません: 接続が閉じられました",
                "无法连接到 {peer}：连接已关闭",
                "無法連線到 {peer}：連線已關閉",
                "Keine Verbindung zu {peer}: Die Verbindung wurde geschlossen",
                "Connexion à {peer} impossible : la connexion a été fermée",
                "No se puede conectar a {peer}: se cerró la conexión",
            ],
            FailSecret => [
                "シークレットがサーバーのものと違います(サーバーからコピーし直してください)",
                "密钥与服务器的不同(需要从服务器重新复制)",
                "密鑰與伺服器的不同(需要從伺服器重新複製)",
                "Das Geheimnis passt nicht zu dem des Servers: erneut vom Server kopieren",
                "Le secret diffère de celui du serveur : copiez-le à nouveau depuis le serveur",
                "El secreto no coincide con el del servidor: cópielo de nuevo desde el servidor",
            ],
            FailNotFloe => [
                "{peer} に接続できません: Floe サーバーではありません",
                "无法连接到 {peer}：那不是 Floe 服务器",
                "無法連線到 {peer}：那不是 Floe 伺服器",
                "Keine Verbindung zu {peer}: Das ist kein Floe-Server",
                "Connexion à {peer} impossible : ce n'est pas un serveur Floe",
                "No se puede conectar a {peer}: no es un servidor de Floe",
            ],
            Details => [
                "詳細",
                "详细信息",
                "詳細資訊",
                "Details",
                "Détails",
                "Detalles",
            ],
            SecureDesktop => [
                "ロック画面と UAC でも操作",
                "也可操作锁屏和 UAC 窗口",
                "也可操作鎖定畫面和 UAC 視窗",
                "Auch Sperrbildschirm und UAC-Abfragen bedienen",
                "Aussi sur l'écran de verrouillage et les invites UAC",
                "También en la pantalla de bloqueo y los avisos de UAC",
            ],
            SecureDesktopNote => [
                "管理者の承認を得て Floe のサービスを SYSTEM として動かします。ペアリングの秘密を持つ人は、このコンピューターの UAC に答えたりロック画面に入力したりできるほか、管理者として動いているウィンドウ（Windows セキュリティ、インストーラー）にも入力できます。標準アカウントで誰かが管理者として開いたウィンドウも同じです。",
                "经管理员批准后以 SYSTEM 身份运行 Floe 服务。之后持有配对密钥的人也能应答这台电脑的 UAC 提示、在锁屏上输入，还能在以管理员身份运行的窗口（Windows 安全中心、安装程序）中输入。在标准账户里，有人以管理员身份打开的窗口也一样。",
                "經管理員核准後以 SYSTEM 身分執行 Floe 服務。之後持有配對密鑰的人也能回應這台電腦的 UAC 提示、在鎖定畫面輸入，還能在以系統管理員身分執行的視窗（Windows 安全性、安裝程式）中輸入。在標準帳戶裡，有人以系統管理員身分開啟的視窗也一樣。",
                "Startet nach Zustimmung eines Administrators einen Floe-Dienst als SYSTEM. Wer das Kopplungsgeheimnis hat, kann dann auch UAC-Abfragen dieses Computers beantworten, auf dem Sperrbildschirm tippen und in Fenster tippen, die als Administrator laufen (Windows-Sicherheit, Installationsprogramme), auch in eines, das jemand in einem Standardkonto als Administrator geöffnet hat.",
                "Lance un service Floe en tant que SYSTEM, après accord d'un administrateur. Qui détient le secret d'appairage peut alors aussi répondre aux invites UAC de cet ordinateur, taper sur l'écran de verrouillage et taper dans les fenêtres lancées en administrateur (Sécurité Windows, programmes d'installation), même celle que quelqu'un a ouverte en administrateur dans un compte standard.",
                "Ejecuta un servicio de Floe como SYSTEM, tras la aprobación de un administrador. Quien tenga el secreto de emparejamiento podrá también responder a los avisos de UAC de este equipo, escribir en la pantalla de bloqueo y escribir en las ventanas que se ejecutan como administrador (Seguridad de Windows, instaladores), incluso en una que alguien abrió como administrador en una cuenta estándar.",
            ],
            KnownHelpers => [
                "このサーバーが知っている Windows クライアントの入力ヘルパーと、その鍵です。その鍵を持つヘルパーだけをそのクライアントのヘルパーとして受け入れるので、ロック画面や管理者のウィンドウへの入力を、そのコンピューターのほかのプログラムが受け取ることはありません。クライアントに Windows を入れ直したら、ここでそのヘルパーを忘れさせてください。",
                "这台服务器认识的 Windows 客户端输入助手及其密钥。只有持有该密钥的助手才会被当作那台客户端的助手，这样那台电脑上的其他程序就收不到输入到锁屏或管理员窗口的内容。客户端重装 Windows 之后，请在这里忘记它的助手。",
                "這台伺服器認識的 Windows 用戶端輸入助手及其金鑰。只有持有該金鑰的助手才會被當作那台用戶端的助手，這樣那台電腦上的其他程式就收不到輸入到鎖定畫面或系統管理員視窗的內容。用戶端重新安裝 Windows 之後，請在這裡忘記它的助手。",
                "Die Eingabehelfer der Windows-Clients, die dieser Server kennt, mit ihrem Schlüssel. Nur der Helfer mit diesem Schlüssel gilt als der seines Clients; so erhält kein anderes Programm dort, was für den Sperrbildschirm oder ein Administratorfenster getippt wird. Wurde Windows auf einem Client neu eingerichtet, den Helfer hier vergessen.",
                "Les assistants de saisie des clients Windows que ce serveur connaît, avec leur clé. Seul l'assistant qui détient la clé est accepté pour son client ; aucun autre programme de cet ordinateur ne reçoit ainsi ce qui est tapé pour son écran de verrouillage ou une fenêtre d'administrateur. Après une réinstallation de Windows sur un client, oubliez ici son assistant.",
                "Los asistentes de entrada de los clientes Windows que este servidor conoce, con su clave. Solo el asistente que tiene la clave se acepta para su cliente; así ningún otro programa de ese equipo recibe lo que se escribe para su pantalla de bloqueo o una ventana de administrador. Si se reinstaló Windows en un cliente, olvide aquí su asistente.",
            ],
            ForgetHelper => ["忘れる", "忘记", "忘記", "Vergessen", "Oublier", "Olvidar"],
            ServerHelper => [
                "管理者として実行中のウィンドウが前面にあるときも操作",
                "以管理员身份运行的窗口在前台时也可操作",
                "以系統管理員身分執行的視窗在前景時也可操作",
                "Auch wenn ein Fenster mit Administratorrechten im Vordergrund ist",
                "Aussi quand une fenêtre lancée en administrateur est au premier plan",
                "También cuando hay una ventana ejecutada como administrador al frente",
            ],
            ServerHelperNote => [
                "管理者の承認を得て Floe のサービスを SYSTEM として動かします。タスク マネージャーのように管理者として動くウィンドウが前面にあると、Windows はマウスとキーボードを Floe に見せません。そのときこのサービスがカーソルをクライアントへ移し、カーソルがそこにある間に打った入力を Floe に渡します。その代わり、このアカウントで動くプログラムも、管理者として動くウィンドウに打った入力を読めるようになります。",
                "经管理员批准后以 SYSTEM 身份运行 Floe 服务。任务管理器等以管理员身份运行的窗口在前台时，Windows 不让 Floe 读取鼠标和键盘；这时该服务会把光标移到客户端，并把光标在那里时输入的内容交给 Floe。代价是，以此账户运行的程序也能读取在管理员窗口中输入的内容。",
                "經管理員核准後以 SYSTEM 身分執行 Floe 服務。工作管理員等以系統管理員身分執行的視窗在前景時，Windows 不讓 Floe 讀取滑鼠和鍵盤；這時該服務會把游標移到用戶端，並把游標在那裡時輸入的內容交給 Floe。代價是，以此帳戶執行的程式也能讀取在系統管理員視窗中輸入的內容。",
                "Startet nach Zustimmung eines Administrators einen Floe-Dienst als SYSTEM. Solange ein Fenster mit Administratorrechten wie der Task-Manager im Vordergrund ist, hält Windows Maus und Tastatur von Floe fern: Der Dienst bringt den Mauszeiger dann zum Client und gibt Floe weiter, was getippt wird, während er dort ist. Dafür können Programme unter Ihrem Konto dann auch lesen, was in Fenster mit Administratorrechten getippt wird.",
                "Lance un service Floe en tant que SYSTEM, après accord d'un administrateur. Tant qu'une fenêtre lancée en administrateur, comme le Gestionnaire des tâches, est au premier plan, Windows empêche Floe de lire la souris et le clavier : le service amène alors le curseur sur le client et transmet à Floe ce qui est tapé pendant qu'il y est. En contrepartie, un programme lancé sous votre compte pourrait aussi lire ce qui est tapé dans les fenêtres lancées en administrateur.",
                "Ejecuta un servicio de Floe como SYSTEM, tras la aprobación de un administrador. Mientras una ventana que se ejecuta como administrador, como el Administrador de tareas, está al frente, Windows no deja que Floe lea el ratón y el teclado: el servicio lleva entonces el cursor al cliente y pasa a Floe lo que se escribe mientras está allí. A cambio, un programa que se ejecute con su cuenta también podría leer lo que se escribe en las ventanas que se ejecutan como administrador.",
            ],
            HelperOldSettings => [
                "ヘルパーはまだ変更前の設定で動いています。",
                "助手仍在使用更改前的设置。",
                "助手仍在使用變更前的設定。",
                "Der Helfer hat noch die Einstellungen von vorher.",
                "L'assistant a encore les réglages d'avant.",
                "El asistente aún tiene los ajustes de antes.",
            ],
            TryAgain => [
                "もう一度試す",
                "重试",
                "重試",
                "Erneut versuchen",
                "Réessayer",
                "Reintentar",
            ],
            Helper => [
                "Floe 入力ヘルパー",
                "Floe 输入助手",
                "Floe 輸入助手",
                "Floe-Eingabehelfer",
                "Assistant de saisie Floe",
                "Asistente de entrada de Floe",
            ],
            HelperDeclined => [
                "管理者の承認が拒否されました",
                "管理员批准被拒绝",
                "管理員核准被拒絕",
                "Die Zustimmung des Administrators wurde abgelehnt",
                "L'accord de l'administrateur a été refusé",
                "Se rechazó la aprobación del administrador",
            ],
            HelperNoSettings => [
                "設定にまだサーバーかペアリング文字列がありません",
                "设置中还没有服务器或配对字符串",
                "設定中還沒有伺服器或配對字串",
                "Die Einstellungen nennen noch keinen Server oder keine Kopplungszeichenfolge",
                "Les réglages n'indiquent pas encore de serveur ou de chaîne d'appairage",
                "Los ajustes aún no indican un servidor o una cadena de emparejamiento",
            ],
            HelperNoKey => [
                "サーバーの鍵がまだわかりません: このクライアントを一度サーバーに接続してから、もう一度試してください",
                "尚不知道服务器的密钥：先让此客户端连接一次服务器，然后再试",
                "尚不知道伺服器的金鑰：先讓此用戶端連線一次伺服器，然後再試",
                "Der Schlüssel des Servers ist noch nicht bekannt: Diesen Client einmal mit dem Server verbinden, dann erneut versuchen",
                "La clé du serveur n'est pas encore connue : connectez ce client une fois au serveur, puis réessayez",
                "Aún no se conoce la clave del servidor: conecte este cliente una vez al servidor y vuelva a intentarlo",
            ],
            HelperFailed => [
                "うまくいきませんでした。管理者は {log} で理由を確認できます",
                "未能完成；管理员可在 {log} 中查看原因",
                "未能完成；管理員可在 {log} 中查看原因",
                "Das hat nicht geklappt; ein Administrator findet den Grund in {log}",
                "Cela n'a pas fonctionné ; un administrateur peut en lire la raison dans {log}",
                "No funcionó; un administrador puede leer el motivo en {log}",
            ],
            HelperNotInstalled => [
                "まだインストールされていません。管理者の承認が必要です。",
                "尚未安装，需要管理员批准。",
                "尚未安裝，需要管理員核准。",
                "Noch nicht installiert: Dafür muss ein Administrator zustimmen.",
                "Pas encore installé : il faut l'accord d'un administrateur.",
                "Aún no está instalado: hace falta la aprobación de un administrador.",
            ],
            HelperDeclinedOff => [
                "インストールを拒否したため、オフになっています。",
                "安装被拒绝，所以没有开启。",
                "安裝被拒絕，所以沒有開啟。",
                "Aus, weil die Installation abgelehnt wurde.",
                "Désactivé, car l'installation a été refusée.",
                "Desactivado, porque se rechazó la instalación.",
            ],
            HelperBadFolder => [
                "ヘルパーのフォルダーを信頼できないため、オフになっています。もう一度インストールしてください。",
                "助手的文件夹不可信，因此已停用。请重新安装。",
                "助手的資料夾不可信，因此已停用。請重新安裝。",
                "Dem Ordner des Helfers ist nicht zu trauen, daher ist er aus: bitte neu installieren.",
                "Le dossier de l'assistant n'est pas fiable, il est donc désactivé : réinstallez-le.",
                "La carpeta del asistente no es de fiar, así que está desactivado: vuelva a instalarlo.",
            ],
            HelperStopped => [
                "ヘルパーが停止しています。",
                "助手已停止运行。",
                "助手已停止執行。",
                "Der Helfer ist angehalten.",
                "L'assistant est arrêté.",
                "El asistente está detenido.",
            ],
            HelperOtherKey => [
                "サーバーがこのコンピューターの別のヘルパーを記憶しているため、このヘルパーは使われません。サーバーの設定で忘れさせてください。",
                "服务器记住的是这台电脑的另一个助手，因此不使用这个助手。请在服务器的设置中让它忘记。",
                "伺服器記住的是這台電腦的另一個助手，因此不使用這個助手。請在伺服器的設定中讓它忘記。",
                "Der Server kennt einen anderen Helfer dieses Computers und nutzt diesen nicht: Lassen Sie ihn in den Einstellungen des Servers vergessen.",
                "Le serveur connaît un autre assistant pour cet ordinateur et n'utilise pas celui-ci : faites-le oublier dans les réglages du serveur.",
                "El servidor conoce otro asistente de este equipo y no usa este: haga que lo olvide en los ajustes del servidor.",
            ],
            HelperOtherVersion => [
                "ヘルパーのバージョンが違います: {version}",
                "助手的版本不同：{version}",
                "助手的版本不同：{version}",
                "Der Helfer hat eine andere Version: {version}",
                "L'assistant est d'une autre version : {version}",
                "El asistente es de otra versión: {version}",
            ],
            HelperUnknownVersion => [
                "ヘルパーのバージョンが分かりません。アップデートするとそろいます。",
                "无法得知助手的版本，更新后即可一致。",
                "無法得知助手的版本，更新後即可一致。",
                "Die Version des Helfers ist unbekannt; ein Update gleicht sie an.",
                "La version de l'assistant est inconnue ; la mise à jour l'aligne.",
                "Se desconoce la versión del asistente; al actualizar se iguala.",
            ],
            HelperStillOn => [
                "オフにしましたが、ヘルパーはまだインストールされています。",
                "已关闭，但助手还没有卸载。",
                "已關閉，但助手還沒有解除安裝。",
                "Ausgeschaltet, aber der Helfer ist noch installiert.",
                "Désactivé, mais l'assistant est encore installé.",
                "Desactivado, pero el asistente sigue instalado.",
            ],
            HelperWithFloe => [
                "Floe をアップデートすると一緒にアップデートされます。",
                "更新 Floe 时会一并更新。",
                "更新 Floe 時會一併更新。",
                "Wird mit Floe aktualisiert.",
                "Mis à jour avec Floe.",
                "Se actualiza junto con Floe.",
            ],
            NewerAsk => [
                "インストール済みの Floe {installed} より新しいバージョン（{this}）です。",
                "这是比已安装的 Floe {installed} 更新的版本（{this}）。",
                "這是比已安裝的 Floe {installed} 更新的版本（{this}）。",
                "Dieses Floe ({this}) ist neuer als das installierte ({installed}).",
                "Ce Floe ({this}) est plus récent que celui installé ({installed}).",
                "Este Floe ({this}) es más reciente que el instalado ({installed}).",
            ],
            NewerAskUnknown => [
                "インストール済みの Floe より新しいバージョン（{this}）です。",
                "这是比已安装的 Floe 更新的版本（{this}）。",
                "這是比已安裝的 Floe 更新的版本（{this}）。",
                "Dieses Floe ({this}) ist neuer als das installierte.",
                "Ce Floe ({this}) est plus récent que celui installé.",
                "Este Floe ({this}) es más reciente que el instalado.",
            ],
            RunOnce => [
                "今回だけ実行",
                "仅本次运行",
                "僅這次執行",
                "Nur diesmal starten",
                "Lancer cette fois seulement",
                "Ejecutar solo esta vez",
            ],
            HelperOn => [
                "オンで実行中",
                "已开启，正在运行",
                "已開啟，正在執行",
                "An und aktiv",
                "Activé et en marche",
                "Activado y en ejecución",
            ],
            CopiesCutOne => [
                "進行中のファイルのコピー 1 件が中断されます。",
                "正在进行的 1 个文件复制将被中断。",
                "正在進行的 1 個檔案複製將被中斷。",
                "Eine laufende Dateikopie wird abgebrochen.",
                "Une copie de fichiers en cours sera interrompue.",
                "Se cortará una copia de archivos en curso.",
            ],
            CopiesCutMany => [
                "進行中のファイルのコピー {n} 件が中断されます。",
                "正在进行的 {n} 个文件复制将被中断。",
                "正在進行的 {n} 個檔案複製將被中斷。",
                "{n} laufende Dateikopien werden abgebrochen.",
                "{n} copies de fichiers en cours seront interrompues.",
                "Se cortarán {n} copias de archivos en curso.",
            ],
            AskRole => [
                "役割を変更しますか？",
                "要更改角色吗？",
                "要變更角色嗎？",
                "Rolle wechseln?",
                "Changer de rôle ?",
                "¿Cambiar el rol?",
            ],
            AskInstallAgain => [
                "再インストールしますか？",
                "要重新安装吗？",
                "要重新安裝嗎？",
                "Erneut installieren?",
                "Réinstaller ?",
                "¿Reinstalar?",
            ],
            AskUninstall => [
                "アンインストールしますか？",
                "要卸载吗？",
                "要解除安裝嗎？",
                "Deinstallieren?",
                "Désinstaller ?",
                "¿Desinstalar?",
            ],
            AskUpdate => [
                "アップデートをインストールしますか？",
                "要安装更新吗？",
                "要安裝更新嗎？",
                "Update installieren?",
                "Installer la mise à jour ?",
                "¿Instalar la actualización?",
            ],
            AskApply => [
                "設定を今すぐ適用しますか？",
                "要立即应用设置吗？",
                "要立即套用設定嗎？",
                "Einstellungen jetzt übernehmen?",
                "Appliquer les réglages maintenant ?",
                "¿Aplicar los ajustes ahora?",
            ],
            ApplyNow => ["適用", "应用", "套用", "Übernehmen", "Appliquer", "Aplicar"],
            Change => ["変更する", "更改", "變更", "Wechseln", "Changer", "Cambiar"],
            CannotConnect => [
                "接続できません（{why}）",
                "无法连接（{why}）",
                "無法連線（{why}）",
                "Keine Verbindung ({why})",
                "Connexion impossible ({why})",
                "No se puede conectar ({why})",
            ],
            WhyRefused => [
                "拒否",
                "被拒绝",
                "被拒絕",
                "abgewiesen",
                "refusée",
                "rechazada",
            ],
            WhyTimedOut => [
                "応答なし",
                "无响应",
                "無回應",
                "keine Antwort",
                "pas de réponse",
                "sin respuesta",
            ],
            WhyUnreachable => [
                "届かない",
                "无法到达",
                "無法到達",
                "nicht erreichbar",
                "injoignable",
                "inalcanzable",
            ],
            WhyClosed => [
                "接続中に切断",
                "连接中被断开",
                "連線中被中斷",
                "beim Verbinden getrennt",
                "fermée pendant la connexion",
                "cerrada al conectar",
            ],
            WhySecret => [
                "シークレット不一致",
                "密钥不符",
                "密鑰不符",
                "anderes Geheimnis",
                "secret différent",
                "secreto distinto",
            ],
            WhyNotFloe => [
                "Floe サーバーではない",
                "不是 Floe 服务器",
                "不是 Floe 伺服器",
                "kein Floe-Server",
                "pas un serveur Floe",
                "no es un servidor de Floe",
            ],
            WhyServerChanged => [
                "サーバーの鍵が変更",
                "服务器密钥已变",
                "伺服器金鑰已變",
                "Serverschlüssel geändert",
                "clé du serveur changée",
                "clave del servidor cambiada",
            ],
            NameRequired => [
                "名前を入力してください",
                "请输入名称",
                "請輸入名稱",
                "Namen eingeben",
                "Saisissez un nom",
                "Escribe un nombre",
            ],
            NameMade => [
                "文字、数字、-、_、. で {max} 文字まで(空白なし)",
                "最多 {max} 个字母、数字、-、_ 或 .(不含空格)",
                "最多 {max} 個字母、數字、-、_ 或 .(不含空格)",
                "Bis zu {max} Buchstaben, Ziffern, -, _ oder . (ohne Leerzeichen)",
                "Jusqu'à {max} lettres, chiffres, -, _ ou . (sans espace)",
                "Hasta {max} letras, dígitos, -, _ o . (sin espacios)",
            ],
            NameServer => [
                "\"server\" はこのコンピューターの名前です",
                "\"server\" 是本机的名称",
                "\"server\" 是本機的名稱",
                "\"server\" ist der Name dieses Computers",
                "\"server\" est le nom de cet ordinateur",
                "\"server\" es el nombre de este equipo",
            ],
            NameTaken => [
                "{name} の画面はもうあります",
                "已有名为 {name} 的屏幕",
                "已有名為 {name} 的螢幕",
                "Einen Bildschirm {name} gibt es schon",
                "L'écran {name} existe déjà",
                "Ya hay una pantalla {name}",
            ],
            NameTakenCase => [
                "{other} の画面はもうあります。大文字と小文字は同じ名前とみなします",
                "已有屏幕 {other}；大小写不同也视为同一名称",
                "已有螢幕 {other}；大小寫不同也視為同一名稱",
                "Einen Bildschirm {other} gibt es schon; Groß- und Kleinschreibung zählen nicht",
                "L'écran {other} existe déjà ; majuscules et minuscules ne comptent pas",
                "Ya hay una pantalla {other}; mayúsculas y minúsculas no cuentan",
            ],
            Profile => ["プロファイル", "方案", "方案", "Profil", "Profil", "Perfil"],
            ProfileDefault => [
                "標準",
                "默认",
                "預設",
                "Standard",
                "Par défaut",
                "Predeterminado",
            ],
            ProfileNumbered => [
                "プロファイル {n}",
                "方案 {n}",
                "方案 {n}",
                "Profil {n}",
                "Profil {n}",
                "Perfil {n}",
            ],
            ProfileName => [
                "プロファイル名",
                "方案名称",
                "方案名稱",
                "Profilname",
                "nom du profil",
                "nombre del perfil",
            ],
            ProfileHelp => [
                "保存した画面の配置です。選ぶとすぐその配置になります",
                "已保存的屏幕布局，选中后立即使用",
                "已儲存的螢幕配置，選了就立即使用",
                "Gespeicherte Bildschirmanordnungen: die gewählte gilt sofort",
                "Dispositions des écrans enregistrées : celle choisie s'applique tout de suite",
                "Disposiciones de pantallas guardadas: la elegida se usa al momento",
            ],
            ProfileAddHelp => [
                "今の配置を新しいプロファイルとして保存します",
                "把当前布局另存为新方案",
                "把目前的配置另存為新方案",
                "Die jetzige Anordnung als neues Profil speichern",
                "Enregistrer la disposition actuelle comme nouveau profil",
                "Guardar la disposición actual como perfil nuevo",
            ],
            AskRemoveProfile => [
                "プロファイル {name} とその画面の配置を削除しますか？",
                "要删除方案 {name} 及其屏幕布局吗？",
                "要刪除方案 {name} 及其螢幕配置嗎？",
                "Profil {name} samt seiner Bildschirmanordnung löschen?",
                "Supprimer le profil {name} et sa disposition des écrans ?",
                "¿Quitar el perfil {name} y su disposición de pantallas?",
            ],
            ProfileTaken => [
                "プロファイル {name} はもうあります",
                "已有方案 {name}",
                "已有方案 {name}",
                "Ein Profil {name} gibt es schon",
                "Le profil {name} existe déjà",
                "Ya hay un perfil {name}",
            ],
            ProfileNameMade => [
                ". # = を使わず {max} 文字までにします",
                "最多 {max} 个字符，不能含 . # =",
                "最多 {max} 個字元，不能含 . # =",
                "Bis zu {max} Zeichen, ohne . # und =",
                "{max} caractères au plus, sans . # ni =",
                "Hasta {max} caracteres, sin . # ni =",
            ],
            ProfilesFull => [
                "プロファイルは {max} 個まで作れます。1 つ削除すると追加できます",
                "最多可以有 {max} 个方案：删除一个后才能再添加",
                "最多可以有 {max} 個方案：刪除一個後才能再新增",
                "Es gibt schon {max} Profile, mehr geht nicht: eines löschen, um ein neues anzulegen",
                "Il y a déjà {max} profils, le maximum : supprimez-en un pour en ajouter un autre",
                "Ya hay {max} perfiles, el máximo: quite uno para añadir otro",
            ],
            TabScreens => ["画面", "屏幕", "螢幕", "Bildschirme", "Écrans", "Pantallas"],
            TabCross => [
                "カーソル移動",
                "光标切换",
                "游標切換",
                "Zeigerwechsel",
                "Curseur",
                "Cursor",
            ],
            TabFiles => [
                "ファイル",
                "文件",
                "檔案",
                "Dateien",
                "Fichiers",
                "Archivos",
            ],
            TabInput => [
                "入力・ファイル",
                "输入与文件",
                "輸入與檔案",
                "Eingabe & Dateien",
                "Saisie et fichiers",
                "Entrada y archivos",
            ],
            TabUpdates => [
                "アップデート",
                "更新",
                "更新",
                "Updates",
                "Mises à jour",
                "Actualizaciones",
            ],
            NeedsALook => [
                "確認が必要です",
                "有需要查看的内容",
                "有需要查看的內容",
                "Hier gibt es etwas zu prüfen",
                "Quelque chose demande votre attention",
                "Hay algo que revisar",
            ],
            ServerAddress => [
                "サーバーのアドレス",
                "服务器地址",
                "伺服器位址",
                "Serveradresse",
                "Adresse du serveur",
                "Dirección del servidor",
            ],
            ClientName => [
                "このコンピューターの名前",
                "本机名称",
                "本機名稱",
                "Name dieses Computers",
                "Nom de cet ordinateur",
                "Nombre de este equipo",
            ],
            SectionSelected => [
                "選択した画面",
                "选中的屏幕",
                "選取的螢幕",
                "Ausgewählter Bildschirm",
                "Écran sélectionné",
                "Pantalla seleccionada",
            ],
            AtTheEdge => [
                "画面の端で",
                "在屏幕边缘",
                "在螢幕邊緣",
                "Am Bildschirmrand",
                "Au bord de l'écran",
                "En el borde de la pantalla",
            ],
            CrossHow => [
                "カーソルを隣へ移す",
                "光标越过边缘",
                "游標越過邊緣",
                "Zeiger hinüberlassen",
                "Laisser passer le curseur",
                "Pasar el cursor",
            ],
            CrossFree => [
                "すぐに",
                "直接",
                "直接",
                "Sofort",
                "Directement",
                "Directamente",
            ],
            CrossHeld => [
                "キーを押しながら",
                "按住按键时",
                "按住按鍵時",
                "Mit gehaltener Taste",
                "Touche maintenue",
                "Con una tecla pulsada",
            ],
            CrossHotkey => [
                "ホットキーのみ",
                "仅用快捷键",
                "僅用快速鍵",
                "Nur per Tastenkürzel",
                "Par raccourci seulement",
                "Solo con el atajo",
            ],
            HeldKey => [
                "押しておくキー",
                "要按住的键",
                "要按住的鍵",
                "Taste zum Halten",
                "Touche à maintenir",
                "Tecla que se mantiene",
            ],
            HeldNote => [
                "戻るときはキーを押さなくてもかまいません",
                "返回时无需按键",
                "返回時不必按鍵",
                "Zurück geht es ohne Taste",
                "Le retour se fait sans touche",
                "Para volver no hace falta ninguna tecla",
            ],
            OwnKeys => ["カスタム", "自定义", "自訂", "Eigene", "Autre", "Otra"],
            OwnCombo => [
                "カスタムの組み合わせ",
                "自定义组合键",
                "自訂組合鍵",
                "Eigene Kombination",
                "Combinaison choisie",
                "Combinación propia",
            ],
            SectionHotkey => [
                "ホットキー",
                "快捷键",
                "快速鍵",
                "Tastenkürzel",
                "Raccourci",
                "Atajo de teclado",
            ],
            NextScreen => [
                "次の画面へ",
                "切换到下一屏幕",
                "切換到下一個螢幕",
                "Zum nächsten Bildschirm",
                "Vers l'écran suivant",
                "A la pantalla siguiente",
            ],
            NextScreenNote => [
                "押すたびに次の画面の中央へ移り、最後の画面の次はこのコンピューターに戻ります",
                "每按一次，光标移到下一个屏幕中央；最后一个屏幕之后回到本机",
                "每按一次，游標移到下一個螢幕中央；最後一個螢幕之後回到本機",
                "Jeder Druck bringt den Zeiger in die Mitte des nächsten Bildschirms; nach dem letzten kommt dieser Computer",
                "Chaque appui amène le curseur au milieu de l'écran suivant ; après le dernier, il revient sur cet ordinateur",
                "Cada pulsación lleva el cursor al centro de la pantalla siguiente; tras la última vuelve a este equipo",
            ],
            NoHotkey => [
                "未設定",
                "未设置",
                "未設定",
                "Nicht festgelegt",
                "Non défini",
                "Sin definir",
            ],
            Clear => ["クリア", "清除", "清除", "Löschen", "Effacer", "Borrar"],
            PressKeys => [
                "キーを押してください（Esc で取り消し）",
                "请按下按键，Esc 取消",
                "請按下按鍵，Esc 取消",
                "Tasten drücken, Esc bricht ab",
                "Appuyez sur les touches, Échap annule",
                "Pulse las teclas, Esc cancela",
            ],
            HoldAModifier => [
                "{keys} のどれかと一緒に押してください",
                "请与 {keys} 之一同时按下",
                "請與 {keys} 之一同時按下",
                "Zusammen mit {keys} drücken",
                "Appuyez en même temps sur {keys}",
                "Púlsela junto con {keys}",
            ],
            HotkeyMissing => [
                "ホットキーを設定しないと、ほかの画面へ移れません",
                "需要设置快捷键，光标才能移到其他屏幕",
                "需要設定快速鍵，游標才能移到其他螢幕",
                "Ohne Tastenkürzel bleibt der Zeiger auf diesem Computer: hier eines festlegen",
                "Sans raccourci, le curseur reste sur cet ordinateur : définissez-en un ici",
                "Sin un atajo, el cursor se queda en este equipo: defina uno aquí",
            ],
            HeldUnknown => [
                "このデスクトップは押されているキーを知らせないため、キーを押したままの移動は使えません",
                "此桌面不提供按键状态，无法使用按住按键切换",
                "此桌面不提供按鍵狀態，無法使用按住按鍵切換",
                "Wechsel mit gedrückter Taste geht hier nicht: Diese Desktopumgebung meldet gedrückte Tasten nicht",
                "Ce bureau n'indique pas les touches enfoncées : le passage avec une touche maintenue est impossible",
                "Este escritorio no indica qué teclas están pulsadas: no se puede cruzar manteniendo una tecla",
            ],
            HeldModifiersOnly => [
                "このデスクトップで使えるのは {keys} だけです",
                "在此桌面上只能使用 {keys}",
                "在此桌面上只能使用 {keys}",
                "In dieser Desktopumgebung gehen nur {keys}",
                "Sur ce bureau, seules les touches {keys} sont possibles",
                "En este escritorio solo se pueden usar {keys}",
            ],
            HotkeyOnClientOnly => [
                "このデスクトップでは、カーソルがクライアントにあるときだけ使えます",
                "在此桌面上，仅当光标位于客户端时有效",
                "在此桌面上，僅當游標位於用戶端時有效",
                "In dieser Desktopumgebung nur, solange der Zeiger auf einem Client ist",
                "Sur ce bureau, ne fonctionne que lorsque le curseur est sur un client",
                "En este escritorio solo funciona mientras el cursor está en un cliente",
            ],
            HotkeyAsks => [
                "最初に一度だけ、ホットキーを許可するかデスクトップが確認します",
                "桌面会在首次使用时询问是否允许该快捷键",
                "桌面會在首次使用時詢問是否允許該快速鍵",
                "Die Desktopumgebung fragt einmal, ob das Tastenkürzel erlaubt ist",
                "Le bureau demande une seule fois s'il faut autoriser le raccourci",
                "El escritorio pregunta una vez si se permite el atajo",
            ],
            SectionInput => [
                "キーボードとマウス",
                "键盘和鼠标",
                "鍵盤和滑鼠",
                "Tastatur und Maus",
                "Clavier et souris",
                "Teclado y ratón",
            ],
            MaxCopy => [
                "一度に受け取る最大サイズ",
                "单次接收的最大大小",
                "單次接收的大小上限",
                "Größte Kopie beim Empfang",
                "Taille maximale reçue",
                "Tamaño máximo por recepción",
            ],
            SectionWindow => [
                "このウィンドウ",
                "此窗口",
                "此視窗",
                "Dieses Fenster",
                "Cette fenêtre",
                "Esta ventana",
            ],
            ThemeSystem => ["システム", "系统", "系統", "System", "Système", "Sistema"],
            CheckNow => [
                "今すぐ確認",
                "立即检查",
                "立即檢查",
                "Jetzt prüfen",
                "Vérifier maintenant",
                "Comprobar ahora",
            ],
            PleaseWait => [
                "お待ちください",
                "请稍候",
                "請稍候",
                "Bitte warten",
                "Veuillez patienter",
                "Espere un momento",
            ],
            InstallNew => [
                "{version} をインストール",
                "安装 {version}",
                "安裝 {version}",
                "{version} installieren",
                "Installer {version}",
                "Instalar {version}",
            ],
            Downloading => [
                "ダウンロード中 {done} / {all} MB",
                "正在下载 {done} / {all} MB",
                "正在下載 {done} / {all} MB",
                "Wird heruntergeladen: {done} / {all} MB",
                "Téléchargement : {done} / {all} Mo",
                "Descargando {done} / {all} MB",
            ],
            CheckEvery => [
                "確認の間隔",
                "检查间隔",
                "檢查間隔",
                "Prüfintervall",
                "Fréquence de vérification",
                "Frecuencia de comprobación",
            ],
        };
        match lang {
            Lang::Ja => ja,
            Lang::ZhCn => zh_cn,
            Lang::ZhTw => zh_tw,
            Lang::De => de,
            Lang::Fr => fr,
            Lang::Es => es,
            Lang::En | Lang::Ko => unreachable!("in the English and Korean table"),
        }
    }
}

/// Which computer this is; it decides which settings the window shows. The
/// file says it (`role`), and Floe started without a role runs as it says
/// ([`role_of`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Server,
    Client,
}

/// The role shown first: what the file is set up for (`role`, else a
/// server where clients are placed and a client where a server is named),
/// else the usual one for this system (the server on Windows, the client
/// elsewhere).
pub fn role_of(cfg: &Config, windows: bool) -> Role {
    if let Some(r) = cfg.role.as_deref() {
        return if r == "server" {
            Role::Server
        } else {
            Role::Client
        };
    }
    if cfg.side.is_some() || !cfg.clients.is_empty() {
        Role::Server
    } else if cfg.server.is_some() {
        Role::Client
    } else if windows {
        Role::Server
    } else {
        Role::Client
    }
}

/// The look of the settings and info windows (`theme`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Theme {
    /// As the desktop is set.
    #[default]
    System,
    Light,
    Dark,
}

impl Theme {
    const ALL: [Theme; 3] = [Theme::System, Theme::Light, Theme::Dark];

    /// The theme a `theme` value of the settings stands for; none, or one
    /// not known, follows the system.
    pub fn of(code: Option<&str>) -> Theme {
        match code {
            Some("light") => Theme::Light,
            Some("dark") => Theme::Dark,
            _ => Theme::System,
        }
    }

    /// The value written to the file; `None` leaves the key out.
    fn code(self) -> Option<&'static str> {
        match self {
            Theme::System => None,
            Theme::Light => Some("light"),
            Theme::Dark => Some("dark"),
        }
    }

    fn preference(self) -> egui::ThemePreference {
        match self {
            Theme::System => egui::ThemePreference::System,
            Theme::Light => egui::ThemePreference::Light,
            Theme::Dark => egui::ThemePreference::Dark,
        }
    }

    fn name(self, lang: Lang) -> &'static str {
        match self {
            Theme::System => T::ThemeSystem.text(lang),
            Theme::Light => T::ThemeLight.text(lang),
            Theme::Dark => T::ThemeDark.text(lang),
        }
    }
}

/// What the window edits.
#[derive(Debug, Clone, PartialEq)]
pub struct Form {
    pub role: Role,
    pub secret: String,
    /// The client's server, HOST[:PORT].
    pub server: String,
    /// The client's name, which the server places its screen by; empty for
    /// the host name.
    pub name: String,
    /// Language of the window; `None` follows the system.
    pub language: Option<Lang>,
    pub theme: Theme,
    /// The server's listen address, kept as the file has it; the window only
    /// edits the port.
    pub listen_ip: IpAddr,
    pub port: String,
    /// How the cursor leaves a server's screen at an edge (`cross`), the
    /// keys held for that (`cross_keys`), and the hotkey that takes it to
    /// the next one (`next_screen_hotkey`).
    pub cross: CrossMode,
    pub cross_keys: proto::Combo,
    pub next_screen: Option<proto::Combo>,
    /// The client screens next to this server.
    pub screens: Vec<Screen>,
    /// The name of the profile in use, whose layout `screens` is.
    pub profile: String,
    /// The other profiles, each with its screens, in the order of the file.
    pub profiles: Vec<(String, Vec<Screen>)>,
    /// Desktop notifications about file copies.
    pub notify: bool,
    /// `max_copy_size` as typed (`64G`); empty for none.
    pub max_copy: String,
    /// The Windows input helper is wanted (`secure_desktop`).
    pub secure_desktop: bool,
    /// Looking for a newer Floe while running (`update_check`).
    pub update_check: bool,
    /// How often, in hours (`update_check_every`).
    pub update_every: u32,
    /// A macOS client swaps Control and Command (`swap_control_command`).
    pub swap_control_command: bool,
    /// A client turns the wheel the other way (`reverse_wheel`).
    pub reverse_wheel: bool,
}

/// Whether the window offers to swap Control and Command: only a macOS
/// client posts keys that way.
fn form_shows_swap_control_command(role: Role) -> bool {
    shows_swap_control_command(role, cfg!(target_os = "macos"))
}

fn shows_swap_control_command(role: Role, mac: bool) -> bool {
    mac && role == Role::Client
}

/// The choices of how often to look for updates: hours and their text.
const UPDATE_EVERY: [(u32, T); 5] = [
    (1, T::Hourly),
    (6, T::Every6h),
    (12, T::Every12h),
    (24, T::Daily),
    (24 * 7, T::Weekly),
];

impl Form {
    pub fn from_config(cfg: &Config, role: Role) -> Form {
        let listen = cfg
            .listen
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], proto::DEFAULT_PORT)));
        let with_one = |mut screens: Vec<Screen>| {
            if screens.is_empty() {
                screens.push(Screen {
                    name: layout_conf::DEFAULT_NAME.to_string(),
                    of: Of::Server,
                    placement: Placement::default(),
                });
            }
            screens
        };
        let screens = with_one(layout_conf::screens_from(cfg));
        let (profile, profiles) = layout_conf::profiles_from(cfg);
        let profiles = profiles
            .into_iter()
            .map(|(n, s)| (n, with_one(s)))
            .collect();
        Form {
            role,
            secret: cfg.secret.clone().unwrap_or_default(),
            server: cfg.server.clone().unwrap_or_default(),
            name: cfg.name.clone().unwrap_or_default(),
            language: cfg.language.as_deref().and_then(Lang::from_code),
            theme: Theme::of(cfg.theme.as_deref()),
            listen_ip: listen.ip(),
            port: listen.port().to_string(),
            cross: cfg.cross.unwrap_or_default(),
            cross_keys: cfg.cross_keys.unwrap_or(config::CROSS_KEYS),
            next_screen: cfg.next_screen_hotkey,
            screens,
            profile,
            profiles,
            notify: cfg.notify.unwrap_or(true),
            max_copy: cfg
                .max_copy_size
                .map(config::size_value)
                .unwrap_or_default(),
            secure_desktop: crate::service::wanted_in(cfg),
            update_check: cfg.update_check.unwrap_or(true),
            update_every: cfg.update_check_every.unwrap_or(config::UPDATE_EVERY_HOURS),
            swap_control_command: cfg.swap_control_command.unwrap_or(false),
            reverse_wheel: cfg.reverse_wheel.unwrap_or(false),
        }
    }

    /// The keys to write (`Some`) or take out of the file (`None`) for this
    /// role, or why the form cannot be saved.
    pub fn changes(&self) -> Result<Vec<(String, Option<String>)>, FormError> {
        let secret = self.secret.trim();
        let mut out = vec![
            (
                "language".to_string(),
                self.language.map(|l| l.code().to_string()),
            ),
            ("theme".to_string(), self.theme.code().map(String::from)),
            (
                "role".to_string(),
                Some(
                    match self.role {
                        Role::Server => "server",
                        Role::Client => "client",
                    }
                    .to_string(),
                ),
            ),
        ];
        // On, the default, is left out of the file, and so is no limit.
        out.push((
            "notify".to_string(),
            (!self.notify).then(|| "off".to_string()),
        ));
        let max = self.max_copy.trim();
        let max = if max.is_empty() {
            None
        } else {
            config::parse_size(max).map_err(|e| key_error("max_copy_size", e))?
        };
        out.push(("max_copy_size".to_string(), max.map(config::size_value)));
        out.push((
            "update_check".to_string(),
            (!self.update_check).then(|| "off".to_string()),
        ));
        out.push((
            "update_check_every".to_string(),
            (self.update_every != config::UPDATE_EVERY_HOURS)
                .then(|| config::every_value(self.update_every)),
        ));
        // Left empty, the secret in the file stays as it is.
        if !secret.is_empty() {
            config::check_secret(secret).map_err(|e| key_error("secret", e))?;
            out.push(("secret".to_string(), Some(secret.to_string())));
        }
        match self.role {
            Role::Server => {
                let port = self
                    .port
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or_else(|| FormError::NotAPort(self.port.clone()))?;
                out.push((
                    "listen".to_string(),
                    Some(SocketAddr::new(self.listen_ip, port).to_string()),
                ));
                // The defaults are left out of the file.
                out.push((
                    "cross".to_string(),
                    (self.cross != CrossMode::default()).then(|| self.cross.as_str().to_string()),
                ));
                out.push((
                    "cross_keys".to_string(),
                    (self.cross_keys != config::CROSS_KEYS).then(|| self.cross_keys.to_string()),
                ));
                out.push((
                    "next_screen_hotkey".to_string(),
                    self.next_screen.map(|c| c.to_string()),
                ));
                out.extend(layout_conf::changes(&self.screens).ok_or(FormError::NoScreen)?);
            }
            Role::Client => {
                let server = self.server.trim();
                if server.is_empty() {
                    return Err(FormError::ServerRequired);
                }
                // Half typed or mistyped: kept out of the file, which a
                // running client reads at once.
                if !config::server_address_ok(server) {
                    return Err(FormError::BadServer(server.to_string()));
                }
                // On, the default, is left out of the file.
                out.push((
                    "secure_desktop".to_string(),
                    (!self.secure_desktop).then(|| "off".to_string()),
                ));
                // Off, the default, is left out of the file.
                out.push((
                    "swap_control_command".to_string(),
                    self.swap_control_command.then(|| "on".to_string()),
                ));
                out.push((
                    "reverse_wheel".to_string(),
                    self.reverse_wheel.then(|| "on".to_string()),
                ));
                out.push(("server".to_string(), Some(server.to_string())));
                if let Some(e) = self.name_error() {
                    return Err(e);
                }
                let name = &composed(self.name.trim());
                out.push((
                    "name".to_string(),
                    (!name.is_empty()).then(|| name.to_string()),
                ));
            }
        }
        Ok(out)
    }

    /// The names of all profiles, the one in use among them, as the list
    /// shows them: the default first, then the others by name.
    pub fn profile_names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::iter::once(self.profile.clone())
            .chain(self.profiles.iter().map(|(n, _)| n.clone()))
            .collect();
        names.sort_by(|a, b| {
            (a != config::DEFAULT_PROFILE, a.to_lowercase(), a).cmp(&(
                b != config::DEFAULT_PROFILE,
                b.to_lowercase(),
                b,
            ))
        });
        names
    }

    /// `typed` as a profile name, or why it is not taken: empty, a
    /// character the file cannot hold, or the name of another profile
    /// (upper and lower case alike, the default one also by the name it is
    /// shown with in `lang`). The profile in use may keep its own name when
    /// `renaming` it.
    pub fn check_profile_name(
        &self,
        typed: &str,
        lang: Lang,
        renaming: bool,
    ) -> Result<String, ProfileNameError> {
        let name = composed(typed.trim());
        if name.is_empty() {
            return Err(ProfileNameError::Required);
        }
        if !config::profile_name_ok(&name) {
            return Err(ProfileNameError::Made);
        }
        let same = |n: &str| {
            n.to_lowercase() == name.to_lowercase()
                || (n == config::DEFAULT_PROFILE
                    && profile_label(n, lang).to_lowercase() == name.to_lowercase())
        };
        let in_use = (!renaming).then_some(&self.profile);
        match self
            .profiles
            .iter()
            .map(|(n, _)| n)
            .chain(in_use)
            .find(|n| same(n))
        {
            Some(n) => Err(ProfileNameError::Taken(profile_label(n, lang))),
            None => Ok(name),
        }
    }

    /// A name for a new profile that no profile has: "Profile 2", or the
    /// next number free, in `lang`.
    pub fn new_profile_name(&self, lang: Lang) -> String {
        (2..)
            .map(|n| T::ProfileNumbered.text(lang).replace("{n}", &n.to_string()))
            .find(|name| self.check_profile_name(name, lang, false).is_ok())
            .unwrap_or_default()
    }

    /// Whether another profile may be made: at most [`MAX_PROFILES`],
    /// counting the one in use. A file with more keeps them all.
    pub fn can_add_profile(&self) -> bool {
        self.profiles.len() + 1 < MAX_PROFILES
    }

    /// Makes a profile `name` (checked) with the layout in use, and uses it.
    pub fn add_profile(&mut self, name: String) {
        let left = std::mem::replace(&mut self.profile, name);
        self.profiles.push((left, self.screens.clone()));
    }

    /// Gives the profile in use the name `name` (checked).
    pub fn rename_profile(&mut self, name: String) {
        self.profile = name;
    }

    /// Uses profile `name`: its layout takes the place of the one in use,
    /// which is kept under its own name. Nothing for the one in use or a
    /// name there is no profile of.
    pub fn use_profile(&mut self, name: &str) {
        let Some(i) = self.profiles.iter().position(|(n, _)| n == name) else {
            return;
        };
        let (name, screens) = self.profiles.remove(i);
        let left = std::mem::replace(&mut self.profile, name);
        let left_screens = std::mem::replace(&mut self.screens, screens);
        self.profiles.insert(i, (left, left_screens));
    }

    /// Takes out the profile in use and uses the first of the others as
    /// the list shows them. Nothing when it is the only one.
    pub fn remove_profile(&mut self) {
        let Some(next) = self
            .profile_names()
            .into_iter()
            .find(|n| *n != self.profile)
        else {
            return;
        };
        let i = self
            .profiles
            .iter()
            .position(|(n, _)| *n == next)
            .expect("listed");
        let (name, screens) = self.profiles.remove(i);
        self.profile = name;
        self.screens = screens;
    }

    /// Why this computer's client name cannot be written to the file and
    /// read back the same, or `None` when it can (or is left empty).
    fn name_error(&self) -> Option<FormError> {
        let name = &composed(self.name.trim());
        (!name.is_empty() && !config::name_chars_ok(name)).then(|| FormError::BadName(name.clone()))
    }

    /// Why the client name, changed from `loaded`'s, is not taken: longer
    /// than [`config::NAME_MAX`]. One that long from the file is kept.
    fn new_name_error(&self, loaded: &Form) -> Option<FormError> {
        let name = &composed(self.name.trim());
        (self.role == Role::Client
            && !name.is_empty()
            && *name != composed(loaded.name.trim())
            && !config::name_ok(name))
        .then(|| FormError::LongName(name.clone()))
    }
}

/// Why a name typed for a profile is not taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileNameError {
    Required,
    /// A character the file cannot hold, or too long.
    Made,
    /// The name of another profile, as shown.
    Taken(String),
}

impl ProfileNameError {
    fn text(&self, lang: Lang) -> String {
        match self {
            ProfileNameError::Required => T::NameRequired.text(lang).to_string(),
            ProfileNameError::Made => T::ProfileNameMade
                .text(lang)
                .replace("{max}", &config::NAME_MAX.to_string()),
            ProfileNameError::Taken(n) => T::ProfileTaken.text(lang).replace("{name}", n),
        }
    }
}

/// Profile `name` as the window shows it: the default one in `lang`.
fn profile_label(name: &str, lang: Lang) -> String {
    if name == config::DEFAULT_PROFILE {
        T::ProfileDefault.text(lang).to_string()
    } else {
        name.to_string()
    }
}

/// The key of a settings line, or `None` for a blank or comment line; the
/// same reading as `config`.
fn line_key(line: &str) -> Option<&str> {
    let text = line.split('#').next().unwrap_or("").trim();
    if text.is_empty() {
        return None;
    }
    Some(text.split_once('=').map_or(text, |(k, _)| k).trim())
}

/// `text` without the lines of `key`; other lines are kept as they are, a
/// byte order mark is not (see [`config::without_bom`]).
pub fn drop_key(text: &str, key: &str) -> String {
    let mut out = String::new();
    for line in config::without_bom(text).lines() {
        if line_key(line) != Some(key) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// `text` without the `client.NAME.*`, `profile` and `profile.NAME.*` lines of a
/// layout saved before.
fn drop_client_keys(text: &str) -> String {
    let mut out = String::new();
    for line in config::without_bom(text).lines() {
        if !line_key(line).is_some_and(is_layout_key) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Whether `key` is one of a screen of a server's layout or of a profile.
fn is_layout_key(key: &str) -> bool {
    layout_conf::is_client_key(key) || layout_conf::is_profile_key(key)
}

/// `text` with `changes` made.
pub fn apply(text: &str, changes: &[(String, Option<String>)]) -> String {
    let mut out = text.to_string();
    for (key, value) in changes {
        out = match value {
            Some(v) => config::set_value(&out, key, v),
            None => drop_key(&out, key),
        };
    }
    out
}

/// `e` about settings key `key`.
fn key_error(key: &str, e: config::Error) -> FormError {
    FormError::Config(config::Error::Key(key.into(), Box::new(e)))
}

/// Why the form cannot be saved, or the settings were not read, kept as
/// what it is and said in the window's language as it is drawn. The
/// English is what the command line says of the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormError {
    /// About the settings file or a value of the form.
    Config(config::Error),
    /// The client screens do not hold together.
    Layout(config::Error),
    /// A client without the server's address.
    ServerRequired,
    /// The server address is not a whole one (see `config::server_address_ok`).
    BadServer(String),
    /// A port that is not 1-65535.
    NotAPort(String),
    /// A server without a client screen.
    NoScreen,
    /// No folder for the settings: `HOME` or `APPDATA` is not set.
    NoFolder,
    /// No random numbers for a new secret.
    NoRandom,
    /// This computer's client name has other characters than letters,
    /// digits, `-`, `_` and `.`.
    BadName(String),
    /// This computer's client name, typed new, is longer than
    /// [`config::NAME_MAX`] or has other characters.
    LongName(String),
}

impl FormError {
    /// What it says in `lang`.
    pub fn text(&self, lang: Lang) -> String {
        match self {
            // Beside its row: named as the row is.
            FormError::Config(config::Error::Key(k, e)) => E::Key.fill(
                lang,
                key_label(k, lang),
                &crate::error_text::config(e, lang),
            ),
            FormError::Config(e) => crate::error_text::config(e, lang),
            FormError::Layout(e) => E::Layout.fill(lang, &crate::error_text::config(e, lang), ""),
            FormError::ServerRequired => E::ServerRequired.text(lang).to_string(),
            FormError::BadServer(s) => E::BadServer.fill(lang, s, ""),
            FormError::NotAPort(p) => E::NotAPort.fill(lang, &format!("{p:?}"), ""),
            FormError::NoScreen => E::NoScreen.text(lang).to_string(),
            FormError::NoFolder => E::NoFolder.text(lang).to_string(),
            FormError::NoRandom => E::NoRandom.text(lang).to_string(),
            FormError::BadName(n) => E::ClientNameBad.fill(lang, &format!("{n:?}"), ""),
            FormError::LongName(n) => {
                E::ClientNameLong.fill(lang, &format!("{n:?}"), &config::NAME_MAX.to_string())
            }
        }
    }

    /// The key of the form row it is shown at, or `None` for one shown
    /// under the form.
    fn row(&self) -> Option<&'static str> {
        use config::Error as C;
        match self {
            FormError::Config(C::Key(k, _)) if k == "secret" => Some("secret"),
            FormError::Config(C::Key(k, _)) if k == "max_copy_size" => Some("max_copy_size"),
            FormError::Config(C::OtherKey { .. }) => Some("secret"),
            FormError::Config(_) | FormError::NoFolder | FormError::NoRandom => None,
            FormError::Layout(_) | FormError::NoScreen => Some("layout"),
            FormError::ServerRequired | FormError::BadServer(_) => Some("server"),
            FormError::NotAPort(_) => Some("listen"),
            FormError::BadName(_) | FormError::LongName(_) => Some("name"),
        }
    }
}

impl From<config::Error> for FormError {
    fn from(e: config::Error) -> FormError {
        FormError::Config(e)
    }
}

/// The text of the file at `path`, without a byte order mark (see
/// [`config::without_bom`]); empty when there is no such file.
fn read_text(path: &Path) -> Result<String, FormError> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(config::without_bom(&t).to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(config::Error::Read(path.into(), e.to_string()).into()),
    }
}

/// The settings file's text and, after it, the profiles file's beside it,
/// to tell a change made outside this window to either.
fn read_files(path: &Path) -> Result<String, FormError> {
    let profiles = read_text(&config::profiles_path(path))?;
    Ok(format!("{}\0{profiles}", read_text(path)?))
}

/// The profiles file text `old` (empty when there is none) as saving the
/// server form `form` writes it: its profile keys anew, other lines kept.
/// `None` while there is no file and nothing to write in one, so a server
/// with only the default profile makes none.
fn saved_profiles(old: &str, form: &Form) -> Option<String> {
    let changes = layout_conf::profile_changes(&form.profile, &form.profiles);
    if old.is_empty() && changes.iter().all(|(_, v)| v.is_none()) {
        return None;
    }
    let base = if old.is_empty() {
        config::PROFILES_HEAD.to_string()
    } else {
        config::drop_profile_keys(old)
    };
    Some(apply(&base, &changes))
}

/// Writes the form into the settings file at `path`, keeping its other lines
/// and comments; the layout keys of a server are written anew, and its
/// profiles into the profiles file beside it. Nothing is written when a
/// file would not read back, nor over a screen or profile whose lines cannot
/// be read: the form does not have it. Another line that cannot be read stays
/// as a comment.
///
/// The profiles file goes first. Its writing fails, nothing has changed.
/// The settings file's fails after it, the profiles file is put back as it
/// was: the layout in use stays the one the profiles file names.
pub fn save(path: &Path, form: &Form) -> Result<(), FormError> {
    let changes = form.changes()?;
    let old = read_text(path)?;
    if form.role == Role::Server
        && let Some(e) =
            config::first_bad_line(&old, |k| is_layout_key(k) || layout_conf::is_side_key(k))
    {
        return Err(config::Error::File(path.into(), Box::new(e)).into());
    }
    let new = saved_text(&old, form, &changes);
    let parsed = config::parse(&new).map_err(|e| config::Error::File(path.into(), Box::new(e)))?;
    // The server's own check of the layout and of the key the pairing
    // string names: one it refuses would stop the running server as it
    // starts again.
    if form.role == Role::Server {
        let identity = config::server_identity(Some(path))?;
        // Without a secret it is saved all the same: the pairing comes later.
        match config::server_settings(Config::default(), parsed, None, identity) {
            Err(e @ config::Error::OtherKey { .. }) => return Err(e.into()),
            Err(config::Error::NoSecret(_)) | Ok(_) => {}
            Err(e) => return Err(FormError::Layout(e)),
        }
    }
    let profiles = if form.role == Role::Server {
        let at = config::profiles_path(path);
        let old = read_text(&at)?;
        config::parse_profiles(&old).map_err(|e| config::Error::File(at.clone(), Box::new(e)))?;
        match saved_profiles(&old, form) {
            Some(text) if text != old => {
                config::parse_profiles(&text)
                    .map_err(|e| config::Error::File(at.clone(), Box::new(e)))?;
                Some((at, old, text))
            }
            _ => None,
        }
    } else {
        None
    };
    if let Some((at, _, text)) = &profiles {
        config::write_file(at, text)
            .map_err(|e| FormError::from(config::Error::Write(at.clone(), e.to_string())))?;
    }
    let at = |e: std::io::Error| FormError::from(config::Error::Write(path.into(), e.to_string()));
    crate::update_check::before_settings(path);
    let written = config::write_file(path, &new).map_err(at);
    if written.is_err()
        && let Some((at, old, _)) = &profiles
        && let Err(e) = config::write_file(at, old)
    {
        eprintln!("floe: {} not put back: {e}", at.display());
    }
    written
}

/// The settings file text `old` as saving `form`, which makes `changes`,
/// writes it: the layout keys of a server anew.
fn saved_text(old: &str, form: &Form, changes: &[(String, Option<String>)]) -> String {
    let keys: Vec<&str> = changes.iter().map(|(k, _)| k.as_str()).collect();
    let old = config::bad_lines_commented(old, &keys);
    let base = if form.role == Role::Server {
        drop_client_keys(&old)
    } else {
        old
    };
    apply(&base, changes)
}

/// Whether saving `form` over the settings file at `path` runs the server
/// or client running with it again (see [`Config::reruns`]); not when the
/// save would fail.
fn save_reruns(path: &Path, form: &Form) -> bool {
    let (Ok(changes), Ok(old)) = (form.changes(), read_text(path)) else {
        return false;
    };
    match (
        config::parse(&old),
        config::parse(&saved_text(&old, form, &changes)),
    ) {
        (Ok(before), Ok(after)) => before.reruns(&after),
        (Err(_), Ok(_)) => true,
        (_, Err(_)) => false,
    }
}

/// A server monitor: where it is and whether it is the primary one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Monitor {
    pub rect: Rect,
    pub primary: bool,
}

/// The monitors in the order `server_monitor` numbers them, or `None` where
/// this system cannot list them yet (all monitors are then shown as one).
#[cfg(windows)]
pub fn system_monitors() -> Option<Vec<Monitor>> {
    win::monitors()
}

/// The monitors as the server reads them: RandR's on X11, the outputs on
/// Wayland.
#[cfg(target_os = "linux")]
pub fn system_monitors() -> Option<Vec<Monitor>> {
    let list: Vec<Monitor> = server::monitors()
        .into_iter()
        .map(|(r, primary)| Monitor {
            rect: Rect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            },
            primary,
        })
        .collect();
    (!list.is_empty()).then_some(list)
}

#[cfg(target_os = "macos")]
pub fn system_monitors() -> Option<Vec<Monitor>> {
    mac::monitors()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn system_monitors() -> Option<Vec<Monitor>> {
    None
}

/// The displays `ids` in their order, where `bounds` puts each, the empty
/// ones left out and `main` the primary one (macOS).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn displays(ids: &[u32], main: u32, bounds: impl Fn(u32) -> Rect) -> Vec<Monitor> {
    ids.iter()
        .map(|&id| Monitor {
            rect: bounds(id),
            primary: id == main,
        })
        .filter(|m| m.rect.width() > 0 && m.rect.height() > 0)
        .collect()
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{Monitor, displays};
    use crate::layout::Rect;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
        fn CGDisplayBounds(display: u32) -> CGRect;
        fn CGMainDisplayID() -> u32;
    }

    /// The active displays in `CGGetActiveDisplayList` order, as the server
    /// numbers them, in global display points.
    pub fn monitors() -> Option<Vec<Monitor>> {
        let mut ids = [0u32; 32];
        let mut n = 0u32;
        // SAFETY: the list has room for the count passed.
        if unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) } != 0 {
            return None;
        }
        // SAFETY: a plain call.
        let main = unsafe { CGMainDisplayID() };
        let ids = &ids[..(n as usize).min(ids.len())];
        let list = displays(ids, main, |id| {
            // SAFETY: a display id from the list.
            let r = unsafe { CGDisplayBounds(id) };
            let (left, top) = (r.origin.x.floor() as i32, r.origin.y.floor() as i32);
            Rect {
                left,
                top,
                right: left + r.size.width.round() as i32,
                bottom: top + r.size.height.round() as i32,
            }
        });
        (!list.is_empty()).then_some(list)
    }
}

#[cfg(windows)]
mod win {
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    use super::Monitor;
    use crate::layout::Rect;

    unsafe extern "system" fn collect(
        m: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> windows_sys::core::BOOL {
        let list = unsafe { &mut *(data as *mut Vec<Monitor>) };
        let mut mi: MONITORINFO = unsafe { zeroed() };
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(m, &mut mi) } != 0 {
            let r = mi.rcMonitor;
            list.push(Monitor {
                rect: Rect {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                },
                primary: mi.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        1
    }

    /// Monitors in `EnumDisplayMonitors` order, as the server numbers them.
    pub fn monitors() -> Option<Vec<Monitor>> {
        let mut list: Vec<Monitor> = Vec::new();
        // SAFETY: `collect` only writes to `list`, which outlives the call.
        unsafe {
            EnumDisplayMonitors(
                null_mut(),
                null(),
                Some(collect),
                &mut list as *mut _ as LPARAM,
            );
        }
        (!list.is_empty()).then_some(list)
    }
}

/// Width of every text field and list.
const INPUT_WIDTH: f32 = 220.0;
/// Width of those for a name or a size.
const NAME_WIDTH: f32 = 160.0;
/// Width of the profile list beside the layout card's title.
const PROFILE_PICK_WIDTH: f32 = 150.0;
/// Size of the section titles, above the 14 of the rows.
const TITLE_SIZE: f32 = 15.0;
const CANVAS_HEIGHT: f32 = 170.0;
/// Height of the layout box left for the names over and under the screens.
const NAMES_ROOM: f32 = 26.0;
/// Corner radius of the monitor and client boxes in the layout box.
const BOX_ROUNDING: u8 = 6;
/// Corner radius of a card that opens over the window, less its margin.
const CONTROL_ROUNDING: u8 = 10;
/// Corner radius of what is pressed or typed in (buttons, lists, chips,
/// fields): as round as they are high.
const PILL: u8 = 15;
/// Room between two cards.
const CARD_GAP: f32 = 12.0;

/// The colours of the settings and info windows, named by what they are
/// for: one set for the light theme and one for the dark, with the same
/// names. The rules that draw the window name these and no colour of their
/// own. egui blurs nothing behind a shape, so a card is glass by a
/// see-through fill lighter at its top, a lit rim and the shade it casts.
#[derive(Debug, Clone, Copy)]
struct Look {
    /// The window before anything is drawn on it.
    page: egui::Color32,
    /// Text, from what is read first down to what is only glanced at.
    text: egui::Color32,
    text_dim: egui::Color32,
    text_on_accent: egui::Color32,
    /// The line around a list's open menu and what parts two rows.
    border: egui::Color32,
    /// What frames a field typed in.
    border_strong: egui::Color32,
    /// The inside of a field typed in.
    sunken: egui::Color32,
    /// The one colour the window carries: the focus, the pick in a list.
    accent: egui::Color32,
    /// Around the field that has the focus.
    accent_ring: egui::Color32,
    /// Every other button, list and chip: a tint of the accent.
    control: egui::Color32,
    control_hover: egui::Color32,
    control_active: egui::Color32,
    control_edge: egui::Color32,
    /// The item of an open list under the pointer.
    row_hover: egui::Color32,
    /// An open list and a notice over the window, and their shade.
    popup: egui::Color32,
    popup_cast: egui::Color32,
    /// As it should be, not as it should be, failed, and not done.
    ok: Status,
    warn: Status,
    danger: Status,
    off: Status,
    /// The layout box the screens are placed in.
    desk: (egui::Color32, egui::Color32),
    /// The frame and stand of a screen.
    bezel: egui::Color32,
    bezel_edge: egui::Color32,
    /// The screen of a monitor of this computer and of a client, from top to
    /// bottom, and the lines under a screen's name.
    server_screen: (egui::Color32, egui::Color32),
    client_screen: (egui::Color32, egui::Color32),
    screen_weak_text: egui::Color32,
    /// What a client's monitors lie on.
    plate: egui::Color32,
    /// Edge of the selected box and the edge it is attached to.
    picked: egui::Color32,
}

/// The text, fill and edge of a status chip.
#[derive(Debug, Clone, Copy)]
struct Status {
    text: egui::Color32,
    fill: egui::Color32,
    edge: egui::Color32,
}

fn look(dark: bool) -> Look {
    use egui::Color32 as C;
    let rgb = C::from_rgb;
    let rgba = |r, g, b, a: f32| C::from_rgba_unmultiplied(r, g, b, (a * 255.0).round() as u8);
    // The screens are lit whatever the theme: the same in both.
    let server_screen = (rgb(104, 140, 240), rgb(52, 76, 190));
    let client_screen = (rgb(150, 112, 240), rgb(92, 58, 206));
    let picked = rgb(245, 158, 11);
    if dark {
        Look {
            page: rgb(25, 23, 34),
            text: rgb(232, 234, 237),
            text_dim: rgb(155, 161, 172),
            text_on_accent: rgb(17, 21, 26),
            border: rgb(52, 58, 67),
            border_strong: rgb(70, 77, 88),
            sunken: rgba(14, 16, 23, 0.55),
            accent: rgb(182, 160, 251),
            accent_ring: rgb(111, 82, 224),
            control: rgba(182, 160, 251, 0.12),
            control_hover: rgba(182, 160, 251, 0.2),
            control_active: rgba(182, 160, 251, 0.3),
            control_edge: rgba(182, 160, 251, 0.3),
            row_hover: rgba(182, 160, 251, 0.14),
            popup: rgb(34, 38, 44),
            popup_cast: rgba(0, 0, 0, 0.5),
            ok: Status {
                text: rgb(94, 234, 212),
                fill: rgba(45, 212, 191, 0.14),
                edge: rgba(45, 212, 191, 0.32),
            },
            warn: Status {
                text: rgb(252, 210, 138),
                fill: rgba(245, 158, 11, 0.11),
                edge: rgba(245, 158, 11, 0.26),
            },
            danger: Status {
                text: rgb(255, 154, 169),
                fill: rgba(255, 95, 120, 0.15),
                edge: rgba(255, 95, 120, 0.32),
            },
            off: Status {
                text: rgb(182, 188, 198),
                fill: rgba(255, 255, 255, 0.05),
                edge: rgb(52, 58, 67),
            },
            desk: (rgba(10, 12, 18, 0.55), rgba(22, 25, 34, 0.55)),
            bezel: rgb(12, 13, 17),
            bezel_edge: rgb(74, 79, 90),
            server_screen,
            client_screen,
            screen_weak_text: rgba(255, 255, 255, 0.8),
            plate: rgba(150, 120, 255, 0.18),
            picked,
        }
    } else {
        Look {
            page: rgb(238, 240, 246),
            text: rgb(28, 28, 28),
            text_dim: rgb(100, 105, 113),
            text_on_accent: C::WHITE,
            border: rgb(220, 223, 228),
            border_strong: rgb(198, 203, 210),
            sunken: rgb(243, 244, 248),
            accent: rgb(111, 82, 224),
            accent_ring: rgb(205, 189, 251),
            control: rgba(111, 82, 224, 0.09),
            control_hover: rgba(111, 82, 224, 0.16),
            control_active: rgba(111, 82, 224, 0.24),
            control_edge: rgba(111, 82, 224, 0.26),
            row_hover: rgba(111, 82, 224, 0.11),
            popup: C::WHITE,
            popup_cast: rgba(28, 28, 28, 0.2),
            ok: Status {
                text: rgb(13, 111, 102),
                fill: rgba(45, 212, 191, 0.16),
                edge: rgba(45, 212, 191, 0.4),
            },
            warn: Status {
                text: rgb(141, 90, 11),
                fill: rgba(245, 158, 11, 0.12),
                edge: rgba(245, 158, 11, 0.3),
            },
            danger: Status {
                text: rgb(163, 43, 61),
                fill: rgba(196, 59, 80, 0.1),
                edge: rgba(196, 59, 80, 0.3),
            },
            off: Status {
                text: rgb(74, 79, 87),
                fill: rgb(240, 241, 243),
                edge: rgb(220, 223, 228),
            },
            desk: (rgb(236, 238, 245), rgb(226, 229, 238)),
            bezel: rgb(36, 38, 46),
            bezel_edge: rgb(20, 21, 26),
            server_screen,
            client_screen,
            screen_weak_text: rgba(255, 255, 255, 0.8),
            plate: rgba(112, 72, 225, 0.15),
            picked,
        }
    }
}

/// [`look`] for the theme `ui` is drawn in.
fn look_of(ui: &egui::Ui) -> Look {
    look(ui.visuals().dark_mode)
}

/// How a badge of the install section reads: as it should be, not done
/// (nothing wrong), or not as the settings want it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Ok,
    Off,
    Warn,
}

/// A small rounded badge: a dot and `text`, in the colours of `tone`.
fn badge(ui: &mut egui::Ui, text: &str, tone: Tone) {
    let k = look_of(ui);
    let g = glass::Look::of(ui);
    let (ink, fill) = match tone {
        Tone::Ok => g.ok,
        Tone::Off => (k.off.text, k.off.fill),
        Tone::Warn => g.warn,
    };
    // Laid out here: in a row from the right, a frame would turn it around.
    let pad = egui::vec2(10.0, 4.0);
    let dot = 13.0;
    let line = if ui.layout().main_wrap() {
        ui.max_rect().width()
    } else {
        ui.available_width()
    };
    let galley = egui::WidgetText::from(egui::RichText::new(text).small().strong()).into_galley(
        ui,
        Some(egui::TextWrapMode::Wrap),
        (line - 2.0 * pad.x - dot).max(40.0),
        egui::TextStyle::Small,
    );
    let size = galley.size() + egui::vec2(dot, 0.0) + 2.0 * pad;
    let (rect, r) = ui.allocate_exact_size(size, egui::Sense::hover());
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
    let painter = ui.painter();
    painter.rect_filled(rect, PILL, fill);
    let c = egui::pos2(rect.left() + pad.x + 4.0, rect.center().y);
    if tone == Tone::Off {
        painter.circle_stroke(c, 3.0, egui::Stroke::new(1.2, ink));
    } else {
        painter.circle_filled(c, 3.5, ink);
    }
    painter.galley(rect.min + pad + egui::vec2(dot, 0.0), galley, ink);
}

/// `a` turned `t` (0 to 1) of the way to `b`.
fn mix(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    egui::Color32::from_rgba_premultiplied(
        m(a.r(), b.r()),
        m(a.g(), b.g()),
        m(a.b(), b.b()),
        m(a.a(), b.a()),
    )
}

/// A shape filling `rect`, its corners rounded by `radius`, in `top` along
/// its top edge fading to `bottom` along its bottom one: egui fills a shape
/// with one colour only, a mesh takes one per corner point.
fn gradient_rect(
    rect: egui::Rect,
    radius: f32,
    top: egui::Color32,
    bottom: egui::Color32,
) -> egui::Shape {
    const STEPS: usize = 6;
    if !rect.is_finite() || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return egui::Shape::Noop;
    }
    let r = radius
        .min(rect.width() / 2.0)
        .min(rect.height() / 2.0)
        .max(0.0);
    let at = |p: egui::Pos2| {
        let t = if rect.height() > 0.0 {
            (p.y - rect.top()) / rect.height()
        } else {
            0.0
        };
        mix(top, bottom, t)
    };
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.center(), at(rect.center()));
    // Around the edge, each corner a quarter circle, clockwise from the top
    // right one.
    let corners = [
        (egui::pos2(rect.right() - r, rect.top() + r), -90.0_f32),
        (egui::pos2(rect.right() - r, rect.bottom() - r), 0.0),
        (egui::pos2(rect.left() + r, rect.bottom() - r), 90.0),
        (egui::pos2(rect.left() + r, rect.top() + r), 180.0),
    ];
    for (center, from) in corners {
        for i in 0..=STEPS {
            let a = (from + 90.0 * i as f32 / STEPS as f32).to_radians();
            let p = center + r * egui::vec2(a.cos(), a.sin());
            mesh.colored_vertex(p, at(p));
        }
    }
    let n = mesh.vertices.len() as u32 - 1;
    for i in 1..=n {
        mesh.add_triangle(0, i, if i == n { 1 } else { i + 1 });
    }
    egui::Shape::mesh(mesh)
}

/// The window's background, from [`glass::Look::page`]'s top colour to its bottom
/// one.
fn paint_back(ui: &egui::Ui) {
    let (top, bottom) = glass::Look::of(ui).page;
    ui.painter()
        .add(gradient_rect(ui.max_rect(), 0.0, top, bottom));
}

/// A central panel drawn over [`paint_back`]: no fill of its own, and `side`
/// left free at its left and right.
fn clear_panel(style: &egui::Style, side: i8) -> egui::CentralPanel {
    egui::CentralPanel::default().frame(
        egui::Frame::central_panel(style)
            .fill(egui::Color32::TRANSPARENT)
            .inner_margin(egui::Margin::symmetric(side, 12)),
    )
}

/// Room on both sides of what a window shows, one of them for the bar it
/// scrolls with.
const BESIDE_BAR: i8 = 14;
/// Room between that and the edge of the window.
const BESIDE_PANEL: i8 = 2;

/// What `add` draws in a scrolled area, clear of the bar it scrolls with on
/// the right and with room for the shade of the cards on every side.
fn beside_bar(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: BESIDE_BAR,
            right: BESIDE_BAR,
            top: 4,
            bottom: 4,
        })
        .show(ui, add);
}

/// A line that says what a section is for or what to know about it.
fn note(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).weak().small()).wrap());
}

/// A list picked from, `id` among the others: a pill with a chevron, which
/// opens on a card of its items.
fn pick<'a>(id: &str) -> egui::ComboBox<'a> {
    egui::ComboBox::from_id_salt(id)
        .icon(|ui, rect, visuals, open| {
            let k = look_of(ui);
            let color = if open {
                k.accent
            } else {
                visuals.fg_stroke.color
            };
            let c = rect.center();
            let (w, h) = (4.0, 2.5);
            let points = vec![
                c + egui::vec2(-w, -h / 2.0),
                c + egui::vec2(0.0, h),
                c + egui::vec2(w, -h / 2.0),
            ];
            ui.painter()
                .add(egui::Shape::line(points, egui::Stroke::new(1.6, color)));
        })
        .popup_style(
            (|s: &mut egui::Style| {
                let k = look(s.visuals.dark_mode);
                s.spacing.button_padding = egui::vec2(10.0, 4.0);
                s.spacing.item_spacing.y = 2.0;
                let w = &mut s.visuals.widgets;
                for v in [&mut w.inactive, &mut w.hovered, &mut w.active, &mut w.open] {
                    v.corner_radius = egui::CornerRadius::same(CONTROL_ROUNDING - 2);
                    v.bg_stroke = egui::Stroke::NONE;
                }
                w.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
                w.hovered.weak_bg_fill = k.row_hover;
                w.active.weak_bg_fill = k.control_active;
            })
            .into(),
        )
}

/// A notice over the window no wider than `width`: `text` after a tick in
/// a circle, or an exclamation mark where what it says `failed`, on a card
/// over the window tinted with the colour of what went or failed.
fn toast(ui: &mut egui::Ui, text: &str, failed: bool, width: f32) {
    const MARK: f32 = 20.0;
    let k = look_of(ui);
    let s = if failed { k.danger } else { k.ok };
    let under = ui.painter().add(egui::Shape::Noop);
    let rect = egui::Frame::new()
        .fill(s.fill)
        .stroke(egui::Stroke::new(1.0, s.edge))
        .corner_radius(PILL + 2)
        .inner_margin(egui::Margin::symmetric(16, 11))
        .show(ui, |ui| {
            ui.set_max_width(width);
            ui.spacing_mut().item_spacing.x = 10.0;
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(egui::vec2(MARK, MARK), egui::Sense::hover());
                let p = ui.painter();
                let c = r.center();
                p.circle_filled(c, MARK / 2.0, s.text);
                let ink = egui::Stroke::new(2.0, k.text_on_accent);
                if failed {
                    p.line_segment([c - egui::vec2(0.0, 5.0), c + egui::vec2(0.0, 1.5)], ink);
                    p.circle_filled(c + egui::vec2(0.0, 5.0), 1.3, k.text_on_accent);
                } else {
                    let tick = vec![
                        c + egui::vec2(-4.5, 0.3),
                        c + egui::vec2(-1.3, 3.5),
                        c + egui::vec2(4.8, -3.2),
                    ];
                    p.add(egui::Shape::line(tick, ink));
                }
                let text = egui::RichText::new(text)
                    .size(TITLE_SIZE)
                    .color(s.text)
                    .strong();
                ui.add(egui::Label::new(text).wrap());
            });
        })
        .response
        .rect;
    let shadow = egui::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: k.popup_cast,
    };
    let card = vec![
        shadow.as_shape(rect, PILL + 2).into(),
        egui::Shape::rect_filled(rect, PILL + 2, k.popup),
    ];
    ui.painter().set(under, egui::Shape::Vec(card));
}

/// A row of chips, which wraps onto more lines where it is too long, its
/// lines apart so that no chip touches another.
fn chip_row(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
        add(ui);
    });
    ui.add_space(2.0);
}

/// The buttons of a card, on a line of their own at its bottom, from the
/// right: the first `add` draws is the rightmost.
fn button_row(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(4.0);
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), ui.spacing().interact_size.y),
        egui::Layout::right_to_left(egui::Align::Center),
        add,
    );
}

/// What `add` adds, greyed out and not to be pressed while `busy`.
fn unless<R>(ui: &mut egui::Ui, busy: bool, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    if busy {
        ui.add_enabled_ui(false, add).inner
    } else {
        add(ui)
    }
}

/// What the install section shows: a badge of the installed Floe and one of
/// the one running here, the main button when something is left to do, and
/// the line under them that says what that button does.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallStatus {
    installed: (String, Tone),
    running: (&'static str, Tone),
    /// Install, Update or Start, all of which install this program and
    /// start it; `None` when this version is installed and runs, or a
    /// newer one is installed.
    button: Option<T>,
    hint: Option<String>,
    /// Whether Install again is offered when there is no main button.
    again: bool,
}

/// [`InstallStatus`] of Floe `installed` or not, with the version its
/// version file says (`version`, `None` without one) beside this program's
/// (`own`), and the role it runs as here (`running`, `server` or `client`)
/// beside the one on the form (`role`). An older version installed,
/// another build of this one, or one that does not say which, is updated
/// with this program; a newer one is left as it is.
fn install_status(
    installed: bool,
    version: Option<&str>,
    own: &str,
    running: Option<&str>,
    role: Role,
    lang: Lang,
) -> InstallStatus {
    use crate::install::Compared;
    let t = |k: T| k.text(lang);
    let compared = crate::install::compare(own, false, installed, false, version);
    let ((installed, button), hint) = match (installed, version) {
        (false, _) => (
            (
                (t(T::NotInstalled).to_string(), Tone::Off),
                Some(T::Install),
            ),
            Some(t(T::HintInstall).replace("{button}", t(T::Install))),
        ),
        (true, Some(v)) if v == own => (
            (
                (t(T::InstalledVersion).replace("{version}", v), Tone::Ok),
                running.is_none().then_some(T::Start),
            ),
            None,
        ),
        (true, Some(v)) if compared == Compared::Older => (
            (
                (t(T::NewerInstalled).replace("{version}", v), Tone::Warn),
                None,
            ),
            None,
        ),
        (true, Some(v)) => (
            (
                (t(T::OtherInstalled).replace("{version}", v), Tone::Warn),
                Some(T::Update),
            ),
            running
                .is_none()
                .then(|| t(T::HintStart).replace("{button}", t(T::Update))),
        ),
        (true, None) => (
            (
                (t(T::InstalledUnknown).to_string(), Tone::Warn),
                Some(T::Update),
            ),
            Some(t(T::HintUnknown).replace("{button}", t(T::Update))),
        ),
    };
    InstallStatus {
        installed,
        running: running_badge(running, role, lang),
        button,
        hint,
        again: !matches!(compared, Compared::NotInstalled | Compared::Older),
    }
}

/// The badge of what runs here (`running`, `server` or `client`) beside
/// the role on the form (`role`).
fn running_badge(running: Option<&str>, role: Role, lang: Lang) -> (&'static str, Tone) {
    let form = match role {
        Role::Server => "server",
        Role::Client => "client",
    };
    match running {
        Some(r) => {
            let text = if r == "server" {
                T::RunningServer.text(lang)
            } else {
                T::RunningClient.text(lang)
            };
            (text, if r == form { Tone::Ok } else { Tone::Warn })
        }
        None => (T::NotRunningHere.text(lang), Tone::Off),
    }
}

/// The package manager that keeps this Floe, as the Install card names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeptBy {
    /// A .deb (dpkg has its program).
    Deb,
    /// An .rpm (rpm has its program).
    Rpm,
    /// A program in /usr no package tool here names.
    System,
    /// Homebrew, Scoop, winget or the AUR, by name.
    With(&'static str),
}

/// Which package manager keeps this running Floe, if any.
fn kept_by() -> Option<KeptBy> {
    use crate::install::Owner;
    let m = crate::install::managed()?;
    if m.update.is_some() {
        return Some(KeptBy::With(m.by));
    }
    Some(match crate::install::package_owner() {
        Some(Owner::Dpkg(_)) => KeptBy::Deb,
        Some(Owner::Rpm(_)) => KeptBy::Rpm,
        Some(Owner::Pacman(_)) => KeptBy::With("AUR"),
        None => KeptBy::System,
    })
}

/// [`InstallStatus`] of a Floe that the package manager `kept` put in
/// place: installed by it whether or not it starts at login (its switch
/// does that), with this program's version (`own`). Nothing to install;
/// Start while nothing runs here (`running`).
fn kept_status(
    kept: KeptBy,
    own: &str,
    running: Option<&str>,
    role: Role,
    lang: Lang,
) -> InstallStatus {
    let version = own.split(" (").next().unwrap_or(own);
    let text = match kept {
        KeptBy::Deb => T::InstalledDeb.text(lang).to_string(),
        KeptBy::Rpm => T::InstalledRpm.text(lang).to_string(),
        KeptBy::System => T::InstalledSystem.text(lang).to_string(),
        KeptBy::With(by) => T::InstalledWith.text(lang).replace("{by}", by),
    };
    InstallStatus {
        installed: (text.replace("{version}", version), Tone::Ok),
        running: running_badge(running, role, lang),
        button: running.is_none().then_some(T::Start),
        hint: None,
        again: false,
    }
}

/// Spacing, text sizes and the colours of egui's own widgets for both
/// themes, from [`look`]: buttons and lists are pills tinted with the
/// accent, fields are sunken, and what is picked or has the focus is in the
/// accent.
fn style(ctx: &egui::Context) {
    ctx.all_styles_mut(|s| {
        let k = look(s.visuals.dark_mode);
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(11.0, 4.0);
        s.spacing.interact_size.y = glass::CONTROL_HEIGHT;
        s.spacing.menu_margin = egui::Margin::same(5);
        if let Some(f) = s.text_styles.get_mut(&egui::TextStyle::Small) {
            f.size = 12.0;
        }
        for style in [egui::TextStyle::Body, egui::TextStyle::Button] {
            if let Some(f) = s.text_styles.get_mut(&style) {
                f.size = 15.0;
            }
        }
        let v = &mut s.visuals;
        v.weak_text_color = Some(k.text_dim);
        v.hyperlink_color = k.accent;
        v.warn_fg_color = k.warn.text;
        v.error_fg_color = k.danger.text;
        v.text_edit_bg_color = Some(k.sunken);
        v.extreme_bg_color = k.sunken;
        v.faint_bg_color = k.control;
        v.panel_fill = k.page;
        v.window_fill = k.popup;
        v.window_stroke = egui::Stroke::new(1.0, k.border);
        v.window_corner_radius = egui::CornerRadius::same(CONTROL_ROUNDING + 4);
        v.menu_corner_radius = egui::CornerRadius::same(CONTROL_ROUNDING + 4);
        let cast = egui::Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: k.popup_cast,
        };
        v.popup_shadow = cast;
        v.window_shadow = cast;
        v.selection.bg_fill = k.control_active;
        v.selection.stroke = egui::Stroke::new(1.0, k.accent);
        v.text_cursor.stroke = egui::Stroke::new(2.0, k.accent);
        let w = &mut v.widgets;
        w.noninteractive.fg_stroke = egui::Stroke::new(1.0, k.text);
        w.noninteractive.bg_stroke = egui::Stroke::new(1.0, k.border);
        for (state, fill, edge) in [
            (&mut w.inactive, k.control, k.control_edge),
            (&mut w.hovered, k.control_hover, k.control_edge),
            (&mut w.active, k.control_active, k.accent),
            (&mut w.open, k.control_active, k.accent),
        ] {
            state.weak_bg_fill = fill;
            state.bg_fill = fill;
            state.bg_stroke = egui::Stroke::new(1.0, edge);
            state.fg_stroke = egui::Stroke::new(1.5, k.text);
            state.corner_radius = egui::CornerRadius::same(PILL);
            state.expansion = 0.0;
        }
    });
}

/// A row: the key, its widget, and beside that `summary` or the error about
/// the row.
/// `text` and `font`, made smaller (down to 7 pt) until `text` fits in a
/// box of `size` with a little margin: a long label (Japanese
/// "このコンピューター" in a small box, say) would otherwise run over the
/// box's edges. A line still too wide at 7 pt is cut short with "…".
fn fitting_text(
    painter: &egui::Painter,
    text: &str,
    size: egui::Vec2,
    font: &egui::FontId,
) -> (String, egui::FontId) {
    let room = size - egui::vec2(6.0, 4.0);
    let width = |t: &str, f: &egui::FontId| {
        painter
            .layout_no_wrap(t.to_string(), f.clone(), egui::Color32::WHITE)
            .size()
    };
    let mut f = font.clone();
    while f.size > 7.0 {
        let g = width(text, &f);
        if g.x <= room.x && g.y <= room.y {
            return (text.to_string(), f);
        }
        f.size -= 0.5;
    }
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| {
            if width(line, &f).x <= room.x {
                return line.to_string();
            }
            let chars: Vec<char> = line.chars().collect();
            (0..chars.len())
                .rev()
                .map(|n| chars[..n].iter().collect::<String>() + "\u{2026}")
                .find(|cut| width(cut, &f).x <= room.x)
                .unwrap_or_default()
        })
        .collect();
    (lines.join("\n"), f)
}

/// The name of monitor `n` of a client's list and its size, as the
/// server's monitors are named: "Monitor n (w \u{d7} h)".
fn client_monitor_name(n: usize, m: &proto::Monitor, lang: Lang) -> String {
    let name = T::Monitor.text(lang).replace("{n}", &(n + 1).to_string());
    format!("{name} ({} \u{d7} {})", m.w, m.h)
}

/// A client's monitor as drawn in the layout box: its number in the client's
/// list, how many there are, and itself.
type OneOf = (usize, usize, proto::Monitor);

/// Below this size of its letters a monitor's name gives way to its number.
const NAME_LEAST: f32 = 9.0;

/// What a client's monitor `m` is labelled with, `None` being a client whose
/// monitors are not known: its number and size, the only one with its size
/// alone, as the client's name is on the plate it lies on. Where the plate
/// has no room for it (`name`), the name goes before the number; where both
/// do not fit, the `first` monitor of the plate keeps the name and the
/// others say their number. `fits` gives the size a text's letters get in
/// the monitor's box, `None` where even the smallest are too wide.
fn monitor_label(
    m: Option<OneOf>,
    name: Option<&str>,
    first: bool,
    lang: Lang,
    fits: impl Fn(&str) -> Option<f32>,
) -> (String, Vec<String>) {
    let Some((n, count, m)) = m else {
        return (name.unwrap_or_default().to_string(), Vec::new());
    };
    let number = (n + 1).to_string();
    let size = format!("{} \u{d7} {}", m.w, m.h);
    let title = match (name, count) {
        (Some(name), ..=1) => name.to_string(),
        (Some(name), _) => {
            let both = format!("{name} \u{b7} {number}");
            match (fits(&both), first) {
                (Some(_), _) => both,
                (None, true) => name.to_string(),
                (None, false) => number,
            }
        }
        (None, ..=1) => {
            let size = fits(&size).map(|_| size);
            return (size.unwrap_or_default(), Vec::new());
        }
        (None, _) => {
            let words = T::Monitor.text(lang).replace("{n}", &number);
            match fits(&words) {
                Some(s) if s >= NAME_LEAST => words,
                _ => number,
            }
        }
    };
    (title, vec![size])
}

/// Where each monitor of `shape` that lies in `area` of it (in the client's
/// pixels) is in the box `shown` that `area` is drawn as.
fn monitors_in(
    shown: egui::Rect,
    area: Rect,
    shape: &[proto::Monitor],
) -> Vec<(egui::Rect, OneOf)> {
    let (sx, sy) = (
        shown.width() / area.width().max(1) as f32,
        shown.height() / area.height().max(1) as f32,
    );
    let at = |x: i32, y: i32| {
        shown.min + egui::vec2((x - area.left) as f32 * sx, (y - area.top) as f32 * sy)
    };
    let mut out = Vec::new();
    for (n, m) in shape.iter().enumerate() {
        let Some(r) = layout::bounds(std::slice::from_ref(m)) else {
            continue;
        };
        let inside = r.left >= area.left
            && r.top >= area.top
            && r.right <= area.right
            && r.bottom <= area.bottom;
        if inside {
            let drawn = egui::Rect::from_min_max(at(r.left, r.top), at(r.right, r.bottom));
            out.push((drawn, (n, shape.len(), *m)));
        }
    }
    out
}

/// The faint plate a client's monitors lie on: all of it, and the parts of
/// it beyond the monitors that nothing else may take, a strip for their
/// stands (`feet`) and one for the client's name (`name`), each where there
/// was room.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Plate {
    all: egui::Rect,
    feet: Option<egui::Rect>,
    name: Option<egui::Rect>,
}

/// How high the strip of a plate for the stands is.
const PLATE_FEET: f32 = 11.0;
/// How high the strip for the name over or under the monitors is.
const PLATE_NAME: f32 = 19.0;

/// The plate under the monitors drawn in `shown` of a client on `side` of
/// what it is next to, its name `room` in size. The name goes over them for
/// one at the left or right, and beside them for one above or below, where
/// what is stacked over and under it would cover it; else where `free` says
/// that nothing is.
fn plate(
    shown: egui::Rect,
    side: Side,
    room: egui::Vec2,
    free: impl Fn(egui::Rect) -> bool,
) -> Plate {
    let under = |r: egui::Rect, h: f32| {
        egui::Rect::from_min_size(r.left_bottom(), egui::vec2(r.width(), h))
    };
    let feet = Some(under(shown, PLATE_FEET)).filter(|r| free(*r));
    let stood = feet.map_or(shown, |f| shown.union(f));
    let over = shown.min - egui::vec2(0.0, room.y);
    let before = stood.min - egui::vec2(room.x, 0.0);
    let beside = egui::vec2(room.x, stood.height());
    let top = egui::Rect::from_min_size(over, egui::vec2(shown.width(), room.y));
    let bottom = under(stood, room.y);
    let right = egui::Rect::from_min_size(stood.right_top(), beside);
    let left = egui::Rect::from_min_size(before, beside);
    let order = match side {
        Side::Left | Side::Right => [top, bottom, right, left],
        Side::Top | Side::Bottom => [right, left, top, bottom],
    };
    let name = order.into_iter().find(|r| free(*r));
    Plate {
        all: name.map_or(stood, |n| stood.union(n)),
        feet,
        name,
    }
}

/// The client of `list` screen `i` is the screen of: the one of its name,
/// or for the only screen, kept in the single-client keys that any client
/// takes, the only client of `list` (`only`), else the first (seen last).
fn client_entry<'a>(
    screens: &[Screen],
    i: usize,
    list: &'a layout::Shapes,
    only: bool,
) -> Option<&'a (String, Vec<proto::Monitor>)> {
    let s = screens.get(i)?;
    list.iter()
        .find(|(n, _)| layout::same_name(n, &s.name))
        .or_else(|| {
            let any = screens.len() == 1
                && s.of == Of::Server
                && s.name == layout_conf::DEFAULT_NAME
                && (!only || list.len() == 1);
            any.then(|| list.first()).flatten()
        })
}

/// What a right-click menu of the layout box is open on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuOn {
    /// A client screen.
    Screen(usize),
    /// A monitor of this computer.
    Monitor(usize),
    /// The layout box where nothing is.
    Desk,
}

/// A right-click menu of the layout box: what it is open on, where it was
/// opened (server pixels), the name typed in it and why it was refused, and
/// whether its name field is to take the keyboard.
#[derive(Debug, Clone)]
struct CanvasMenu {
    on: MenuOn,
    at: (i32, i32),
    name: String,
    error: Option<layout::NameError>,
    focus: bool,
}

/// What a layout box keeps from one frame to the next: there are two while
/// the large window is open.
#[derive(Debug, Default)]
struct Canvas {
    /// The one in the large window.
    big: bool,
    /// The bottom of it, in window points.
    bottom: f32,
    /// The right-click menu open on it now, whether it was shown in the last
    /// frame, and whether one was on the other box.
    menu: Option<CanvasMenu>,
    menu_shown: bool,
    menu_elsewhere: bool,
    /// The layers the right-click menus (and their submenus) were drawn on
    /// in the last frame.
    #[cfg_attr(not(test), allow(dead_code))]
    menu_layers: Vec<egui::LayerId>,
    /// Where each screen's box was drawn in the last frame, in window points:
    /// each part of a split one.
    #[cfg_attr(not(test), allow(dead_code))]
    screen_boxes: Vec<(usize, egui::Rect)>,
    /// The plate each part of each screen was drawn on in the last frame.
    plates: Vec<(usize, usize, egui::Rect)>,
    /// What those plates said in the last frame.
    #[cfg_attr(not(test), allow(dead_code))]
    screen_names: Vec<(usize, String)>,
    /// What each screen's monitors said in the last frame: the title and
    /// lines of each.
    #[cfg_attr(not(test), allow(dead_code))]
    screen_labels: Vec<(usize, String, Vec<String>)>,
}

/// A screen being dragged: which, which of its parts (see `layout::Part`),
/// where that is now, in server pixels so that both layout boxes draw it
/// there, and whether the pointer that has it is in the large window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Drag {
    screen: usize,
    part: usize,
    at: Rect,
    big: bool,
}

/// The large window with the layout box: a window of its own, drawn from
/// the same settings as the one it was opened from.
struct Big {
    /// The layout box of the window not being drawn now.
    canvas: Canvas,
    /// The size it opens with, and where, if the desktop lets that be said.
    size: egui::Vec2,
    place: Option<egui::Pos2>,
    icon: Option<std::sync::Arc<egui::IconData>>,
    /// The height under the layout box.
    rest: f32,
    /// A text field had the keyboard in the last frame, or a menu was open:
    /// Esc is theirs.
    esc_taken: bool,
}

/// How much larger the letters in the layout box of the large window are.
const BIG_ZOOM: f32 = 1.4;
/// The smallest the large window is made by hand.
const BIG_LEAST: egui::Vec2 = egui::vec2(560.0, 360.0);
/// What is beside, and over and under, the layout box in the large window.
const BIG_AROUND: egui::Vec2 = egui::vec2(66.0, 130.0);

/// The widest a monitor is drawn in the large window as it opens: a layout of
/// a few does not need a window that hides the settings window.
const BIG_MONITOR: f32 = 320.0;

/// The size the large window opens with for a layout of the shape of `world`,
/// the widest monitor in it `widest`, on a monitor of size `monitor`: as wide
/// as the layout is for its height, and at most [`FIT_SHARE`] of the monitor.
fn big_size(world: Rect, widest: i32, monitor: egui::Vec2) -> egui::Vec2 {
    let most = monitor * FIT_SHARE;
    let ratio = world.height().max(1) as f32 / world.width().max(1) as f32;
    let full = world.width() as f32 * BIG_MONITOR / widest.max(1) as f32;
    // A quarter more height than the layout takes, for the names around it.
    const NAMES: f32 = 1.25;
    let h = (most.x - BIG_AROUND.x).min(full) * ratio * NAMES;
    let h = h.max(380.0).min(most.y - BIG_AROUND.y);
    let w = (h / ratio / NAMES + BIG_AROUND.x).max(900.0).min(most.x);
    egui::vec2(w, h + BIG_AROUND.y).max(BIG_LEAST).round()
}

/// Where the large window of `size` opens on `monitor` to leave as much as
/// it can of the settings window at `beside` in sight: at its right or left,
/// whichever covers less of it.
fn big_place(beside: egui::Rect, monitor: egui::Rect, size: egui::Vec2) -> egui::Pos2 {
    const GAP: f32 = 8.0;
    let right = (beside.right() + GAP).min(monitor.right() - size.x - GAP);
    let left = (beside.left() - GAP - size.x).max(monitor.left() + GAP);
    let covered_right = beside.right() - right;
    let covered_left = left + size.x - beside.left();
    let x = if covered_right <= covered_left {
        right
    } else {
        left
    };
    let low = monitor.bottom() - size.y - BOTTOM_ROOM;
    egui::pos2(x, beside.top().min(low).max(monitor.top()))
}

/// The part of the desktop a layout box shows: the monitors `mons` and the
/// screens at `parts`, with half a monitor to spare on every side.
fn shown_world(mons: &[Rect], parts: &[Vec<layout::Part>]) -> Rect {
    let (cw, ch) = mons
        .iter()
        .fold((0, 0), |(w, h), m| (w.max(m.width()), h.max(m.height())));
    let used = parts
        .iter()
        .flatten()
        .map(|p| p.rect)
        .fold(layout::desk(mons), Rect::union);
    Rect {
        left: used.left - cw / 2,
        top: used.top - ch / 2,
        right: used.right + cw / 2,
        bottom: used.bottom + ch / 2,
    }
}

/// Draws the arrows of the button that opens the large window in `r`: out to
/// the four corners, or in from them where it closes it (`inward`).
fn four_arrows(painter: &egui::Painter, r: egui::Rect, inward: bool, color: egui::Color32) {
    let stroke = egui::Stroke::new(1.6, color);
    let (tip, tail) = if inward { (2.4, 7.4) } else { (7.0, 2.4) };
    let barb = if inward { 4.0 } else { -4.0 };
    for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let way = egui::vec2(x, y);
        let end = r.center() + way * tip;
        painter.line_segment([r.center() + way * tail, end], stroke);
        painter.line_segment([end, end + egui::vec2(x * barb, 0.0)], stroke);
        painter.line_segment([end, end + egui::vec2(0.0, y * barb)], stroke);
    }
}

/// Room around the text of a menu entry, inside its highlight.
const MENU_PAD: egui::Vec2 = egui::vec2(12.0, 5.0);

/// The right-click menu of `resp`, made by `add`: open until a click
/// outside it, Esc or an entry that closes it, so its name field can be
/// clicked and typed in.
/// Whether it is open.
fn canvas_menu(resp: &egui::Response, add: impl FnOnce(&mut egui::Ui)) -> bool {
    egui::Popup::context_menu(resp)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(add)
        .is_some()
}

/// How high the split choices of a client's menu get before they scroll.
const MENU_SPLITS_H: f32 = 300.0;

/// The height the menu's entries under them take, with some to spare.
const MENU_REST_H: f32 = 200.0;

/// How wide a name field in a menu is.
const MENU_FIELD_W: f32 = 150.0;

/// Gives the menu in `ui` its entries' room (see [`MENU_PAD`]).
fn menu_look(ui: &mut egui::Ui) {
    ui.spacing_mut().button_padding = MENU_PAD;
    ui.spacing_mut().interact_size.y = 26.0;
    if let Some(f) = ui.style_mut().text_styles.get_mut(&egui::TextStyle::Button) {
        f.size = 14.0;
    }
    ui.spacing_mut().item_spacing.y = 2.0;
}

/// What a split choice sets: no split, or the side and the place to cut
/// at (see `layout::Placement::split`).
type SplitTo = Option<(Side, u8)>;

/// A line of the split list: what it sets and what it says. One whose place
/// is taken (`blocked`) cannot be picked and says what is in the way.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SplitChoice {
    to: SplitTo,
    label: String,
    blocked: bool,
}

/// Where screen `i` can be split (see `layout::Placement::split`), each
/// with its label: not at all, then each place its client's monitors can
/// be cut at, across (the parts left and right of this computer) and down
/// (above and below it), by all the monitors on each side of it, with their
/// sizes where there are just two (more would not fit in the menu); without
/// them known, the first three places by number, on its side. The side of a
/// place is the screen's own when that cuts the same way, else left or top.
/// Those with something in the way (see [`split_blocks`]) come last. The
/// place it is split at now is among them. With no place to cut at, why not.
fn split_choices(
    monitors: &[Rect],
    screens: &[Screen],
    i: usize,
    shapes: &layout::Shapes,
    lang: Lang,
) -> (Vec<SplitChoice>, Option<String>) {
    let free = |to: SplitTo, label: String| SplitChoice {
        to,
        label,
        blocked: false,
    };
    let mut out = vec![free(None, T::SplitNone.text(lang).to_string())];
    let at = |n: u8| T::SplitAt.text(lang).replace("{n}", &n.to_string());
    let Some(s) = screens.get(i) else {
        return (out, None);
    };
    let side = s.placement.side;
    let now = split_now(&s.placement);
    let choice = |cut: Side, n: u8, label: String| {
        let to = Some((cut, n));
        if to == now {
            return free(to, label);
        }
        let blocks = split_blocks(monitors, screens, i, (cut, n), shapes, lang);
        if blocks.is_empty() {
            return free(to, label);
        }
        SplitChoice {
            to,
            label: format!("{label} ({})", blocks.join(", ")),
            blocked: true,
        }
    };
    let mut why = None;
    match layout::shape_of(screens, i, shapes) {
        Some(shape) => {
            let across = matches!(side, Side::Left | Side::Right);
            let ways = [
                (if across { side } else { Side::Left }, T::SplitLeftRight),
                (if across { Side::Top } else { side }, T::SplitTopBottom),
            ];
            let ways = if across { ways } else { [ways[1], ways[0]] };
            let names = |list: &[usize]| {
                list.iter()
                    .filter_map(|&k| {
                        let m = shape.get(k)?;
                        Some(match shape.len() {
                            ..=2 => client_monitor_name(k, m, lang),
                            _ => T::Monitor.text(lang).replace("{n}", &(k + 1).to_string()),
                        })
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            for (cut, text) in ways {
                for (n, (a, b)) in (1..).zip(&layout::cut_places(shape, cut)) {
                    let label = text
                        .text(lang)
                        .replace("{a}", &names(a))
                        .replace("{b}", &names(b));
                    out.push(choice(cut, n, label));
                }
            }
            if out.len() == 1 {
                let one = shape.iter().filter(|m| m.w > 0 && m.h > 0).count() < 2;
                let text = if one {
                    T::SplitOneMonitor
                } else {
                    T::SplitNoPlace
                };
                why = Some(text.text(lang).to_string());
            }
        }
        // By number alone, the places would each say the same.
        None => {
            out.extend(
                (1..=3)
                    .map(|n| choice(side, n, at(n)))
                    .filter(|c| !c.blocked),
            );
            let blocks = split_blocks(monitors, screens, i, (side, 1), shapes, lang);
            if out.len() == 1 && !blocks.is_empty() {
                let text = T::SplitTaken.text(lang);
                why = Some(text.replace("{what}", &blocks.join(", ")));
            }
        }
    }
    if let Some(n) = s.placement.split
        && !out.iter().any(|c| c.to == now)
    {
        out.push(free(now, at(n)));
        why = None;
    }
    out.sort_by_key(|c| c.blocked);
    (out, why)
}

/// What is in the way of screen `i` split at `to`, on each side of this
/// computer a part would go to: another monitor of this computer beyond the
/// one it is next to (`monitors` in server pixels), else the clients the
/// part would cover, but for those that hang off it.
fn split_blocks(
    monitors: &[Rect],
    screens: &[Screen],
    i: usize,
    to: (Side, u8),
    shapes: &layout::Shapes,
    lang: Lang,
) -> Vec<String> {
    let mut split = screens.to_vec();
    split[i].placement = split_to(split[i].placement, Some(to));
    let parts = layout::screen_parts(monitors, &split, shapes);
    let covered = |side: Side| {
        let mine = parts[i].iter().filter(|p| p.side == side);
        let mine: Vec<Rect> = mine.map(|p| p.rect).collect();
        let names: Vec<&str> = (0..split.len())
            .filter(|&j| j != i && !layout::hangs_off(&split, j, i))
            .filter(|&j| {
                let over = |o: &layout::Part| mine.iter().any(|m| layout::overlaps(*m, o.rect));
                parts[j].iter().any(over)
            })
            .map(|j| split[j].name.as_str())
            .collect();
        (!names.is_empty()).then(|| names.join(", "))
    };
    layout::split_sides(to.0)
        .into_iter()
        .filter_map(|side| {
            let here = split[i]
                .placement
                .server_monitor
                .and_then(|n| layout::beyond(monitors, n, side))
                .map(|k| {
                    T::MonitorHere
                        .text(lang)
                        .replace("{n}", &(k + 1).to_string())
                });
            let what = here.or_else(|| covered(side))?;
            let text = match side {
                Side::Left => T::InWayLeft,
                Side::Right => T::InWayRight,
                Side::Top => T::InWayAbove,
                Side::Bottom => T::InWayBelow,
            };
            Some(text.text(lang).replace("{what}", &what))
        })
        .collect()
}

/// `p` split as `to` says (see [`split_choices`]): a new side starts again
/// from no offset.
fn split_to(p: Placement, to: SplitTo) -> Placement {
    match to {
        None => Placement { split: None, ..p },
        Some((side, n)) => Placement {
            side,
            split: Some(n),
            offset: if side == p.side { p.offset } else { 0 },
            ..p
        },
    }
}

/// The split choice `p` is at now.
fn split_now(p: &Placement) -> SplitTo {
    p.split.map(|n| (p.side, n))
}

/// `title` in `color` over `lines` in `weak`, each line centred in `r`
/// and made smaller or cut short by [`fitting_text`] to fit its width; the
/// last of `lines` are left out while they do not fit under the others.
/// The letters are `zoom` times their size.
fn box_label(
    painter: &egui::Painter,
    r: egui::Rect,
    zoom: f32,
    title: &str,
    lines: &[String],
    color: egui::Color32,
    weak: egui::Color32,
) {
    const GAP: f32 = 1.0;
    let fit = |text: &str, size: f32, c: egui::Color32| {
        let font = egui::FontId::proportional(size);
        let (text, font) = fitting_text(painter, text, r.size(), &font);
        painter.layout_no_wrap(text, font, c)
    };
    let mut rows = vec![fit(title, 13.0 * zoom, color)];
    rows.extend(lines.iter().map(|l| fit(l, 11.0 * zoom, weak)));
    let height = |rows: &[std::sync::Arc<egui::Galley>]| {
        rows.iter().map(|g| g.size().y + GAP).sum::<f32>() - GAP
    };
    while rows.len() > 1 && height(&rows) > r.height() - 4.0 {
        rows.pop();
    }
    let clipped = painter.with_clip_rect(r);
    let mut y = r.center().y - height(&rows) / 2.0;
    for g in rows {
        let h = g.size().y;
        let at = egui::pos2(r.center().x - g.size().x / 2.0, y);
        clipped.galley(at, g, color);
        y += h + GAP;
    }
}

/// A screen of the layout drawn in `r` as a monitor: a dark frame with
/// rounded corners around a screen fading from `tint`'s top colour to its
/// bottom one, with a soft shine from its top left corner. Gives the rect of
/// the screen inside the frame.
fn paint_monitor(
    painter: &egui::Painter,
    r: egui::Rect,
    tint: (egui::Color32, egui::Color32),
    g: &Look,
) -> egui::Rect {
    let frame = (r.width().min(r.height()) * 0.07).clamp(2.5, 5.0);
    painter.rect(
        r,
        BOX_ROUNDING,
        g.bezel,
        egui::Stroke::new(1.0, g.bezel_edge),
        egui::StrokeKind::Inside,
    );
    let screen = r.shrink(frame);
    painter.add(gradient_rect(screen, 2.0, tint.0, tint.1));
    let mut shine = egui::Mesh::default();
    let corner = screen.left_top() + egui::vec2(1.0, 1.0);
    shine.colored_vertex(corner, egui::Color32::from_white_alpha(52));
    shine.colored_vertex(
        corner + egui::vec2(screen.width() * 0.7, 0.0),
        egui::Color32::TRANSPARENT,
    );
    shine.colored_vertex(
        corner + egui::vec2(0.0, screen.height() * 0.9),
        egui::Color32::TRANSPARENT,
    );
    shine.add_triangle(0, 1, 2);
    painter.add(egui::Shape::mesh(shine));
    screen
}

/// The plate a client's monitors lie on, in `r`: faint, with the edge of a
/// `selected` one lit.
fn plate_shapes(r: egui::Rect, selected: bool, g: &Look) -> Vec<egui::Shape> {
    let r = r.shrink2(egui::vec2(1.0, 0.0));
    let round = BOX_ROUNDING + 2;
    let mut out = vec![egui::Shape::rect_filled(r, round, g.plate)];
    let edge = if selected {
        let glow = egui::Stroke::new(3.0, g.picked.gamma_multiply(0.35));
        out.push(egui::Shape::rect_stroke(
            r.expand(1.0),
            round + 1,
            glow,
            egui::StrokeKind::Outside,
        ));
        egui::Stroke::new(2.0, g.picked)
    } else {
        egui::Stroke::new(1.0, g.plate.gamma_multiply(2.0))
    };
    let inside = egui::StrokeKind::Inside;
    out.push(egui::Shape::rect_stroke(r, round, edge, inside));
    out
}

/// The stand under a monitor drawn in `r`: a neck and a foot.
fn monitor_stand(r: egui::Rect, g: &Look) -> egui::Shape {
    let neck = egui::Rect::from_min_size(
        egui::pos2(
            r.center().x - (r.width() * 0.08).clamp(4.0, 12.0) / 2.0,
            r.bottom() - 1.0,
        ),
        egui::vec2(
            (r.width() * 0.08).clamp(4.0, 12.0),
            (r.height() * 0.12).clamp(3.0, 9.0) + 1.0,
        ),
    );
    let foot = egui::Rect::from_center_size(
        egui::pos2(r.center().x, neck.bottom() + 1.5),
        egui::vec2((r.width() * 0.34).clamp(14.0, 56.0), 3.0),
    );
    let edge = egui::Stroke::new(1.0, g.bezel_edge);
    egui::Shape::Vec(vec![
        egui::Shape::rect_filled(neck, 0.0, g.bezel),
        egui::Shape::rect_stroke(foot, 1.5, edge, egui::StrokeKind::Outside),
        egui::Shape::rect_filled(foot, 1.5, g.bezel),
    ])
}

/// The label of the row for settings key `key`, in `lang`.
fn key_label(key: &str, lang: Lang) -> &str {
    let names: [&'static str; 8] = match key {
        "role" => [
            "Role", "역할", "役割", "角色", "角色", "Rolle", "Rôle", "Función",
        ],
        "language" => [
            "Language", "언어", "言語", "语言", "語言", "Sprache", "Langue", "Idioma",
        ],
        "theme" => [
            "Theme",
            "테마",
            "テーマ",
            "主题",
            "主題",
            "Farbschema",
            "Thème",
            "Tema",
        ],
        "secret" => [
            "Secret",
            "비밀",
            "シークレット",
            "密钥",
            "密鑰",
            "Geheimnis",
            "Secret",
            "Secreto",
        ],
        "screens" => [
            "Screens",
            "화면",
            "画面",
            "屏幕",
            "螢幕",
            "Bildschirme",
            "Écrans",
            "Pantallas",
        ],
        "name" => [
            "Name", "이름", "名前", "名称", "名稱", "Name", "Nom", "Nombre",
        ],
        "of" => [
            "Next to",
            "붙은 대상",
            "接続先",
            "所靠",
            "所靠",
            "Neben",
            "Accolé à",
            "Unido a",
        ],
        "side" => [
            "Side",
            "붙는 쪽",
            "位置",
            "位置",
            "位置",
            "Seite",
            "Côté",
            "Lado",
        ],
        "align" => [
            "Align",
            "정렬",
            "揃え",
            "对齐",
            "對齊",
            "Ausrichtung",
            "Alignement",
            "Alineación",
        ],
        "offset" => [
            "Offset",
            "오프셋",
            "オフセット",
            "偏移",
            "偏移",
            "Versatz",
            "Décalage",
            "Desplazamiento",
        ],
        "listen" => [
            "Port",
            "포트",
            "ポート",
            "端口",
            "連接埠",
            "Port",
            "Port",
            "Puerto",
        ],
        "server" => [
            "Server",
            "서버",
            "サーバー",
            "服务器",
            "伺服器",
            "Server",
            "Serveur",
            "Servidor",
        ],
        "split" => [
            "Split",
            "나누기",
            "分割",
            "分开",
            "分開",
            "Teilen",
            "Répartir",
            "Dividir",
        ],
        "server_monitor" => [
            "Monitor",
            "모니터",
            "モニター",
            "显示器",
            "顯示器",
            "Monitor",
            "Écran",
            "Monitor",
        ],
        "notify" => [
            "Notify",
            "알림",
            "通知",
            "通知",
            "通知",
            "Mitteilungen",
            "Notifications",
            "Notificaciones",
        ],
        "swap_control_command" => [
            "Modifiers",
            "보조키",
            "修飾キー",
            "修饰键",
            "修飾鍵",
            "Sondertasten",
            "Modificateurs",
            "Modificadores",
        ],
        "reverse_wheel" => [
            "Wheel",
            "휠",
            "ホイール",
            "滚轮",
            "滾輪",
            "Mausrad",
            "Molette",
            "Rueda",
        ],
        "max_copy_size" => [
            "Largest copy",
            "최대 복사 크기",
            "最大コピーサイズ",
            "最大复制大小",
            "最大複製大小",
            "Max. Kopiegröße",
            "Taille max. de copie",
            "Tamaño máx. de copia",
        ],
        "log" => [
            "Log",
            "로그",
            "ログ",
            "日志",
            "日誌",
            "Protokoll",
            "Journal",
            "Registro",
        ],
        other => return other,
    };
    let i = Lang::ALL.iter().position(|l| *l == lang).unwrap_or(0);
    names[i]
}

thread_local! {
    /// The language the rows are drawn in this frame.
    static ROW_LANG: std::cell::Cell<Lang> = const { std::cell::Cell::new(Lang::En) };
}

/// A grid cell `width` wide holding what `add` draws left to right, as tall
/// as it was drawn the frame before: laid out one line high, a cell whose
/// text wraps to more lines would run into the row below.
fn as_tall_as_drawn(ui: &mut egui::Ui, width: f32, add: impl FnOnce(&mut egui::Ui)) {
    let id = ui.next_auto_id().with("row widget");
    let h = ui.data(|d| d.get_temp(id));
    let r = ui.allocate_ui_with_layout(
        egui::vec2(width, h.unwrap_or(ui.spacing().interact_size.y)),
        egui::Layout::left_to_right(egui::Align::Min),
        |ui| {
            ui.set_width(width);
            add(ui);
        },
    );
    let drawn = r.response.rect.height();
    if h != Some(drawn) {
        ui.data_mut(|d| d.insert_temp(id, drawn));
        ui.ctx().request_repaint();
    }
}

/// How wide what `add` draws on one line is, drawn nowhere and not clicked.
fn measured(ui: &mut egui::Ui, salt: &str, add: impl FnOnce(&mut egui::Ui)) -> f32 {
    let room = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(10_000.0, 100.0));
    let mut m = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("measured", salt))
            .max_rect(room)
            .layout(egui::Layout::left_to_right(egui::Align::Center))
            .invisible(),
    );
    add(&mut m);
    m.min_rect().width()
}

/// Width of a field on a line `room` wide with `count` buttons `buttons`
/// wide in all after it, `gap` apart: what they leave of the line, but no
/// narrower than [`FIELD_LEAST`], the buttons then wrapping below.
fn field_beside(room: f32, buttons: f32, count: u8, gap: f32) -> f32 {
    (room - buttons - f32::from(count) * gap)
        .floor()
        .max(FIELD_LEAST)
}

/// The narrowest a field with buttons beside it is made: a pairing secret
/// still shows a good part of itself.
const FIELD_LEAST: f32 = 160.0;

/// The name of `align` as the window shows it for a client on `side`.
fn align_label(align: Align, side: Side, lang: Lang) -> &'static str {
    let across = matches!(side, Side::Top | Side::Bottom);
    match align {
        Align::Proportional => T::Proportional.text(lang),
        Align::Top if across => T::Left.text(lang),
        Align::Top => T::Top.text(lang),
        Align::Center => T::Center.text(lang),
        Align::Bottom if across => T::Right.text(lang),
        Align::Bottom => T::Bottom.text(lang),
    }
}

fn side_label(side: Side, lang: Lang) -> &'static str {
    match side {
        Side::Left => T::Left.text(lang),
        Side::Right => T::Right.text(lang),
        Side::Top => T::Top.text(lang),
        Side::Bottom => T::Bottom.text(lang),
    }
}

pub struct SettingsApp {
    path: Option<PathBuf>,
    form: Form,
    /// The form as the file holds it; Save is offered when they differ.
    loaded: Form,
    /// The form as read from the file or last saved: what differs from it
    /// is the user's, not saved yet.
    unedited: Form,
    /// The role and command-line options of a running server or client,
    /// shown over the file.
    running: Option<(Role, Config)>,
    /// The text of the settings file and the profiles file ([`read_files`])
    /// as this window last read or wrote them (empty when there was none);
    /// `None` when they could not be read.
    seen: Option<String>,
    /// The file changed outside this window while the form had changes not
    /// saved: nothing is saved over it until the user says which to keep.
    outside: bool,
    error: Option<FormError>,
    /// The form a save of it failed with `error`; the error goes once the
    /// form is edited. Errors of the file as loaded stay.
    failed: Option<Form>,
    /// When the form was last saved, to show and fade the notice.
    saved_at: Option<Instant>,
    copied_at: Option<Instant>,
    /// The tab chosen last.
    tab: Tab,
    /// The field that waits for a combination of keys.
    listening: Option<keys::Listening>,
    /// What there is outside the window, as last looked at, what looks at it
    /// (none in tests), and what that is to look at.
    around: Around,
    /// How the cursor can cross here: all of it until the desktop said.
    crossing: server::CrossingSupport,
    /// Where the desktop's answer to that comes, once asked.
    crossing_said: Option<std::sync::mpsc::Receiver<server::CrossingSupport>>,
    watch: Option<Watch<Around>>,
    wants: std::sync::Arc<std::sync::Mutex<Wants>>,
    looked: bool,
    /// Counts what this window did that shows only once looked at again.
    looks: u32,
    /// The settings file changed while it could not be read again.
    file_changed: bool,
    /// The title last given to the window.
    title: Option<String>,
    /// How high the part under the tabs was drawn.
    foot_h: f32,
    /// How often the size of the monitor was waited for.
    waited: u32,
    /// The form as last drawn, and when it last changed.
    last_form: Form,
    changed_at: Option<Instant>,
    /// Monitors from the system, or one standing for all of them.
    monitors: Vec<Monitor>,
    /// True while `monitors` is that stand-in.
    monitors_as_one: bool,
    monitors_read: bool,
    /// Role the window was last sized for.
    sized_for: Option<Role>,
    /// Whether Floe starts at login, as the checkbox shows it.
    autostart: bool,
    /// What Install, Uninstall or the checkboxes did last when it failed,
    /// kept in its card; what they did, failed or not, over the window.
    install_note: Option<String>,
    toast: Option<Toast>,
    /// What Install, Uninstall or the input helper's buttons started, until
    /// it is done: meanwhile they cannot be pressed again, and the settings
    /// file is left alone, as that reads and writes it too.
    job: Option<std::sync::mpsc::Receiver<Did>>,
    /// The window was closed during `job`, and closes once that is done.
    close_after_job: bool,
    helper_due: Option<HelperDue>,
    /// What waits for the user's word, as it would cut off this many file
    /// copies in progress.
    asking: Option<(Ask, usize)>,
    /// Set while saving what the user said may cut off the copies.
    cut_ok: bool,
    /// Held while the window is open: another `floe settings` connects to
    /// bring this one to the front instead of opening a second window.
    single: Option<Single>,
    answering: Option<Watch<()>>,
    show_secret: bool,
    /// The screen whose settings the rows below the layout box show.
    selected: usize,
    /// The screen being dragged, in either layout box.
    drag: Option<Drag>,
    /// Where in the dragged box the pointer took hold of it.
    grab: egui::Vec2,
    /// The layout box of the window being drawn now, and the large window
    /// with the other one while it is open.
    canvas: Canvas,
    big: Option<Big>,
    /// Each client's monitors as the running server last saw them, read
    /// with `live` unless given (tests), and the clients connected now.
    seen_shapes: Vec<(String, Vec<proto::Monitor>)>,
    connected: Vec<String>,
    shapes_given: bool,
    /// Each client's monitors as last seen, kept beside the settings file
    /// (see [`crate::known_screens`]).
    kept_shapes: Vec<(String, Vec<proto::Monitor>)>,
    /// The monitors each screen is drawn with, by screen name (see
    /// [`SettingsApp::shapes_for_screens`]), and the screens drawn with
    /// those of a client not connected now.
    client_shapes: Vec<(String, Vec<proto::Monitor>)>,
    offline: Vec<usize>,
    /// The name typed for a new screen, and why it was refused.
    new_name: String,
    name_error: Option<layout::NameError>,
    /// The screen being renamed, the name typed for it, and why it was
    /// refused.
    renaming: Option<(usize, String)>,
    rename_error: Option<layout::NameError>,
    /// The profile being added or renamed and the name typed for it, why
    /// that name was refused, and whether its field takes the keyboard now.
    profile_edit: Option<(ProfileEdit, String)>,
    profile_error: Option<ProfileNameError>,
    focus_profile_edit: bool,
    lang: Lang,
    system: Lang,
    fonts_for: Option<Lang>,
    styled: bool,
    /// A text field had the keyboard in the last frame, or a list was open.
    esc_taken: bool,
    /// Opened by running the program with no arguments, before the settings
    /// were enough to run: see [`SettingsApp::start_when_ready`].
    start_when_ready: bool,
    /// Whether the update check was started, and what it or installing the
    /// release found says, as in the info window.
    update_checked: bool,
    update: std::sync::Arc<std::sync::Mutex<UpdateState>>,
    /// What putting the update in place of the input helper said.
    update_helper_note: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// The release to install once the user says the copies going may be
    /// cut off ([`Ask::Update`]).
    asking_update: Option<crate::update::Release>,
}

/// The form of the settings file at `path` with the role and command-line
/// options of a running server or client over it (`running`), so the window
/// shows what runs; the form of the file alone; and why the file cannot be
/// shown as it is, if it cannot.
fn read_form(
    path: Option<&Path>,
    running: Option<(Role, Config)>,
) -> (Form, Form, Option<FormError>) {
    let (cfg, error) = match path {
        // A secret not made by `floe pair` shows at its row, with the
        // rest of the file in the form so a new one can be saved over it.
        // Neither does another line that cannot be read empty the form: it
        // would be saved over the rest of the file.
        Some(p) => match config::load_what_reads(p) {
            Ok((c, Some(e @ config::Error::File(..)))) => (c, Some(e.into())),
            Ok((c, refused)) => (c, refused.map(|e| key_error("secret", e))),
            Err(e) => (Config::default(), Some(e.into())),
        },
        None => (Config::default(), Some(FormError::NoFolder)),
    };
    let (cfg, error) = match path.map(config::load_profiles) {
        Some(Ok(p)) => (with_profiles(cfg, p), error),
        Some(Err(e)) => (cfg, error.or(Some(e.into()))),
        None => (cfg, error),
    };
    let file_cfg = cfg.clone();
    let (cfg, role) = match running {
        Some((role, mut cli)) => {
            // The file's layout wins over the one the command line gave:
            // its `--side` would come back as a second, unnamed screen.
            if cfg.side.is_some() || !cfg.clients.is_empty() {
                cli.side = None;
                cli.align = None;
                cli.offset = None;
                cli.server_monitor = None;
            }
            (cli.over(cfg.clone()), role)
        }
        None => {
            let role = role_of(&cfg, cfg!(windows));
            (cfg, role)
        }
    };
    let form = Form::from_config(&cfg, role);
    // A name written by hand that the window would not save shows at its
    // row, to be fixed there.
    let error = error.or_else(|| (role == Role::Client).then(|| form.name_error()).flatten());
    // What the file holds, so options a running one was started with and
    // the file lacks can be saved.
    let loaded = Form::from_config(&file_cfg, role);
    (form, loaded, error)
}

/// `cfg` with the profiles `profiles` read from the profiles file: the
/// name of the one in use and the others. A profile the settings file still
/// has, its lines not yet moved, wins over one of the same name.
fn with_profiles(mut cfg: Config, profiles: Config) -> Config {
    cfg.profile = cfg.profile.or(profiles.profile);
    for p in profiles.profiles {
        if !cfg.profiles.iter().any(|q| q.name == p.name) {
            cfg.profiles.push(p);
        }
    }
    cfg
}

impl SettingsApp {
    #[cfg(test)]
    pub fn new(path: Option<PathBuf>) -> Self {
        Self::with_running(path, None)
    }

    /// Like [`SettingsApp::new`], with the role and the command-line options of
    /// a running server or client over the file, so the window shows what runs.
    pub fn with_running(path: Option<PathBuf>, running: Option<(Role, Config)>) -> Self {
        let seen = path.as_deref().and_then(|p| read_files(p).ok());
        let (form, loaded, error) = read_form(path.as_deref(), running.clone());
        let last_form = form.clone();
        let wants = Wants {
            path: path.clone(),
            lang: Lang::En,
            role: form.role,
            looks: 0,
        };
        let mut app = SettingsApp {
            path,
            loaded,
            unedited: form.clone(),
            running,
            seen,
            outside: false,
            form,
            error,
            failed: None,
            saved_at: None,
            copied_at: None,
            tab: Tab::Connection,
            listening: None,
            around: Around::default(),
            crossing: tabs::ALL_CROSSING,
            crossing_said: None,
            watch: None,
            wants: std::sync::Arc::new(std::sync::Mutex::new(wants)),
            looked: false,
            looks: 0,
            file_changed: false,
            title: None,
            last_form,
            changed_at: None,
            foot_h: 0.0,
            waited: 0,
            monitors: Vec::new(),
            monitors_as_one: false,
            monitors_read: false,
            sized_for: None,
            single: None,
            answering: None,
            autostart: crate::install::autostart_enabled(),
            install_note: None,
            toast: None,
            job: None,
            close_after_job: false,
            helper_due: None,
            asking: None,
            cut_ok: false,
            show_secret: false,
            selected: 0,
            drag: None,
            grab: egui::Vec2::ZERO,
            canvas: Canvas::default(),
            big: None,
            seen_shapes: Vec::new(),
            connected: Vec::new(),
            shapes_given: false,
            kept_shapes: Vec::new(),
            client_shapes: Vec::new(),
            offline: Vec::new(),
            new_name: String::new(),
            name_error: None,
            renaming: None,
            rename_error: None,
            profile_edit: None,
            profile_error: None,
            focus_profile_edit: false,
            lang: Lang::En,
            system: crate::i18n::detect(),
            fonts_for: None,
            styled: false,
            esc_taken: false,
            start_when_ready: false,
            // Tests say what the check found: none asks GitHub.
            update_checked: cfg!(test),
            update: Default::default(),
            update_helper_note: Default::default(),
            asking_update: None,
        };
        app.go_to_error();
        app
    }

    #[cfg(test)]
    /// Takes `lang` instead of the system language.
    pub fn with_system_language(mut self, lang: Lang) -> Self {
        self.system = lang;
        self
    }

    #[cfg(test)]
    /// Uses `monitors` instead of asking the system.
    pub fn with_monitors(mut self, monitors: Vec<Monitor>) -> Self {
        self.monitors = monitors;
        self.monitors_read = true;
        self
    }

    #[cfg(test)]
    pub fn form(&self) -> &Form {
        &self.form
    }

    #[cfg(test)]
    pub fn form_mut(&mut self) -> &mut Form {
        &mut self.form
    }

    #[cfg(test)]
    /// The error the window shows, in English.
    pub fn error(&self) -> Option<String> {
        self.error.as_ref().map(|e| e.text(Lang::En))
    }

    #[cfg(test)]
    /// Where screen `i`'s box was drawn in the last frame, in window points.
    pub fn screen_box(&self, i: usize) -> Option<egui::Rect> {
        self.canvas
            .screen_boxes
            .iter()
            .find(|(k, _)| *k == i)
            .map(|(_, r)| *r)
    }

    #[cfg(test)]
    /// Where each part of screen `i` was drawn in the last frame.
    pub fn screen_parts_drawn(&self, i: usize) -> Vec<egui::Rect> {
        self.canvas
            .screen_boxes
            .iter()
            .filter(|(k, _)| *k == i)
            .map(|(_, r)| *r)
            .collect()
    }

    #[cfg(test)]
    /// What the plates of screen `i` said in the last frame.
    pub fn screen_names(&self, i: usize) -> Vec<&str> {
        self.canvas
            .screen_names
            .iter()
            .filter(|(k, _)| *k == i)
            .map(|(_, t)| t.as_str())
            .collect()
    }

    #[cfg(test)]
    /// What the monitors of screen `i` said in the last frame.
    pub fn screen_labels(&self, i: usize) -> Vec<(String, Vec<String>)> {
        self.canvas
            .screen_labels
            .iter()
            .filter(|(k, _, _)| *k == i)
            .map(|(_, t, l)| (t.clone(), l.clone()))
            .collect()
    }

    #[cfg(test)]
    /// Draws the clients with `shapes` as their monitors, all of them
    /// connected, not those of the status file.
    pub fn give_client_shapes(&mut self, shapes: Vec<(String, Vec<proto::Monitor>)>) {
        let connected = shapes.iter().map(|(n, _)| n.clone()).collect();
        self.give_clients(shapes, connected);
    }

    #[cfg(test)]
    /// [`Self::give_client_shapes`], with only the clients `connected`
    /// connected now.
    pub fn give_clients(
        &mut self,
        shapes: Vec<(String, Vec<proto::Monitor>)>,
        connected: Vec<String>,
    ) {
        self.shapes_given = true;
        self.take_shapes(shapes, connected);
    }

    /// Takes the clients' monitors the running server sees (`seen`) and
    /// the clients connected now, and keeps the monitors of each beside
    /// the settings file for when it is not.
    fn take_shapes(&mut self, seen: Vec<(String, Vec<proto::Monitor>)>, connected: Vec<String>) {
        self.seen_shapes = seen;
        self.connected = connected;
        let Some(path) = self.path.as_deref().map(crate::known_screens::path_beside) else {
            return;
        };
        let kept = crate::known_screens::read(&path);
        let now = crate::known_screens::merged(&kept, &self.seen_shapes);
        if now != kept {
            let _ = crate::known_screens::write(&path, &now);
        }
        self.kept_shapes = now;
    }

    /// The monitors each screen is drawn with, by screen name: those the
    /// running server sees its client with, else those kept from before;
    /// none for a client never seen. The screens drawn with kept ones, or
    /// whose client is not connected now, are [`Self::offline`].
    fn shapes_for_screens(&mut self) {
        let screens = &self.form.screens;
        let mut shapes = Vec::new();
        let mut offline = Vec::new();
        for (i, s) in screens.iter().enumerate() {
            let seen = client_entry(screens, i, &self.seen_shapes, true);
            let entry = seen.or_else(|| client_entry(screens, i, &self.kept_shapes, false));
            let Some((name, list)) = entry else {
                continue;
            };
            if !list.iter().any(|m| m.w > 0 && m.h > 0) {
                continue;
            }
            shapes.push((s.name.clone(), list.clone()));
            let on = seen.is_some() && self.connected.iter().any(|c| layout::same_name(c, name));
            if !on {
                offline.push(i);
            }
        }
        self.client_shapes = shapes;
        self.offline = offline;
    }

    pub fn can_save(&self) -> bool {
        self.form != self.loaded || self.error.is_some()
    }

    pub fn save(&mut self) -> bool {
        // Not over a file changed outside since it was read: see
        // [`Self::look_at_file`].
        self.look_at_file();
        if self.outside {
            return false;
        }
        // Another role, or settings read only as it starts, run the running
        // one again: asked first while it has copies going.
        if !self.cut_ok
            && let Some(ask) = copies_cut(
                crate::live::running_role().as_deref(),
                self.form.role,
                self.path
                    .as_deref()
                    .is_some_and(|p| save_reruns(p, &self.form)),
                crate::live::copies_going(),
            )
        {
            self.asking = Some(ask);
            return false;
        }
        let Some(path) = &self.path else {
            return false;
        };
        let saved = match self.form.new_name_error(&self.loaded) {
            Some(e) => Err(e),
            None => save(path, &self.form),
        };
        match saved {
            Ok(()) => {
                if self.around.helper.on && helper_settings_differ(&self.loaded, &self.form) {
                    self.helper_due.get_or_insert(HelperDue::Give);
                    // Looked at again now.
                    self.looks += 1;
                }
                self.seen = read_files(path).ok();
                self.loaded = self.form.clone();
                self.unedited = self.form.clone();
                self.error = None;
                self.saved_at = Some(Instant::now());
                true
            }
            Err(e) => {
                self.error = Some(e);
                self.failed = Some(self.form.clone());
                self.saved_at = None;
                self.go_to_error();
                false
            }
        }
    }

    /// Reads the settings file again when it or the profiles file changed
    /// outside this window (another settings window, `floe pair`, an editor,
    /// the profile lines of the settings file moved): the form takes it
    /// when nothing in the form waits to be saved. Else nothing is saved
    /// over the file until the user says which to keep ([`Self::outside`]):
    /// saving the form would put back what the file had before.
    fn look_at_file(&mut self) {
        if self.outside {
            return;
        }
        let Some(path) = &self.path else {
            return;
        };
        let Ok(text) = read_files(path) else {
            return;
        };
        if self.seen.as_ref() == Some(&text) {
            return;
        }
        if self.form == self.unedited {
            self.reload();
        } else {
            self.outside = true;
        }
    }

    /// Looks at what is outside the window: the first time here, and from
    /// then on on a thread of its own, which has the window drawn again when
    /// something changed.
    fn look_around(&mut self, ctx: &egui::Context) {
        let wants = Wants {
            path: self.path.clone(),
            lang: self.lang,
            role: self.form.role,
            looks: self.looks,
        };
        let changed = {
            let mut w = self.wants.lock().unwrap_or_else(|e| e.into_inner());
            let changed = *w != wants;
            *w = wants.clone();
            changed
        };
        if !self.looked {
            self.looked = true;
            let mut clock = Clock::default();
            let now = Around::look(&wants, &Around::default(), &mut clock);
            // Tests look when they say so.
            if !cfg!(test) {
                let wants = self.wants.clone();
                self.watch = Watch::start(ctx, LOOK_EVERY, now.clone(), move |was| {
                    let wants = wants.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    Around::look(&wants, was, &mut clock)
                });
            }
            self.take_around(now);
        } else if changed {
            match &self.watch {
                Some(w) => w.now(),
                None => {
                    let now = Around::look(&wants, &self.around, &mut Clock::default());
                    self.take_around(now);
                }
            }
        }
        if self.form.role == Role::Server && !cfg!(test) {
            self.ask_crossing(ctx);
        }
        // Not while a button is held: nothing but the drag happens then.
        if !ctx.input(|i| i.pointer.any_down())
            && self.drag.is_none()
            && let Some(now) = self.watch.as_ref().and_then(Watch::take)
        {
            self.take_around(now);
        }
        if self.file_changed && self.job.is_none() {
            self.file_changed = false;
            self.look_at_file();
        }
        // The running one's state and other end in the title bar.
        let state = self
            .around
            .running
            .as_ref()
            .map(|(_, title)| title.as_str());
        let state = state.unwrap_or(T::NotRunning.text(self.lang));
        let title = format!("{} \u{b7} {state}", T::WindowTitle.text(self.lang));
        if self.title.as_deref() != Some(title.as_str()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = Some(title);
        }
    }

    /// Takes what was seen outside the window.
    fn take_around(&mut self, now: Around) {
        self.file_changed |= now.files.is_some() && now.files != self.seen;
        if !self.shapes_given {
            // The peers of a running server are its clients.
            let server = now.running.as_ref().is_some_and(|(r, _)| r == "server");
            let connected: Vec<String> = match server {
                true => now.versions.peers.iter().map(|(n, _)| n.clone()).collect(),
                false => Vec::new(),
            };
            self.take_shapes(now.shapes.clone(), connected);
        }
        self.around = now;
    }

    /// Takes the settings file as it is now into the form, dropping what
    /// was not saved.
    fn reload(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        self.seen = read_files(&path).ok();
        let (form, loaded, error) = read_form(Some(&path), self.running.clone());
        self.unedited = form.clone();
        self.last_form = form.clone();
        self.form = form;
        self.loaded = loaded;
        self.error = error;
        self.failed = None;
        self.changed_at = None;
        self.outside = false;
        self.listening = None;
        self.go_to_error();
        self.selected = self.selected.min(self.form.screens.len().saturating_sub(1));
        self.drag = None;
        self.renaming = None;
        self.rename_error = None;
    }

    /// Saves the form over the file changed outside this window
    /// ([`Self::outside`]).
    fn keep_mine(&mut self) {
        self.seen = self.path.as_deref().and_then(|p| read_files(p).ok());
        self.outside = false;
        if self.save() {
            self.changed_at = None;
            self.start_when_ready();
        }
    }

    /// Drops the error of a failed save once the form was edited since.
    pub fn forget_stale_error(&mut self) {
        if self.failed.as_ref().is_some_and(|f| *f != self.form) {
            self.error = None;
            self.failed = None;
        }
    }

    fn rects(&self) -> Vec<Rect> {
        self.monitors.iter().map(|m| m.rect).collect()
    }

    /// The monitors as last looked at. Where the system's list cannot be
    /// read, one monitor of the size of the one the window is on stands for
    /// all.
    fn read_monitors(&mut self, ctx: &egui::Context) {
        if cfg!(test) && self.monitors_read {
            return;
        }
        if let Some(list) = &self.around.monitors {
            if *list != self.monitors {
                self.monitors = list.clone();
            }
            self.monitors_as_one = false;
            self.monitors_read = true;
            return;
        }
        if self.monitors_read {
            return;
        }
        let (size, ppp) = ctx.input(|i| (i.viewport().monitor_size, i.pixels_per_point));
        let rect = match size {
            Some(s) if s.x > 0.0 && s.y > 0.0 => {
                Rect::new(0, 0, (s.x * ppp).round() as i32, (s.y * ppp).round() as i32)
            }
            _ => layout::FALLBACK_MONITOR,
        };
        self.monitors = vec![Monitor {
            rect,
            primary: true,
        }];
        self.monitors_as_one = true;
        self.monitors_read = size.is_some();
    }

    /// Saves a change on its own once nothing changed for a while (see
    /// [`settled`]): there is no Save button. A form that would not save
    /// shows why at its field instead.
    fn save_when_settled(&mut self, ctx: &egui::Context) {
        if self.form != self.last_form {
            self.last_form = self.form.clone();
            self.changed_at = Some(Instant::now());
        }
        let Some(at) = self.changed_at else {
            return;
        };
        if self.outside || self.job.is_some() {
            return;
        }
        let rest = if self.esc_taken {
            SETTLE_TYPING
        } else {
            SETTLE
        };
        if !settled(at.elapsed(), self.esc_taken) {
            ctx.request_repaint_after(rest.saturating_sub(at.elapsed()));
            return;
        }
        self.changed_at = None;
        if self.can_save() && self.save() {
            self.start_when_ready();
        }
    }

    /// Saves a change that waits to be saved when the window is closed
    /// (Close, Esc, the window's own close button): closing right after
    /// typing keeps what was typed. When it cannot be saved, the window
    /// stays open to say why (the field's error, or the question about
    /// copies in progress); closing again leaves without saving.
    ///
    /// While [`Self::job`] goes on the window stays, and closes after: the
    /// program ends with its window, and would leave it half done.
    fn save_before_close(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            if ctx.input(|i| i.viewport().close_requested()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_after_job = true;
            }
            return;
        }
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        if self.changed_at.take().is_some() && !self.outside && self.can_save() {
            if !self.save() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                return;
            }
            self.start_when_ready();
        }
        if let Some(due) = self.helper_due.take() {
            self.start_helper_job(ctx, due);
            if self.job.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_after_job = true;
            }
        }
    }

    /// Does what the input helper waits for ([`Self::helper_due`]) once
    /// nothing is typed or asked: the settings are given when it is seen to
    /// have older ones.
    fn mend_helper(&mut self, ctx: &egui::Context) {
        let Some(due) = self.helper_due else {
            return;
        };
        if self.job.is_some()
            || self.esc_taken
            || self.changed_at.is_some()
            || self.asking.is_some()
            || (due == HelperDue::Give && !self.helper_is_old())
        {
            return;
        }
        self.helper_due = None;
        self.start_helper_job(ctx, due);
    }

    fn start_helper_job(&mut self, ctx: &egui::Context, due: HelperDue) {
        match due {
            // No UAC prompt from the tests.
            _ if cfg!(test) => self.start_job(ctx, || Did::HelperGiven(None)),
            HelperDue::Give => {
                self.start_job(ctx, || Did::HelperGiven(crate::service::give_changed()))
            }
            HelperDue::TurnOn => self.start_job(ctx, || Did::HelperOn {
                was_on: false,
                said: crate::install::turn_helper_on(),
            }),
        }
    }

    /// Whether the input helper was last seen with older settings.
    fn helper_is_old(&self) -> bool {
        crate::service::has_old_settings(self.form.secure_desktop, &self.around.helper)
    }

    /// The same with nothing under way to give it the new ones: declined,
    /// failed, or changed outside this window. Said until it has them.
    fn helper_left_old(&self) -> bool {
        self.helper_due.is_none() && self.job.is_none() && self.helper_is_old()
    }

    /// Opened by running the program with no arguments: once the settings
    /// saved are enough to run the role shown and nothing runs here, that
    /// role starts, from this program, with its tray icon. Once.
    fn start_when_ready(&mut self) {
        if !self.start_when_ready {
            return;
        }
        let (role, ready) = match self.form.role {
            Role::Server => ("server", config::server_config(&[]).is_ok()),
            Role::Client => ("client", config::client_config(&[]).is_ok()),
        };
        if !ready {
            return;
        }
        self.start_when_ready = false;
        let started = crate::install::start_here(role);
        let failed = matches!(started, crate::install::Started::Failed(_));
        if !failed && crate::install::start_asks_for_helper() {
            self.helper_due = Some(HelperDue::TurnOn);
        }
        self.report(started_note(self.lang, started), failed);
    }

    /// Sizes the window for the role on show: a client has no layout.
    /// Also keeps the window on its monitor: on a small or scaled screen the
    /// size asked for can be taller than the screen.
    fn fit_role(&mut self, ctx: &egui::Context) {
        let role = self.form.role;
        if self.sized_for == Some(role) {
            return;
        }
        let Some(monitor) = ctx.input(|i| i.viewport().monitor_size) else {
            // Not known on the very first frames on some systems, and never on
            // others.
            if self.waited < MONITOR_WAITS {
                self.waited += 1;
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            return;
        };
        let h = window_size(role)[1];
        let size = egui::vec2(widest(role, monitor.x), h.min(tallest(monitor.y)));
        set_inner_size(ctx, size);
        let outer = ctx.input(|i| i.viewport().outer_rect);
        if let Some(outer) = outer {
            let high = outer.top() < 0.0 || outer.top() + size.y + BOTTOM_ROOM > monitor.y;
            let wide = outer.left() < 0.0 || outer.left() + size.x > monitor.x;
            if high || wide {
                let x = ((monitor.x - size.x) / 2.0).max(0.0);
                let y = if high { TOP_GAP } else { outer.top() };
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
            }
        }
        self.sized_for = Some(role);
    }

    /// Gives the field that waits for a combination of keys what the
    /// keyboard did, before anything else in the window sees it.
    fn hear_keys(&mut self, ctx: &egui::Context) {
        let Some(l) = &mut self.listening else {
            return;
        };
        // Tab and the arrows would go on to another one.
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
        let Some(taken) = ctx.input_mut(|i| l.hear(&mut i.events)) else {
            return;
        };
        if let keys::Taken::Keys(c) = taken {
            match l.slot {
                keys::Slot::Held => self.form.cross_keys = c,
                keys::Slot::Next => self.form.next_screen = Some(c),
            }
        }
        self.listening = None;
    }

    /// Gives the window the fonts of its language, when that changed.
    fn follow_language(&mut self, ctx: &egui::Context) {
        let want = self.form.language.unwrap_or(self.system);
        if self.fonts_for == Some(want) {
            return;
        }
        self.fonts_for = Some(want);
        self.lang = crate::font::install_fonts(ctx, want).shown;
        self.title = None;
        ctx.request_repaint();
    }

    /// Ctrl+S saves when Save is offered. Esc closes the window unless a text
    /// field had the keyboard or a list was open.
    fn keys(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S))
            && self.can_save()
            && self.job.is_none()
        {
            self.save();
        }
        if !self.esc_taken
            && self.asking.is_none()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// Opens the large window with the layout box beside the window of `ctx`.
    fn open_big(&mut self, ctx: &egui::Context) {
        let (outer, monitor, ppp) = ctx.input(|i| {
            let v = i.viewport();
            (v.outer_rect, v.monitor_size, i.pixels_per_point)
        });
        // The monitors are in points on macOS already.
        let ppp = if cfg!(target_os = "macos") { 1.0 } else { ppp };
        let points = |r: &Rect| {
            egui::Rect::from_min_max(
                egui::pos2(r.left as f32, r.top as f32) / ppp,
                egui::pos2(r.right as f32, r.bottom as f32) / ppp,
            )
        };
        let mons = self.rects();
        let on = outer.filter(|_| !self.monitors_as_one).and_then(|o| {
            let on = mons.iter().map(points).find(|m| m.contains(o.center()));
            on.map(|m| (o, m))
        });
        let monitor = on.map(|(_, m)| m.size()).or(monitor);
        let monitor = monitor.unwrap_or(egui::vec2(1920.0, 1080.0));
        self.shapes_for_screens();
        let parts = layout::screen_parts(&mons, &self.form.screens, &self.client_shapes);
        let widest = mons.iter().map(Rect::width).max().unwrap_or(0);
        let size = big_size(shown_world(&mons, &parts), widest, monitor);
        self.big = Some(Big {
            canvas: Canvas {
                big: true,
                ..Canvas::default()
            },
            size,
            place: on.map(|(o, m)| big_place(o, m, size)),
            icon: window_icon().map(std::sync::Arc::new),
            rest: BIG_AROUND.y / 2.0,
            esc_taken: false,
        });
    }

    /// Closes the large window, letting go of a box dragged in it.
    fn close_big(&mut self) {
        self.big = None;
        self.drag = self.drag.filter(|d| !d.big);
    }

    /// The large window while it is open, until it is closed by its own
    /// close button, Esc, or the button that opened it.
    fn show_big(&mut self, ctx: &egui::Context) {
        if self.form.role != Role::Server {
            self.close_big();
        }
        let Some(mut big) = self.big.take() else {
            return;
        };
        let words = [T::SectionLayout, T::WindowTitle].map(|k| k.text(self.lang));
        let mut builder = egui::ViewportBuilder::default()
            .with_app_id(APP_ID)
            .with_title(words.join(" \u{b7} "))
            .with_inner_size(big.size)
            .with_min_inner_size(BIG_LEAST);
        if let Some(at) = big.place {
            builder = builder.with_position(at);
        }
        if let Some(icon) = &big.icon {
            builder = builder.with_icon(icon.clone());
        }
        let before = (self.drag, self.selected, self.form.screens.clone());
        std::mem::swap(&mut self.canvas, &mut big.canvas);
        self.canvas.menu_elsewhere = big.canvas.menu_shown;
        let id = egui::ViewportId::from_hash_of("large layout");
        let shut = ctx.show_viewport_immediate(id, builder, |ui, _| {
            let esc = !big.esc_taken
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            paint_back(ui);
            clear_panel(ui.style(), BESIDE_BAR + BESIDE_PANEL).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                self.draw_big(ui, &mut big);
            });
            big.esc_taken |= egui::Popup::is_any_open(ui.ctx());
            esc || ui.input(|i| i.viewport().close_requested())
        });
        std::mem::swap(&mut self.canvas, &mut big.canvas);
        self.canvas.menu_elsewhere = big.canvas.menu_shown;
        if shut {
            self.close_big();
        } else {
            self.big = Some(big);
        }
        // The settings window was drawn before what was done here.
        if before != (self.drag, self.selected, self.form.screens.clone()) || shut {
            ctx.request_repaint();
        }
    }

    /// Where the button that opens the large window is on the layout box.
    fn big_button_at(canvas: egui::Rect) -> egui::Rect {
        let size = egui::vec2(30.0, 30.0);
        let corner = canvas.right_top() + egui::vec2(-8.0 - size.x, 8.0);
        egui::Rect::from_min_size(corner, size)
    }

    /// The button on the layout box that opens it in a large window, and
    /// closes that.
    fn big_button(&mut self, ui: &mut egui::Ui, canvas: egui::Rect) {
        let r = Self::big_button_at(canvas);
        let open = self.big.is_some();
        let resp = ui.interact(r, ui.make_persistent_id("large"), egui::Sense::click());
        let words = if open { T::BigClose } else { T::BigOpen }.text(self.lang);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, words));
        let color = glass::disc(ui, r, &resp);
        four_arrows(ui.painter(), r, open, color);
        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.on_hover_text(words).clicked() {
            if open {
                self.close_big();
            } else {
                self.open_big(ui.ctx());
            }
            ui.ctx().request_repaint();
        }
    }

    /// The layout box: the server's monitors and the client boxes to drag.
    /// `height` points high.
    fn draw_canvas(&mut self, ui: &mut egui::Ui, height: f32) {
        let lang = self.lang;
        self.shapes_for_screens();
        // egui closes a menu on a click outside it only: a press moved a
        // few points before it is let go, as a box is dragged, is none, and
        // it would stay open. Any press outside it closes it.
        let pressed_at = ui.input(|i| i.pointer.any_pressed().then(|| i.pointer.interact_pos()));
        if (self.canvas.menu_shown || self.canvas.menu_elsewhere)
            && let Some(Some(at)) = pressed_at
            && ui
                .ctx()
                .layer_id_at(at)
                .is_none_or(|l| l.order != egui::Order::Foreground)
        {
            egui::Popup::close_all(ui.ctx());
        }
        let mut shown = false;
        self.canvas.menu_layers.clear();
        let mons = self.rects();
        let screens = self.form.screens.clone();
        let shapes = self.client_shapes.clone();
        let parts = layout::screen_parts(&mons, &screens, &shapes);
        let rects = layout::screen_rects(&mons, &screens, &shapes);
        let world = shown_world(&mons, &parts);
        let big = self.canvas.big;
        let zoom = if big { BIG_ZOOM } else { 1.0 };
        let (resp, painter) = ui.allocate_painter(
            egui::vec2(ui.available_width(), height),
            egui::Sense::click(),
        );
        let desk_resp = resp;
        let canvas = desk_resp.rect;
        self.canvas.bottom = canvas.bottom();
        let visuals = ui.visuals().clone();
        let g = look(visuals.dark_mode);
        let radius = f32::from(CONTROL_ROUNDING + 4);
        painter.add(gradient_rect(canvas, radius, g.desk.0, g.desk.1));
        painter.rect_stroke(
            canvas,
            CONTROL_ROUNDING + 4,
            egui::Stroke::new(1.0, g.border),
            egui::StrokeKind::Inside,
        );
        let painter = painter.with_clip_rect(canvas);
        // The stands go under every screen, those of the clients too, whose
        // place is known only further down, and the plates of those under them.
        let plates_at = painter.add(egui::Shape::Noop);
        let mut plates = Vec::new();
        let stands_at = painter.add(egui::Shape::Noop);
        let mut stands = Vec::new();
        // Monitors that say they have no size leave the world one: no
        // scale of infinity.
        let (world_w, world_h) = (world.width().max(1) as f32, world.height().max(1) as f32);
        let scale = (canvas.width() / world_w).min((canvas.height() - NAMES_ROOM * zoom) / world_h);
        let origin = canvas.center() - egui::vec2(world_w, world_h) * scale / 2.0;
        let to_screen = |r: Rect| {
            egui::Rect::from_min_max(
                origin
                    + egui::vec2((r.left - world.left) as f32, (r.top - world.top) as f32) * scale,
                origin
                    + egui::vec2((r.right - world.left) as f32, (r.bottom - world.top) as f32)
                        * scale,
            )
        };
        let from_screen = |r: egui::Rect| {
            let x = |v: f32| ((v - origin.x) / scale).round() as i32 + world.left;
            let y = |v: f32| ((v - origin.y) / scale).round() as i32 + world.top;
            Rect {
                left: x(r.min.x),
                top: y(r.min.y),
                right: x(r.max.x),
                bottom: y(r.max.y),
            }
        };

        let shadow = egui::Shadow {
            offset: [0, 1],
            blur: 4,
            spread: 0,
            color: egui::Color32::from_black_alpha(if visuals.dark_mode { 90 } else { 40 }),
        };
        // Where the pointer is, in server pixels: where a menu opens.
        let pointer_at = ui.input(|inp| inp.pointer.interact_pos()).map(|p| {
            let x = ((p.x - origin.x) / scale).round() as i32 + world.left;
            let y = ((p.y - origin.y) / scale).round() as i32 + world.top;
            (x, y)
        });
        let open_menu = |menu: &mut Option<CanvasMenu>, on: MenuOn, name: String| {
            // Adding a client asks for nothing but its name.
            let focus = !matches!(on, MenuOn::Screen(_));
            *menu = Some(CanvasMenu {
                on,
                at: pointer_at.unwrap_or_default(),
                name,
                error: None,
                focus,
            });
        };
        let many = self.monitors.len() > 1;
        let monitors = self.monitors.clone();
        for (i, m) in monitors.iter().enumerate() {
            let r = to_screen(m.rect).shrink(1.5);
            let resp = ui.interact(
                r,
                ui.make_persistent_id(("monitor", i)),
                egui::Sense::click(),
            );
            if resp.secondary_clicked() {
                open_menu(&mut self.canvas.menu, MenuOn::Monitor(i), String::new());
            }
            shown |= canvas_menu(&resp, |ui| {
                self.add_menu(ui, MenuOn::Monitor(i), &mons, &shapes);
            });
            stands.push(monitor_stand(r, &g));
            painter.add(shadow.as_shape(r, BOX_ROUNDING));
            let screen = paint_monitor(&painter, r, g.server_screen, &g);
            let mut lines = Vec::new();
            if many {
                let n = T::Monitor.text(lang).replace("{n}", &(i + 1).to_string());
                lines.push(if m.primary {
                    format!("{n} \u{b7} {}", T::Primary.text(lang))
                } else {
                    n
                });
            }
            // The size of the one standing for all monitors is not theirs.
            if !self.monitors_as_one {
                lines.push(format!("{} \u{d7} {}", m.rect.width(), m.rect.height()));
            }
            box_label(
                &painter,
                screen,
                zoom,
                T::ThisComputer.text(lang),
                &lines,
                egui::Color32::WHITE,
                g.screen_weak_text,
            );
        }

        // Hit areas first, so a drag that started last frame keeps its box.
        let mut boxes: Vec<(usize, usize, egui::Rect)> = Vec::new();
        for (i, screen_parts) in parts.iter().enumerate() {
            for (k, part) in screen_parts.iter().enumerate() {
                let placed = to_screen(part.rect);
                let hit = match self.drag {
                    Some(d) if (d.screen, d.part) == (i, k) => to_screen(d.at),
                    // The name beside the monitors takes hold of them too.
                    _ => (self.canvas.plates.iter())
                        .find(|(j, l, _)| (*j, *l) == (i, k))
                        .map_or(placed, |(_, _, all)| all.union(placed)),
                };
                let resp = ui.interact(
                    hit,
                    ui.make_persistent_id(("screen", i, k)),
                    egui::Sense::click_and_drag(),
                );
                if resp.clicked() || resp.drag_started() || resp.secondary_clicked() {
                    self.selected = i;
                }
                if resp.secondary_clicked() {
                    open_menu(
                        &mut self.canvas.menu,
                        MenuOn::Screen(i),
                        screens[i].name.clone(),
                    );
                }
                if resp.drag_started() {
                    // A drag is not a click: the menu open would stay.
                    egui::Popup::close_all(ui.ctx());
                    self.drag = Some(Drag {
                        screen: i,
                        part: k,
                        at: part.rect,
                        big,
                    });
                    let origin = ui.input(|inp| inp.pointer.press_origin());
                    self.grab = origin.map_or(placed.size() / 2.0, |o| o - placed.min);
                }
                if let Some(d) = self.drag.as_mut()
                    && (d.screen, d.part, d.big) == (i, k, big)
                {
                    // The box follows the pointer from where it was taken hold
                    // of, also over the distance moved before egui calls it a
                    // drag.
                    let to = match ui.input(|inp| inp.pointer.latest_pos()) {
                        Some(pos) => pos - self.grab,
                        None => to_screen(d.at).min + resp.drag_delta(),
                    };
                    d.at = from_screen(egui::Rect::from_min_size(to, placed.size()));
                    if resp.drag_stopped() || !resp.dragged() {
                        let (of, p) = layout::snap(
                            &mons,
                            &screens,
                            i,
                            d.at,
                            screens[i].placement.align,
                            &shapes,
                        );
                        self.form.screens[i].of = of;
                        self.form.screens[i].placement = p;
                        self.drag = None;
                    }
                }
                if resp.hovered() || self.drag.is_some_and(|d| d.screen == i) {
                    ui.ctx().set_cursor_icon(if self.drag.is_some() {
                        egui::CursorIcon::Grabbing
                    } else {
                        egui::CursorIcon::Grab
                    });
                }
                shown |= canvas_menu(&resp, |ui| {
                    self.screen_menu(ui, i, &mons, &screens, &shapes);
                });
                boxes.push((i, k, placed));
            }
        }

        // Where the dragged screen would go, and its box with the screens that
        // hang off it moved along.
        let mut moved = egui::Vec2::ZERO;
        let mut dragged = None;
        let mut preview = None;
        if let Some(Drag {
            screen: d,
            part,
            at,
            ..
        }) = self.drag
            && let Some(r) = parts.get(d).and_then(|p| p.get(part))
        {
            moved = to_screen(at).min - to_screen(r.rect).min;
            dragged = Some(d);
            let (of, p) = layout::snap(&mons, &screens, d, at, screens[d].placement.align, &shapes);
            let mut snapped = screens.clone();
            snapped[d].of = of;
            snapped[d].placement = p;
            preview = Some(snapped);
        }

        // The edge the selected screen is attached to, or while one is
        // dragged, the edge it would be attached to; each edge of a split one.
        let (shown_screens, shown_parts, shown_i) = match &preview {
            Some(p) => (
                p,
                layout::screen_parts(&mons, p, &shapes),
                dragged.unwrap_or(0),
            ),
            None => (&screens, parts.clone(), self.selected),
        };
        let shown_rects = match &preview {
            Some(p) => layout::screen_rects(&mons, p, &shapes),
            None => rects.clone(),
        };
        if let Some(s) = shown_screens.get(shown_i) {
            let anchor = match &s.of {
                Of::Server => Some(layout::target(&mons, s.placement.server_monitor)),
                Of::Client(name) => {
                    layout::index_of(shown_screens, name).and_then(|k| shown_rects[k])
                }
            };
            if let Some(t) = anchor.map(to_screen) {
                let t = t.shrink(1.5);
                let width = if preview.is_some() { 5.0 } else { 3.5 };
                for part in shown_parts.get(shown_i).into_iter().flatten() {
                    let (a, b) = match part.side {
                        Side::Left => (t.left_top(), t.left_bottom()),
                        Side::Right => (t.right_top(), t.right_bottom()),
                        Side::Top => (t.left_top(), t.right_top()),
                        Side::Bottom => (t.left_bottom(), t.right_bottom()),
                    };
                    painter.line_segment([a, b], egui::Stroke::new(width, g.picked));
                }
            }
        }
        let ghosts: Vec<Rect> = match (&preview, dragged) {
            (Some(_), Some(d)) => shown_parts
                .get(d)
                .into_iter()
                .flatten()
                .map(|p| p.rect)
                .collect(),
            _ => Vec::new(),
        };
        for at in ghosts {
            let ghost = to_screen(at).shrink(1.5);
            painter.rect_filled(ghost, BOX_ROUNDING, g.picked.gamma_multiply(0.18));
            let pts = [
                ghost.left_top(),
                ghost.right_top(),
                ghost.right_bottom(),
                ghost.left_bottom(),
                ghost.left_top(),
            ];
            let dash = egui::Stroke::new(1.5, g.picked);
            painter.extend(egui::Shape::dashed_line(&pts, dash, 6.0, 4.0));
        }
        self.canvas.screen_boxes.clear();
        self.canvas.screen_names.clear();
        self.canvas.screen_labels.clear();
        self.canvas.plates.clear();
        // What the names and stands of the plates drawn so far take, and the
        // button.
        let mut strips = Vec::new();
        if !big {
            strips.push(Self::big_button_at(canvas));
        }
        let others = boxes.clone();
        for (i, k, placed) in boxes {
            let follows = dragged.is_some_and(|d| layout::hangs_off(&screens, i, d));
            let shown = if follows {
                placed.translate(moved)
            } else {
                placed
            };
            let selected = i == self.selected;
            let name = &screens[i].name;
            let part = parts[i][k];
            // Drawn with the monitors of a client not connected now: faded.
            let offline = self.offline.contains(&i);
            let each: Vec<(egui::Rect, Option<OneOf>)> =
                match (part.area, layout::shape_of(&screens, i, &shapes)) {
                    (Some(area), Some(shape)) => monitors_in(shown, area, shape)
                        .into_iter()
                        .map(|(r, m)| (r, Some(m)))
                        .collect(),
                    _ => vec![(shown, None)],
                };
            let font = egui::FontId::proportional(13.0 * zoom);
            let ink = visuals.text_color();
            let said = if offline {
                format!("{name} \u{b7} {}", T::NotConnected.text(lang))
            } else {
                name.clone()
            };
            let wide = painter.layout_no_wrap(said.clone(), font.clone(), ink);
            let room = egui::vec2(wide.size().x + 14.0, PLATE_NAME * zoom);
            let on = plate(shown, part.side, room, |r| {
                let r = r.shrink(1.0);
                let meets = |o: egui::Rect| o.shrink(1.0).intersects(r);
                canvas.contains_rect(r)
                    && !strips.iter().any(|s| s.intersects(r))
                    && !mons.iter().any(|m| meets(to_screen(*m)))
                    && !others
                        .iter()
                        .any(|(j, l, o)| (*j, *l) != (i, k) && meets(*o))
            });
            strips.extend(on.name);
            strips.extend(on.feet);
            let mut back = plate_shapes(on.all, selected, &g);
            if let Some(strip) = on.name {
                let size = strip.size() + egui::vec2(0.0, 6.0);
                let (said, font) = fitting_text(&painter, &said, size, &font);
                self.canvas.screen_names.push((i, said.clone()));
                let galley = painter.layout_no_wrap(said, font, ink);
                let at = strip.center() - galley.size() / 2.0;
                back.push(egui::Shape::galley(at, galley, ink));
            }
            let feet = each.iter().map(|(r, _)| monitor_stand(r.shrink(2.5), &g));
            // One that is being moved goes over the others.
            if follows {
                painter.extend(back);
                painter.extend(feet);
            } else {
                plates.extend(back);
                stands.extend(feet);
            }
            for (r, _) in &each {
                painter.add(shadow.as_shape(r.shrink(2.5), BOX_ROUNDING));
            }
            for (at, (r, m)) in each.into_iter().enumerate() {
                let screen = paint_monitor(&painter, r.shrink(2.5), g.client_screen, &g);
                let (color, weak) = if offline {
                    painter.rect_filled(screen, 2, g.desk.0.gamma_multiply(0.6));
                    (
                        egui::Color32::WHITE.gamma_multiply(0.7),
                        g.screen_weak_text.gamma_multiply(0.8),
                    )
                } else {
                    (egui::Color32::WHITE, g.screen_weak_text)
                };
                let fits = |text: &str| {
                    let (cut, f) = fitting_text(&painter, text, screen.size(), &font);
                    (cut == text).then_some(f.size)
                };
                let named = on.name.is_none().then_some(name.as_str());
                let (title, mut lines) = monitor_label(m, named, at == 0, lang, fits);
                // Said before the size, which goes first where there is no
                // room.
                if offline && named.is_some() {
                    lines.insert(0, T::NotConnected.text(lang).to_string());
                }
                box_label(&painter, screen, zoom, &title, &lines, color, weak);
                self.canvas.screen_labels.push((i, title, lines));
            }
            self.canvas.plates.push((i, k, on.all));
            self.canvas.screen_boxes.push((i, shown));
        }
        painter.set(plates_at, egui::Shape::Vec(plates));
        painter.set(stands_at, egui::Shape::Vec(stands));
        if !big {
            self.big_button(ui, canvas);
        }
        if desk_resp.secondary_clicked() {
            open_menu(&mut self.canvas.menu, MenuOn::Desk, String::new());
        }
        shown |= canvas_menu(&desk_resp, |ui| {
            self.add_menu(ui, MenuOn::Desk, &mons, &shapes);
        });
        self.canvas.menu_shown = shown;
        let lost: Vec<&str> = screens
            .iter()
            .zip(&rects)
            .filter(|(_, r)| r.is_none())
            .map(|(s, _)| s.name.as_str())
            .collect();
        if !lost.is_empty() {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!("{}: {}", T::Unplaced.text(lang), lost.join(", ")),
            );
        }
    }

    /// The right-click menu of client screen `i`: where to split it (next
    /// to the server), then its name, the side it is on, the monitor it is
    /// next to, and removing it.
    fn screen_menu(
        &mut self,
        ui: &mut egui::Ui,
        i: usize,
        mons: &[Rect],
        screens: &[Screen],
        shapes: &layout::Shapes,
    ) {
        let lang = self.lang;
        self.canvas.menu_layers.push(ui.layer_id());
        menu_look(ui);
        let Some(s) = screens.get(i).cloned() else {
            return;
        };
        if s.of == Of::Server {
            let (choices, why) = split_choices(mons, screens, i, shapes, lang);
            let now = split_now(&s.placement);
            if choices.len() > 1 {
                // Many places scroll, so that the entries under them stay
                // in the window.
                let room = ui.ctx().content_rect().height() - MENU_REST_H;
                egui::ScrollArea::vertical()
                    .max_height(room.clamp(MENU_REST_H / 2.0, MENU_SPLITS_H))
                    .show(ui, |ui| {
                        let opened = ui.is_sizing_pass();
                        for c in &choices {
                            let on = now == c.to;
                            let entry = egui::Button::selectable(on, c.label.as_str());
                            let entry = ui.add_enabled(!c.blocked, entry);
                            if opened && on {
                                entry.scroll_to_me(Some(egui::Align::Center));
                            }
                            if entry.clicked() {
                                if let Some(x) = self.form.screens.get_mut(i) {
                                    x.placement = split_to(x.placement, c.to);
                                }
                                ui.close();
                            }
                        }
                    });
            }
            if let Some(why) = why {
                ui.add_enabled(false, egui::Button::selectable(false, why));
            }
            ui.separator();
        }
        self.menu_name(
            ui,
            MenuOn::Screen(i),
            &s.name,
            (T::Rename, T::RenameDone),
            |app, typed| layout::rename(&mut app.form.screens, i, &typed),
        );
        ui.separator();
        ui.menu_button(T::AttachSide.text(lang), |ui| {
            self.canvas.menu_layers.push(ui.layer_id());
            menu_look(ui);
            for side in layout::SIDES {
                let open = match s.placement.server_monitor {
                    Some(n) if s.of == Of::Server && n < mons.len() => {
                        layout::open_side(mons, n, side)
                    }
                    _ => true,
                };
                let now = s.placement.side == side;
                if open && ui.selectable_label(now, side_label(side, lang)).clicked() {
                    if let Some(x) = self.form.screens.get_mut(i)
                        && !now
                    {
                        let p = x.placement;
                        let same_way = layout::split_sides(p.side) == layout::split_sides(side);
                        x.placement = Placement {
                            side,
                            offset: 0,
                            split: p.split.filter(|_| same_way),
                            ..p
                        };
                    }
                    ui.close();
                }
            }
        });
        if self.monitors.len() > 1 {
            let monitors = self.monitors.clone();
            ui.menu_button(T::NextToMonitor.text(lang), |ui| {
                self.canvas.menu_layers.push(ui.layer_id());
                menu_look(ui);
                let items = std::iter::once(None).chain((0..monitors.len()).map(Some));
                for n in items {
                    let label = match n {
                        None => T::WholeDesktop.text(lang).to_string(),
                        Some(k) => {
                            let name = T::Monitor.text(lang).replace("{n}", &(k + 1).to_string());
                            match monitors[k].primary {
                                true => format!("{name} ({})", T::Primary.text(lang)),
                                false => name,
                            }
                        }
                    };
                    let now = s.of == Of::Server && s.placement.server_monitor == n;
                    if ui.selectable_label(now, label).clicked() {
                        if let Some(x) = self.form.screens.get_mut(i)
                            && !now
                        {
                            let p = match x.of {
                                Of::Server => x.placement,
                                Of::Client(_) => Placement {
                                    split: None,
                                    ..x.placement
                                },
                            };
                            x.of = Of::Server;
                            x.placement = layout::on_monitor(mons, p, n);
                        }
                        ui.close();
                    }
                }
            });
        }
        ui.separator();
        if ui.button(T::Remove.text(lang)).clicked() {
            layout::remove(&mut self.form.screens, i);
            self.selected = self.selected.min(self.form.screens.len().saturating_sub(1));
            self.canvas.menu = None;
            ui.close();
        }
    }

    /// The right-click menu of a monitor of this computer, or of the layout
    /// box where nothing is: a client added by name next to that monitor,
    /// or next to the server, where it comes closest to where the menu was
    /// opened.
    fn add_menu(&mut self, ui: &mut egui::Ui, on: MenuOn, mons: &[Rect], shapes: &layout::Shapes) {
        self.canvas.menu_layers.push(ui.layer_id());
        menu_look(ui);
        let title = match on {
            MenuOn::Monitor(_) => T::AddNextToThis,
            _ => T::AddClient,
        };
        let only = match on {
            MenuOn::Monitor(n) => Some(n),
            _ => None,
        };
        let at = self
            .canvas
            .menu
            .as_ref()
            .filter(|m| m.on == on)
            .map_or_else(
                || {
                    let d = layout::desk(mons);
                    ((d.left + d.right) / 2, (d.top + d.bottom) / 2)
                },
                |m| m.at,
            );
        self.menu_name(ui, on, "", (title, T::Add), |app, typed| {
            let name = layout::check_name(&app.form.screens, &typed)?;
            layout::add_near(mons, &mut app.form.screens, name, at, only, shapes);
            app.selected = app.form.screens.len() - 1;
            Ok(())
        });
    }

    /// A name typed in the menu open on `on` (`name` at first), under the
    /// title of `words`, beside its button: that or Enter gives it to
    /// `done`, and the menu closes once it takes it, else says why not.
    fn menu_name(
        &mut self,
        ui: &mut egui::Ui,
        on: MenuOn,
        name: &str,
        (title, button): (T, T),
        done: impl FnOnce(&mut Self, String) -> Result<(), layout::NameError>,
    ) {
        let lang = self.lang;
        if self.canvas.menu.as_ref().is_none_or(|m| m.on != on) {
            self.canvas.menu = Some(CanvasMenu {
                on,
                at: (0, 0),
                name: name.to_string(),
                error: None,
                focus: false,
            });
        }
        let Some(menu) = self.canvas.menu.as_mut() else {
            return;
        };
        ui.horizontal(|ui| {
            ui.add_space(MENU_PAD.x);
            ui.label(egui::RichText::new(title.text(lang)).weak());
        });
        let mut go = false;
        ui.horizontal(|ui| {
            ui.add_space(MENU_PAD.x - 4.0);
            let edit = egui::TextEdit::singleline(&mut menu.name)
                .hint_text(T::NewName.text(lang))
                .desired_width(MENU_FIELD_W);
            let r = ui.add(edit);
            if std::mem::take(&mut menu.focus) {
                r.request_focus();
            }
            go |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            go |= ui.button(button.text(lang)).clicked();
        });
        if let Some(e) = &menu.error {
            ui.horizontal(|ui| {
                ui.add_space(MENU_PAD.x);
                ui.colored_label(ui.visuals().error_fg_color, name_error_text(e, lang));
            });
        }
        if go {
            let typed = menu.name.clone();
            match done(self, typed) {
                Ok(()) => {
                    self.canvas.menu = None;
                    ui.close();
                }
                Err(e) => {
                    if let Some(m) = self.canvas.menu.as_mut() {
                        m.error = Some(e);
                    }
                }
            }
        }
    }

    /// `secret` with the fingerprint of this computer's server key, which
    /// is made beside the settings file the first time.
    fn pairing_of_this_server(&self, secret: &str) -> Result<String, FormError> {
        let id = config::server_identity(self.path.as_deref())?;
        Ok(config::with_key(secret, &id.fingerprint()))
    }

    /// Installs release `r` now, or with `going` file copies in progress
    /// asks first: the running one starts again with it.
    fn choose_update(&mut self, r: crate::update::Release, going: usize, ctx: &egui::Context) {
        match going {
            0 => install_update(&self.update, ctx, r, &self.update_helper_note, self.lang),
            n => {
                self.asking_update = Some(r);
                self.asking = Some((Ask::Update, n));
            }
        }
    }

    /// Says what install, uninstall, starting Floe or the input helper did
    /// (`text`) over the window, and in its card too while it `failed`.
    fn report(&mut self, text: String, failed: bool) {
        self.install_note = failed.then(|| text.clone());
        self.toast = Some(Toast {
            text,
            failed,
            at: Instant::now(),
        });
    }

    /// Runs `job` on a thread of its own, one at a time; what it did is
    /// taken by [`Self::end_job`].
    fn start_job(&mut self, ctx: &egui::Context, job: impl FnOnce() -> Did + Send + 'static) {
        if self.job.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        let started = std::thread::Builder::new()
            .name("install".into())
            .spawn(move || {
                let _ = tx.send(job());
                ctx.request_repaint();
            });
        match started {
            Ok(_) => self.job = Some(rx),
            Err(e) => eprintln!("floe: cannot start a thread to install with: {e}"),
        }
    }

    /// Takes what [`Self::job`] did, once it is done, and then closes the
    /// window if it was closed meanwhile.
    fn end_job(&mut self, ctx: &egui::Context) {
        use std::sync::mpsc::TryRecvError;
        let did = match self.job.as_ref().map(|j| j.try_recv()) {
            None | Some(Err(TryRecvError::Empty)) => return,
            Some(Ok(did)) => Some(did),
            // It broke off: what is there now is looked at all the same.
            Some(Err(TryRecvError::Disconnected)) => None,
        };
        self.job_done(did);
        if std::mem::take(&mut self.close_after_job) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// [`Self::end_job`] once the window is gone for good, waiting for it.
    fn wait_for_job(&mut self) {
        if let Some(job) = &self.job {
            let did = job.recv().ok();
            self.job_done(did);
        }
    }

    fn job_done(&mut self, did: Option<Did>) {
        self.job = None;
        let lang = self.lang;
        match did {
            Some(Did::Installed(note, failed)) => self.report(note, failed),
            Some(Did::Uninstalled(Ok(()))) => {
                self.report(T::UninstallDone.text(lang).to_string(), false)
            }
            Some(Did::Uninstalled(Err(e))) => self.report(
                E::UninstallFailed.fill(lang, &crate::error_text::install(&e, lang), ""),
                true,
            ),
            Some(Did::HelperOn { was_on, said }) => match said {
                Ok(()) => self.report(T::InstallDone.text(lang).to_string(), false),
                // Off and declined: the line under the checkbox says so.
                Err(crate::service::Problem::Declined) if !was_on => self.install_note = None,
                Err(p) => self.report(helper_problem(&p, lang), true),
            },
            Some(Did::HelperOff { was_on, said }) => match said {
                Ok(()) => self.helper_is_off(was_on),
                Err(p) => self.report(helper_problem(&p, lang), true),
            },
            Some(Did::HelperGiven(Some(Ok(())))) => {
                self.around.helper.stale = false;
                self.report(T::Saved.text(lang).to_string(), false)
            }
            Some(Did::HelperGiven(Some(Err(p)))) => self.report(helper_problem(&p, lang), true),
            Some(Did::HelperGiven(None)) | None => {}
        }
        self.autostart = crate::install::autostart_enabled();
        self.looks += 1;
    }

    /// Installs as the role on the form; the first time, the input
    /// helper too, as the settings want it unless they say off.
    fn install_now(&mut self, ctx: &egui::Context) {
        let lang = self.lang;
        let role = match self.form.role {
            Role::Server => "server",
            Role::Client => "client",
        };
        let first = !crate::install::installed();
        // The port and role on the form are what install uses. Installed
        // already, the running one quits all the same, as was asked.
        if self.can_save() {
            self.changed_at = None;
            self.cut_ok = !first;
            self.save();
            self.cut_ok = false;
        }
        self.start_job(ctx, move || {
            let (note, failed) = install_as(role, first, lang);
            Did::Installed(note, failed)
        });
    }

    fn uninstall_now(&mut self, ctx: &egui::Context) {
        self.start_job(ctx, || {
            Did::Uninstalled(crate::install::run_uninstall(false))
        });
    }

    /// Turns the input helper on (UAC), as the settings then want it.
    /// `was_on`: it was on already, so this installs it again.
    fn helper_on(&mut self, ctx: &egui::Context, was_on: bool) {
        self.form.secure_desktop = true;
        // The settings on the form are what the helper is given.
        if self.can_save() {
            self.changed_at = None;
            self.save();
        }
        self.helper_due = None;
        self.start_job(ctx, move || Did::HelperOn {
            was_on,
            said: crate::service::turn_on(),
        });
    }

    /// Turns the input helper off (UAC when it is on), and then the
    /// settings say off ([`Self::helper_is_off`]); still on when that did
    /// not go.
    fn helper_off(&mut self, ctx: &egui::Context, was_on: bool) {
        self.start_job(ctx, move || Did::HelperOff {
            was_on,
            said: crate::service::turn_off(),
        });
    }

    /// The input helper was turned off: the settings say so too.
    fn helper_is_off(&mut self, was_on: bool) {
        self.form.secure_desktop = false;
        if self.changed_at.is_some() {
            // Saved with what was typed meanwhile, once that settled.
            self.changed_at = Some(Instant::now());
        } else if self.can_save() {
            self.save();
        }
        if was_on {
            self.report(T::UninstallDone.text(self.lang).to_string(), false);
        } else {
            self.install_note = None;
        }
    }

    /// What the notice over the window says, whether it is an error, and how
    /// strongly it shows: "Saved" for a moment after a save, then fading
    /// out; why a save failed while that stands (until a save goes through
    /// or the form is edited, which saves again).
    fn notice(&self) -> Option<(String, bool, f32)> {
        if self.failed.is_some()
            && let Some(e) = &self.error
        {
            return Some((e.text(self.lang), true, 1.0));
        }
        let at = self.saved_at?;
        let shown = saved_opacity(at.elapsed());
        (self.form == self.loaded && shown > 0.0)
            .then(|| (T::Saved.text(self.lang).to_string(), false, shown))
    }

    /// [`Self::notice`] and the [`Toast`] of what install or the input
    /// helper did, as they show now: each with whether it is an error, how
    /// strongly it shows, and when it came and how long it stays where it
    /// fades out. A save that failed comes first, then the newest first.
    fn notices(&self) -> Vec<(String, bool, f32, Option<(Instant, Duration)>)> {
        let mut shown = Vec::new();
        if let Some((text, error, o)) = self.notice() {
            let timed = self.saved_at.filter(|_| !error).map(|at| (at, SAVED_SHOWN));
            shown.push((text, error, o, timed));
        }
        if let Some(t) = &self.toast
            && t.opacity() > 0.0
        {
            let timed = Some((t.at, t.shown_for()));
            shown.push((t.text.clone(), t.failed, t.opacity(), timed));
        }
        shown.sort_by(|a, b| {
            let (a, b) = (a.3.map(|(at, _)| at), b.3.map(|(at, _)| at));
            a.is_some().cmp(&b.is_some()).then(b.cmp(&a))
        });
        shown
    }

    /// Shows [`Self::notices`] at the top of the window, over the form
    /// wherever it is scrolled to.
    fn draw_notice(&self, ctx: &egui::Context) {
        let shown = self.notices();
        if shown.is_empty() {
            return;
        }
        let next = shown
            .iter()
            .filter_map(|(.., timed)| *timed)
            .map(|(at, stay)| match stay.saturating_sub(at.elapsed()) {
                left if left.is_zero() => Duration::from_millis(30),
                left => left,
            })
            .min();
        if let Some(next) = next {
            ctx.request_repaint_after(next);
        }
        let width = (ctx.content_rect().width() - 60.0).clamp(120.0, 520.0);
        egui::Area::new(egui::Id::NULL.with("floe-save-notice"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_TOP, [0.0, 12.0])
            .interactable(false)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                for (text, failed, o, _) in &shown {
                    ui.scope(|ui| {
                        ui.multiply_opacity(*o);
                        toast(ui, text, *failed, width);
                    });
                }
            });
    }

    /// While the file changed outside this window and the form has changes
    /// not saved ([`Self::outside`]), says so over the tabs and asks which to
    /// keep.
    fn draw_outside(&mut self, ui: &mut egui::Ui) {
        if !self.outside || self.job.is_some() {
            return;
        }
        let t = |k: T| k.text(self.lang);
        let (mut load, mut keep) = (false, false);
        glass::card(ui, |ui| {
            ui.add_space(8.0);
            let text = egui::RichText::new(t(T::FileChanged)).color(ui.visuals().warn_fg_color);
            ui.add(egui::Label::new(text).wrap());
            ui.add_space(4.0);
            chip_row(ui, |ui| {
                load = glass::button(ui, t(T::LoadFile), false).clicked();
                keep = glass::button(ui, t(T::KeepMine), false).clicked();
            });
            ui.add_space(6.0);
        });
        ui.add_space(CARD_GAP);
        if load {
            self.reload();
        } else if keep {
            self.keep_mine();
        }
    }

    /// Forgets what the rows below the layout said of the screens of the
    /// profile left, and the profile's name field.
    fn left_profile(&mut self) {
        self.selected = 0;
        self.drag = None;
        self.renaming = None;
        self.rename_error = None;
        self.name_error = None;
        self.profile_edit = None;
        self.profile_error = None;
    }

    /// Asks before what would cut off the file copies going
    /// ([`Self::asking`]), and does it or not as answered.
    fn draw_asking(&mut self, ctx: &egui::Context) {
        let Some((ask, n)) = self.asking else {
            return;
        };
        // The answer saves the settings.
        if self.job.is_some() && matches!(ask, Ask::Role | Ask::Apply) {
            return;
        }
        let lang = self.lang;
        let (question, yes) = match ask {
            Ask::Role => (T::AskRole.text(lang).to_string(), T::Change),
            Ask::Apply => (T::AskApply.text(lang).to_string(), T::ApplyNow),
            Ask::InstallAgain => (T::AskInstallAgain.text(lang).to_string(), T::InstallAgain),
            Ask::Uninstall => (T::AskUninstall.text(lang).to_string(), T::Uninstall),
            Ask::RemoveProfile => (
                T::AskRemoveProfile
                    .text(lang)
                    .replace("{name}", &profile_label(&self.form.profile, lang)),
                T::Remove,
            ),
            Ask::Update => (T::AskUpdate.text(lang).to_string(), T::Update),
        };
        let Some(go) = ask_cut(ctx, lang, n, &question, yes.text(lang)) else {
            return;
        };
        self.asking = None;
        match (ask, go) {
            (Ask::Role | Ask::Apply, true) => {
                self.cut_ok = true;
                let saved = self.save();
                self.cut_ok = false;
                if saved {
                    self.changed_at = None;
                    self.start_when_ready();
                }
            }
            // Back to the role that runs: nothing is left to save.
            (Ask::Role, false) => self.form.role = self.loaded.role,
            (Ask::InstallAgain, true) => self.install_now(ctx),
            (Ask::Uninstall, true) => self.uninstall_now(ctx),
            (Ask::RemoveProfile, true) => {
                self.form.remove_profile();
                self.left_profile();
            }
            (Ask::Update, true) => {
                if let Some(r) = self.asking_update.take() {
                    install_update(&self.update, ctx, r, &self.update_helper_note, lang);
                }
            }
            (Ask::Update, false) => self.asking_update = None,
            (_, false) => {}
        }
    }
}

/// Lays out the whole window in `ui`.
pub fn layout(app: &mut SettingsApp, ui: &mut egui::Ui) {
    if !app.styled {
        style(ui.ctx());
        app.styled = true;
        ui.ctx().request_repaint();
    }
    let ctx = ui.ctx().clone();
    if app.answering.is_none()
        && let Some(s) = &app.single
    {
        app.answering = s.answer_with(&ctx);
    }
    app.hear_keys(&ctx);
    app.end_job(&ctx);
    app.forget_stale_error();
    app.follow_language(&ctx);
    app.look_around(&ctx);
    follow_theme(&ctx, app.form.theme);
    app.read_monitors(&ctx);
    app.fit_role(&ctx);
    app.keys(&ctx);
    paint_back(ui);
    clear_panel(ui.style(), BESIDE_PANEL).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.add_space(4.0);
        let beside = egui::Margin::symmetric(BESIDE_BAR, 0);
        egui::Frame::new().inner_margin(beside).show(ui, |ui| {
            app.draw_outside(ui);
            app.draw_mismatch(ui);
            app.draw_tabs(ui);
        });
        ui.add_space(4.0);
        // What is on the tab scrolls between the tabs and the foot, which
        // stay where they are.
        let tab = app.tab();
        let room = (ui.available_height() - app.foot_h).max(60.0);
        egui::ScrollArea::both()
            .id_salt(("tab", tab as u8))
            .max_height(room)
            .min_scrolled_height(room)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                beside_bar(ui, |ui| {
                    ui.add_space(4.0);
                    app.draw_tab(ui);
                });
            });
        let foot = egui::Frame::new().inner_margin(beside).show(ui, |ui| {
            ui.add_space(6.0);
            app.draw_foot(ui);
            ui.add_space(4.0);
        });
        let h = foot.response.rect.height();
        if (h - app.foot_h).abs() > 0.5 {
            app.foot_h = h;
            ctx.request_discard("the foot of the window has another height");
            ctx.request_repaint();
        }
    });
    app.show_big(&ctx);
    app.save_when_settled(&ctx);
    app.draw_notice(&ctx);
    app.draw_asking(&ctx);
    app.esc_taken |= egui::Popup::is_any_open(&ctx);
    app.mend_helper(&ctx);
    app.save_before_close(&ctx);
}

impl eframe::App for SettingsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        layout(self, ui);
    }
}

/// The size of the window, the same on every tab: what a tab shows more of
/// scrolls.
pub const WINDOW_SIZE: [f32; 2] = [680.0, 680.0];
/// A client has no screens to lay out: a shorter window.
pub const CLIENT_WINDOW_SIZE: [f32; 2] = [680.0, 600.0];
/// How long a change rests before it is saved.
const SETTLE: Duration = Duration::from_millis(1500);

/// How long nothing changed before a change is saved while a text field
/// has the keyboard or a list is open: longer than [`SETTLE`], so a pause
/// in the middle of typing an address does not run the client with half
/// of it.
const SETTLE_TYPING: Duration = Duration::from_millis(2500);

/// Whether a change made `elapsed` ago is saved now, `typing` telling
/// whether a text field has the keyboard or a list is open.
fn settled(elapsed: Duration, typing: bool) -> bool {
    elapsed >= if typing { SETTLE_TYPING } else { SETTLE }
}

/// The tallest the settings window gets, as a share of its monitor's height
/// in points (the resolution over the display scale): what does not fit
/// scrolls, rather than the window filling the screen.
const FIT_SHARE: f32 = 0.8;
/// Room below a window for a task bar or panel.
const BOTTOM_ROOM: f32 = 80.0;

/// The tallest the settings window gets on a monitor `monitor_h` points
/// high.
fn tallest(monitor_h: f32) -> f32 {
    monitor_h * FIT_SHARE
}
/// How far from the top of the monitor a window too tall for where it was
/// is put.
const TOP_GAP: f32 = 40.0;
/// How many times the size of the monitor is waited for.
const MONITOR_WAITS: u32 = 40;

/// Where a window with its top at `top` goes to be `h` high on a monitor
/// `monitor_h` high: up to [`TOP_GAP`] when its bottom would come within
/// [`BOTTOM_ROOM`] of the monitor's, else it stays.
fn top_to_fit(top: f32, h: f32, monitor_h: f32) -> Option<f32> {
    (top + h + BOTTOM_ROOM > monitor_h).then_some(TOP_GAP)
}

/// The window size for `role`.
pub fn window_size(role: Role) -> [f32; 2] {
    match role {
        Role::Server => WINDOW_SIZE,
        Role::Client => CLIENT_WINDOW_SIZE,
    }
}

/// Room beside the settings window, on a monitor narrower than the window,
/// for a dock or panel.
const SIDE_ROOM: f32 = 80.0;

/// How wide the settings window for `role` is on a monitor `monitor_w`
/// points wide: as [`window_size`] says, or the monitor less [`SIDE_ROOM`]
/// when that is narrower. What is then too wide wraps or scrolls sideways.
fn widest(role: Role, monitor_w: f32) -> f32 {
    window_size(role)[0].min(monitor_w - SIDE_ROOM)
}

/// The size the settings window for `role` opens with, from `given`: the
/// size asked for, cut by eframe to the largest monitor. Where it was cut,
/// the monitor is that big, and the window opens as `fit_role` sizes it
/// there. The desktop places a window (clear of a dock or panel) at the size
/// it first shows with, and eframe shows it after its first frame, before
/// `fit_role` can size it.
fn opening_size(role: Role, given: egui::Vec2) -> egui::Vec2 {
    let [w, h] = window_size(role);
    egui::vec2(
        if given.x < w {
            widest(role, given.x)
        } else {
            given.x
        },
        if given.y < h {
            tallest(given.y)
        } else {
            given.y
        },
    )
}

/// The icon for the title bar and task bar.
fn window_icon() -> Option<egui::IconData> {
    let png = include_bytes!("../../assets/floe-256.png");
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()?
        .into_rgba8();
    Some(egui::IconData {
        width: image.width(),
        height: image.height(),
        rgba: image.into_raw(),
    })
}

pub fn native_options(role: Role) -> eframe::NativeOptions {
    let mut viewport = egui::ViewportBuilder::default()
        .with_app_id(APP_ID)
        .with_title(TITLE)
        .with_inner_size(window_size(role))
        // Sized by Floe to what it shows, within the screen, with a scroll
        // bar for the rest: not resized by hand (which stutters with OpenGL).
        .with_resizable(false);
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    eframe::NativeOptions {
        viewport,
        renderer: RENDERER,
        window_builder: Some(Box::new(move |b| match b.inner_size {
            Some(given) => b.with_inner_size(opening_size(role, given)),
            None => b,
        })),
        ..Default::default()
    }
}

/// Whether to open the window through X11 instead of Wayland: on GNOME, which
/// does not frame Wayland windows, when an X server (Xwayland) is there.
pub fn prefer_x11(desktop: Option<&str>, x11: bool) -> bool {
    x11 && desktop.is_some_and(|d| d.split(':').any(|p| p.eq_ignore_ascii_case("gnome")))
}

/// Draws the window in `theme` from the next frame on, when it is not so
/// already.
fn follow_theme(ctx: &egui::Context, theme: Theme) {
    let want = theme.preference();
    if ctx.options(|o| o.theme_preference) != want {
        ctx.set_theme(want);
    }
}

/// Takes the light or dark setting of the desktop from the XDG desktop portal.
/// The window keeps egui's `ThemePreference::System`, which through X11 (and so
/// Xwayland on GNOME) gets no theme and uses the fallback; this sets that
/// fallback, now and on every change.
#[cfg(target_os = "linux")]
mod system_theme {
    use eframe::egui;
    use proto::bus::{Connection, Proxy};
    use zbus::{OwnedVariant, Variant};

    const PORTAL: &str = "org.freedesktop.portal.Desktop";
    const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
    const SETTINGS: &str = "org.freedesktop.portal.Settings";
    const APPEARANCE: &str = "org.freedesktop.appearance";
    const COLOR_SCHEME: &str = "color-scheme";

    /// Starts a thread that keeps the fallback theme of `ctx` on the desktop's
    /// setting. Without a portal nothing changes.
    pub fn follow(ctx: egui::Context) {
        let _ = std::thread::Builder::new()
            .name("theme".into())
            .spawn(move || {
                let _ = watch(&ctx);
            });
    }

    fn watch(ctx: &egui::Context) -> zbus::Result<()> {
        let conn = Connection::session()?;
        let portal = Proxy::new(&conn, PORTAL, PORTAL_PATH, SETTINGS)?;
        let changes = portal.receive_signal("SettingChanged")?;
        let now: zbus::Result<OwnedVariant> = portal.call("ReadOne", &(APPEARANCE, COLOR_SCHEME));
        let now = match now {
            Ok(v) => v,
            Err(_) => portal.call("Read", &(APPEARANCE, COLOR_SCHEME))?,
        };
        set(ctx, &now);
        for m in changes {
            let Ok((namespace, key, value)) =
                m.body().deserialize::<(String, String, OwnedVariant)>()
            else {
                continue;
            };
            if namespace == APPEARANCE && key == COLOR_SCHEME {
                set(ctx, &value);
            }
        }
        Ok(())
    }

    fn set(ctx: &egui::Context, value: &Variant<'_>) {
        if let Some(theme) = color_scheme(value).and_then(super::theme_of_color_scheme) {
            ctx.options_mut(|o| o.fallback_theme = theme);
            ctx.request_repaint();
        }
    }

    /// The number in `value`; `Read` wraps it in one more variant.
    fn color_scheme(value: &Variant<'_>) -> Option<u32> {
        match value {
            Variant::U32(n) => Some(*n),
            Variant::Variant(inner) => color_scheme(inner),
            _ => None,
        }
    }
}

/// The theme for the portal's `color-scheme`: 1 prefers dark; 2 prefers light,
/// and 0 (no preference) is what GNOME sends for its light default.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn theme_of_color_scheme(n: u32) -> Option<egui::Theme> {
    match n {
        1 => Some(egui::Theme::Dark),
        0 | 2 => Some(egui::Theme::Light),
        _ => None,
    }
}

/// The Floe icon, `size` points wide.
fn floe_icon(ui: &mut egui::Ui, size: f32) {
    let id = egui::Id::NULL.with("floe-header-icon");
    let tex = ui.ctx().data_mut(|d| d.get_temp::<egui::TextureHandle>(id));
    let tex = tex.or_else(|| {
        let png = include_bytes!("../../assets/floe-256.png");
        let img = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?;
        let rgba = img.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        let t = ui
            .ctx()
            .load_texture("floe-icon", color, egui::TextureOptions::LINEAR);
        ui.ctx().data_mut(|d| d.insert_temp(id, t.clone()));
        Some(t)
    });
    if let Some(t) = &tex {
        ui.add(egui::Image::new(t).fit_to_exact_size(egui::vec2(size, size)));
    }
}

/// The Floe icon and name, centred at the top of the info window, and the
/// line under them in `lang`.
fn header(ui: &mut egui::Ui, lang: Lang) {
    // As at the top of the README: the icon large, the name and the line
    // under it.
    ui.vertical_centered(|ui| {
        ui.add_space(8.0);
        floe_icon(ui, 128.0);
        ui.label(egui::RichText::new("Floe").size(30.0).strong());
        ui.label(egui::RichText::new(T::Tagline.text(lang)).weak());
        ui.add_space(8.0);
    });
}

/// A text field with a right-click menu: cut, copy and paste, through the
/// system clipboard, on the field's selection. `password` hides the text and,
/// as with egui's own shortcuts, keeps it off the clipboard.
fn text_menu(
    ui: &mut egui::Ui,
    edit: egui::TextEdit<'_>,
    password: bool,
    [cut, copy, paste]: [&str; 3],
) -> egui::Response {
    let ctx = ui.ctx().clone();
    let (right_down, right_pressed, other_down) = ctx.input(|i| {
        let p = &i.pointer;
        (
            p.secondary_down() || p.secondary_pressed(),
            p.secondary_pressed(),
            p.primary_down() || p.middle_down(),
        )
    });
    // The field a right press is held on. Held long or moved, the press
    // becomes a drag, which egui would carry the cursor along with frame
    // after frame: the drag is called off before the field sees it.
    let held = egui::Id::NULL.with("text-field-under-right-press");
    if !right_down {
        ctx.data_mut(|d| d.remove::<egui::Id>(held));
    } else if !right_pressed
        && let Some(id) = ctx.data(|d| d.get_temp::<egui::Id>(held))
        && ctx.is_being_dragged(id)
    {
        ctx.stop_dragging();
    }
    // A field is ringed in the accent while it has the focus.
    let others = ui.style().clone();
    let k = look_of(ui);
    let w = &mut ui.style_mut().visuals.widgets;
    w.inactive.bg_stroke = egui::Stroke::new(1.0, k.border_strong);
    w.hovered.bg_stroke = egui::Stroke::new(1.0, k.accent);
    let (out, text) = edit.password(password).show_returning_text(ui);
    ui.set_style(others);
    let mut r = out.response.response;
    if r.has_focus() {
        ui.painter().rect_stroke(
            r.rect,
            PILL,
            egui::Stroke::new(2.0, k.accent_ring),
            egui::StrokeKind::Outside,
        );
    }
    let composing = ime_composing(&r);
    // The selection the menu acts on. A right press makes egui put the
    // cursor at the pointer, and a click on the menu takes the focus, which
    // drops the selection before the menu's code runs.
    let kept = r.id.with("selection-before-right-click");
    let now = out.state.cursor.char_range();
    if right_down {
        let before = ctx
            .data(|d| d.get_temp::<Option<egui::text::CCursorRange>>(kept))
            .flatten();
        let ours = (r.is_pointer_button_down_on() || r.secondary_clicked())
            && !other_down
            && !composing
            && !r.changed();
        if ours && right_pressed {
            ctx.data_mut(|d| d.insert_temp(held, r.id));
        }
        if ours
            && let Some(before) = before
            && now != Some(before)
        {
            let mut state = out.state.clone();
            state.cursor.set_char_range(Some(before));
            state.store(&ctx, r.id);
            // Run the pass again, so the moved cursor is never painted;
            // only as the button goes down, as egui warns of a pass run
            // again frame after frame.
            if right_pressed {
                ctx.request_discard("keep a text field's selection under a right click");
            }
        }
    } else if r.has_focus() || !r.context_menu_opened() {
        ctx.data_mut(|d| d.insert_temp(kept, now));
    }

    let mut picked = None;
    r.context_menu(|ui| {
        for (label, action) in [
            (cut, MenuAction::Cut),
            (copy, MenuAction::Copy),
            (paste, MenuAction::Paste),
        ] {
            if ui.button(label).clicked() {
                picked = Some(action);
                ui.close();
            }
        }
    });
    let Some(action) = picked else {
        return r;
    };
    let range = ctx
        .data(|d| d.get_temp::<Option<egui::text::CCursorRange>>(kept))
        .flatten()
        .unwrap_or_default();
    let mut cursor = range;
    match action {
        MenuAction::Copy => {
            if let Some(s) = selection_text(text.as_str(), range)
                && !password
            {
                ctx.copy_text(s);
            }
        }
        MenuAction::Cut => {
            if let Some(s) = selection_text(text.as_str(), range) {
                if !password {
                    ctx.copy_text(s);
                }
                let (rest, at) = cut_selection(text.as_str(), range);
                text.replace_with(&rest);
                cursor = egui::text::CCursorRange::one(egui::text::CCursor::new(at));
                r.mark_changed();
            }
        }
        MenuAction::Paste => {
            // egui cannot read the clipboard: eframe reads it and hands it
            // to the focused field as a paste, onto the selection put back
            // below.
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
        }
    }
    let mut state = egui::TextEdit::load_state(&ctx, r.id).unwrap_or_default();
    state.cursor.set_char_range(Some(cursor));
    state.store(&ctx, r.id);
    ctx.data_mut(|d| d.insert_temp(kept, Some(cursor)));
    r.request_focus();
    r
}

/// What a text field's menu was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuAction {
    Cut,
    Copy,
    Paste,
}

/// Whether an input method is composing in the field of `r`, as its events
/// have said so far.
fn ime_composing(r: &egui::Response) -> bool {
    let key = r.id.with("ime-composing");
    let mut composing = r.ctx.data(|d| d.get_temp::<bool>(key)).unwrap_or(false);
    if r.has_focus() {
        r.ctx.input(|i| {
            for e in &i.events {
                match e {
                    egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                        composing = !text.is_empty();
                    }
                    egui::Event::Ime(egui::ImeEvent::Commit(_)) => composing = false,
                    _ => {}
                }
            }
        });
    } else {
        composing = false;
    }
    r.ctx.data_mut(|d| d.insert_temp(key, composing));
    composing
}

/// The characters of `text` in `range`, the order of its ends aside, or
/// `None` when it selects nothing.
fn selection_text(text: &str, range: egui::text::CCursorRange) -> Option<String> {
    let (from, to) = char_span(text, range);
    (from < to).then(|| text.chars().skip(from).take(to - from).collect())
}

/// `text` without the characters in `range`, and the character index the
/// cursor goes to: where they were.
fn cut_selection(text: &str, range: egui::text::CCursorRange) -> (String, usize) {
    let (from, to) = char_span(text, range);
    let rest = text
        .chars()
        .enumerate()
        .filter(|&(i, _)| i < from || i >= to)
        .map(|(_, c)| c)
        .collect();
    (rest, from)
}

/// The ends of `range` as character indices into `text`, the lower first,
/// no further than its end.
fn char_span(text: &str, range: egui::text::CCursorRange) -> (usize, usize) {
    let n = text.chars().count();
    let [a, b] = range.sorted_cursors();
    (a.index.0.min(n), b.index.0.min(n))
}

/// The one-window lock and where to reach the window of the settings
/// ([`single_window`]).
const SETTINGS_WINDOW: &str = "floe-settings";
/// The same of the info window.
const INFO_WINDOW: &str = "floe-info";

/// The files of their locks, and those saying where they listen.
pub const SETTINGS_LOCK: &str = "floe-settings.lock";
pub const SETTINGS_PORT: &str = "floe-settings.port";
pub const INFO_LOCK: &str = "floe-info.lock";
pub const INFO_PORT: &str = "floe-info.port";

/// Where a window listens for other Floes, not blocking, and the key they
/// send first.
type Wake = std::sync::Arc<(std::net::TcpListener, String)>;

/// Held while a settings or info window is open: its lock, `NAME.lock` in
/// the user's own folder (`live::dir`), and the loopback port where another
/// Floe of this user asks it to come to the front or close, or which
/// program it runs. The port and a random key that must come first are in
/// `NAME.port` beside the lock, which only this user may read: other users
/// can neither take the lock nor tell the window anything.
#[derive(Default)]
struct Single {
    /// `None` when there is no folder to keep it in.
    _lock: Option<crate::live::Held>,
    /// The listener, not blocking, and the key.
    wake: Option<Wake>,
}

impl Single {
    /// Answers other Floes ([`answer`]) on a thread of its own, for as long
    /// as what it returns is kept.
    fn answer_with(&self, ctx: &egui::Context) -> Option<Watch<()>> {
        let (wake, window) = (self.wake.clone()?, ctx.clone());
        Watch::start(ctx, ANSWER_EVERY, (), move |()| answer(&wake, &window))
    }
}

/// How often a window looks whether another Floe asks something of it.
const ANSWER_EVERY: Duration = Duration::from_millis(250);

/// The windows this process opened ([`single_window`]).
static OWN_WINDOWS: std::sync::Mutex<OpenWindows> = std::sync::Mutex::new(OpenWindows {
    settings: false,
    info: false,
});

/// Takes the one-window lock `name` and listens for other Floes, or asks
/// the window holding it to come to the front and returns `None`.
fn single_window(name: &str) -> Option<Single> {
    let single = match crate::live::dir() {
        Some(dir) => single_in(&dir, name),
        None => {
            eprintln!("floe: no one-window lock: set XDG_RUNTIME_DIR or HOME");
            Some(Single::default())
        }
    };
    if single.is_some() {
        let mut own = OWN_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
        if name == SETTINGS_WINDOW {
            own.settings = true;
        } else {
            own.info = true;
        }
    }
    single
}

/// [`single_window`] in `dir`.
fn single_in(dir: &Path, name: &str) -> Option<Single> {
    single_as(dir, name, BUILD)
}

/// [`single_in`] for a window of the program `ours` (see [`BUILD`]): the
/// open one gives way to it when it runs an older program ([`gives_way`]).
fn single_as(dir: &Path, name: &str, ours: &str) -> Option<Single> {
    let lock = match crate::live::lock_in(dir, &format!("{name}.lock"), Duration::ZERO) {
        Ok(Some(f)) => f,
        Ok(None) => match take_over(dir, name, ours) {
            Some(f) => f,
            None => {
                poke(dir, name, b'f');
                return None;
            }
        },
        Err(e) => {
            eprintln!("floe: no one-window lock: {e}");
            return Some(Single::default());
        }
    };
    let wake = (|| {
        use ring::rand::{SecureRandom, SystemRandom};
        let l = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        // Not blocking, or the window would wait in `accept` on every frame.
        // Set on this handle itself: on Windows a clone does not keep it.
        l.set_nonblocking(true)?;
        let mut key = [0u8; 16];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| std::io::Error::other("no random bytes"))?;
        let key: String = key.iter().map(|b| format!("{b:02x}")).collect();
        let port = l.local_addr()?.port();
        crate::live::write_private(
            &dir.join(format!("{name}.port")),
            format!("{port} {key}\n").as_bytes(),
        )?;
        Ok::<_, std::io::Error>(std::sync::Arc::new((l, key)))
    })();
    let wake = wake
        .map_err(|e| eprintln!("floe: other Floes cannot reach this window: {e}"))
        .ok();
    Some(Single {
        _lock: Some(lock),
        wake,
    })
}

/// The program a window runs, as it says when asked ([`build_of`]): its
/// version and commit.
const BUILD: &str = concat!(env!("CARGO_PKG_VERSION"), " ", env!("FLOE_COMMIT"));
/// How long a window is given to say which program it runs: it looks at
/// its port four times a second ([`ANSWER_EVERY`]).
const BUILD_WAIT: Duration = Duration::from_secs(2);
/// How long a window that gives way is given to close and let go of its
/// lock.
const GIVE_WAY_WAIT: Duration = Duration::from_secs(5);

/// Closes the window `name` open in `dir` when it gives way to one of the
/// program `ours` ([`gives_way`]) and takes its lock: `None` when it stays.
/// So a newer program run while an older one's window is open shows its
/// own window, and Install again there installs the newer one.
fn take_over(dir: &Path, name: &str, ours: &str) -> Option<crate::live::Held> {
    if !gives_way(build_of(dir, name).as_deref(), ours) || !poke(dir, name, b'q') {
        return None;
    }
    crate::live::lock_in(dir, &format!("{name}.lock"), GIVE_WAY_WAIT)
        .ok()
        .flatten()
}

/// Whether a window running the program `theirs` ([`build_of`]) closes for
/// one of the program `ours`: not when it runs the same program or a newer
/// version. One that does not say runs a program from before windows
/// could: older.
fn gives_way(theirs: Option<&str>, ours: &str) -> bool {
    let Some(theirs) = theirs else {
        return true;
    };
    let version = |b: &str| crate::update::version_key(b.split(' ').next().unwrap_or_default());
    theirs != ours && version(theirs) <= version(ours)
}

/// The program the window `name` open in `dir` runs, as it says when sent
/// `v` ([`heard`]): `None` when it does not say. A window from before it
/// could takes `v` as come to the front and says nothing.
fn build_of(dir: &Path, name: &str) -> Option<String> {
    let mut s = reach(dir, name, b'v')?;
    s.set_read_timeout(Some(BUILD_WAIT)).ok()?;
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::Read::take(&mut s, 128), &mut text).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Sends `what` to the window `name` that is open in `dir` (see [`heard`]):
/// whether it was reached.
fn poke(dir: &Path, name: &str, what: u8) -> bool {
    reach(dir, name, what).is_some()
}

/// [`poke`], keeping the connection for the window's answer.
fn reach(dir: &Path, name: &str, what: u8) -> Option<std::net::TcpStream> {
    let text = std::fs::read_to_string(dir.join(format!("{name}.port"))).ok()?;
    let (port, key) = text.trim().split_once(' ')?;
    let port = port.parse::<u16>().ok()?;
    let addr = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    let mut s = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).ok()?;
    let mut m = key.as_bytes().to_vec();
    m.push(what);
    std::io::Write::write_all(&mut s, &m).ok()?;
    Some(s)
}

/// Whether the window `name` is open in `dir`: someone holds its lock.
fn is_open(dir: &Path, name: &str) -> bool {
    let lock = format!("{name}.lock");
    dir.join(&lock).exists() && matches!(crate::live::lock_in(dir, &lock, Duration::ZERO), Ok(None))
}

/// What another Floe of this user asked of the window holding `s`, if one
/// did since the last look: the byte after the key ([`poke`]). `v` is
/// answered here with the program the window runs ([`BUILD`]) and asks
/// nothing more of it.
fn heard(wake: &Wake) -> Option<u8> {
    let (l, key) = &**wake;
    let (mut c, _) = l.accept().ok()?;
    let _ = c.set_nonblocking(false);
    let _ = c.set_read_timeout(Some(Duration::from_millis(200)));
    let mut b = vec![0u8; key.len() + 1];
    std::io::Read::read_exact(&mut c, &mut b).ok()?;
    let (got, what) = b.split_at(key.len());
    if got != key.as_bytes() {
        return None;
    }
    if what[0] == b'v' {
        let _ = c.set_write_timeout(Some(Duration::from_millis(200)));
        let _ = std::io::Write::write_all(&mut c, format!("{BUILD}\n").as_bytes());
        return None;
    }
    Some(what[0])
}

/// What another Floe asks of an open window ([`heard`]): `q` (the server or
/// client quit) closes it, anything else brings it to the front.
fn answer(wake: &Wake, ctx: &egui::Context) {
    match heard(wake) {
        Some(b'q') => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        Some(_) => {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        None => {}
    }
}

/// The settings and info windows that were open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenWindows {
    pub settings: bool,
    pub info: bool,
}

impl OpenWindows {
    /// As an environment variable says them: `settings`, `info`, or both
    /// with a comma.
    pub fn parse(s: &str) -> OpenWindows {
        let has = |w: &str| s.split(',').any(|p| p == w);
        OpenWindows {
            settings: has("settings"),
            info: has("info"),
        }
    }

    /// The windows open in `self` or in `other`.
    pub fn with(self, other: OpenWindows) -> OpenWindows {
        OpenWindows {
            settings: self.settings || other.settings,
            info: self.info || other.info,
        }
    }

    pub fn text(self) -> String {
        let mut v = Vec::new();
        if self.settings {
            v.push("settings");
        }
        if self.info {
            v.push("info");
        }
        v.join(",")
    }
}

/// Closes the open settings and info windows, as the server or client
/// quits, and says which were open.
pub fn close_windows() -> OpenWindows {
    let Some(dir) = crate::live::dir() else {
        return OpenWindows::default();
    };
    let close = |name: &str| is_open(&dir, name) && poke(&dir, name, b'q');
    OpenWindows {
        settings: close(SETTINGS_WINDOW),
        info: close(INFO_WINDOW),
    }
}

/// Closes the settings and info windows other processes of this user have
/// open, as install run again starts the program it put in place, and says
/// which to open again from that: they run the program from before. A
/// window of this process stays and is not opened again: it runs the
/// program installed.
pub fn close_other_windows() -> OpenWindows {
    let own = *OWN_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    match crate::live::dir() {
        Some(dir) => close_others_in(&dir, own),
        None => OpenWindows::default(),
    }
}

/// [`close_other_windows`] of this version's windows, open in `dir`,
/// leaving the `own` ones.
fn close_others_in(dir: &Path, own: OpenWindows) -> OpenWindows {
    let close = |name: &str, own: bool| !own && is_open(dir, name) && poke(dir, name, b'q');
    OpenWindows {
        settings: close(SETTINGS_WINDOW, own.settings),
        info: close(INFO_WINDOW, own.info),
    }
}

/// Longest wait in [`reopen`] for a closing window to let go of its lock.
const REOPEN_WAIT: Duration = Duration::from_secs(5);

/// Opens `windows` again, from this program, once the ones closed before
/// it started again let go of their locks; on a thread of its own.
pub fn reopen(windows: OpenWindows) {
    if windows == OpenWindows::default() {
        return;
    }
    let opened = std::thread::Builder::new()
        .name("reopen".into())
        .spawn(move || reopen_now(windows));
    if let Err(e) = opened {
        eprintln!("floe: cannot open the windows again: {e}");
    }
}

/// [`reopen`], waiting here.
pub fn reopen_now(windows: OpenWindows) {
    reopen_now_by(windows, |what| match what {
        "info" => tray::open_info(),
        _ => tray::open_settings(),
    });
}

/// [`reopen_now`], `open` opening each window: `info` or `settings`, the
/// command that runs it.
pub fn reopen_now_by(windows: OpenWindows, open: impl Fn(&'static str)) {
    let free = |name: &str| {
        let Some(dir) = crate::live::dir() else {
            return;
        };
        let until = Instant::now() + REOPEN_WAIT;
        while is_open(&dir, name) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    if windows.info {
        free(INFO_WINDOW);
        open("info");
    }
    if windows.settings {
        free(SETTINGS_WINDOW);
        open("settings");
    }
}

/// The info window's title in `lang`, as the tray's entry that opens it
/// says it.
pub fn info_title(lang: Lang) -> &'static str {
    T::InfoTitle.text(lang)
}

/// The tray menu's Settings, About and Quit in the settings' language, or
/// the system's.
pub fn tray_labels() -> [String; tray::LABEL_COUNT] {
    let lang = crate::config::path()
        .and_then(|p| crate::config::load_keeping_secret(&p).ok())
        .and_then(|(c, _)| c.language)
        .and_then(|c| Lang::from_code(&c))
        .unwrap_or_else(crate::i18n::detect);
    tray_menu_labels(lang)
}

/// The tray menu's words in `lang`: those of [`tray_labels_in`], a failure
/// to connect said short, as the info window's title says it. The menu
/// names the server on the line under it.
fn tray_menu_labels(lang: Lang) -> [String; tray::LABEL_COUNT] {
    use proto::status::Failure;
    let mut labels = tray_labels_in(lang);
    for f in [
        Failure::Refused,
        Failure::TimedOut,
        Failure::Unreachable,
        Failure::Closed,
        Failure::NotFloe,
    ] {
        if let (Some(i), Some(short)) = (tray::failure_label(f), cannot_connect(f, lang)) {
            labels[i] = short;
        }
    }
    labels[tray::CANNOT_CONNECT] = T::CannotConnect.text(lang).to_string();
    labels
}

/// The tray's words (see [`tray::LABEL_COUNT`]) in `lang`.
pub fn tray_labels_in(lang: Lang) -> [String; tray::LABEL_COUNT] {
    let words = [
        T::WindowTitle,
        T::InfoTitle,
        T::Quit,
        T::Connected,
        T::Last,
        T::WaitingClient,
        T::ConnectingTo,
        T::RoleClient,
        T::RoleServer,
        T::ServerChanged,
        T::FailRefused,
        T::FailTimedOut,
        T::FailUnreachable,
        T::FailClosed,
        T::FailSecret,
        T::FailNotFloe,
    ]
    .map(|k| k.text(lang).to_string());
    let [a, b, c, d, e, f, g, h, i, changed, failures @ ..] = words;
    let [refused, timed_out, unreachable, closed, secret, not_floe] = failures;
    let cannot_connect = E::CannotConnect
        .text(lang)
        .replace("{a}", "{peer}")
        .replace("{b}", "{why}");
    [
        a,
        b,
        c,
        d,
        e,
        f,
        g,
        h,
        i,
        crate::peer_version::tray_label(lang),
        changed,
        refused,
        timed_out,
        unreachable,
        closed,
        secret,
        not_floe,
        E::NeedsAccess.text(lang).to_string(),
        E::NeedsAccessInput.text(lang).to_string(),
        cannot_connect,
        E::PortForbidden.text(lang).to_string(),
    ]
}

/// What the window title says of a client that cannot connect for `why`, in
/// `lang`: short, without the server, which the title names after it. `None`
/// for a reason it has no words for.
pub fn cannot_connect(why: proto::status::Failure, lang: Lang) -> Option<String> {
    use proto::status::Failure;
    let why = match why {
        Failure::Other
        | Failure::NeedsAccess
        | Failure::NeedsAccessInput
        | Failure::PortForbidden => return None,
        Failure::Refused => T::WhyRefused,
        Failure::TimedOut => T::WhyTimedOut,
        Failure::Unreachable => T::WhyUnreachable,
        Failure::Closed => T::WhyClosed,
        Failure::SecretMismatch => T::WhySecret,
        Failure::NotFloe => T::WhyNotFloe,
        Failure::ServerChanged => T::WhyServerChanged,
    };
    Some(T::CannotConnect.text(lang).replace("{why}", why.text(lang)))
}

/// Asks for an inner size of `size`. The window is not resizable: its
/// smallest and largest size are its size, and a Wayland compositor holds it
/// to those.
fn set_inner_size(ctx: &egui::Context, size: egui::Vec2) {
    ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(size));
    ctx.send_viewport_cmd(egui::ViewportCommand::MaxInnerSize(size));
    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
}

/// OpenGL first: wgpu on Windows flashed the window white. See
/// [`next_renderer`] for when wgpu draws instead.
const RENDERER: eframe::Renderer = eframe::Renderer::Glow;

/// What draws a window that OpenGL could not: wgpu (Direct3D 12, else its
/// software adapter WARP) on Windows, where OpenGL 2.0 is missing over
/// Remote Desktop and in a virtual machine without a graphics driver.
/// Nothing on Linux and macOS, whose OpenGL has a software renderer of its
/// own (Mesa's llvmpipe, Apple's).
#[cfg(windows)]
const NOT_GL: Option<eframe::Renderer> = Some(eframe::Renderer::Wgpu);
#[cfg(not(windows))]
const NOT_GL: Option<eframe::Renderer> = None;

/// The info window: the program and what the running server or client does,
/// read once a second.
struct InfoApp {
    lang: Lang,
    styled: bool,
    /// Whether the update check was started.
    checked: bool,
    single: Option<Single>,
    answering: Option<Watch<()>>,
    /// What the window shows of what is outside it, and what looks at it.
    seen: InfoSeen,
    watch: Option<Watch<InfoSeen>>,
    /// Height last asked for, and when.
    fitted_h: f32,
    asked_at: Option<Instant>,
    /// The update check or install running, and what it said last.
    update: std::sync::Arc<std::sync::Mutex<UpdateState>>,
    /// What updating the input helper said.
    helper_note: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// The release to install once the user says the file copies going,
    /// this many, may be cut off: the running one starts again.
    asking_update: Option<(crate::update::Release, usize)>,
}

/// What the info window shows of what is outside it.
#[derive(Clone, Default, PartialEq)]
struct InfoSeen {
    running: Option<crate::live::Running>,
    /// What the running one knows of the other side's Floe.
    versions: crate::live::Versions,
    threads: Option<(&'static str, String)>,
    /// As the settings say.
    theme: Theme,
    helper: crate::service::State,
}

impl InfoSeen {
    fn look(lang: Lang) -> InfoSeen {
        InfoSeen {
            running: crate::live::read_running(lang),
            versions: crate::live::versions(),
            threads: crate::live::input_threads(lang),
            theme: theme_in_file(),
            helper: if crate::service::available() {
                crate::service::state()
            } else {
                Default::default()
            },
        }
    }
}

/// What the info and settings windows know of updates.
#[derive(Default, Clone)]
enum UpdateState {
    #[default]
    Checking,
    UpToDate,
    Available(crate::update::Release),
    Installing,
    Done,
    /// Looking for a release failed: why, as it was said.
    CheckFailed(crate::update::Error),
    /// Installing it failed: why, as it was said.
    Failed(crate::update::Error),
}

/// Installs release `r`, and puts it in place of the input helper when that
/// is on (what went wrong there in `helper_note`, in `lang`), saying how it
/// goes in `state`.
fn install_update(
    state: &std::sync::Arc<std::sync::Mutex<UpdateState>>,
    ctx: &egui::Context,
    r: crate::update::Release,
    helper_note: &std::sync::Arc<std::sync::Mutex<Option<String>>>,
    lang: Lang,
) {
    *state.lock().unwrap_or_else(|e| e.into_inner()) = UpdateState::Installing;
    let note = helper_note.clone();
    let running = run_update(state, ctx, move || match crate::update::install_held(&r) {
        Ok(()) => {
            // The input helper with it, as the update the notification
            // offers does: one Update for both.
            if crate::service::available() && crate::service::state().on {
                let said = crate::service::update()
                    .err()
                    .map(|p| helper_problem(&p, lang));
                *note.lock().unwrap_or_else(|e| e.into_inner()) = said;
            }
            crate::update::restart_running();
            UpdateState::Done
        }
        Err(e) => UpdateState::Failed(e),
    });
    *UPDATING.lock().unwrap_or_else(|e| e.into_inner()) = Some(running);
}

/// The thread of the update a window here started last ([`install_update`]).
static UPDATING: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

/// Waits, once the window is gone, for the update started in it: the process
/// ending would break it off, before the running Floe starts again as the new
/// one. `single`, the window's, goes first, so another can open meanwhile.
fn finish_update(single: Option<Single>) {
    let running = UPDATING.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(running) = running.filter(|r| !r.is_finished()) else {
        return;
    };
    eprintln!("floe: the window was closed during the update, which goes on");
    drop(single);
    let _ = running.join();
}

/// Looks for a newer release on a thread of its own, saying what it found
/// in `state`.
fn check_update(state: &std::sync::Arc<std::sync::Mutex<UpdateState>>, ctx: &egui::Context) {
    run_update(state, ctx, || match crate::update::check() {
        Ok(Some(r)) => UpdateState::Available(r),
        Ok(None) => UpdateState::UpToDate,
        Err(e) => UpdateState::CheckFailed(e),
    });
}

/// Runs `job` on a thread of its own, putting what it says in `state`.
fn run_update(
    state: &std::sync::Arc<std::sync::Mutex<UpdateState>>,
    ctx: &egui::Context,
    job: impl FnOnce() -> UpdateState + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let (state, ctx) = (state.clone(), ctx.clone());
    std::thread::spawn(move || {
        let s = job();
        *state.lock().unwrap_or_else(|e| e.into_inner()) = s;
        ctx.request_repaint();
    })
}

/// [`section`] of lines to read, closer together than rows with a control.
fn info_section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    section(ui, title, |ui| {
        ui.spacing_mut().interact_size.y = 24.0;
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.add_space(8.0);
        add(ui);
        ui.add_space(8.0);
    });
}

impl eframe::App for InfoApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.styled {
            style(&ctx);
            self.lang = crate::font::install_fonts(&ctx, self.lang).shown;
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(
                T::InfoTitle.text(self.lang).to_string(),
            ));
            self.styled = true;
        }
        if !self.checked {
            self.checked = true;
            check_update(&self.update, &ctx);
        }
        if self.answering.is_none()
            && let Some(s) = &self.single
        {
            self.answering = s.answer_with(&ctx);
        }
        let lang = self.lang;
        match &self.watch {
            None => {
                self.seen = InfoSeen::look(lang);
                let seen = self.seen.clone();
                self.watch = Watch::start(&ctx, LOOK_EVERY, seen, move |_| InfoSeen::look(lang));
            }
            Some(w) => self.seen = w.take().unwrap_or(std::mem::take(&mut self.seen)),
        }
        follow_theme(&ctx, self.seen.theme);
        let helper = Some(self.seen.helper.clone()).filter(|s| s.on);
        let t = |k: T| k.text(self.lang);
        let release_out = matches!(
            *self.update.lock().unwrap_or_else(|e| e.into_inner()),
            UpdateState::Available(_)
        );
        // The release whose Install was pressed in this frame.
        let mut chosen: Option<crate::update::Release> = None;
        let line = |ui: &mut egui::Ui, key: &str, value: &str| {
            ui.label(egui::RichText::new(key).weak());
            let value_w = ui.available_width();
            as_tall_as_drawn(ui, value_w, |ui| {
                ui.add(egui::Label::new(value).wrap());
            });
            ui.end_row();
        };
        // What does not fit on the monitor scrolls.
        paint_back(ui);
        let panel = clear_panel(ui.style(), BESIDE_PANEL).show(ui, |ui| {
            let out = egui::ScrollArea::vertical()
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    beside_bar(ui, |ui| {
                        header(ui, self.lang);
                        info_section(ui, t(T::SectionProgram), |ui| {
                            egui::Grid::new("program").num_columns(2).show(ui, |ui| {
                                line(
                                    ui,
                                    t(T::Version),
                                    concat!(
                                        env!("CARGO_PKG_VERSION"),
                                        " (",
                                        env!("FLOE_COMMIT"),
                                        ")"
                                    ),
                                );
                                if let Some(h) = &helper {
                                    // Its own version, and an update to this
                                    // one's when it differs.
                                    ui.label(egui::RichText::new(t(T::Helper)).weak());
                                    let value_w = ui.available_width();
                                    as_tall_as_drawn(ui, value_w, |ui| {
                                        ui.label(
                                            h.version.as_deref().unwrap_or(t(T::VersionUnknown)),
                                        );
                                        let note = self
                                            .helper_note
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .clone();
                                        match note {
                                            Some(n) => {
                                                ui.add(
                                                    egui::Label::new(egui::RichText::new(n).weak())
                                                        .wrap(),
                                                );
                                            }
                                            // A newer Floe to install below
                                            // puts the helper in place too.
                                            None if h.other_version && release_out => {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(t(T::HelperWithFloe))
                                                            .weak(),
                                                    )
                                                    .wrap(),
                                                );
                                            }
                                            None if h.other_version => {
                                                if glass::button(ui, t(T::Update), true).clicked() {
                                                    *self
                                                        .helper_note
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner()) =
                                                        Some(t(T::Installing).to_string());
                                                    let (note, ctx, lang) = (
                                                        self.helper_note.clone(),
                                                        ctx.clone(),
                                                        self.lang,
                                                    );
                                                    std::thread::spawn(move || {
                                                        let said = match crate::service::update() {
                                                            Ok(()) => None,
                                                            Err(p) => {
                                                                Some(helper_problem(&p, lang))
                                                            }
                                                        };
                                                        *note
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner()) =
                                                            said;
                                                        ctx.request_repaint();
                                                    });
                                                }
                                            }
                                            None => {}
                                        }
                                    });
                                    ui.end_row();
                                }
                                line(ui, t(T::License), "Apache-2.0");
                                ui.label(egui::RichText::new(t(T::Update)).weak());
                                let state = self
                                    .update
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clone();
                                let value_w = ui.available_width();
                                as_tall_as_drawn(ui, value_w, |ui| match state {
                                    UpdateState::Checking => {
                                        ui.label(t(T::Checking));
                                    }
                                    UpdateState::UpToDate => {
                                        ui.label(t(T::UpToDate));
                                    }
                                    UpdateState::Available(r) => {
                                        // ASCII: egui's own font has no
                                        // arrow, and a system font may not
                                        // be loaded to draw one.
                                        ui.horizontal(|ui| {
                                            ui.label(format!(
                                                "{} -> {}",
                                                env!("CARGO_PKG_VERSION"),
                                                r.version
                                            ));
                                            if glass::button(ui, t(T::InstallVersion), true)
                                                .clicked()
                                            {
                                                chosen = Some(r);
                                            }
                                        });
                                    }
                                    UpdateState::Installing => {
                                        ui.label(t(T::Installing));
                                    }
                                    UpdateState::Done => {
                                        // macOS asks again for the permissions of a
                                        // program it does not know as the one before.
                                        let done = if cfg!(target_os = "macos") {
                                            T::UpdatedMac
                                        } else {
                                            T::Updated
                                        };
                                        ui.add(egui::Label::new(t(done)).wrap());
                                    }
                                    UpdateState::CheckFailed(e) => {
                                        let e = crate::error_text::update(&e, self.lang);
                                        let e = E::CheckFailed.fill(self.lang, &e, "");
                                        ui.add(
                                            egui::Label::new(egui::RichText::new(e).weak()).wrap(),
                                        );
                                    }
                                    UpdateState::Failed(e) => {
                                        let e = crate::error_text::update(&e, self.lang);
                                        let e = E::UpdateFailed.fill(self.lang, &e, "");
                                        ui.add(
                                            egui::Label::new(egui::RichText::new(e).weak()).wrap(),
                                        );
                                    }
                                });
                                ui.end_row();
                                line(
                                    ui,
                                    key_label("log", self.lang),
                                    &crate::live::log_path().display().to_string(),
                                );
                                ui.label(egui::RichText::new(t(T::Source)).weak());
                                ui.hyperlink("https://github.com/jollaman999/floe");
                                ui.end_row();
                            });
                        });
                        info_section(ui, t(T::SectionRunning), |ui| {
                            match self.seen.running.as_ref() {
                                Some(crate::live::Running {
                                    role,
                                    status,
                                    peer,
                                    detail,
                                    ..
                                }) => {
                                    egui::Grid::new("running").num_columns(2).show(ui, |ui| {
                                        let role = if role == "server" {
                                            t(T::RoleServer)
                                        } else {
                                            t(T::RoleClient)
                                        };
                                        line(ui, t(T::SectionRole), role);
                                        line(ui, t(T::State), status);
                                        if let Some(p) = peer {
                                            line(ui, "", p);
                                        }
                                        if let Some(d) = detail {
                                            line(ui, t(T::Details), d);
                                        }
                                        if let Some((k, v)) = crate::peer_version::peers_line(
                                            &self.seen.versions.peers,
                                            self.lang,
                                        ) {
                                            line(ui, k, &v);
                                        }
                                        if let Some((k, v)) = &self.seen.threads {
                                            line(ui, k, v);
                                        }
                                    });
                                }
                                None => {
                                    ui.label(egui::RichText::new(t(T::NotRunning)).weak());
                                }
                            }
                            if let Some(m) = &self.seen.versions.mismatch {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(crate::peer_version::mismatch_text(
                                            m, self.lang,
                                        ))
                                        .color(ui.visuals().warn_fg_color),
                                    )
                                    .wrap(),
                                );
                                let state = self
                                    .update
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clone();
                                if m.newer()
                                    && let UpdateState::Available(r) = state
                                    && glass::button(ui, t(T::InstallVersion), true).clicked()
                                {
                                    chosen = Some(r);
                                }
                            }
                        });
                    })
                });
            // Where the content ends, scrolled or not, and the space after
            // it, as where the next widget would go.
            out.inner_rect.top() + out.content_size.y + ui.spacing().item_spacing.y
        });
        // The running one starts again on the new program: asked first
        // while it has copies going.
        if let Some(r) = chosen {
            match crate::live::copies_going() {
                0 => install_update(&self.update, &ctx, r, &self.helper_note, self.lang),
                n => self.asking_update = Some((r, n)),
            }
        }
        if let Some((r, n)) = self.asking_update.clone()
            && let Some(go) = ask_cut(
                &ctx,
                self.lang,
                n,
                T::AskUpdate.text(self.lang),
                T::InstallVersion.text(self.lang),
            )
        {
            self.asking_update = None;
            if go {
                install_update(&self.update, &ctx, r, &self.helper_note, self.lang);
            }
        }
        // As tall as what it shows: no empty space below, and no taller
        // than the settings window gets on this monitor.
        // Checked against the window's real height, again after a while: a
        // resize asked for before the window is shown can be dropped.
        // A little room below, as at the bottom of the settings window.
        let (monitor, size, outer) = ctx.input(|i| {
            let v = i.viewport();
            (v.monitor_size, i.viewport_rect().size(), v.outer_rect)
        });
        let want = (panel.inner + 12.0).min(monitor.map_or(f32::INFINITY, |m| tallest(m.y)));
        let again = (self.fitted_h - want).abs() > 0.5
            || self
                .asked_at
                .is_none_or(|t| t.elapsed() > Duration::from_millis(500));
        // The size from the viewport, not `inner_rect`: Wayland tells no
        // window position, and without one there is no `inner_rect`.
        if (size.y - want).abs() > 2.0 && again {
            set_inner_size(&ctx, egui::vec2(size.x, want));
            if let (Some(outer), Some(m)) = (outer, monitor)
                && let Some(top) = top_to_fit(outer.top(), want, m.y)
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                    outer.left(),
                    top,
                )));
            }
            self.fitted_h = want;
            self.asked_at = Some(Instant::now());
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

/// Opens the info window through `display` ([`choose_display`]), or brings
/// the open one to the front.
pub fn run_info(display: Display) -> ExitCode {
    let Some(single) = single_window(INFO_WINDOW) else {
        return ExitCode::SUCCESS;
    };
    #[cfg(target_os = "linux")]
    crate::install::ensure_window_icon();
    let lang = crate::config::path()
        .and_then(|p| crate::config::load_keeping_secret(&p).ok())
        .and_then(|(c, _)| c.language)
        .and_then(|c| Lang::from_code(&c))
        .unwrap_or_else(crate::i18n::detect);
    let app = InfoApp {
        lang,
        styled: false,
        checked: false,
        single: Some(single),
        answering: None,
        seen: InfoSeen::default(),
        watch: None,
        fitted_h: 0.0,
        asked_at: None,
        update: Default::default(),
        helper_note: Default::default(),
        asking_update: None,
    };
    let kept = std::cell::RefCell::new(Some(app));
    let place = std::cell::Cell::new(None);
    let drawn = std::cell::Cell::new(false);
    let r = open_until_closed(|renderer| {
        let mut viewport = egui::ViewportBuilder::default()
            .with_app_id(APP_ID)
            .with_title(TITLE)
            .with_inner_size([480.0, 420.0])
            .with_resizable(false);
        if let Some(icon) = window_icon() {
            viewport = viewport.with_icon(icon);
        }
        if let Some(at) = place.get() {
            viewport = viewport.with_position(at);
        }
        let options = eframe::NativeOptions {
            viewport,
            renderer,
            ..Default::default()
        };
        let opened = open_kept(&kept, &place, options);
        drawn.set(drawn.get() || opened.created);
        opened
    });
    if let Some(app) = kept.borrow_mut().as_mut() {
        app.answering = None;
        finish_update(app.single.take());
    }
    closed(&display, drawn.get(), true, r)
}

/// What to do with a newer Floe opened by hand than the one installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Newer {
    /// Put it in place of the installed Floe and its input helper.
    Update,
    /// Run it from where it is, leaving the installed Floe as it is.
    RunOnce,
    /// Nothing.
    Cancel,
}

impl Newer {
    /// The exit code of the process that asked ([`run_ask_newer`]).
    pub fn code(self) -> u8 {
        match self {
            Newer::Update => 0,
            Newer::RunOnce => 3,
            Newer::Cancel => 4,
        }
    }

    /// What the asking process's exit `code` says; `None` (the window did
    /// not open, the process did not start) as for Run this time, which
    /// leaves the installed Floe as it is.
    pub fn of_code(code: Option<i32>) -> Newer {
        match code {
            Some(0) => Newer::Update,
            Some(4) => Newer::Cancel,
            _ => Newer::RunOnce,
        }
    }
}

/// The question of [`run_ask_newer`] in `lang`: this Floe's version `own`
/// against the installed one's, `installed` (unknown: `None`), each named
/// with its build when the numbers are the same.
fn newer_question(own: &str, installed: Option<&str>, lang: Lang) -> String {
    let this = crate::install::updated_to(own, installed);
    match installed {
        Some(v) => T::NewerAsk
            .text(lang)
            .replace("{installed}", &crate::install::updated_to(v, Some(own)))
            .replace("{this}", &this),
        None => T::NewerAskUnknown.text(lang).replace("{this}", &this),
    }
}

/// How wide the window of [`run_ask_newer`] is.
const ASK_NEWER_WIDTH: f32 = 440.0;

/// The window that asks what to do with a newer Floe opened by hand.
struct AskNewerApp {
    lang: Lang,
    theme: Theme,
    styled: bool,
    installed: Option<String>,
    answer: Option<Newer>,
    /// The inner size last asked for: as tall as what it shows.
    sized: Option<egui::Vec2>,
}

impl Redrawn for AskNewerApp {
    fn for_new_window(&mut self) {
        self.styled = false;
        self.sized = None;
    }
}

impl eframe::App for AskNewerApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ask_newer_ui(self, ui);
    }
}

/// What [`AskNewerApp`] draws, and the size it asks for.
fn ask_newer_ui(me: &mut AskNewerApp, ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    if !me.styled {
        style(&ctx);
        me.lang = crate::font::install_fonts(&ctx, me.lang).shown;
        ctx.send_viewport_cmd(egui::ViewportCommand::Title("Floe".to_string()));
        me.styled = true;
    }
    follow_theme(&ctx, me.theme);
    let t = |k: T| k.text(me.lang);
    let question = newer_question(
        crate::install::OWN_VERSION,
        me.installed.as_deref(),
        me.lang,
    );
    let mut answer = None;
    let mut shown = 0.0;
    paint_back(ui);
    clear_panel(ui.style(), 12).show(ui, |ui| {
        // What it shows, measured on its own: the panel itself takes all of
        // the window.
        let what = ui.vertical(|ui| {
            ui.add_space(8.0);
            ui.add(egui::Label::new(egui::RichText::new(question).strong()).wrap());
            ui.add_space(12.0);
            // The main one last, as in the settings window.
            button_row(ui, |ui| {
                if glass::button(ui, t(T::Update), true).clicked() {
                    answer = Some(Newer::Update);
                }
                if glass::button(ui, t(T::RunOnce), false).clicked() {
                    answer = Some(Newer::RunOnce);
                }
                if glass::button(ui, t(T::Cancel), false)
                    .on_hover_text("Esc")
                    .clicked()
                {
                    answer = Some(Newer::Cancel);
                }
            });
        });
        shown = what.response.rect.height();
    });
    // As tall as the question and the buttons, with the panel's margin
    // below as above: a fixed height left room under the buttons.
    let size = egui::vec2(ASK_NEWER_WIDTH, (shown + 2.0 * 12.0).ceil());
    if me.sized != Some(size) {
        me.sized = Some(size);
        set_inner_size(&ctx, size);
    }
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        answer = Some(Newer::Cancel);
    }
    if let Some(a) = answer {
        me.answer = Some(a);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

/// Asks, in a small window opened through `display`, what to do with this
/// Floe, newer than the one installed: update it ([`Newer::Update`]), run
/// this one this time or nothing. The answer is the exit code
/// ([`Newer::code`]); closed without one, Cancel.
pub fn run_ask_newer(display: Display) -> ExitCode {
    #[cfg(target_os = "linux")]
    crate::install::ensure_window_icon();
    let cfg = crate::config::path().and_then(|p| crate::config::load_keeping_secret(&p).ok());
    let lang = cfg
        .as_ref()
        .and_then(|(c, _)| c.language.as_deref())
        .and_then(Lang::from_code)
        .unwrap_or_else(crate::i18n::detect);
    let app = AskNewerApp {
        lang,
        theme: theme_in_file(),
        styled: false,
        installed: crate::install::installed_version(),
        answer: None,
        sized: None,
    };
    let kept = std::cell::RefCell::new(Some(app));
    let place = std::cell::Cell::new(None);
    let drawn = std::cell::Cell::new(false);
    let r = open_until_closed(|renderer| {
        let mut viewport = egui::ViewportBuilder::default()
            .with_app_id(APP_ID)
            .with_title("Floe")
            .with_inner_size([ASK_NEWER_WIDTH, 100.0])
            .with_resizable(false);
        if let Some(icon) = window_icon() {
            viewport = viewport.with_icon(icon);
        }
        if let Some(at) = place.get() {
            viewport = viewport.with_position(at);
        }
        let options = eframe::NativeOptions {
            viewport,
            renderer,
            ..Default::default()
        };
        let opened = open_kept(&kept, &place, options);
        drawn.set(drawn.get() || opened.created);
        opened
    });
    if r.is_err() {
        return closed(&display, drawn.get(), false, r);
    }
    let answer = kept.borrow().as_ref().and_then(|a| a.answer);
    ExitCode::from(answer.unwrap_or(Newer::Cancel).code())
}

/// The theme the settings file says, or the system's.
fn theme_in_file() -> Theme {
    let cfg = crate::config::path().and_then(|p| crate::config::load_keeping_secret(&p).ok());
    Theme::of(cfg.as_ref().and_then(|(c, _)| c.theme.as_deref()))
}

/// Why a screen cannot take a name, in `lang`.
fn name_error_text(e: &layout::NameError, lang: Lang) -> String {
    use layout::NameError;
    match e {
        NameError::Empty => T::NameRequired.text(lang).to_string(),
        NameError::Made(_) => T::NameMade
            .text(lang)
            .replace("{max}", &config::NAME_MAX.to_string()),
        NameError::Server(_) => T::NameServer.text(lang).to_string(),
        NameError::Taken { name, by } if name == by => T::NameTaken
            .text(lang)
            .replace("{name}", &format!("\"{name}\"")),
        NameError::Taken { by, .. } => T::NameTakenCase
            .text(lang)
            .replace("{other}", &format!("\"{by}\"")),
    }
}

/// This computer's host name, shown where a client's name is left empty.
fn host_name() -> String {
    ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Installs as `role`, for the `first` time here or again, and puts the
/// input helper in place with it: what it did, in `lang`, and whether
/// something in it failed.
fn install_as(role: &str, first: bool, lang: Lang) -> (String, bool) {
    let (r, started) = crate::install::run_install(role);
    let installed = r.is_ok();
    let mut failed = !installed || matches!(started, Some(crate::install::Started::Failed(_)));
    let mut note = install_note(lang, r, started);
    if installed
        && let Some(Err(p)) = crate::install::helper_on_first_install(first, Duration::ZERO, || {})
        && p != crate::service::Problem::Declined
    {
        // Declined, the line under the checkbox says so.
        note = format!("{note}\n{}", helper_problem(&p, lang));
        failed = true;
    }
    // A helper on another build of this version or an older one would
    // stay behind the program just put in place: as `floe install` does,
    // it is put in place there too.
    if installed
        && crate::service::behind_this()
        && let Err(p) = crate::service::turn_on()
    {
        note = format!("{note}\n{}", helper_problem(&p, lang));
        failed = true;
    }
    (note, failed)
}

/// What Install did, for the note under it: where the program went (or why
/// not), and whether it runs now.
fn install_note(
    lang: Lang,
    installed: Result<PathBuf, crate::install::Error>,
    started: Option<crate::install::Started>,
) -> String {
    let mut note = match installed {
        Ok(at) => format!("{}: {}", T::InstallDone.text(lang), at.display()),
        Err(e) => E::InstallFailed.fill(lang, &crate::error_text::install(&e, lang), ""),
    };
    let Some(started) = started else {
        return note;
    };
    note.push('\n');
    note.push_str(&started_note(lang, started));
    note
}

/// Whether the server or client was started, for the note under Install.
fn started_note(lang: Lang, started: crate::install::Started) -> String {
    use crate::install::Started;
    match started {
        Started::Now => T::StartedNow.text(lang).to_string(),
        Started::Running => T::AlreadyRunning.text(lang).to_string(),
        Started::RunningAs(r) => {
            let role = if r == "server" {
                T::RoleServer
            } else {
                T::RoleClient
            };
            T::RunningAs.text(lang).replace("{role}", role.text(lang))
        }
        Started::Failed(e) => T::NotStarted
            .text(lang)
            .replace("{e}", &crate::error_text::install(&e, lang)),
    }
}

/// The settings window, opened through `display` ([`choose_display`]).
pub fn run(args: &[String], display: Display) -> ExitCode {
    run_settings(args, display, false)
}

/// The settings window of the program run with no arguments, whose settings
/// are not enough to run yet: it starts the server or client once they are.
pub fn run_until_ready(display: Display) -> ExitCode {
    run_settings(&[], display, true)
}

fn run_settings(args: &[String], display: Display, start_when_ready: bool) -> ExitCode {
    let Some(single) = single_window(SETTINGS_WINDOW) else {
        eprintln!("floe settings: the settings window is open already");
        return ExitCode::SUCCESS;
    };
    #[cfg(target_os = "linux")]
    crate::install::ensure_window_icon();
    let path = config::path();
    // `floe settings server|client OPTIONS`: what a running one was started with.
    let running = match args.first().map(String::as_str) {
        Some("server") => Some((Role::Server, config::SERVER_OPTIONS)),
        Some("client") => Some((Role::Client, config::CLIENT_OPTIONS)),
        _ => None,
    }
    .and_then(|(role, known)| {
        let cli = crate::options(&args[1..], known)
            .and_then(|o| Config::from_options(&o).map_err(String::from));
        match cli {
            Ok(c) => Some((role, c)),
            Err(e) => {
                eprintln!("floe settings: {e}");
                None
            }
        }
    });
    match &path {
        Some(p) => eprintln!("settings file: {}", p.display()),
        None => eprintln!("no settings folder: set HOME (APPDATA on Windows)"),
    }
    let mut app = SettingsApp::with_running(path, running);
    app.single = Some(single);
    app.start_when_ready = start_when_ready;
    let kept = std::cell::RefCell::new(Some(app));
    let place = std::cell::Cell::new(None);
    let drawn = std::cell::Cell::new(false);
    let result = open_until_closed(|renderer| {
        let role = kept.borrow().as_ref().map_or(Role::Client, |a| a.form.role);
        let mut options = native_options(role);
        options.renderer = renderer;
        if let Some(at) = place.get() {
            options.viewport = options.viewport.with_position(at);
        }
        let opened = open_kept(&kept, &place, options);
        drawn.set(drawn.get() || opened.created);
        opened
    });
    if let Some(app) = kept.borrow_mut().as_mut() {
        app.wait_for_job();
        app.answering = None;
        finish_update(app.single.take());
    }
    closed(&display, drawn.get(), false, result)
}

/// `WAYLAND_DISPLAY` as this process got it, when it was taken away to open
/// the window through X11 ([`choose_display`]): what the window starts
/// needs the Wayland session.
static HIDDEN_WAYLAND: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();

/// See [`HIDDEN_WAYLAND`].
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn hidden_wayland_display() -> Option<&'static std::ffi::OsString> {
    HIDDEN_WAYLAND.get()
}

/// What a window opens through on Linux, where X11 and Wayland both are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    X11,
    Wayland,
}

impl Backend {
    fn other(self) -> Self {
        match self {
            Backend::X11 => Backend::Wayland,
            Backend::Wayland => Backend::X11,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Backend::X11 => "X11",
            Backend::Wayland => "Wayland",
        }
    }
}

/// Set for a window's process started again to open it the other way, for
/// that process only (`main` takes it out of the environment): the way
/// that failed on the first line, then what it said, a line each.
pub const WINDOW_FAILED: &str = "FLOE_WINDOW_FAILED";

/// Set for the program run in the place of a window's process that crashed
/// before it drew the window ([`proto::crash`]): the signal it crashed of.
#[cfg(target_os = "linux")]
pub const WINDOW_CRASHED: &str = "FLOE_WINDOW_CRASHED";

/// The frames after which the graphics driver has shown that it draws the
/// window: a frame is drawn after the app made it.
#[cfg(target_os = "linux")]
const FRAMES_DRAWN: u32 = 3;

/// Says that the settings window (the info window with `info`) did not open
/// as its process crashed of `signal`, in that process's place.
#[cfg(target_os = "linux")]
pub fn window_crashed(info: bool, signal: &str) -> ExitCode {
    let name = if info { "info" } else { "settings" };
    let errors = [format!(
        "the process crashed as it opened the window ({signal})"
    )];
    eprintln!("floe: cannot open the {name} window: {}", errors[0]);
    let no_code = !proto::crash::may_make_code();
    if no_code {
        eprintln!("floe: {}", E::NoCodeMade.text(Lang::En));
    }
    tell_not_opened(info, &errors, no_code);
    ExitCode::FAILURE
}

/// Has a crash of this process say so ([`window_crashed`]) until the result
/// is dropped or the window is drawn.
#[cfg(target_os = "linux")]
fn tell_a_crash() -> Option<proto::crash::Instead> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    proto::exe::current_exe()
        .and_then(|exe| proto::crash::instead(&exe, &args, WINDOW_CRASHED))
        .inspect_err(|e| eprintln!("floe: a crash of the window will not be told: {e}"))
        .ok()
}

/// What [`WINDOW_FAILED`] said when this process started.
static FAILED_BEFORE: std::sync::OnceLock<(Backend, String)> = std::sync::OnceLock::new();

/// Keeps what [`WINDOW_FAILED`] said, `text`, for the window this process
/// opens.
pub fn window_failed_before(text: &std::ffi::OsStr) {
    if let Some(failed) = window_failed(&text.to_string_lossy()) {
        let _ = FAILED_BEFORE.set(failed);
    }
}

/// [`WINDOW_FAILED`] for a window that failed through `way` with `errors`.
#[cfg_attr(not(unix), allow(dead_code))]
fn window_failed_text(way: Backend, errors: &[String]) -> String {
    std::iter::once(way.name())
        .chain(errors.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The way and what it said, from [`window_failed_text`].
fn window_failed(text: &str) -> Option<(Backend, String)> {
    let (way, said) = text.split_once('\n').unwrap_or((text, ""));
    let way = [Backend::X11, Backend::Wayland]
        .into_iter()
        .find(|b| b.name() == way)?;
    Some((way, said.to_string()))
}

/// Where the window of this process opens.
#[derive(Debug, Default, PartialEq)]
pub struct Display {
    /// What it opens through; winit's own choice with `None`, where only
    /// one of them is there.
    through: Option<Backend>,
    /// Whether the window opens the other way in a new process when this
    /// way gives none ([`other_way`]): this is the first way tried.
    other_next: bool,
    /// What the way tried in the process before said, a line each.
    failed_before: Option<String>,
}

/// Chooses where the window of this process opens ([`display_for`]), and
/// takes `WAYLAND_DISPLAY` away where that is X11: winit opens through
/// Wayland while it is set.
///
/// # Safety
///
/// No other thread may exist yet in this process: it changes the
/// environment, which another thread may be reading.
pub unsafe fn choose_display() -> Display {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    let display = display_for(
        cfg!(target_os = "linux"),
        set("WAYLAND_DISPLAY"),
        set("DISPLAY"),
        std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
        FAILED_BEFORE.get(),
    );
    if let Some(way) = only_way(&display, set("WAYLAND_DISPLAY"), set("DISPLAY")) {
        missing_library(way);
    }
    let (display, why) = with_libraries(display, missing_library);
    if let Some(why) = why {
        eprintln!("floe: {why}");
    }
    if display.through == Some(Backend::X11)
        && let Some(w) = std::env::var_os("WAYLAND_DISPLAY")
    {
        let _ = HIDDEN_WAYLAND.set(w);
        // SAFETY: the caller makes sure no other thread exists yet.
        unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
    }
    display
}

/// [`choose_display`] on Linux (`linux`) with a Wayland display (`wayland`)
/// and an X display (`x11`) in `desktop`: through X11 where [`prefer_x11`]
/// says so, else through Wayland; the other way where this process was
/// started again after the one before `failed` that way.
fn display_for(
    linux: bool,
    wayland: bool,
    x11: bool,
    desktop: Option<&str>,
    failed: Option<&(Backend, String)>,
) -> Display {
    let failed_before = failed.map(|(_, said)| said.clone());
    if !(linux && wayland && x11) {
        return Display {
            failed_before,
            ..Default::default()
        };
    }
    let (through, other_next) = match failed {
        Some((way, _)) => (way.other(), false),
        None if prefer_x11(desktop, x11) => (Backend::X11, true),
        None => (Backend::Wayland, true),
    };
    Display {
        through: Some(through),
        other_next,
        failed_before,
    }
}

/// The way the window opens through where [`with_libraries`] leaves it and
/// so looks for no libraries: the one there is, or the one chosen after the
/// other failed. [`missing_library`] has to be asked for it to load those
/// this program carries.
fn only_way(display: &Display, wayland: bool, x11: bool) -> Option<Backend> {
    if display.other_next {
        return None;
    }
    display.through.or(if wayland {
        Some(Backend::Wayland)
    } else {
        x11.then_some(Backend::X11)
    })
}

/// The libraries a window needs through `way`, as winit and glutin open
/// them when it opens: winit panics, rather than fails, where
/// libxkbcommon-x11 is missing through X11 and glutin where libwayland-egl
/// is through Wayland.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn libraries_for(way: Backend) -> &'static [&'static std::ffi::CStr] {
    match way {
        Backend::X11 => &[
            c"libX11.so.6",
            c"libX11-xcb.so.1",
            c"libXcursor.so.1",
            c"libXi.so.6",
            c"libxkbcommon.so.0",
            c"libxkbcommon-x11.so.0",
        ],
        Backend::Wayland => &[
            c"libwayland-client.so.0",
            c"libwayland-egl.so.1",
            c"libxkbcommon.so.0",
        ],
    }
}

/// The first of the libraries a window needs through `way`
/// ([`libraries_for`]) that neither the system nor this program has. Those
/// this program carries ([`crate::own_xkb`]) are loaded where the system is
/// missing one of them.
#[cfg(target_os = "linux")]
fn missing_library(way: Backend) -> Option<&'static std::ffi::CStr> {
    missing_after(
        way,
        not_loading,
        crate::own_xkb::carries,
        crate::own_xkb::load,
    )
}

/// [`missing_library`], with what the system is `missing`, what this program
/// `carries` and how it is `load`ed. The libraries it carries come last in
/// [`libraries_for`]: they are loaded only for a window that then has all.
#[cfg(target_os = "linux")]
fn missing_after(
    way: Backend,
    missing: impl Fn(Backend) -> Option<&'static std::ffi::CStr>,
    carries: impl Fn(&std::ffi::CStr) -> bool,
    load: impl Fn(&[&std::ffi::CStr]) -> Result<(), String>,
) -> Option<&'static std::ffi::CStr> {
    missing(way).filter(|lib| {
        // Not one of its own: nothing to load, and it stays missing.
        if !carries(lib) {
            return true;
        }
        let lib = lib.to_string_lossy();
        match load(libraries_for(way)) {
            Ok(()) => {
                eprintln!("floe: {lib} is not on this system; using the one in this program");
                false
            }
            Err(e) => {
                eprintln!("floe: {lib} does not load, nor does the one in this program: {e}");
                true
            }
        }
    })
}

/// The first of the libraries a window needs through `way` that the system
/// does not have.
#[cfg(target_os = "linux")]
fn not_loading(way: Backend) -> Option<&'static std::ffi::CStr> {
    use std::ffi::{c_char, c_int, c_void};
    unsafe extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
    }
    const RTLD_LAZY: c_int = 1;
    libraries_for(way).iter().copied().find(|name| {
        // SAFETY: a NUL-terminated name; a library that loads is let go
        // of at once, and winit loads it again for itself.
        let handle = unsafe { dlopen(name.as_ptr(), RTLD_LAZY) };
        if handle.is_null() {
            return true;
        }
        // SAFETY: the handle dlopen just gave.
        unsafe { dlclose(handle) };
        false
    })
}

#[cfg(not(target_os = "linux"))]
fn missing_library(_way: Backend) -> Option<&'static std::ffi::CStr> {
    None
}

/// `display` where its first way, that of [`display_for`], is missing a
/// library it needs (`missing` names the first a way is missing): the other
/// way from the start, with nothing after it, where that one is missing
/// none. With it the line that says why. Unchanged where both are missing
/// one, or the way is chosen after the other failed.
fn with_libraries(
    display: Display,
    missing: impl Fn(Backend) -> Option<&'static std::ffi::CStr>,
) -> (Display, Option<String>) {
    let Some(way) = display.through.filter(|_| display.other_next) else {
        return (display, None);
    };
    let Some(lib) = missing(way) else {
        return (display, None);
    };
    let other = way.other();
    if missing(other).is_some() {
        return (display, None);
    }
    let said = format!(
        "{} does not load, which a window through {} needs",
        lib.to_string_lossy(),
        way.name()
    );
    let why = format!("{said}; opening the window through {}", other.name());
    let display = Display {
        through: Some(other),
        other_next: false,
        failed_before: Some(said),
    };
    (display, Some(why))
}

/// The way to open the window through in a new process, when it opened the
/// first way (`display`) and no window was `drawn`. winit makes one event
/// loop a process, so that one way failed to give one (Xwayland without
/// its XAUTHORITY, a Wayland display that is gone) leaves this process
/// none to open the other way with.
fn other_way(display: &Display, drawn: bool) -> Option<Backend> {
    if !display.other_next || drawn {
        return None;
    }
    display.through.map(Backend::other)
}

/// Puts a new run of this program in this process's place, with the same
/// arguments, to open the window through `way`; told by [`WINDOW_FAILED`]
/// what the other way said, `errors`. Returns only when it could not start.
fn open_through(way: Backend, errors: &[String]) -> std::io::Error {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let exe = match proto::exe::current_exe() {
            Ok(exe) => exe,
            Err(e) => return e,
        };
        let failed = way.other();
        eprintln!(
            "floe: cannot open the window through {}; opening it through {}",
            failed.name(),
            way.name()
        );
        let mut cmd = std::process::Command::new(exe);
        cmd.args(std::env::args_os().skip(1))
            .env(WINDOW_FAILED, window_failed_text(failed, errors));
        if let Some(w) = HIDDEN_WAYLAND.get() {
            cmd.env("WAYLAND_DISPLAY", w);
        }
        cmd.exec()
    }
    #[cfg(not(unix))]
    {
        let _ = (way, errors);
        std::io::ErrorKind::Unsupported.into()
    }
}

/// What a window's event loop, `run`, came to: its error, or that it
/// panicked, as text; and whether that left this process no event loop.
/// winit panics where a library it needs does not load (libxkbcommon-x11
/// through X11), after it took the one event loop of the process: a panic
/// leaves none, and the window opens the other way in a new process
/// ([`other_way`]). `made_loop` and `created` are as in [`open_kept`].
fn ran(
    run: std::thread::Result<Result<(), eframe::Error>>,
    made_loop: bool,
    created: bool,
) -> (Result<(), String>, bool) {
    match run {
        Ok(result) => {
            let no_loop =
                made_loop && !created && matches!(result, Err(eframe::Error::WinitEventLoop(_)));
            (result.map_err(|e| e.to_string()), no_loop)
        }
        Err(payload) => {
            let said = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("no message");
            (Err(format!("the window panicked: {said}")), true)
        }
    }
}

/// What a window that came to `result` ends this process with (the info
/// window with `info`): it opens again the other way where the first gave
/// it nothing ([`other_way`]), and else is told when it did not open, with
/// what the way tried before said.
fn closed(display: &Display, drawn: bool, info: bool, result: Result<(), Vec<String>>) -> ExitCode {
    let Err(mut errors) = result else {
        return ExitCode::SUCCESS;
    };
    if let Some(way) = other_way(display, drawn) {
        let e = open_through(way, &errors);
        errors.push(format!(
            "cannot open the window through {}: {e}",
            way.name()
        ));
    }
    let errors = with_failed_before(display.failed_before.as_deref(), errors);
    let name = if info { "info" } else { "settings" };
    eprintln!("floe: cannot open the {name} window: {}", errors.join("; "));
    tell_not_opened(info, &errors, false);
    ExitCode::FAILURE
}

/// `errors` after what the way tried in the process before said
/// ([`WINDOW_FAILED`]).
fn with_failed_before(failed_before: Option<&str>, errors: Vec<String>) -> Vec<String> {
    failed_before
        .into_iter()
        .flat_map(str::lines)
        .map(String::from)
        .chain(errors)
        .collect()
}

/// What a window opened once ([`open_kept`]) came to.
#[derive(Debug)]
struct Opened {
    /// What its event loop returned.
    result: Result<(), String>,
    /// Whether its app was given the window: drawing had started.
    created: bool,
    /// Whether it closed to open again: the session went from the console
    /// to a remote desktop or back, and with it the graphics driver.
    again: bool,
    /// Whether its event loop could not be made: eframe, which keeps the
    /// one it made, tried to make one and it failed. winit makes one a
    /// process and none after it, even when that one failed: no window
    /// opens in this process any more.
    no_loop: bool,
}

/// Most windows in a row that may end in an error before none is opened
/// again.
const OPEN_FAILURES: usize = 3;

/// What to draw a window with next, after it was drawn with `drawn` and
/// came to `opened`, the `failures`-th error in a row; `None` when it stays
/// closed. OpenGL where it works: wgpu on Windows flashed the window white.
/// [`NOT_GL`] where OpenGL 2.0 is missing.
fn next_renderer(
    opened: &Opened,
    drawn: eframe::Renderer,
    failures: usize,
) -> Option<eframe::Renderer> {
    use eframe::Renderer::Glow;
    match &opened.result {
        Ok(()) if opened.again => Some(Glow),
        Ok(()) => None,
        Err(_) if failures >= OPEN_FAILURES || opened.no_loop => None,
        Err(_) if drawn == Glow && NOT_GL.is_some() => NOT_GL,
        // The window did not start with wgpu either, or OpenGL has nothing
        // after it: there is nothing else to draw with.
        Err(_) if !opened.created => None,
        // Drawing broke off after the window came: OpenGL may work again.
        Err(_) => Some(Glow),
    }
}

/// Opens a window with `open`, drawn with what [`next_renderer`] says,
/// until it closes for good: the errors of the windows that failed in a row
/// when the last one failed too.
fn open_until_closed(mut open: impl FnMut(eframe::Renderer) -> Opened) -> Result<(), Vec<String>> {
    let mut renderer = RENDERER;
    let mut errors = Vec::new();
    loop {
        let opened = open(renderer);
        match &opened.result {
            Ok(()) => errors.clear(),
            Err(e) => {
                eprintln!("floe: the window drawn with {renderer:?} ended: {e}");
                errors.push(e.clone());
            }
        }
        match next_renderer(&opened, renderer, errors.len()) {
            Some(next) => {
                eprintln!("floe: opening the window again, drawn with {next:?}");
                renderer = next;
            }
            None if opened.result.is_ok() => return Ok(()),
            None => return Err(errors),
        }
    }
}

/// A window's app that can be drawn again in a new window.
trait Redrawn: eframe::App {
    /// Forgets what belonged to the window it was drawn in: its style,
    /// fonts, title and the size asked for are given again to the next.
    fn for_new_window(&mut self);
}

impl Redrawn for SettingsApp {
    fn for_new_window(&mut self) {
        self.styled = false;
        self.fonts_for = None;
        self.title = None;
        self.sized_for = None;
        self.waited = 0;
        // Those had the window drawn that is gone.
        self.watch = None;
        self.looked = false;
        self.answering = None;
        self.listening = None;
        self.drag = None;
        self.canvas = Canvas::default();
        self.big = None;
        if self.monitors_as_one {
            self.monitors_as_one = false;
            self.monitors_read = false;
        }
    }
}

impl Redrawn for InfoApp {
    fn for_new_window(&mut self) {
        self.styled = false;
        self.watch = None;
        self.answering = None;
        self.fitted_h = 0.0;
        self.asked_at = None;
    }
}

/// Has wgpu compile its shaders with FXC, which comes with Windows. Left to
/// itself it looks first for `dxcompiler.dll`, which does not: any such file
/// in the current folder or on the PATH would be loaded.
#[cfg(windows)]
fn compile_shaders_with_fxc(options: &mut eframe::NativeOptions) {
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(new) = &mut options.wgpu_options.wgpu_setup {
        new.instance_descriptor.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
    }
}

/// Loads the DLLs the window's libraries load by name from System32. They
/// look beside the program first, where a file of that name in the downloads
/// folder would be taken; one that is loaded already is what they get.
#[cfg(windows)]
fn load_from_system32(renderer: eframe::Renderer) {
    use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    let mut names = vec!["uxtheme.dll", "shcore.dll"];
    if renderer != RENDERER {
        names.extend(["dxgi.dll", "d3d12.dll", "dcomp.dll", "d3dcompiler_47.dll"]);
    }
    for name in names {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: `wide` ends in a NUL and outlives the call. The library
        // stays loaded.
        unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
    }
}

/// Which of the libraries glutin, which draws with OpenGL, loads by name
/// lies in `dir`, the program's folder. Where Windows' own OpenGL
/// (`opengl32.dll`, of System32) does not start, glutin looks for EGL there
/// before System32, which has none: what a file of such a name in the
/// downloads folder holds would run as Floe. It asks for that folder
/// itself, so no default of the process keeps it out, and nothing of
/// System32 can be loaded in its place. One that cannot be looked at counts.
#[cfg(any(windows, test))]
fn egl_beside(dir: &std::path::Path) -> Option<&'static str> {
    // The last is what the first, where it is ANGLE's, is linked with.
    ["libEGL.dll", "atioglxx.dll", "libGLESv2.dll"]
        .into_iter()
        .find(|name| {
            !matches!(dir.join(name).symlink_metadata(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        })
}

/// Why a window is not drawn with OpenGL here, if it is not: see
/// [`egl_beside`].
#[cfg(windows)]
fn opengl_not_safe() -> Option<String> {
    let exe = std::env::current_exe();
    match exe.as_deref().map(std::path::Path::parent) {
        Ok(Some(dir)) => egl_beside(dir).map(|name| {
            format!("OpenGL is not used with {name} next to Floe, which would be loaded for it")
        }),
        _ => Some("OpenGL is not used: the folder Floe is in is not known".into()),
    }
}

/// Opens the app in `slot` in a window with `options`, and puts it back
/// there when the window closes or fails, with what was typed in it and not
/// saved: to be drawn again in a new window at `place`, where this one was.
fn open_kept<A: Redrawn>(
    slot: &std::cell::RefCell<Option<A>>,
    place: &std::cell::Cell<Option<egui::Pos2>>,
    mut options: eframe::NativeOptions,
) -> Opened {
    let created = std::cell::Cell::new(false);
    let again = std::cell::Cell::new(false);
    let making_loop = std::rc::Rc::new(std::cell::Cell::new(false));
    let making = making_loop.clone();
    options.event_loop_builder = Some(Box::new(move |_| making.set(true)));
    #[cfg(target_os = "linux")]
    let _told = tell_a_crash();
    #[cfg(windows)]
    {
        if options.renderer == eframe::Renderer::Glow
            && let Some(why) = opengl_not_safe()
        {
            return Opened {
                result: Err(why),
                created: false,
                again: false,
                no_loop: false,
            };
        }
        load_from_system32(options.renderer);
        compile_shaders_with_fxc(&mut options);
    }
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        eframe::run_native(
            TITLE,
            options,
            Box::new(|cc| {
                #[cfg(target_os = "linux")]
                system_theme::follow(cc.egui_ctx.clone());
                let Some(app) = slot.borrow_mut().take() else {
                    return Err("the window's app is gone".into());
                };
                created.set(true);
                Ok(Box::new(Kept {
                    app: Some(app),
                    slot,
                    place,
                    again: &again,
                    remote: remote_session(),
                    #[cfg(target_os = "linux")]
                    frames: 0,
                    // Only Windows has sessions that move.
                    _session: cfg!(windows)
                        .then(|| {
                            let now = remote_session();
                            Watch::start(&cc.egui_ctx, SESSION_LOOK, now, |_| remote_session())
                        })
                        .flatten(),
                }))
            }),
        )
    }));
    let (result, no_loop) = ran(run, making_loop.get(), created.get());
    if let Some(app) = slot.borrow_mut().as_mut()
        && created.get()
    {
        app.for_new_window();
    }
    Opened {
        result,
        created: created.get(),
        again: again.get(),
        no_loop,
    }
}

/// The app of a window, given back to `slot` when eframe lets go of it.
struct Kept<'a, A: Redrawn> {
    app: Option<A>,
    slot: &'a std::cell::RefCell<Option<A>>,
    place: &'a std::cell::Cell<Option<egui::Pos2>>,
    again: &'a std::cell::Cell<bool>,
    /// Whether the window opened in a remote session: the graphics driver
    /// changes when it moves, and OpenGL may stop drawing (Remote Desktop has
    /// no OpenGL 2.0 of its own).
    remote: bool,
    /// The frames made, up to [`FRAMES_DRAWN`].
    #[cfg(target_os = "linux")]
    frames: u32,
    /// Has the window drawn when the session moves.
    _session: Option<Watch<bool>>,
}

impl<A: Redrawn> Kept<'_, A> {
    /// After a frame: notes where the window is, and closes it to be opened
    /// again when the session moved (`remote` says what it is now).
    fn after_frame(&mut self, ctx: &egui::Context, remote: impl FnOnce() -> bool) {
        if let Some(outer) = ctx.input(|i| i.viewport().outer_rect) {
            self.place.set(Some(outer.min));
        }
        if remote() != self.remote {
            eprintln!(
                "floe: the session moved to or from a remote desktop; opening the window again"
            );
            self.again.set(true);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl<A: Redrawn> eframe::App for Kept<'_, A> {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Some(app) = &mut self.app {
            app.ui(ui, frame);
        }
        #[cfg(target_os = "linux")]
        if self.frames < FRAMES_DRAWN {
            self.frames += 1;
            if self.frames == FRAMES_DRAWN {
                proto::crash::over();
            }
        }
        let ctx = ui.ctx().clone();
        self.after_frame(&ctx, remote_session);
    }
}

impl<A: Redrawn> Drop for Kept<'_, A> {
    fn drop(&mut self) {
        if let Some(app) = self.app.take() {
            *self.slot.borrow_mut() = Some(app);
        }
    }
}

/// How often a window looks whether the session moved.
const SESSION_LOOK: Duration = Duration::from_secs(1);

/// Whether this process runs in a remote desktop session.
fn remote_session() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
        // SAFETY: a plain call.
        unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
    }
    #[cfg(not(windows))]
    false
}

/// What says that the settings window (the info window with `info`) could
/// not open, in `lang`: a title and the text under it. `errors` are what
/// each way of drawing it said; `no_code`: the system lets no program make
/// code as it runs, which drew nothing; `settings` is the settings file.
fn not_opened_text(
    lang: Lang,
    info: bool,
    errors: &[String],
    no_code: bool,
    settings: Option<&Path>,
) -> (String, String) {
    let title = if info {
        E::NoInfoWindow
    } else {
        E::NoSettingsWindow
    };
    let mut parts = Vec::new();
    if NOT_GL.is_some()
        && errors
            .iter()
            .any(|e| e.to_ascii_lowercase().contains("opengl 2.0"))
    {
        parts.push(E::NoOpenGl.text(lang).to_string());
    }
    if no_code {
        parts.push(E::NoCodeMade.text(lang).to_string());
    }
    if !info {
        let file = settings.map_or_else(|| "floe.conf".into(), |p| p.display().to_string());
        parts.push(E::SetUpInFile.fill(lang, &file, ""));
    }
    parts.push(errors.join("\n"));
    (title.text(lang).to_string(), parts.join("\n\n"))
}

/// Says that a window could not open, where no window opens: a message box
/// on Windows, a notification elsewhere. `no_code` as in [`not_opened_text`].
fn tell_not_opened(info: bool, errors: &[String], no_code: bool) {
    let path = config::path();
    let lang = path
        .as_deref()
        .and_then(|p| config::load_keeping_secret(p).ok())
        .and_then(|(c, _)| c.language)
        .and_then(|c| Lang::from_code(&c))
        .unwrap_or_else(crate::i18n::detect);
    let (title, body) = not_opened_text(lang, info, errors, no_code, path.as_deref());
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MessageBoxW,
        };
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let (text, caption) = (wide(&format!("{title}\n\n{body}")), wide("Floe"));
        // SAFETY: both strings end in a NUL and outlive the call; no owner
        // window.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_OK | MB_ICONWARNING | MB_SETFOREGROUND,
            )
        };
    }
    #[cfg(not(windows))]
    crate::notify::window_not_opened(title, body);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    pub(super) const SECRET: &str = "abcde-fghjk-mnpqr-stuvw-xyz23-45678";

    #[test]
    fn a_floe_a_package_manager_keeps_shows_installed_by_it_and_no_install_button() {
        let own = "0.3.1 (abc1234)";
        // Not starting at login, as install::installed() then says it is
        // not installed: the card says who installed it all the same.
        for (kept, en, ko) in [
            (
                KeptBy::Deb,
                "Installed from the .deb package 0.3.1",
                "deb 패키지로 설치됨 0.3.1",
            ),
            (
                KeptBy::Rpm,
                "Installed from the .rpm package 0.3.1",
                "rpm 패키지로 설치됨 0.3.1",
            ),
            (
                KeptBy::System,
                "Installed by the system package manager 0.3.1",
                "시스템 패키지 관리자로 설치됨 0.3.1",
            ),
            (
                KeptBy::With("Homebrew"),
                "Installed with Homebrew 0.3.1",
                "Homebrew(으)로 설치됨 0.3.1",
            ),
        ] {
            for running in [None, Some("client")] {
                let s = kept_status(kept, own, running, Role::Client, Lang::En);
                assert_eq!(s.installed, (en.to_string(), Tone::Ok), "{kept:?}");
                assert_eq!(s.hint, None, "{kept:?}");
                assert!(!s.again);
                assert_ne!(s.button, Some(T::Install));
                assert_eq!(s.button, running.is_none().then_some(T::Start));
                let ko_s = kept_status(kept, own, running, Role::Client, Lang::Ko);
                assert_eq!(ko_s.installed.0, ko);
            }
        }
        // Starting at login or not, a Floe not kept by one is as before.
        let off = install_status(false, None, own, None, Role::Client, Lang::Ko);
        assert_eq!(off.installed.0, "설치 안 됨");
        assert_eq!(off.button, Some(T::Install));
        let on = install_status(true, Some(own), own, None, Role::Client, Lang::Ko);
        assert_eq!(on.installed.0, "설치됨 0.3.1 (abc1234)");
        assert_eq!(on.button, Some(T::Start));
        for lang in Lang::ALL {
            for k in [
                T::InstalledDeb,
                T::InstalledRpm,
                T::InstalledSystem,
                T::InstalledWith,
            ] {
                assert!(k.text(lang).contains("{version}"), "{k:?} {lang:?}");
            }
            assert!(T::InstalledWith.text(lang).contains("{by}"), "{lang:?}");
        }
    }

    #[test]
    fn one_update_button_shows_for_floe_and_its_helper_behind_together() {
        use crate::service::Gap;
        let own = "0.9.0 (abc1234)";
        // The installed Floe another version than this one, or this one;
        // the helper behind or not: the Update buttons that show.
        let shown = |installed_other: bool, helper_behind: bool| {
            let installed = if installed_other {
                "0.8.0 (def5678)"
            } else {
                own
            };
            let status = install_status(
                true,
                Some(installed),
                own,
                Some("server"),
                Role::Server,
                Lang::En,
            );
            let gap = helper_behind.then_some(Gap::OtherVersion);
            let (floe, helper) = updates_shown(status.button, gap);
            usize::from(floe) + usize::from(helper)
        };
        assert_eq!(shown(true, true), 1);
        assert_eq!(
            updates_shown(Some(T::Update), Some(Gap::OtherVersion)),
            (true, false),
            "Floe's, which puts the helper in place too"
        );
        assert_eq!(shown(true, false), 1);
        assert_eq!(shown(false, true), 1);
        assert_eq!(
            updates_shown(None, Some(Gap::OtherVersion)),
            (false, true),
            "the helper's alone"
        );
        assert_eq!(shown(false, false), 0);
        // Other gaps keep their own buttons, which are not updates.
        assert_eq!(
            updates_shown(Some(T::Update), Some(Gap::Stopped)),
            (true, false)
        );
    }

    #[test]
    fn the_answer_about_a_newer_floe_goes_back_as_an_exit_code() {
        for a in [Newer::Update, Newer::RunOnce, Newer::Cancel] {
            assert_eq!(Newer::of_code(Some(i32::from(a.code()))), a);
        }
        assert_eq!(Newer::of_code(None), Newer::RunOnce, "it did not start");
        assert_eq!(Newer::of_code(Some(1)), Newer::RunOnce, "no window");
    }

    #[test]
    fn the_window_about_a_newer_floe_is_as_tall_as_what_it_shows() {
        let ctx = egui::Context::default();
        let mut app = AskNewerApp {
            lang: Lang::Ko,
            theme: Theme::System,
            styled: false,
            installed: None,
            answer: None,
            sized: None,
        };
        let mut asked = Vec::new();
        let mut last_frame = Vec::new();
        for frame in 0..4 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(ASK_NEWER_WIDTH, 130.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| ask_newer_ui(&mut app, ui));
            out.textures_delta.clear();
            for c in out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.commands.clone())
                .unwrap_or_default()
            {
                if let egui::ViewportCommand::InnerSize(s) = c {
                    asked.push(s);
                    if frame == 3 {
                        last_frame.push(s);
                    }
                }
            }
        }
        // The fonts change on the first frame; then it stays as it is.
        assert!(!asked.is_empty() && last_frame.is_empty(), "{asked:?}");
        let h = asked[asked.len() - 1].y;
        assert_eq!(asked[asked.len() - 1].x, ASK_NEWER_WIDTH);
        // The question, the buttons and the margins: well short of the
        // 130 it was, under which room was left.
        assert!((60.0..120.0).contains(&h), "{h}");
        assert_eq!(app.answer, None);
    }

    #[test]
    fn the_question_about_a_newer_floe_names_both_versions() {
        assert_eq!(
            newer_question("0.2.0 (abc1234)", Some("0.1.9 (def5678)"), Lang::En),
            "This Floe (0.2.0) is newer than the one installed (0.1.9)."
        );
        assert_eq!(
            newer_question("0.2.0 (abc1234)", Some("0.2.0 (def5678)"), Lang::Ko),
            "설치된 Floe 0.2.0 (def5678)보다 새 버전(0.2.0 (abc1234))입니다."
        );
        assert_eq!(
            newer_question("0.2.0 (abc1234)", None, Lang::En),
            "This Floe (0.2.0) is newer than the one installed."
        );
        for lang in Lang::ALL {
            let q = newer_question("0.2.0 (abc1234)", Some("0.1.9 (def5678)"), lang);
            assert!(q.contains("0.2.0") && q.contains("0.1.9"), "{lang:?}: {q}");
            assert!(!q.contains('{'), "{lang:?}: {q}");
        }
    }

    #[test]
    fn the_dropped_input_notice_names_the_helper_checkbox_as_it_reads() {
        for lang in Lang::ALL {
            let p = crate::notify::Planner::new(lang, crate::notify::PACE);
            let crate::notify::Show::Note { body, .. } = p.input_dropped() else {
                panic!("not a note");
            };
            let label = T::SecureDesktop.text(lang);
            assert!(body.contains(label), "{lang:?}: {body:?} lacks {label:?}");
        }
    }

    fn server_form() -> Form {
        Form {
            role: Role::Server,
            secret: SECRET.into(),
            server: String::new(),
            name: String::new(),
            language: None,
            theme: Theme::System,
            listen_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: "24900".into(),
            cross: CrossMode::default(),
            cross_keys: config::CROSS_KEYS,
            next_screen: None,
            screens: vec![Screen {
                name: layout_conf::DEFAULT_NAME.into(),
                of: Of::Server,
                placement: Placement {
                    side: Side::Left,
                    align: Align::Center,
                    offset: -40,
                    server_monitor: Some(1),
                    split: None,
                },
            }],
            profile: config::DEFAULT_PROFILE.into(),
            profiles: Vec::new(),
            notify: true,
            max_copy: String::new(),
            secure_desktop: true,
            update_check: true,
            update_every: 6,
            swap_control_command: false,
            reverse_wheel: false,
        }
    }

    #[test]
    fn the_line_under_the_helper_checkbox_is_in_every_language() {
        use crate::service::Gap;
        assert!(!mended_here(Gap::OtherKey) && mended_here(Gap::Stopped));
        let gaps = [
            Gap::NotInstalled,
            Gap::Declined,
            Gap::BadFolder,
            Gap::Stopped,
            Gap::OtherKey,
            Gap::OtherVersion,
            Gap::StillOn,
        ];
        let v = Some("0.9.0 (abc1234)");
        for lang in Lang::ALL {
            for g in gaps {
                let (why, button) = gap_text(g, v, lang);
                assert!(!why.is_empty() && !button.is_empty(), "{lang:?} {g:?}");
                assert!(!why.contains('{'), "{lang:?} {g:?}: {why}");
                if lang != Lang::En {
                    assert_ne!(why, gap_text(g, v, Lang::En).0, "{lang:?} {g:?}");
                }
            }
            let mut said: Vec<String> = gaps.iter().map(|g| gap_text(*g, v, lang).0).collect();
            said.sort();
            said.dedup();
            assert_eq!(said.len(), gaps.len(), "{lang:?}: each gap says its own");
        }
        assert_eq!(
            gap_text(Gap::NotInstalled, None, Lang::Ko),
            (
                "아직 설치되지 않았습니다. 관리자 승인이 필요합니다.".to_string(),
                "설치"
            )
        );
        assert_eq!(
            gap_text(Gap::Declined, None, Lang::Ko),
            ("설치를 거절해서 꺼져 있습니다.".to_string(), "다시 설치")
        );
        assert_eq!(gap_text(Gap::BadFolder, None, Lang::En).1, "Install again");
        assert_eq!(
            gap_text(Gap::OtherVersion, v, Lang::En),
            (
                "The helper is another version: 0.9.0 (abc1234)".to_string(),
                "Update"
            )
        );
        assert_eq!(
            gap_text(Gap::OtherVersion, None, Lang::Ko).0,
            "도우미 버전을 알 수 없습니다. 업데이트하면 맞춰집니다."
        );
        for lang in Lang::ALL {
            let (why, _) = gap_text(Gap::OtherVersion, None, lang);
            assert!(!why.contains('?') && !why.contains('{'), "{lang:?}: {why}");
        }
        assert_eq!(gap_text(Gap::StillOn, None, Lang::En).1, "Uninstall");
    }

    #[test]
    fn the_install_section_says_what_is_done_and_which_button_does_the_rest() {
        const OWN: &str = "0.9.0 (abc1234)";
        let en = |installed, version, running, role| {
            install_status(installed, version, OWN, running, role, Lang::En)
        };
        assert_eq!(
            en(false, None, None, Role::Server),
            InstallStatus {
                installed: ("Not installed".into(), Tone::Off),
                running: ("Not running", Tone::Off),
                button: Some(T::Install),
                hint: Some(
                    "Press Install to keep Floe on this computer and start it at every login."
                        .into()
                ),
                again: false,
            }
        );
        // This version, not running: Start, which says what it does.
        assert_eq!(
            en(true, Some(OWN), None, Role::Client),
            InstallStatus {
                installed: ("Installed 0.9.0 (abc1234)".into(), Tone::Ok),
                running: ("Not running", Tone::Off),
                button: Some(T::Start),
                hint: None,
                again: true,
            }
        );
        // Nothing left to do: no main button.
        assert_eq!(
            en(true, Some(OWN), Some("server"), Role::Server),
            InstallStatus {
                installed: ("Installed 0.9.0 (abc1234)".into(), Tone::Ok),
                running: ("Running as server", Tone::Ok),
                button: None,
                hint: None,
                again: true,
            }
        );
        // Another build of the same version is another version too.
        assert_eq!(
            en(true, Some("0.9.0 (def5678)"), Some("server"), Role::Server),
            InstallStatus {
                installed: (
                    "The installed Floe is another version: 0.9.0 (def5678)".into(),
                    Tone::Warn
                ),
                running: ("Running as server", Tone::Ok),
                button: Some(T::Update),
                hint: None,
                again: true,
            }
        );
        assert_eq!(
            en(true, Some("0.8.0 (1234567)"), None, Role::Server)
                .hint
                .as_deref(),
            Some("Press Update to start Floe.")
        );
        // A newer version installed is not taken back to this one.
        for running in [None, Some("server")] {
            assert_eq!(
                en(true, Some("0.10.0 (fedcba9)"), running, Role::Server),
                InstallStatus {
                    installed: (
                        "A newer version is installed: 0.10.0 (fedcba9)".into(),
                        Tone::Warn
                    ),
                    running: if running.is_some() {
                        ("Running as server", Tone::Ok)
                    } else {
                        ("Not running", Tone::Off)
                    },
                    button: None,
                    hint: None,
                    again: false,
                }
            );
        }
        // An older one, or another build of this one, is updated, and this
        // one can be installed again over itself.
        assert_eq!(
            en(true, Some("0.8.0 (1234567)"), None, Role::Server).button,
            Some(T::Update)
        );
        assert!(en(true, Some(OWN), Some("server"), Role::Server).again);
        assert!(en(true, None, None, Role::Server).again);
        assert!(!en(false, None, None, Role::Server).again);
        // Put in place by a Floe that wrote no version file.
        let unknown = en(true, None, None, Role::Server);
        assert_eq!(
            unknown.installed,
            ("Installed, version unknown".into(), Tone::Warn)
        );
        assert_eq!(
            (unknown.button, unknown.hint.as_deref()),
            (
                Some(T::Update),
                Some("Press Update to bring it to this version.")
            )
        );
        assert_eq!(
            en(true, None, Some("server"), Role::Server).button,
            Some(T::Update)
        );
        // Running as the other role than the form's: it switches once saved.
        assert_eq!(
            en(true, Some(OWN), Some("client"), Role::Server).running,
            ("Running as client", Tone::Warn)
        );
        let ko = |installed, version| {
            install_status(installed, version, OWN, None, Role::Client, Lang::Ko)
        };
        assert_eq!(
            ko(false, None).hint.as_deref(),
            Some("설치를 누르면 Floe 를 이 컴퓨터에 두고 로그인할 때마다 시작합니다.")
        );
        assert_eq!(
            ko(true, Some("0.8.0 (1234567)")).installed.0,
            "설치된 Floe 가 다른 버전입니다: 0.8.0 (1234567)"
        );
        assert_eq!(ko(true, Some(OWN)).installed.0, "설치됨 0.9.0 (abc1234)");
        assert_eq!(
            ko(true, Some("1.0.0 (fedcba9)")).installed.0,
            "더 새 버전이 설치되어 있습니다: 1.0.0 (fedcba9)"
        );
        for lang in Lang::ALL {
            for (installed, version, running) in [
                (false, None, None),
                (true, Some(OWN), None),
                (true, Some("0.8.0 (1234567)"), Some("server")),
                (true, Some("1.0.0 (fedcba9)"), None),
                (true, None, None),
            ] {
                let s = install_status(installed, version, OWN, running, Role::Server, lang);
                let en = install_status(installed, version, OWN, running, Role::Server, Lang::En);
                assert!(!s.installed.0.contains('{'), "{lang:?}: {}", s.installed.0);
                assert!(!s.installed.0.contains('?'), "{lang:?}: {}", s.installed.0);
                if let Some(v) = version {
                    assert!(s.installed.0.contains(v), "{lang:?}: {}", s.installed.0);
                }
                if let Some(h) = &s.hint {
                    assert!(!h.contains('{'), "{lang:?}: {h}");
                    let b = s.button.expect("a hint names the button");
                    assert!(h.contains(b.text(lang)), "{lang:?}: {h}");
                }
                if lang != Lang::En {
                    assert_ne!(s.installed.0, en.installed.0, "{lang:?}");
                    assert_ne!(s.running.0, en.running.0, "{lang:?}");
                }
            }
        }
    }

    #[test]
    fn copies_going_are_asked_about_only_when_the_save_would_cut_them() {
        assert_eq!(
            copies_cut(Some("server"), Role::Client, false, 3),
            Some((Ask::Role, 3))
        );
        assert_eq!(
            copies_cut(Some("client"), Role::Server, true, 1),
            Some((Ask::Role, 1))
        );
        assert_eq!(
            copies_cut(Some("client"), Role::Client, false, 3),
            None,
            "same role, taken as it runs"
        );
        assert_eq!(
            copies_cut(Some("client"), Role::Client, true, 2),
            Some((Ask::Apply, 2)),
            "same role, run again"
        );
        assert_eq!(
            copies_cut(Some("server"), Role::Client, true, 0),
            None,
            "none going"
        );
        assert_eq!(copies_cut(None, Role::Client, true, 3), None, "none runs");
        assert_eq!(
            copies_cut_text(1, Lang::En),
            "A file copy in progress will be cut off."
        );
        assert_eq!(
            copies_cut_text(3, Lang::En),
            "3 file copies in progress will be cut off."
        );
        assert_eq!(
            copies_cut_text(3, Lang::Ko),
            "진행 중인 복사 3개가 끊깁니다."
        );
        assert_eq!(
            copies_cut_text(1, Lang::Ko),
            "진행 중인 복사 1개가 끊깁니다."
        );
        for lang in Lang::ALL {
            let many = copies_cut_text(12, lang);
            assert!(
                many.contains("12") && !many.contains('{'),
                "{lang:?}: {many}"
            );
            for q in [
                T::AskRole,
                T::AskInstallAgain,
                T::AskUninstall,
                T::AskUpdate,
                T::AskApply,
            ] {
                assert!(q.text(lang).ends_with(['?', '？']), "{lang:?} {q:?}");
            }
            assert!(!T::Change.text(lang).is_empty());
            assert!(!T::ApplyNow.text(lang).is_empty());
        }
    }

    /// Each text `app` draws in a frame with `events`, in a window tall
    /// enough for all of it, and where.
    pub(super) fn drawn_texts(
        ctx: &egui::Context,
        app: &mut SettingsApp,
        events: Vec<egui::Event>,
    ) -> Vec<(String, egui::Rect)> {
        fn find(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Vec(v) => v.iter().for_each(|s| find(s, out)),
                egui::Shape::Text(t) if !t.galley.text().is_empty() => out.push((
                    t.galley.text().to_string(),
                    t.galley.rect.translate(t.pos.to_vec2()),
                )),
                _ => {}
            }
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(WINDOW_SIZE[0], 2400.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| layout(app, ui));
        out.textures_delta.clear();
        let mut all = Vec::new();
        for c in &out.shapes {
            find(&c.shape, &mut all);
        }
        all
    }

    pub(super) fn set_update(app: &SettingsApp, s: UpdateState) {
        *app.update.lock().unwrap() = s;
    }

    pub(super) fn client_app_ko(path: &Path) -> (egui::Context, SettingsApp) {
        let mut app = SettingsApp::new(Some(path.to_path_buf()))
            .with_system_language(Lang::Ko)
            .with_monitors(two_monitors());
        app.form_mut().role = Role::Client;
        app.tab = Tab::Updates;
        let ctx = egui::Context::default();
        drawn_texts(&ctx, &mut app, vec![]);
        // In Korean whether or not this system has a font for it: what is
        // said is the same.
        app.lang = Lang::Ko;
        drawn_texts(&ctx, &mut app, vec![]);
        (ctx, app)
    }

    #[test]
    fn the_settings_window_shows_the_version_and_what_the_update_check_found() {
        let (path, dir) = temp_conf("update-states");
        let (ctx, mut app) = client_app_ko(&path);
        let shown = |app: &mut SettingsApp, s: UpdateState| {
            set_update(app, s);
            drawn_texts(&ctx, app, vec![]);
            drawn_texts(&ctx, app, vec![])
                .into_iter()
                .map(|(t, _)| t)
                .collect::<Vec<_>>()
        };
        let version = format!("버전 {}", env!("CARGO_PKG_VERSION"));
        let checking = shown(&mut app, UpdateState::Checking);
        let up = shown(&mut app, UpdateState::UpToDate);
        let out = shown(
            &mut app,
            UpdateState::Available(crate::update::Release::unreachable("9.9.9")),
        );
        let installing = shown(&mut app, UpdateState::Installing);
        let done = shown(&mut app, UpdateState::Done);
        let failed = shown(
            &mut app,
            UpdateState::Failed(crate::update::Error::Package {
                why: crate::update::PackageFailure::Cancelled,
                command: "sudo apt-get install -y /tmp/floe-update-0a1b/floe_9.9.9_amd64.deb"
                    .into(),
            }),
        );
        let check_failed = shown(
            &mut app,
            UpdateState::CheckFailed(crate::update::Error::NoTag),
        );
        remove(&path, &dir);
        for texts in [
            &checking,
            &up,
            &out,
            &installing,
            &done,
            &failed,
            &check_failed,
        ] {
            assert!(texts.contains(&version), "{texts:?}");
        }
        let has = |texts: &[String], t: &str| texts.iter().any(|x| x == t);
        assert!(has(&checking, "확인하는 중…"), "{checking:?}");
        assert!(has(&up, "최신 버전입니다"), "{up:?}");
        assert!(has(&out, "9.9.9 버전이 나왔습니다"), "{out:?}");
        assert!(has(&out, "9.9.9 설치"), "the button: {out:?}");
        assert!(!has(&up, "9.9.9 버전이 나왔습니다"));
        assert!(has(&installing, "설치하는 중…"), "{installing:?}");
        assert!(
            // On macOS it goes on about the permissions.
            done.iter()
                .any(|t| t.starts_with("업데이트함: 실행 중인 Floe 가 다시 시작합니다")),
            "{done:?}"
        );
        assert!(
            failed.iter().any(|t| t
                .starts_with("업데이트하지 못함: 비밀번호 입력 창을 취소했습니다")
                && t.contains(
                    "sudo apt-get install -y /tmp/floe-update-0a1b/floe_9.9.9_amd64.deb"
                )),
            "{failed:?}"
        );
        assert!(
            check_failed
                .iter()
                .any(|t| t == "업데이트를 확인할 수 없음: 최신 릴리스에 태그가 없습니다"),
            "{check_failed:?}"
        );
    }

    #[test]
    fn update_in_the_settings_window_installs_the_release_and_says_why_it_failed() {
        let (path, dir) = temp_conf("update-press");
        let (ctx, mut app) = client_app_ko(&path);
        set_update(
            &app,
            UpdateState::Available(crate::update::Release::unreachable("9.9.9")),
        );
        let texts = drawn_texts(&ctx, &mut app, vec![]);
        let badge = texts
            .iter()
            .find(|(t, _)| t == "9.9.9 버전이 나왔습니다")
            .map(|(_, r)| *r)
            .expect("the release offered");
        // The button under it.
        let at = texts
            .iter()
            .find(|(t, r)| t == "9.9.9 설치" && r.top() > badge.bottom())
            .map(|(_, r)| r.center())
            .unwrap_or_else(|| panic!("no button under {badge:?}: {texts:?}"));
        drawn_texts(&ctx, &mut app, vec![egui::Event::PointerMoved(at)]);
        drawn_texts(&ctx, &mut app, vec![button(at, true)]);
        drawn_texts(&ctx, &mut app, vec![button(at, false)]);
        // Installing on a thread of its own: a release that cannot be
        // checked fails before anything is downloaded.
        let mut state = None;
        for _ in 0..200 {
            let s = app.update.lock().unwrap().clone();
            if let UpdateState::Failed(e) = s {
                state = Some(e);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let e = state.expect("the install ended");
        let texts = drawn_texts(&ctx, &mut app, vec![]);
        remove(&path, &dir);
        let said = E::UpdateFailed.fill(Lang::Ko, &crate::error_text::update(&e, Lang::Ko), "");
        assert!(texts.iter().any(|(t, _)| *t == said), "{said}: {texts:?}");
    }

    #[test]
    fn update_in_the_settings_window_asks_first_while_copies_are_going() {
        let (path, dir) = temp_conf("update-ask");
        let (ctx, mut app) = client_app_ko(&path);
        let r = crate::update::Release::unreachable("9.9.9");
        set_update(&app, UpdateState::Available(r.clone()));
        app.choose_update(r, 2, &ctx);
        // An area shows from its second frame, once it knows its size.
        drawn_texts(&ctx, &mut app, vec![]);
        let texts = drawn_texts(&ctx, &mut app, vec![]);
        let asked = texts
            .iter()
            .find(|(t, _)| t.contains("진행 중인 복사 2개가 끊깁니다."))
            .unwrap_or_else(|| panic!("not asked: {texts:?}"));
        assert!(asked.0.ends_with("업데이트를 설치할까요?"), "{}", asked.0);
        // Cancelled: nothing installed, the release still offered.
        let cancel = texts
            .iter()
            .find(|(t, r)| t == "취소" && r.top() > asked.1.top())
            .map(|(_, r)| r.center())
            .expect("Cancel");
        drawn_texts(&ctx, &mut app, vec![egui::Event::PointerMoved(cancel)]);
        drawn_texts(&ctx, &mut app, vec![button(cancel, true)]);
        drawn_texts(&ctx, &mut app, vec![button(cancel, false)]);
        let texts = drawn_texts(&ctx, &mut app, vec![]);
        remove(&path, &dir);
        assert!(app.asking.is_none() && app.asking_update.is_none());
        assert!(matches!(
            *app.update.lock().unwrap(),
            UpdateState::Available(_)
        ));
        assert!(
            !texts
                .iter()
                .any(|(t, _)| t.contains("업데이트를 설치할까요?"))
        );
    }

    /// The commands a frame of `app` gives its window, asked to close when
    /// `close`.
    pub(super) fn window_commands(
        ctx: &egui::Context,
        app: &mut SettingsApp,
        close: bool,
    ) -> Vec<egui::ViewportCommand> {
        let mut input = egui::RawInput::default();
        if close {
            let root = input.viewports.entry(egui::ViewportId::ROOT).or_default();
            root.events.push(egui::ViewportEvent::Close);
        }
        let mut out = ctx.run_ui(input, |ui| layout(app, ui));
        out.textures_delta.clear();
        out.viewport_output
            .remove(&egui::ViewportId::ROOT)
            .map(|v| v.commands)
            .unwrap_or_default()
    }

    /// Draws `app` until its job is done.
    fn until_done(ctx: &egui::Context, app: &mut SettingsApp) -> Vec<egui::ViewportCommand> {
        let end = Instant::now() + Duration::from_secs(30);
        let mut said = Vec::new();
        while app.job.is_some() {
            assert!(Instant::now() < end, "the job never ended");
            std::thread::sleep(Duration::from_millis(5));
            said = window_commands(ctx, app, false);
        }
        said
    }

    /// Install, Uninstall and the input helper wait for a UAC prompt: the
    /// window goes on drawing, takes no other of them, and leaves the
    /// settings file alone until it is answered.
    #[test]
    fn a_job_that_waits_leaves_the_window_drawing_and_runs_alone() {
        let (path, dir) = temp_conf("job");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = format!("role = client\nserver = example.invalid\nsecret = {SECRET}\n");
        std::fs::write(&path, file).unwrap();
        let (ctx, mut app) = client_app_ko(&path);
        let offer = UpdateState::Available(crate::update::Release::unreachable("9.9.9"));
        set_update(&app, offer);
        let (answer, answered) = std::sync::mpsc::channel::<()>();
        app.start_job(&ctx, move || {
            let _ = answered.recv();
            Did::Installed("first".into(), true)
        });
        app.start_job(&ctx, || Did::Installed("second".into(), true));
        // Pressing Update does nothing meanwhile.
        let texts = drawn_texts(&ctx, &mut app, vec![]);
        let badge = texts
            .iter()
            .find(|(t, _)| t == "9.9.9 버전이 나왔습니다")
            .map(|(_, r)| *r)
            .expect("the release offered");
        let at = texts
            .iter()
            .find(|(t, r)| t == "9.9.9 설치" && r.top() > badge.bottom())
            .map(|(_, r)| r.center())
            .expect("Update");
        drawn_texts(&ctx, &mut app, vec![egui::Event::PointerMoved(at)]);
        drawn_texts(&ctx, &mut app, vec![button(at, true)]);
        drawn_texts(&ctx, &mut app, vec![button(at, false)]);
        let offered = matches!(*app.update.lock().unwrap(), UpdateState::Available(_));
        // Typed meanwhile, and settled.
        app.form_mut().notify = false;
        drawn_texts(&ctx, &mut app, vec![]);
        let long_ago = Instant::now().checked_sub(Duration::from_secs(60));
        app.changed_at = long_ago;
        drawn_texts(&ctx, &mut app, vec![]);
        let held = config::load(&path).unwrap().notify;
        let going = app.job.is_some();
        answer.send(()).unwrap();
        until_done(&ctx, &mut app);
        let note = app.install_note.clone();
        app.changed_at = app.changed_at.and(long_ago);
        drawn_texts(&ctx, &mut app, vec![]);
        let saved = config::load(&path).unwrap().notify;
        remove(&path, &dir);
        assert!(offered, "Update was pressed");
        assert!(going, "it ended before it was answered");
        assert_eq!(held, None, "saved during the job");
        assert_eq!(note.as_deref(), Some("first"));
        assert_eq!(saved, Some(false));
    }

    /// The program ends with its window: closed while a job goes on, it
    /// stays until that is done.
    #[test]
    fn the_window_closed_during_a_job_closes_after_it() {
        use egui::ViewportCommand as C;
        let (path, dir) = temp_conf("job-close");
        // Set up as a client: without a file Windows starts as a server, and
        // the role changed on an empty form keeps the window open to say why
        // it cannot be saved.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = format!("role = client\nserver = example.invalid\nsecret = {SECRET}\n");
        std::fs::write(&path, file).unwrap();
        let (ctx, mut app) = client_app_ko(&path);
        let (answer, answered) = std::sync::mpsc::channel::<()>();
        app.start_job(&ctx, move || {
            let _ = answered.recv();
            Did::Uninstalled(Ok(()))
        });
        let asked = window_commands(&ctx, &mut app, true);
        let waiting = window_commands(&ctx, &mut app, false);
        answer.send(()).unwrap();
        let done = until_done(&ctx, &mut app);
        let after = window_commands(&ctx, &mut app, true);
        remove(&path, &dir);
        assert!(asked.contains(&C::CancelClose), "{asked:?}");
        assert!(!waiting.contains(&C::Close), "{waiting:?}");
        assert!(done.contains(&C::Close), "{done:?}");
        assert!(!after.contains(&C::CancelClose), "{after:?}");
    }

    /// The input helper turned off is what the settings then say, and one
    /// that stayed on leaves them as they were.
    #[test]
    fn the_settings_say_off_once_the_input_helper_is() {
        let (path, dir) = temp_conf("job-helper");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = format!(
            "role = client\nserver = example.invalid\nsecret = {SECRET}\nsecure_desktop = on\n"
        );
        std::fs::write(&path, file).unwrap();
        let (ctx, mut app) = client_app_ko(&path);
        let said = |app: &SettingsApp| {
            let file = config::load(&path).unwrap().secure_desktop;
            (app.form().secure_desktop, file)
        };
        app.start_job(&ctx, || Did::HelperOff {
            was_on: true,
            said: Err(crate::service::Problem::Declined),
        });
        until_done(&ctx, &mut app);
        let declined = said(&app);
        app.start_job(&ctx, || Did::HelperOff {
            was_on: true,
            said: Ok(()),
        });
        until_done(&ctx, &mut app);
        let off = said(&app);
        remove(&path, &dir);
        assert_eq!(declined, (true, Some(true)));
        assert_eq!(off, (false, Some(false)));
    }

    /// The input helper is given what it has of a change once nothing is
    /// typed, and once: declined, that it has the old settings is said until
    /// it has the new ones.
    #[test]
    fn a_change_the_input_helper_has_too_is_given_to_it_once_typing_ends() {
        let (path, dir) = temp_conf("helper-due");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = format!("role = client\nserver = example.invalid\nsecret = {SECRET}\n");
        std::fs::write(&path, file).unwrap();
        let (ctx, mut app) = client_app_ko(&path);
        app.around.helper = crate::service::State {
            on: true,
            running: true,
            ..Default::default()
        };
        // Not in what the helper has.
        app.form_mut().notify = !app.form().notify;
        assert!(app.save(), "{:?}", app.error());
        let other = app.helper_due;

        app.form_mut().server = "other.invalid".into();
        assert!(app.save(), "{:?}", app.error());
        let due = app.helper_due;
        app.changed_at = None;
        app.around.helper.stale = true;
        let hidden = app.helper_left_old();
        app.esc_taken = true;
        app.mend_helper(&ctx);
        let typing = (app.helper_due, app.job.is_some());
        app.esc_taken = false;
        app.mend_helper(&ctx);
        let rested = (app.helper_due, app.job.is_some());
        until_done(&ctx, &mut app);

        // Drawn, the window looks at this computer's own helper on Windows.
        let old = crate::service::State {
            on: true,
            running: true,
            stale: true,
            ..Default::default()
        };
        app.start_job(&ctx, || {
            Did::HelperGiven(Some(Err(crate::service::Problem::Declined)))
        });
        until_done(&ctx, &mut app);
        app.around.helper = old;
        app.mend_helper(&ctx);
        let declined = (app.job.is_some(), app.helper_left_old());
        let dot = app.needs_a_look(Tab::Program);
        app.start_job(&ctx, || Did::HelperGiven(Some(Ok(()))));
        until_done(&ctx, &mut app);
        let given = app.helper_left_old();
        remove(&path, &dir);
        assert_eq!(other, None);
        assert_eq!(due, Some(HelperDue::Give));
        assert!(!hidden, "it is about to be given them");
        assert_eq!(typing, (Some(HelperDue::Give), false));
        assert_eq!(rested, (None, true));
        assert_eq!(declined, (false, true), "not asked again, but said");
        assert!(dot);
        assert!(!given);
    }

    #[test]
    fn a_window_closed_right_after_a_change_gives_it_to_the_input_helper_first() {
        type C = egui::ViewportCommand;
        let (path, dir) = temp_conf("helper-close");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = format!("role = client\nserver = example.invalid\nsecret = {SECRET}\n");
        std::fs::write(&path, file).unwrap();
        let (ctx, mut app) = client_app_ko(&path);
        app.around.helper = crate::service::State {
            on: true,
            running: true,
            ..Default::default()
        };
        app.form_mut().name = "laptop".into();
        let asked = window_commands(&ctx, &mut app, true);
        let saved = config::load(&path).unwrap().name;
        let done = until_done(&ctx, &mut app);
        let after = window_commands(&ctx, &mut app, true);
        remove(&path, &dir);
        assert_eq!(saved.as_deref(), Some("laptop"));
        assert!(asked.contains(&C::CancelClose), "{asked:?}");
        assert!(done.contains(&C::Close), "{done:?}");
        assert!(!after.contains(&C::CancelClose), "{after:?}");
    }

    #[test]
    fn the_windows_to_open_again_go_through_the_environment() {
        for w in [
            OpenWindows::default(),
            OpenWindows {
                settings: true,
                info: false,
            },
            OpenWindows {
                settings: false,
                info: true,
            },
            OpenWindows {
                settings: true,
                info: true,
            },
        ] {
            assert_eq!(OpenWindows::parse(&w.text()), w);
        }
        assert_eq!(
            OpenWindows {
                settings: true,
                info: true
            }
            .text(),
            "settings,info"
        );
        assert_eq!(
            OpenWindows::parse("info,bogus"),
            OpenWindows {
                settings: false,
                info: true
            }
        );
    }

    #[test]
    fn swap_control_command_is_offered_to_a_mac_client_and_written_when_on() {
        assert!(shows_swap_control_command(Role::Client, true));
        assert!(!shows_swap_control_command(Role::Server, true));
        assert!(!shows_swap_control_command(Role::Client, false));
        assert!(!shows_swap_control_command(Role::Server, false));
        let key = |c: &[(String, Option<String>)], k: &str| {
            c.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
        };
        let mut f = Form::from_config(&Config::default(), Role::Client);
        assert!(!f.swap_control_command, "off by default");
        f.secret = SECRET.into();
        f.server = "desk.lan".into();
        let c = f.changes().unwrap();
        assert_eq!(
            key(&c, "swap_control_command"),
            Some(None),
            "off is left out"
        );
        f.swap_control_command = true;
        let c = f.changes().unwrap();
        assert_eq!(key(&c, "swap_control_command"), Some(Some("on".into())));
        let text = apply("", &c);
        let back = Form::from_config(&config::parse(&text).unwrap(), Role::Client);
        assert!(back.swap_control_command, "{text}");
        // A server leaves the key as the file has it.
        let c = server_form().changes().unwrap();
        assert_eq!(key(&c, "swap_control_command"), None);
    }

    #[test]
    fn reverse_wheel_is_written_for_a_client_when_on() {
        let key = |c: &[(String, Option<String>)], k: &str| {
            c.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
        };
        let mut f = Form::from_config(&Config::default(), Role::Client);
        assert!(!f.reverse_wheel, "off by default");
        f.secret = SECRET.into();
        f.server = "desk.lan".into();
        let c = f.changes().unwrap();
        assert_eq!(key(&c, "reverse_wheel"), Some(None), "off is left out");
        f.reverse_wheel = true;
        let c = f.changes().unwrap();
        assert_eq!(key(&c, "reverse_wheel"), Some(Some("on".into())));
        let text = apply("", &c);
        let back = Form::from_config(&config::parse(&text).unwrap(), Role::Client);
        assert!(back.reverse_wheel, "{text}");
        // A server leaves the key as the file has it.
        let c = server_form().changes().unwrap();
        assert_eq!(key(&c, "reverse_wheel"), None);
    }

    #[test]
    fn the_update_check_goes_into_the_file_unless_it_is_the_default() {
        let key = |c: &[(String, Option<String>)], k: &str| {
            c.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
        };
        let d = Form::from_config(&Config::default(), Role::Client);
        assert!(d.update_check);
        assert_eq!(d.update_every, 6);
        let c = server_form().changes().unwrap();
        assert_eq!(key(&c, "update_check"), Some(None), "on is the default");
        assert_eq!(
            key(&c, "update_check_every"),
            Some(None),
            "6h is the default"
        );
        for (hours, _) in UPDATE_EVERY {
            let f = Form {
                update_check: false,
                update_every: hours,
                ..server_form()
            };
            let c = f.changes().unwrap();
            assert_eq!(key(&c, "update_check"), Some(Some("off".into())));
            let text = apply("", &c);
            let back = Form::from_config(&config::parse(&text).unwrap(), Role::Server);
            assert!(!back.update_check);
            assert_eq!(back.update_every, hours, "{text}");
        }
        let c = Form {
            update_every: 24 * 7,
            ..server_form()
        }
        .changes()
        .unwrap();
        assert_eq!(key(&c, "update_check_every"), Some(Some("1w".into())));
    }

    #[test]
    fn notifications_and_the_copy_limit_go_into_the_file() {
        let key = |c: &[(String, Option<String>)], k: &str| {
            c.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
        };
        let f = server_form();
        let c = f.changes().unwrap();
        assert_eq!(key(&c, "notify"), Some(None), "on is the default: left out");
        assert_eq!(key(&c, "max_copy_size"), Some(None));
        let f = Form {
            notify: false,
            max_copy: " 64 gb ".into(),
            ..server_form()
        };
        let c = f.changes().unwrap();
        assert_eq!(key(&c, "notify"), Some(Some("off".into())));
        assert_eq!(key(&c, "max_copy_size"), Some(Some("64G".into())));
        let text = apply("", &c);
        let back = Form::from_config(&config::parse(&text).unwrap(), Role::Server);
        assert!(!back.notify);
        assert_eq!(back.max_copy, "64G");
        let bad = Form {
            max_copy: "lots".into(),
            ..server_form()
        };
        let e = bad.changes().unwrap_err();
        assert_eq!(e.row(), Some("max_copy_size"), "{e:?}");
    }

    #[test]
    fn no_more_than_twenty_profiles_are_made_but_more_in_a_file_stay() {
        let ko = Lang::Ko;
        let mut f = server_form();
        for _ in 1..MAX_PROFILES {
            assert!(f.can_add_profile());
            let name = f.new_profile_name(ko);
            f.add_profile(f.check_profile_name(&name, ko, false).unwrap());
        }
        assert_eq!(f.profile_names().len(), MAX_PROFILES);
        assert!(!f.can_add_profile(), "the twentieth is the last");
        f.remove_profile();
        assert!(f.can_add_profile(), "one removed, one may be added");
        // A file that holds more is read in full.
        for n in 0..5 {
            f.profiles.push((format!("more {n}"), f.screens.clone()));
        }
        assert_eq!(f.profile_names().len(), MAX_PROFILES + 4);
        assert!(!f.can_add_profile());
        let full = T::ProfilesFull
            .text(ko)
            .replace("{max}", &MAX_PROFILES.to_string());
        assert!(full.contains("20"), "{full}");
    }

    #[test]
    fn profiles_are_added_used_renamed_and_removed() {
        let ko = Lang::Ko;
        let mut f = server_form();
        assert_eq!(f.profile_names(), [config::DEFAULT_PROFILE]);
        // The only one cannot go.
        f.remove_profile();
        assert_eq!(f, server_form());
        let first = f.screens.clone();
        let name = f.new_profile_name(ko);
        assert_eq!(name, "프로필 2");
        f.add_profile(f.check_profile_name(&name, ko, false).unwrap());
        assert_eq!(f.profile, "프로필 2");
        assert_eq!(f.screens, first, "a new profile starts as a copy");
        assert_eq!(f.new_profile_name(ko), "프로필 3");
        // Names taken, whatever the case, the default one also as shown.
        let taken = |f: &Form, n: &str| f.check_profile_name(n, ko, false).unwrap_err();
        assert_eq!(
            taken(&f, "프로필 2"),
            ProfileNameError::Taken("프로필 2".into())
        );
        assert_eq!(taken(&f, "기본"), ProfileNameError::Taken("기본".into()));
        assert_eq!(taken(&f, "DEFAULT"), ProfileNameError::Taken("기본".into()));
        assert_eq!(taken(&f, "  "), ProfileNameError::Required);
        assert_eq!(taken(&f, "a.b"), ProfileNameError::Made);
        assert_eq!(
            f.check_profile_name("프로필 2", ko, true),
            Ok("프로필 2".into())
        );
        assert_eq!(f.check_profile_name(" 집 ", ko, false), Ok("집".into()));
        // The new one changes on its own; the default keeps its layout.
        f.screens[0].placement.side = Side::Top;
        f.use_profile(config::DEFAULT_PROFILE);
        assert_eq!(f.profile, config::DEFAULT_PROFILE);
        assert_eq!(f.screens, first);
        assert_eq!(f.profiles[0].0, "프로필 2");
        assert_eq!(f.profiles[0].1[0].placement.side, Side::Top);
        f.use_profile("none such");
        assert_eq!(f.profile, config::DEFAULT_PROFILE);
        f.use_profile("프로필 2");
        f.rename_profile("집".into());
        assert_eq!(f.profile_names(), [config::DEFAULT_PROFILE, "집"]);
        // Removing the one in use goes to the first of the others.
        f.remove_profile();
        assert_eq!(f.profile, config::DEFAULT_PROFILE);
        assert_eq!(f.screens, first);
        assert!(f.profiles.is_empty());
        f.remove_profile();
        assert_eq!(f.profile, config::DEFAULT_PROFILE);
    }

    #[test]
    fn a_profile_used_is_what_the_server_reads() {
        let (path, dir) = temp_conf("profiles");
        let profiles = path.with_file_name(config::PROFILES_FILE);
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let read = |p: &Path| std::fs::read_to_string(p).unwrap();
        // A file from before profiles: its layout is the default profile.
        std::fs::write(&path, format!("secret = {SECRET}\nside = left\n# kept\n")).unwrap();
        let cfg = config::load(&path).unwrap();
        let mut f = Form::from_config(&cfg, Role::Server);
        assert_eq!(f.profile, config::DEFAULT_PROFILE);
        assert!(f.profiles.is_empty());
        // Saved as it is, no profile key and no profiles file is written.
        save(&path, &f).unwrap();
        assert!(!read(&path).contains("profile"), "{}", read(&path));
        assert!(!profiles.exists());
        let server_side = |path: &Path| {
            let c = config::load(path).unwrap();
            let id = config::server_identity(Some(path)).unwrap();
            let s = config::server_settings(Config::default(), c, Some(path), id).unwrap();
            s.clients.iter().map(|p| p.side).collect::<Vec<_>>()
        };
        assert_eq!(server_side(&path), [Side::Left]);
        let settings_alone = |path: &Path| {
            let text = read(path);
            assert!(!text.contains("profile"), "{text}");
            config::parse(&text).unwrap()
        };
        // Added: the new one is in use, the left one is kept beside.
        f.add_profile("Office".into());
        f.screens[0].placement.side = Side::Right;
        save(&path, &f).unwrap();
        assert_eq!(server_side(&path), [Side::Right]);
        assert_eq!(settings_alone(&path).side, Some(Side::Right));
        assert!(read(&path).contains("# kept\n"));
        let text = read(&profiles);
        assert!(text.starts_with('#'), "{text}");
        assert!(text.contains("profile = Office\n"), "{text}");
        assert!(text.contains("profile.default.side = left\n"), "{text}");
        assert!(!text.contains("profile.Office."), "{text}");
        // Read back, the form is the one saved.
        let app = SettingsApp::new(Some(path.clone()));
        assert_eq!(app.form.profile, f.profile);
        assert_eq!(app.form.profiles, f.profiles);
        assert_eq!(app.form.screens, f.screens);
        // Using the other profile changes what the server reads, and the
        // profiles file keeps the one left.
        f.use_profile(config::DEFAULT_PROFILE);
        save(&path, &f).unwrap();
        assert_eq!(server_side(&path), [Side::Left]);
        assert_eq!(settings_alone(&path).side, Some(Side::Left));
        let text = read(&profiles);
        assert!(text.contains("profile = default\n"), "{text}");
        assert!(text.contains("profile.Office.side = right\n"), "{text}");
        assert!(!text.contains("profile.default."), "{text}");
        // Renamed: only the profiles file changes.
        let before = read(&path);
        f.rename_profile("Home".into());
        save(&path, &f).unwrap();
        assert_eq!(read(&path), before);
        let text = read(&profiles);
        assert!(text.contains("profile = Home\n"), "{text}");
        assert!(text.contains("profile.Office.side = right\n"), "{text}");
        let back = Form::from_config(
            &with_profiles(
                config::load(&path).unwrap(),
                config::load_profiles(&path).unwrap(),
            ),
            Role::Server,
        );
        assert_eq!(
            (back.profile, back.profiles),
            (f.profile.clone(), f.profiles.clone())
        );
        // Removed down to one: the profiles file names it and holds no other.
        f.remove_profile();
        assert_eq!(f.profile, "Office");
        save(&path, &f).unwrap();
        assert_eq!(server_side(&path), [Side::Right]);
        let text = read(&profiles);
        assert!(text.contains("profile = Office\n"), "{text}");
        assert!(!text.contains("profile."), "{text}");
        f.rename_profile(config::DEFAULT_PROFILE.into());
        save(&path, &f).unwrap();
        let text = read(&profiles);
        assert_eq!(text, config::PROFILES_HEAD);
        assert_eq!(config::load_profiles(&path).unwrap(), Config::default());
        assert_eq!(server_side(&path), [Side::Right]);
        remove(&path, &dir);
    }

    #[test]
    fn profile_lines_of_the_settings_file_are_moved_as_it_is_read() {
        let (path, dir) = temp_conf("profiles-moved");
        let profiles = path.with_file_name(config::PROFILES_FILE);
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        // As a development build wrote it.
        std::fs::write(
            &path,
            format!(
                "secret = {SECRET}\nside = left\nprofile = Home\n# kept\n\
                 profile.Office.side = top\nprofile.Office.client.tab.side = right\n"
            ),
        )
        .unwrap();
        let app = SettingsApp::new(Some(path.clone()));
        assert_eq!(app.form.profile, "Home");
        assert_eq!(app.form.profile_names(), ["Home", "Office"]);
        let office = &app.form.profiles[0].1;
        assert_eq!(office[0].placement.side, Side::Top);
        assert_eq!(office[1].name, "tab");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, format!("secret = {SECRET}\nside = left\n# kept\n"));
        let text = std::fs::read_to_string(&profiles).unwrap();
        assert!(text.contains("profile = Home\n"), "{text}");
        assert!(
            text.contains("profile.Office.client.tab.side = right\n"),
            "{text}"
        );
        // The move is taken in, not held as a change made outside.
        let mut app = app;
        app.look_at_file();
        assert!(!app.outside);
        assert_eq!(app.form.profile, "Home");
        remove(&path, &dir);
    }

    pub(super) fn temp_conf(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("floe-settings-{name}-{}", std::process::id()));
        (dir.join("floe").join("floe.conf"), dir)
    }

    pub(super) fn remove(path: &Path, dir: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_file_name(config::KEY_FILE));
        let _ = std::fs::remove_file(path.with_file_name(config::PROFILES_FILE));
        let _ = std::fs::remove_file(path.with_file_name(crate::known_screens::FILE));
        let _ = std::fs::remove_file(path.with_file_name(crate::update_check::FILE));
        let _ = std::fs::remove_dir(dir.join("floe"));
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn languages() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        use crate::i18n::{from_env, from_langid};
        assert_eq!(from_env(env(&[("LANG", "ko_KR.UTF-8")])), Lang::Ko);
        assert_eq!(
            from_env(env(&[("LANG", "ko_KR.UTF-8"), ("LC_ALL", "en_US.UTF-8")])),
            Lang::En
        );
        assert_eq!(from_env(env(&[("LANG", "de_DE")])), Lang::De);
        assert_eq!(from_env(env(&[("LANG", "zh_TW.UTF-8")])), Lang::ZhTw);
        assert_eq!(from_env(env(&[])), Lang::En);
        assert_eq!(from_langid(0x0412), Lang::Ko);
        assert_eq!(from_langid(0x0411), Lang::Ja);
        assert_eq!(Lang::from_code("zh-cn"), Some(Lang::ZhCn));
        for l in Lang::ALL {
            assert!(!T::Close.text(l).is_empty(), "{l:?}");
        }
    }

    #[test]
    fn the_role_follows_the_file() {
        let side = config::parse("side = right\nserver = example.invalid\n").unwrap();
        assert_eq!(role_of(&side, false), Role::Server);
        let client = config::parse("server = example.invalid\n").unwrap();
        assert_eq!(role_of(&client, true), Role::Client);
        // A server set up before the file said its role: clients placed.
        let placed = config::parse("client.lap.side = right\n").unwrap();
        assert_eq!(role_of(&placed, false), Role::Server);
        assert_eq!(role_of(&Config::default(), true), Role::Server);
        assert_eq!(role_of(&Config::default(), false), Role::Client);
    }

    #[test]
    fn the_form_reads_the_file() {
        let cfg = config::parse(&format!(
            "secret = {SECRET}\nlisten = 192.0.2.1:25000\nside = left\nalign = center\noffset = -40\nserver_monitor = 1\n"
        ))
        .unwrap();
        let f = Form::from_config(&cfg, Role::Server);
        assert_eq!(f.port, "25000");
        assert_eq!(f.listen_ip, "192.0.2.1".parse::<IpAddr>().unwrap());
        let want = Form {
            listen_ip: f.listen_ip,
            port: "25000".into(),
            ..server_form()
        };
        assert_eq!(f, want);
        let d = Form::from_config(&Config::default(), Role::Client);
        assert_eq!(d.port, proto::DEFAULT_PORT.to_string());
        assert_eq!(d.screens.len(), 1, "one screen to drag from the start");
        assert_eq!(d.screens[0].placement, Placement::default());
        assert_eq!(d.secret, "");
    }

    fn owned(c: &[(String, Option<String>)]) -> Vec<(&str, Option<String>)> {
        // These lines are the same in every form here.
        c.iter()
            .filter(|(k, _)| {
                ![
                    "language",
                    "theme",
                    "role",
                    "notify",
                    "max_copy_size",
                    "update_check",
                    "update_check_every",
                ]
                .contains(&k.as_str())
            })
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect()
    }

    #[test]
    fn defaults_write_only_keys_a_floe_0_1_reads() {
        let old = [
            "secret",
            "listen",
            "side",
            "align",
            "offset",
            "server_monitor",
            "server",
            "name",
            "role",
            "language",
            "notify",
            "max_copy_size",
        ];
        let old_key = |k: &str| {
            old.contains(&k)
                || k.strip_prefix("client.")
                    .and_then(|r| r.rsplit_once('.'))
                    .is_some_and(|(_, p)| {
                        ["side", "of", "align", "offset", "server_monitor"].contains(&p)
                    })
        };
        let mut server = Form::from_config(&Config::default(), Role::Server);
        server.secret = SECRET.into();
        server.add_profile("Office".into());
        let mut client = Form::from_config(&Config::default(), Role::Client);
        client.secret = SECRET.into();
        client.server = "desk.lan".into();
        for f in [server, client] {
            let text = apply("", &f.changes().unwrap());
            assert!(text.contains("role = "), "{text}");
            for k in text.lines().filter_map(line_key) {
                assert!(old_key(k), "{k} in {text}");
            }
        }
    }

    #[test]
    fn server_changes() {
        let f = server_form();
        let c = f.changes().unwrap();
        let want: Vec<(&str, Option<String>)> = vec![
            ("secret", Some(SECRET.into())),
            ("listen", Some("0.0.0.0:24900".into())),
            ("cross", None),
            ("cross_keys", None),
            ("next_screen_hotkey", None),
            ("side", Some("left".into())),
            ("align", Some("center".into())),
            ("offset", Some("-40".into())),
            ("server_monitor", Some("1".into())),
            ("split", None),
        ];
        assert_eq!(owned(&c), want);
        // Proportional writes offset 0, which the server requires.
        let mut p = server_form();
        p.screens[0].placement.align = Align::Proportional;
        p.screens[0].placement.server_monitor = None;
        let c = p.changes().unwrap();
        assert!(owned(&c).contains(&("offset", Some("0".into()))), "{c:?}");
        assert!(owned(&c).contains(&("server_monitor", None)), "{c:?}");
        for (port, ok) in [
            ("0", false),
            ("65536", false),
            ("x", false),
            (" 25000 ", true),
        ] {
            let f = Form {
                port: port.into(),
                ..server_form()
            };
            assert_eq!(f.changes().is_ok(), ok, "{port}");
        }
        let e = Form {
            secret: "  ".into(),
            ..server_form()
        };
        // Left empty, the secret in the file stays: no key for it.
        let c = e.changes().unwrap();
        assert!(!c.iter().any(|(k, _)| k == "secret"), "{c:?}");
        let e = Form {
            secret: "short".into(),
            ..server_form()
        };
        assert!(
            e.changes()
                .unwrap_err()
                .text(Lang::En)
                .starts_with("Secret: ")
        );
    }

    #[test]
    fn client_changes() {
        let f = Form {
            role: Role::Client,
            server: " example.invalid:25000 ".into(),
            ..server_form()
        };
        assert_eq!(
            owned(&f.changes().unwrap()),
            vec![
                ("secret", Some(SECRET.to_string())),
                ("secure_desktop", None),
                ("swap_control_command", None),
                ("reverse_wheel", None),
                ("server", Some("example.invalid:25000".to_string())),
                ("name", None),
            ]
        );
        // Off is written, and read back so; a server's form leaves the key
        // as the file has it.
        let off = Form {
            secure_desktop: false,
            ..f.clone()
        };
        let c = off.changes().unwrap();
        assert!(
            owned(&c).contains(&("secure_desktop", Some("off".into()))),
            "{c:?}"
        );
        let back = Form::from_config(&config::parse(&apply("", &c)).unwrap(), Role::Client);
        assert!(!back.secure_desktop);
        let back = Form::from_config(&config::parse("").unwrap(), Role::Client);
        assert!(
            back.secure_desktop,
            "a file without the key wants the helper"
        );
        let server = server_form().changes().unwrap();
        assert!(
            server.iter().all(|(k, _)| k != "secure_desktop"),
            "{server:?}"
        );
        let e = Form {
            server: String::new(),
            ..f
        };
        let refused = e.changes().unwrap_err();
        assert_eq!(refused.row(), Some("server"));
        assert_eq!(
            refused.text(Lang::En),
            "The server is required: HOST or HOST:PORT"
        );
        assert_eq!(
            refused.text(Lang::Ko),
            "서버 주소를 넣으세요(HOST 또는 HOST:PORT)"
        );
    }

    #[test]
    fn a_client_name_is_saved_composed() {
        let f = Form {
            role: Role::Client,
            server: "example.invalid".into(),
            name: "\u{1102}\u{1169}\u{1110}\u{1173}\u{1107}\u{116e}\u{11a8}".into(),
            ..server_form()
        };
        let changes = f.changes();
        assert_eq!(
            changes.map(|c| owned(&c).last().cloned().map(|(k, v)| (k.to_string(), v))),
            Ok(Some(("name".to_string(), Some("노트북".to_string()))))
        );
    }

    #[test]
    fn dropping_and_applying_keep_other_lines() {
        let text = "# mine\nserver_monitor = 2 # was\nside = right\nserver_monitor=3\n";
        assert_eq!(drop_key(text, "server_monitor"), "# mine\nside = right\n");
        assert_eq!(
            drop_key("# server_monitor = 1\n", "server_monitor"),
            "# server_monitor = 1\n"
        );
        let out = apply(
            text,
            &[
                ("side".to_string(), Some("top".into())),
                ("server_monitor".to_string(), None),
            ],
        );
        assert_eq!(out, "# mine\nside = top\n");
    }

    #[cfg(unix)]
    #[test]
    fn saving_never_cuts_the_file_short_and_keeps_a_link_to_it() {
        let (path, dir) = temp_conf("save-whole");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let real = path.with_file_name("real.conf");
        let text = "# my floe\nname = desk\n";
        std::fs::write(&real, text).unwrap();
        std::os::unix::fs::symlink("real.conf", &path).unwrap();
        let mut before = std::fs::File::open(&real).unwrap();
        let saved = save(&path, &server_form());
        let mut old = String::new();
        std::io::Read::read_to_string(&mut before, &mut old).unwrap();
        let is_link = std::fs::symlink_metadata(&path).unwrap().is_symlink();
        let new = std::fs::read_to_string(&real).unwrap();
        std::fs::remove_file(&real).unwrap();
        remove(&path, &dir);
        saved.unwrap();
        assert_eq!(old, text, "the file from before is whole");
        assert!(is_link);
        assert!(new.starts_with(text) && new.contains(SECRET), "{new}");
    }

    #[test]
    fn saving_writes_the_keys_and_keeps_the_rest() {
        let (path, dir) = temp_conf("save");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "# my floe\nname = desk # keep\nserver_monitor = 0\nserver = example.invalid\n",
        )
        .unwrap();
        let mut f = server_form();
        f.screens[0].placement.server_monitor = None;
        let r = save(&path, &f);
        let text = std::fs::read_to_string(&path).unwrap();
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777
        };
        remove(&path, &dir);
        r.unwrap();
        assert_eq!(
            text,
            format!(
                "# my floe\nname = desk # keep\nserver = example.invalid\nrole = server\nsecret = {SECRET}\n\
                 listen = 0.0.0.0:24900\nside = left\nalign = center\noffset = -40\n"
            )
        );
        #[cfg(unix)]
        assert_eq!(mode, 0o600);
        let cfg = config::parse(&text).unwrap();
        assert_eq!(cfg.side, Some(Side::Left));
        assert_eq!(cfg.server_monitor, None);
        assert_eq!(cfg.name.as_deref(), Some("desk"));
    }

    #[test]
    fn a_settings_file_with_a_byte_order_mark_is_saved_and_read_back_without_it() {
        let (path, dir) = temp_conf("bom");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "\u{feff}role = server\n# my floe\nname = desk\nserver = example.invalid\n",
        )
        .unwrap();
        let f = server_form();
        let first = save(&path, &f);
        let text = std::fs::read_to_string(&path).unwrap();
        let second = save(&path, &f);
        let again = std::fs::read_to_string(&path).unwrap();
        remove(&path, &dir);
        first.unwrap();
        second.unwrap();
        assert!(text.starts_with("role = server\n# my floe\n"), "{text:?}");
        assert_eq!(text.lines().filter(|l| l.contains("role")).count(), 1);
        let cfg = config::parse(&text).unwrap();
        assert_eq!(cfg.role.as_deref(), Some("server"));
        assert_eq!(cfg.name.as_deref(), Some("desk"));
        assert_eq!(again, text);
        assert_eq!(
            drop_key("\u{feff}side = left\nname = desk\n", "side"),
            "name = desk\n"
        );
    }

    #[test]
    fn the_theme_is_saved_and_read_back_and_system_leaves_it_out() {
        let (path, dir) = temp_conf("theme");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = server_form();
        let mut said = Vec::new();
        for theme in [Theme::Dark, Theme::Light, Theme::System] {
            f.theme = theme;
            let r = save(&path, &f);
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let back = config::parse(&text).map(|c| Form::from_config(&c, Role::Server).theme);
            said.push((
                r.is_ok(),
                text.lines().any(|l| l.starts_with("theme")),
                back,
            ));
        }
        remove(&path, &dir);
        assert_eq!(
            said,
            [
                (true, true, Ok(Theme::Dark)),
                (true, true, Ok(Theme::Light)),
                (true, false, Ok(Theme::System)),
            ]
        );
        assert_eq!(
            Theme::of(Some("dark")).preference(),
            egui::ThemePreference::Dark
        );
        assert_eq!(Theme::of(None).preference(), egui::ThemePreference::System);
    }

    #[test]
    fn saving_refuses_a_file_that_would_not_read_back() {
        let (path, dir) = temp_conf("refuse");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "colour = blue\n").unwrap();
        let r = save(&path, &server_form());
        let text = std::fs::read_to_string(&path).unwrap();
        remove(&path, &dir);
        let e = r.unwrap_err();
        assert_eq!(e.row(), None);
        let en = e.text(Lang::En);
        assert!(en.contains("unknown key \"colour\""), "{en}");
        let ko = e.text(Lang::Ko);
        assert!(
            ko.ends_with("1번째 줄: 알 수 없는 키입니다: \"colour\""),
            "{ko}"
        );
        assert_eq!(text, "colour = blue\n", "nothing written");
    }

    #[test]
    fn a_line_that_does_not_read_does_not_empty_the_form() {
        let (path, dir) = temp_conf("bad-line");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let start = "role = server\nlisten = 0.0.0.0:25000\nclient.mac.side = left\n";
        std::fs::write(&path, format!("{start}theme = blue\n")).unwrap();
        let mut app = SettingsApp::new(Some(path.clone()));
        let said = app.error().unwrap_or_default().to_string();
        let shown = (app.form().port.clone(), app.form().screens.len());
        app.form_mut().notify = false;
        let saved = app.save();
        let text = std::fs::read_to_string(&path).unwrap();
        // A screen's own line, and one of a profile: not in the form, so
        // nothing is written over them.
        let layout = format!("{start}client.pc.side = lft\n");
        std::fs::write(&path, &layout).unwrap();
        app.reload();
        app.form_mut().notify = true;
        let over_layout = app.save();
        let kept = std::fs::read_to_string(&path).unwrap();
        let profiles = "profile.work.client.pc.side = lft\n";
        std::fs::write(&path, start).unwrap();
        std::fs::write(config::profiles_path(&path), profiles).unwrap();
        app.reload();
        app.form_mut().notify = false;
        let over_profiles = app.save();
        let kept_profiles = std::fs::read_to_string(config::profiles_path(&path)).unwrap();
        remove(&path, &dir);
        assert!(said.contains("line 4: "), "{said}");
        assert_eq!(shown, ("25000".to_string(), 1));
        assert!(saved);
        assert!(text.contains("listen = 0.0.0.0:25000\n"), "{text}");
        assert!(text.contains("client.mac.side = left\n"), "{text}");
        assert!(text.contains("\n# theme = blue\n"), "{text}");
        assert_eq!((over_layout, kept), (false, layout));
        assert_eq!((over_profiles, kept_profiles.as_str()), (false, profiles));
    }

    #[test]
    fn a_made_up_secret_in_the_file_shows_at_its_row_and_a_new_one_saves() {
        let (path, dir) = temp_conf("weak-secret");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "role = server\nsecret = correcthorsebatterystaple\nlisten = 0.0.0.0:25000\n\
             side = left\nalign = center\n",
        )
        .unwrap();
        let mut app = SettingsApp::new(Some(path.clone()));
        let e = app.error().unwrap_or_default().to_string();
        assert!(
            e.starts_with("Secret: not a secret made by `floe pair`"),
            "{e}"
        );
        assert_eq!(app.error.as_ref().and_then(FormError::row), Some("secret"));
        // The rest of the file is in the form, not the defaults.
        assert_eq!(app.form().port, "25000");
        assert_eq!(app.form().screens.len(), 1);
        assert_eq!(app.form().screens[0].placement.side, Side::Left);
        // Saved as it is, the made-up secret is refused again.
        assert!(!app.save());
        assert!(app.error().unwrap().starts_with("Secret: "));
        app.form_mut().secret = crate::new_secret().unwrap();
        assert!(app.save(), "{:?}", app.error());
        let cfg = config::load(&path).unwrap();
        remove(&path, &dir);
        assert_eq!(cfg.secret.as_deref(), Some(app.form().secret.as_str()));
        assert_eq!(cfg.side, Some(Side::Left));
        assert_eq!(cfg.align, Some(Align::Center));
        assert_eq!(cfg.listen, Some("0.0.0.0:25000".parse().unwrap()));
    }

    #[test]
    fn only_saving_what_is_read_as_it_starts_runs_it_again() {
        let (path, dir) = temp_conf("reruns");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = format!("role = client\nserver = example.invalid\nsecret = {SECRET}\n");
        std::fs::write(&path, &file).unwrap();
        let mut app = SettingsApp::new(Some(path.clone()));
        let mut reruns = Vec::new();
        reruns.push(save_reruns(&path, app.form()));
        app.form_mut().notify = false;
        reruns.push(save_reruns(&path, app.form()));
        app.form_mut().language = Some(Lang::Ko);
        reruns.push(save_reruns(&path, app.form()));
        app.form_mut().max_copy = "2G".into();
        reruns.push(save_reruns(&path, app.form()));
        assert!(app.save(), "{:?}", app.error());
        reruns.push(save_reruns(&path, app.form()));
        app.form_mut().server = "other.invalid".into();
        reruns.push(save_reruns(&path, app.form()));
        app.form_mut().server = "example.invalid".into();
        app.form_mut().name = "desk".into();
        reruns.push(save_reruns(&path, app.form()));
        // One that would not save: nothing runs again.
        app.form_mut().max_copy = "lots".into();
        reruns.push(save_reruns(&path, app.form()));
        remove(&path, &dir);
        assert_eq!(
            reruns,
            [false, false, false, false, false, true, true, false]
        );
        // A server's file written by hand: the window writes the defaults
        // out, which change nothing the server runs with.
        let (path, dir) = temp_conf("reruns-server");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = format!("role = server\nsecret = {SECRET}\nclient.desk.side = right\n");
        std::fs::write(&path, &file).unwrap();
        let mut app = SettingsApp::new(Some(path.clone()));
        app.form_mut().language = Some(Lang::De);
        let language = save_reruns(&path, app.form());
        app.form_mut().port = "25000".into();
        let port = save_reruns(&path, app.form());
        remove(&path, &dir);
        assert_eq!((language, port), (false, true));
    }

    #[test]
    fn a_file_changed_outside_is_taken_in_or_not_saved_over_unasked() {
        let (path, dir) = temp_conf("outside");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = format!("role = client\nserver = example.invalid\nsecret = {SECRET}\n");
        std::fs::write(&path, &file).unwrap();
        let mut app = SettingsApp::new(Some(path.clone()));
        // Nothing waits to be saved here: the form takes the file as it is.
        std::fs::write(&path, format!("{file}name = other\n")).unwrap();
        app.look_at_file();
        let taken = (app.outside, app.form().name.clone());
        // A change here not saved yet: the file is not saved over.
        app.form_mut().notify = false;
        std::fs::write(&path, format!("{file}name = third\n")).unwrap();
        app.look_at_file();
        let held = (app.outside, app.form().notify, app.form().name.clone());
        let saved_over = app.save();
        let untouched = config::load(&path).unwrap();
        // Loading the file drops the change.
        app.reload();
        let loaded = (app.outside, app.form().notify, app.form().name.clone());
        // Changed outside just before a save: not saved, until kept.
        app.form_mut().notify = false;
        std::fs::write(&path, format!("{file}name = fourth\n")).unwrap();
        let raced = (app.save(), app.outside);
        app.keep_mine();
        let kept = (app.outside, config::load(&path).unwrap());
        // What the window saved itself is no change from outside.
        app.form_mut().notify = true;
        let again = (app.save(), app.outside);
        remove(&path, &dir);
        assert_eq!(taken, (false, "other".to_string()));
        assert_eq!(held, (true, false, "other".to_string()));
        assert!(!saved_over);
        assert_eq!(untouched.name.as_deref(), Some("third"));
        assert_eq!(untouched.notify, None);
        assert_eq!(loaded, (false, true, "third".to_string()));
        assert_eq!(raced, (false, true));
        assert!(!kept.0);
        assert_eq!(kept.1.name.as_deref(), Some("third"), "the form's");
        assert_eq!(kept.1.notify, Some(false));
        assert_eq!(again, (true, false));
    }

    #[test]
    fn a_client_name_the_file_cannot_hold_is_refused_and_an_old_one_shown_to_fix() {
        let (path, dir) = temp_conf("client-name");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = format!("role = client\nserver = example.invalid\nsecret = {SECRET}\n");
        std::fs::write(&path, &file).unwrap();
        let mut app = SettingsApp::new(Some(path.clone()));
        // `#` starts a comment: written, `a#b` would be read back as `a`.
        app.form_mut().name = "a#b".into();
        let saved = app.save();
        let cfg = config::load(&path).unwrap();
        let e = app.error.as_ref().and_then(FormError::row);
        let ko = app.error.as_ref().map(|e| e.text(Lang::Ko));
        app.form_mut().name = "노트북".into();
        assert!(app.save(), "{:?}", app.error());
        let again = config::load(&path).unwrap();
        // Written by hand before: read as it is, and the row says to fix it.
        std::fs::write(&path, format!("{file}name = my pc\n")).unwrap();
        let old = SettingsApp::new(Some(path.clone()));
        let old_cfg = config::load(&path);
        remove(&path, &dir);
        assert_eq!(cfg.name, None, "the name saved as {:?}", cfg.name);
        assert!(!saved);
        assert_eq!(e, Some("name"));
        assert_eq!(
            ko.as_deref(),
            Some("이름 \"a#b\": 글자, 숫자, '-', '_', '.' 로 64자까지 쓸 수 있습니다")
        );
        assert_eq!(again.name.as_deref(), Some("노트북"));
        assert_eq!(old_cfg.unwrap().name.as_deref(), Some("my pc"));
        assert_eq!(old.form().name, "my pc");
        assert_eq!(old.error.as_ref().and_then(FormError::row), Some("name"));
    }

    #[test]
    fn a_name_past_the_limit_is_kept_from_the_file_but_not_taken_new() {
        let long = format!("{}x", "desktop-livingroom-".repeat(4));
        let (path, dir) = temp_conf("long-name");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A client's own name, written by hand before names had a limit.
        let file = format!("role = client\nserver = example.invalid\nsecret = {SECRET}\n");
        std::fs::write(&path, format!("{file}name = {long}\n")).unwrap();
        let mut app = SettingsApp::new(Some(path.clone()));
        let loaded_error = app.error();
        app.form_mut().notify = false;
        let kept = app.save();
        let kept_error = app.error();
        app.form_mut().name = format!("{long}y");
        let typed = app.save();
        let typed_error = app.error.as_ref().and_then(FormError::row);
        let client = config::load(&path).unwrap();
        // Left empty: the host name.
        app.form_mut().name = String::new();
        let cleared = app.save();
        let cleared_error = app.error();
        let cleared_name = config::load(&path).unwrap().name;
        // A screen of the server's layout, likewise.
        std::fs::write(
            &path,
            format!("role = server\nsecret = {SECRET}\nclient.{long}.side = right\n"),
        )
        .unwrap();
        let mut app = SettingsApp::new(Some(path.clone())).with_monitors(two_monitors());
        let screen = app.form().screens[0].name.clone();
        app.form_mut().notify = false;
        let server_kept = app.save();
        let server_error = app.error();
        let server = config::load(&path).unwrap();
        let new = layout::check_name(&app.form().screens, &format!("{long}y"));
        remove(&path, &dir);
        assert_eq!(loaded_error, None);
        assert!(kept, "{kept_error:?}");
        assert!(!typed);
        assert_eq!(typed_error, Some("name"));
        assert_eq!(client.name.as_deref(), Some(long.as_str()));
        assert_eq!(client.notify, Some(false));
        assert!(cleared, "{cleared_error:?}");
        assert_eq!(cleared_name, None);
        assert_eq!(screen, long);
        assert!(server_kept, "{server_error:?}");
        assert_eq!(server.clients[0].name, long);
        assert!(matches!(new, Err(layout::NameError::Made(_))), "{new:?}");
    }

    #[test]
    fn a_server_takes_only_a_pairing_string_with_its_own_key() {
        let (path, dir) = temp_conf("server-key");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "role = server\nside = left\n").unwrap();
        let mut app = SettingsApp::new(Some(path.clone()));
        let own = config::server_identity(Some(&path)).unwrap().fingerprint();
        // What Copy and New give out on this server.
        let given = app.pairing_of_this_server(SECRET).unwrap();
        assert_eq!(given, config::with_key(SECRET, &own));
        let other = proto::Identity::generate().unwrap().fingerprint();
        app.form_mut().secret = config::with_key(SECRET, &other);
        assert!(!app.save());
        let e = app.error().unwrap_or_default().to_string();
        assert!(
            e.starts_with("secret: this pairing string names the key"),
            "{e}"
        );
        assert_eq!(app.error.as_ref().and_then(FormError::row), Some("secret"));
        app.form_mut().secret = given.clone();
        assert!(app.save(), "{:?}", app.error());
        let cfg = config::load(&path).unwrap();
        remove(&path, &dir);
        assert_eq!(cfg.secret.as_deref(), Some(given.as_str()));
    }

    /// One of each form error; the match fails to build when one is added
    /// and not given here.
    fn form_errors() -> Vec<FormError> {
        let all = vec![
            key_error("secret", config::Error::WeakSecret),
            FormError::Config(config::Error::OtherKey {
                named: "aaaaa".into(),
                ours: "bbbbb".into(),
            }),
            key_error("max_copy_size", config::Error::ZeroSize),
            FormError::Config(config::Error::File(
                PathBuf::from("/cfg/floe.conf"),
                Box::new(config::Error::Line(
                    1,
                    Box::new(config::Error::UnknownKey("colour".into())),
                )),
            )),
            FormError::Layout(config::Error::Layout(server::layout::PlanError::NoWayBack(
                Some("desk".into()),
            ))),
            FormError::ServerRequired,
            FormError::BadServer("10.10.".into()),
            FormError::NotAPort("x".into()),
            FormError::NoScreen,
            FormError::NoFolder,
            FormError::NoRandom,
            FormError::BadName("a#b".into()),
            FormError::LongName("x".repeat(65)),
        ];
        for e in &all {
            match e {
                FormError::Config(_)
                | FormError::Layout(_)
                | FormError::ServerRequired
                | FormError::BadServer(_)
                | FormError::NotAPort(_)
                | FormError::NoScreen
                | FormError::NoFolder
                | FormError::NoRandom
                | FormError::BadName(_)
                | FormError::LongName(_) => {}
            }
        }
        all
    }

    #[test]
    fn errors_go_to_their_row() {
        let rows: Vec<Option<&str>> = form_errors().iter().map(FormError::row).collect();
        assert_eq!(
            rows,
            [
                Some("secret"),
                Some("secret"),
                Some("max_copy_size"),
                None,
                Some("layout"),
                Some("server"),
                Some("server"),
                Some("listen"),
                Some("layout"),
                None,
                None,
                Some("name"),
                Some("name"),
            ]
        );
    }

    #[test]
    fn errors_are_said_in_every_language() {
        assert_eq!(
            FormError::NotAPort("x".into()).text(Lang::En),
            "Port: \"x\" is not a port (1-65535)"
        );
        assert_eq!(
            FormError::NoScreen.text(Lang::En),
            "Screens: add a client screen"
        );
        assert_eq!(
            key_error("max_copy_size", config::Error::ZeroSize).text(Lang::En),
            "Largest copy: 0 takes nothing; use off for no limit"
        );
        assert_eq!(
            key_error("max_copy_size", config::Error::ZeroSize).text(Lang::Ko),
            "최대 복사 크기: 0 이면 아무것도 받지 않습니다. 제한을 없애려면 off 를 쓰세요"
        );
        for e in form_errors() {
            let en = e.text(Lang::En);
            for lang in Lang::ALL.into_iter().skip(1) {
                let t = e.text(lang);
                assert!(!t.trim().is_empty(), "{e:?} {lang:?}");
                assert_ne!(t, en, "{e:?} {lang:?}: as in English");
                assert!(!t.contains('{'), "{e:?} {lang:?}: {t}");
            }
        }
    }

    #[test]
    fn a_failed_save_is_said_in_the_window_language() {
        let (path, dir) = temp_conf("save-ko");
        let mut app = SettingsApp::new(Some(path.clone()));
        app.lang = Lang::Ko;
        app.form_mut().role = Role::Client;
        app.form_mut().server = " ".into();
        assert!(!app.save());
        let (said, error, _) = app.notice().unwrap();
        remove(&path, &dir);
        assert!(error);
        assert_eq!(said, "서버 주소를 넣으세요(HOST 또는 HOST:PORT)");
        assert_eq!(
            app.error().as_deref(),
            Some("The server is required: HOST or HOST:PORT")
        );
    }

    #[test]
    fn align_names_follow_the_side() {
        assert_eq!(align_label(Align::Top, Side::Right, Lang::En), "Top");
        assert_eq!(align_label(Align::Top, Side::Bottom, Lang::En), "Left");
        assert_eq!(align_label(Align::Bottom, Side::Top, Lang::Ko), "오른쪽");
        assert_eq!(align_label(Align::Center, Side::Left, Lang::Ko), "가운데");
    }

    #[test]
    fn a_name_too_long_for_its_box_is_cut_short_inside_it() {
        let ctx = egui::Context::default();
        let font = egui::FontId::proportional(13.0);
        let size = egui::vec2(80.0, 40.0);
        let room = size.x - 6.0;
        let mut got = Vec::new();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let p = ui.painter();
            let width = |t: &str, f: &egui::FontId| {
                p.layout_no_wrap(t.into(), f.clone(), egui::Color32::WHITE)
                    .size()
                    .x
            };
            for text in [
                "desk",
                "a-very-long-client-name-that-is-31",
                "short\nanother-very-long-line-of-a-label",
            ] {
                let (shown, f) = fitting_text(p, text, size, &font);
                let widest = shown.split('\n').map(|l| width(l, &f)).fold(0.0, f32::max);
                got.push((text, shown, f.size, widest));
            }
        });
        out.textures_delta.clear();
        let (_, desk, size_desk, _) = &got[0];
        assert_eq!((desk.as_str(), *size_desk), ("desk", 13.0));
        let (_, long, size_long, w) = &got[1];
        assert_eq!(*size_long, 7.0);
        assert!(
            long.starts_with("a-very") && long.ends_with('\u{2026}'),
            "{long}"
        );
        assert!(long.chars().count() < 34, "{long}");
        assert!(*w <= room, "{w} > {room}");
        let (_, two, _, w) = &got[2];
        let lines: Vec<&str> = two.split('\n').collect();
        assert_eq!(lines[0], "short");
        assert!(lines[1].ends_with('\u{2026}'), "{two}");
        assert!(*w <= room, "{w} > {room}");
    }

    #[test]
    fn a_field_takes_what_its_buttons_leave_of_the_line_down_to_a_least() {
        assert_eq!(field_beside(500.0, 180.0, 3, 8.0), 296.0);
        assert_eq!(field_beside(500.5, 180.0, 3, 8.0), 296.0);
        assert_eq!(field_beside(380.0, 180.0, 3, 8.0), 176.0);
        assert_eq!(field_beside(360.0, 180.0, 3, 8.0), FIELD_LEAST);
        assert_eq!(field_beside(100.0, 300.0, 3, 8.0), FIELD_LEAST);
    }

    #[test]
    fn a_value_wrapped_to_more_lines_in_the_info_grid_stays_out_of_the_next_row() {
        let ctx = egui::Context::default();
        style(&ctx);
        let error = "cannot get https://api.github.com/repos/jollaman999/floe/releases/latest: \
                     io: Failed to lookup address information: Temporary failure in name \
                     resolution";
        let (mut value, mut log) = (egui::Rect::NOTHING, egui::Rect::NOTHING);
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(480.0, 420.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::Grid::new("program").num_columns(2).show(ui, |ui| {
                    ui.label("License");
                    ui.label("Apache-2.0");
                    ui.end_row();
                    ui.label("Update");
                    let w = ui.available_width();
                    as_tall_as_drawn(ui, w, |ui| {
                        value = ui.add(egui::Label::new(error).wrap()).rect;
                    });
                    ui.end_row();
                    log = ui.label("log").rect;
                    ui.end_row();
                });
            });
            out.textures_delta.clear();
        }
        assert!(value.height() > 40.0, "three lines or more: {value:?}");
        assert!(log.top() >= value.bottom(), "{value:?} {log:?}");
    }

    /// Runs one frame of `app` with `events` in a 680x760 window.
    pub(super) fn frame(ctx: &egui::Context, app: &mut SettingsApp, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(WINDOW_SIZE[0], WINDOW_SIZE[1]),
            )),
            events,
            ..Default::default()
        };
        ctx.run_ui(input, |ui| layout(app, ui))
            .textures_delta
            .clear();
    }

    pub(super) fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Drags screen `i`'s box by `by` in steps and lets go.
    fn drag(ctx: &egui::Context, app: &mut SettingsApp, i: usize, by: egui::Vec2) {
        let start = app.screen_box(i).expect("box drawn").center();
        frame(ctx, app, vec![egui::Event::PointerMoved(start)]);
        frame(ctx, app, vec![button(start, true)]);
        for k in 1..=10 {
            let at = start + by * (k as f32 / 10.0);
            frame(ctx, app, vec![egui::Event::PointerMoved(at)]);
        }
        frame(ctx, app, vec![button(start + by, false)]);
        frame(ctx, app, vec![]);
    }

    #[test]
    fn on_a_narrow_monitor_the_window_is_as_narrow_and_kept_on_it() {
        assert_eq!(widest(Role::Server, 1920.0), WINDOW_SIZE[0]);
        assert_eq!(widest(Role::Client, 640.0), 560.0);
        let (path, dir) = temp_conf("narrow");
        let (ctx, mut app) = server_app(&path);
        // Placed by the desktop as wide as it opened, past the left edge; or
        // not shown yet, at the corner as the system cut it to the monitor,
        // and placed by the desktop once shown.
        let mut placed = |left: f32, w: f32| {
            app.sized_for = None;
            let (mut widths, mut moves) = (Vec::new(), Vec::new());
            for _ in 0..4 {
                let mut input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(WINDOW_SIZE[0], 640.0),
                    )),
                    ..Default::default()
                };
                input.viewports.insert(
                    egui::ViewportId::ROOT,
                    egui::ViewportInfo {
                        monitor_size: Some(egui::vec2(640.0, 1200.0)),
                        outer_rect: Some(egui::Rect::from_min_size(
                            egui::pos2(left, 60.0),
                            egui::vec2(w, 640.0),
                        )),
                        ..Default::default()
                    },
                );
                let mut out = ctx.run_ui(input, |ui| layout(&mut app, ui));
                out.textures_delta.clear();
                for c in out
                    .viewport_output
                    .get(&egui::ViewportId::ROOT)
                    .map(|v| v.commands.clone())
                    .unwrap_or_default()
                {
                    match c {
                        egui::ViewportCommand::InnerSize(s) => widths.push(s.x),
                        egui::ViewportCommand::OuterPosition(p) => moves.push(p),
                        _ => {}
                    }
                }
            }
            (widths, moves)
        };
        let (widths, moves) = placed(-30.0, WINDOW_SIZE[0]);
        let (_, not_shown) = placed(0.0, 640.0);
        remove(&path, &dir);
        assert!(!widths.is_empty());
        assert!(widths.iter().all(|w| *w == 560.0), "{widths:?}");
        assert_eq!(moves.first(), Some(&egui::pos2(40.0, 60.0)), "{moves:?}");
        assert!(not_shown.is_empty(), "{not_shown:?}");
    }

    #[test]
    fn on_a_narrow_monitor_the_window_opens_as_narrow_for_the_desktop_to_place_it() {
        // eframe cuts the size asked for to the largest monitor, then asks.
        let opened = |role: Role, w: f32, h: f32| {
            let hook = native_options(role)
                .window_builder
                .expect("a hook sizing the window as it opens");
            hook(egui::ViewportBuilder::default().with_inner_size([w, h])).inner_size
        };
        assert_eq!(
            opened(Role::Server, 640.0, 600.0),
            Some(egui::vec2(560.0, 480.0))
        );
        assert_eq!(
            opened(Role::Client, 640.0, CLIENT_WINDOW_SIZE[1]),
            Some(egui::vec2(560.0, CLIENT_WINDOW_SIZE[1]))
        );
        let [w, h] = WINDOW_SIZE;
        assert_eq!(opened(Role::Server, w, h), Some(egui::vec2(w, h)));
    }

    #[test]
    fn a_window_growing_past_the_bottom_moves_up() {
        let h = tallest(800.0);
        assert_eq!(top_to_fit(123.0, h, 800.0), Some(TOP_GAP));
        assert_eq!(top_to_fit(TOP_GAP, h, 800.0), None);
        assert_eq!(top_to_fit(78.0, 500.0, 800.0), None);
        assert_eq!(top_to_fit(220.0, 500.0, 800.0), None);
        assert_eq!(top_to_fit(221.0, 500.0, 800.0), Some(TOP_GAP));
    }

    #[test]
    fn displays_keep_their_order_and_the_main_one_is_primary() {
        // The main display listed second stays second; an empty one is left out.
        let bounds = |id| match id {
            7 => Rect::new(-1440, 0, 1440, 900),
            3 => Rect::new(0, 0, 1728, 1117),
            9 => Rect::new(0, 0, 0, 0),
            _ => Rect::new(1728, -200, 2560, 1440),
        };
        assert_eq!(
            displays(&[7, 3, 9, 5], 3, bounds),
            [
                Monitor {
                    rect: Rect::new(-1440, 0, 1440, 900),
                    primary: false,
                },
                Monitor {
                    rect: Rect::new(0, 0, 1728, 1117),
                    primary: true,
                },
                Monitor {
                    rect: Rect::new(1728, -200, 2560, 1440),
                    primary: false,
                },
            ]
        );
        assert!(displays(&[], 3, bounds).is_empty());
    }

    fn two_monitors() -> Vec<Monitor> {
        vec![
            Monitor {
                rect: Rect::new(0, 0, 2560, 1440),
                primary: true,
            },
            Monitor {
                rect: Rect::new(2560, 0, 1920, 1080),
                primary: false,
            },
        ]
    }

    pub(super) fn server_app(path: &Path) -> (egui::Context, SettingsApp) {
        let mut app = SettingsApp::new(Some(path.to_path_buf()))
            .with_system_language(Lang::En)
            .with_monitors(two_monitors());
        app.form_mut().role = Role::Server;
        app.form_mut().secret = SECRET.into();
        app.form_mut().screens[0].placement = Placement {
            side: Side::Right,
            align: Align::Top,
            offset: 0,
            server_monitor: Some(1),
            split: None,
        };
        app.tab = Tab::Screens;
        // Set up here, not edited: no save waits for it to rest, which
        // on a slow or busy machine it would midway through a test, the
        // notice that it saved showing over the window.
        app.last_form = app.form.clone();
        let ctx = egui::Context::default();
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![]);
        (ctx, app)
    }

    /// [`open_until_closed`] with windows that come to `script` in turn:
    /// the renderers they were drawn with, and what it returned.
    fn opened_in_turn(
        script: Vec<(Result<(), &str>, bool, bool)>,
    ) -> (Vec<eframe::Renderer>, Result<(), Vec<String>>) {
        let mut drawn = Vec::new();
        let mut script = script.into_iter();
        let r = open_until_closed(|renderer| {
            drawn.push(renderer);
            let (result, created, again) = script.next().expect("opened once too often");
            Opened {
                result: result.map_err(String::from),
                created,
                again,
                no_loop: false,
            }
        });
        (drawn, r)
    }

    #[test]
    fn no_window_opens_again_in_a_process_whose_event_loop_failed() {
        use eframe::Renderer::Glow;
        const NO_X: &str = "winit EventLoopError: os error: Failed to open connection to X server";
        let mut drawn = Vec::new();
        let r = open_until_closed(|renderer| {
            drawn.push(renderer);
            Opened {
                result: Err(NO_X.into()),
                created: false,
                again: false,
                no_loop: true,
            }
        });
        assert_eq!((drawn, r), (vec![Glow], Err(vec![NO_X.to_string()])));
    }

    #[test]
    fn a_window_opens_through_x11_on_gnome_and_through_wayland_elsewhere() {
        use Backend::{Wayland, X11};
        let both = |desktop| display_for(true, true, true, Some(desktop), None);
        let first = |through| Display {
            through: Some(through),
            other_next: true,
            failed_before: None,
        };
        assert_eq!(both("ubuntu:GNOME"), first(X11));
        assert_eq!(both("KDE"), first(Wayland));
        // Only one of them there, or not Linux: winit's own choice, and
        // nothing to open through after it.
        assert_eq!(
            display_for(true, true, false, Some("GNOME"), None),
            Display::default()
        );
        assert_eq!(
            display_for(true, false, true, Some("KDE"), None),
            Display::default()
        );
        assert_eq!(
            display_for(false, true, true, Some("GNOME"), None),
            Display::default()
        );
    }

    #[test]
    fn a_window_started_again_opens_the_other_way_only() {
        use Backend::{Wayland, X11};
        let after = |failed, desktop| {
            display_for(
                true,
                true,
                true,
                Some(desktop),
                Some(&(failed, "no X".to_string())),
            )
        };
        let then = |through| Display {
            through: Some(through),
            other_next: false,
            failed_before: Some("no X".into()),
        };
        assert_eq!(after(X11, "ubuntu:GNOME"), then(Wayland));
        assert_eq!(after(Wayland, "KDE"), then(X11));
        assert_eq!(after(X11, "KDE"), then(Wayland));
    }

    #[test]
    fn a_window_one_way_gave_nothing_opens_the_other_way_in_a_new_process() {
        use Backend::{Wayland, X11};
        let x11 = display_for(true, true, true, Some("GNOME"), None);
        assert_eq!(other_way(&x11, false), Some(Wayland));
        // A window was drawn: it broke off later, not for want of X11.
        assert_eq!(other_way(&x11, true), None);
        let wayland = display_for(true, true, true, Some("KDE"), None);
        assert_eq!(other_way(&wayland, false), Some(X11));
        assert_eq!(other_way(&wayland, true), None);
        // Started again for the other way: nothing after it.
        let again = display_for(true, true, true, None, Some(&(X11, String::new())));
        assert_eq!(other_way(&again, false), None);
        assert_eq!(other_way(&Display::default(), false), None);
    }

    #[test]
    fn a_window_missing_a_library_one_way_opens_the_other_way_from_the_start() {
        use Backend::{Wayland, X11};
        let lacks = |way: Backend, lib: &'static std::ffi::CStr| {
            move |w: Backend| (w == way).then_some(lib)
        };
        let gnome = display_for(true, true, true, Some("ubuntu:GNOME"), None);
        let (display, why) = with_libraries(
            display_for(true, true, true, Some("ubuntu:GNOME"), None),
            lacks(X11, c"libxkbcommon-x11.so.0"),
        );
        let said = "libxkbcommon-x11.so.0 does not load, which a window through X11 needs";
        assert_eq!(
            display,
            Display {
                through: Some(Wayland),
                other_next: false,
                failed_before: Some(said.into()),
            }
        );
        assert_eq!(
            why.as_deref(),
            Some(&*format!("{said}; opening the window through Wayland"))
        );
        assert_eq!(other_way(&display, false), None);

        let kde = display_for(true, true, true, Some("KDE"), None);
        let (display, why) = with_libraries(
            display_for(true, true, true, Some("KDE"), None),
            lacks(Wayland, c"libwayland-egl.so.1"),
        );
        assert_eq!(display.through, Some(X11));
        assert!(!display.other_next);
        assert!(why.is_some_and(|w| w.starts_with("libwayland-egl.so.1 does not load")));

        // Nothing missing, or the library missing is another way's: as chosen.
        let none = |_| None;
        assert_eq!(
            with_libraries(display_for(true, true, true, Some("GNOME"), None), none),
            (gnome, None)
        );
        assert_eq!(
            with_libraries(
                display_for(true, true, true, Some("GNOME"), None),
                lacks(Wayland, c"libwayland-client.so.0")
            ),
            (display_for(true, true, true, Some("GNOME"), None), None)
        );
        // Both ways missing one (a static build that loads none): as chosen,
        // and the other way after it still.
        let both = |w: Backend| Some(libraries_for(w)[0]);
        assert_eq!(
            with_libraries(display_for(true, true, true, Some("KDE"), None), both),
            (kde, None)
        );
        // Started again after the other way failed, or one way only: as chosen.
        let again = || display_for(true, true, true, None, Some(&(X11, "no X".into())));
        assert_eq!(
            with_libraries(again(), lacks(Wayland, c"libxkbcommon.so.0")),
            (again(), None)
        );
        assert_eq!(
            with_libraries(Display::default(), lacks(X11, c"libX11.so.6")),
            (Display::default(), None)
        );
    }

    #[test]
    fn a_window_with_one_way_to_open_has_its_libraries_looked_for_too() {
        use Backend::{Wayland, X11};
        let one = |wayland, x11| only_way(&Display::default(), wayland, x11);
        assert_eq!(one(false, true), Some(X11));
        assert_eq!(one(true, false), Some(Wayland));
        assert_eq!(one(false, false), None);
        // Started again after Wayland failed, though it is still there.
        let again = display_for(true, true, true, None, Some(&(Wayland, "gone".into())));
        assert_eq!(only_way(&again, true, true), Some(X11));
        // Both to choose from: with_libraries looks.
        let both = display_for(true, true, true, Some("GNOME"), None);
        assert_eq!(only_way(&both, true, true), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_libraries_carried_stand_in_only_for_those_the_system_is_missing() {
        use Backend::{Wayland, X11};
        use std::ffi::CStr;
        const OWN: [&CStr; 2] = [c"libxkbcommon.so.0", c"libxkbcommon-x11.so.0"];
        let with = |way, missing: Option<&'static CStr>, loads: Result<(), String>| {
            let asked = std::cell::RefCell::new(Vec::new());
            let left = missing_after(
                way,
                |_| missing,
                |lib| OWN.contains(&lib),
                |needed| {
                    asked
                        .borrow_mut()
                        .extend(OWN.iter().filter(|o| needed.contains(o)));
                    loads.clone()
                },
            );
            (left, asked.into_inner())
        };
        // All there: nothing of its own is loaded.
        assert_eq!(with(X11, None, Ok(())), (None, vec![]));
        // One missing: both, never one next to the system's other.
        assert_eq!(with(X11, Some(OWN[1]), Ok(())), (None, OWN.to_vec()));
        assert_eq!(with(X11, Some(OWN[0]), Ok(())), (None, OWN.to_vec()));
        assert_eq!(
            with(Wayland, Some(OWN[0]), Ok(())),
            (None, vec![c"libxkbcommon.so.0"])
        );
        // One it does not carry, or its own do not load: missing as before.
        assert_eq!(
            with(X11, Some(c"libXi.so.6"), Ok(())),
            (Some(c"libXi.so.6"), vec![])
        );
        assert_eq!(
            with(X11, Some(OWN[1]), Err("no memfd".into())),
            (Some(OWN[1]), OWN.to_vec())
        );
        // Its own come last, so are loaded only once all else is there.
        for way in [X11, Wayland] {
            let own_at: Vec<bool> = libraries_for(way).iter().map(|l| OWN.contains(l)).collect();
            assert!(own_at.is_sorted(), "{way:?}");
        }
    }

    #[test]
    fn a_window_that_panics_leaves_no_event_loop_and_says_why() {
        let panicked = std::panic::catch_unwind(|| -> Result<(), eframe::Error> {
            panic!("Library libxkbcommon-x11.so could not be loaded.")
        });
        assert_eq!(
            ran(panicked, true, false),
            (
                Err("the window panicked: Library libxkbcommon-x11.so could not be loaded.".into()),
                true
            )
        );
        let formatted = std::panic::catch_unwind(|| -> Result<(), eframe::Error> {
            std::panic::panic_any(format!(
                "Library {} could not be loaded.",
                "libwayland-egl.so"
            ))
        });
        assert_eq!(
            ran(formatted, false, false),
            (
                Err("the window panicked: Library libwayland-egl.so could not be loaded.".into()),
                true
            )
        );
        assert_eq!(ran(Ok(Ok(())), true, true), (Ok(()), false));
        // An error that is not the event loop's: the loop is there still.
        let app = ran(
            Ok(Err(eframe::Error::AppCreation("gone".into()))),
            true,
            false,
        );
        assert!(app.0.is_err() && !app.1);
    }

    #[test]
    fn a_new_process_is_told_which_way_failed_and_what_it_said() {
        use Backend::{Wayland, X11};
        let said = ["no X".to_string(), "no GLX".to_string()];
        assert_eq!(
            window_failed(&window_failed_text(X11, &said)),
            Some((X11, "no X\nno GLX".to_string()))
        );
        assert_eq!(
            window_failed(&window_failed_text(Wayland, &[])),
            Some((Wayland, String::new()))
        );
        assert_eq!(window_failed("mir\nno X"), None);
        assert_eq!(window_failed(""), None);
    }

    #[test]
    fn what_the_first_way_said_comes_before_what_the_second_said() {
        let wayland = vec!["no EGL".to_string(), "no adapter".to_string()];
        assert_eq!(
            with_failed_before(Some("no X\nno GLX"), wayland.clone()),
            ["no X", "no GLX", "no EGL", "no adapter"]
        );
        assert_eq!(with_failed_before(None, wayland.clone()), wayland);
    }

    #[test]
    #[cfg(not(windows))]
    fn a_window_is_drawn_with_opengl_alone_on_linux_and_macos() {
        use eframe::Renderer::Glow;
        const NO_GL: &str = "egui_glow: OpenGL: egui_glow requires opengl 2.0+. ";
        assert_eq!(
            opened_in_turn(vec![(Ok(()), true, false)]),
            (vec![Glow], Ok(()))
        );
        // No OpenGL 2.0: nothing else to draw with, the error to be told.
        assert_eq!(
            opened_in_turn(vec![(Err(NO_GL), false, false)]),
            (vec![Glow], Err(vec![NO_GL.into()]))
        );
        assert_eq!(
            opened_in_turn(vec![(Ok(()), true, true), (Err(NO_GL), false, false)]),
            (vec![Glow, Glow], Err(vec![NO_GL.into()]))
        );
        // Drawing broke off after the window came: OpenGL again, and not
        // forever.
        assert_eq!(
            opened_in_turn(vec![
                (Err("context lost"), true, false),
                (Ok(()), true, false),
            ]),
            (vec![Glow, Glow], Ok(()))
        );
        assert_eq!(
            opened_in_turn(vec![(Err("context lost"), true, false); 3]),
            (vec![Glow; 3], Err(vec!["context lost".into(); 3]))
        );
    }

    #[test]
    fn an_update_goes_on_to_its_end_after_its_window_closed() {
        let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let end = ended.clone();
        *UPDATING.lock().unwrap() = Some(std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            end.store(true, std::sync::atomic::Ordering::Release);
        }));
        finish_update(None);
        assert!(ended.load(std::sync::atomic::Ordering::Acquire));
        // With none running it does not wait.
        finish_update(None);
    }

    #[test]
    fn a_library_opengl_would_load_from_the_programs_folder_is_seen() {
        let dir = std::env::temp_dir().join(format!("floe-egl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("opengl32.dll"), "").unwrap();
        assert_eq!(egl_beside(&dir), None);
        for name in ["libGLESv2.dll", "atioglxx.dll", "libEGL.dll"] {
            std::fs::write(dir.join(name), "").unwrap();
            assert_eq!(egl_beside(&dir), Some(name));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What the window's libraries then get by the name alone.
    #[cfg(windows)]
    #[test]
    fn libraries_loaded_by_name_come_from_system32() {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
        load_from_system32(eframe::Renderer::Wgpu);
        let system = std::env::var("SystemRoot").unwrap().to_lowercase() + r"\system32\";
        for name in [
            "uxtheme.dll",
            "shcore.dll",
            "dxgi.dll",
            "d3dcompiler_47.dll",
        ] {
            let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
            let mut path = [0u16; 512];
            let n = unsafe {
                let module = GetModuleHandleW(wide.as_ptr());
                assert!(!module.is_null(), "{name}");
                GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32)
            };
            let path = String::from_utf16_lossy(&path[..n as usize]).to_lowercase();
            assert_eq!(path, format!("{system}{name}"));
        }
    }

    #[test]
    #[cfg(windows)]
    fn a_window_falls_back_to_wgpu_only_where_opengl_fails() {
        use eframe::Renderer::{Glow, Wgpu};
        const NO_GL: &str = "egui_glow: OpenGL: egui_glow requires opengl 2.0+. ";
        // OpenGL works: drawn with it alone.
        assert_eq!(
            opened_in_turn(vec![(Ok(()), true, false)]),
            (vec![Glow], Ok(()))
        );
        // No OpenGL 2.0 (Remote Desktop, a VM without a driver): wgpu.
        assert_eq!(
            opened_in_turn(vec![(Err(NO_GL), false, false), (Ok(()), true, false)]),
            (vec![Glow, Wgpu], Ok(()))
        );
        // Neither: the errors of both, to be told.
        assert_eq!(
            opened_in_turn(vec![
                (Err(NO_GL), false, false),
                (Err("no adapter"), false, false)
            ]),
            (
                vec![Glow, Wgpu],
                Err(vec![NO_GL.into(), "no adapter".into()])
            )
        );
        // The session moved: opened again, OpenGL first, then wgpu where
        // OpenGL is gone; and back.
        assert_eq!(
            opened_in_turn(vec![
                (Ok(()), true, true),
                (Err(NO_GL), false, false),
                (Ok(()), true, true),
                (Ok(()), true, false),
            ]),
            (vec![Glow, Glow, Wgpu, Glow], Ok(()))
        );
        // Drawing broke off after the window came: the other way, and not
        // forever.
        assert_eq!(
            opened_in_turn(vec![
                (Err("context lost"), true, false),
                (Err("device lost"), true, false),
                (Err("context lost"), true, false),
            ]),
            (
                vec![Glow, Wgpu, Glow],
                Err(vec![
                    "context lost".into(),
                    "device lost".into(),
                    "context lost".into()
                ])
            )
        );
    }

    #[test]
    fn a_window_opened_again_keeps_what_was_typed_and_where_it_was() {
        use std::cell::{Cell, RefCell};
        let (path, dir) = temp_conf("kept");
        let (ctx, mut app) = server_app(&path);
        app.new_name = "desk".into();
        app.form_mut().port = "25000".into();
        let slot = RefCell::new(None);
        let place = Cell::new(None);
        let again = Cell::new(false);
        let mut kept = Kept {
            app: Some(app),
            slot: &slot,
            place: &place,
            again: &again,
            remote: false,
            #[cfg(target_os = "linux")]
            frames: 0,
            _session: None,
        };
        kept.after_frame(&ctx, || false);
        assert!(!again.get(), "the session did not move");
        kept.after_frame(&ctx, || true);
        assert!(again.get(), "the session moved: opened again");
        drop(kept);
        let mut app = slot.borrow_mut().take().expect("given back");
        assert_eq!(app.new_name, "desk");
        assert_eq!(app.form().port, "25000");
        // Drawn again in a new window: styled and sized there anew.
        app.for_new_window();
        assert!(!app.styled && app.sized_for.is_none() && app.fonts_for.is_none());
        let ctx = egui::Context::default();
        frame(&ctx, &mut app, vec![]);
        assert!(app.styled);
        assert_eq!(app.new_name, "desk");
        assert_eq!(app.form().port, "25000");
        remove(&path, &dir);
    }

    #[test]
    fn a_window_that_cannot_open_says_why_and_how_to_set_floe_up() {
        let gl = vec!["egui_glow: OpenGL: egui_glow requires opengl 2.0+. ".to_string()];
        let file = Path::new("/cfg/floe/floe.conf");
        for lang in Lang::ALL {
            let (title, body) = not_opened_text(lang, false, &gl, false, Some(file));
            assert_eq!(title, E::NoSettingsWindow.text(lang));
            // That no other way drew it either, where there is one.
            assert_eq!(
                body.contains(E::NoOpenGl.text(lang)),
                NOT_GL.is_some(),
                "{lang:?}: {body}"
            );
            assert!(body.contains("/cfg/floe/floe.conf"), "{lang:?}: {body}");
            assert!(body.contains("floe pair --save"), "{lang:?}: {body}");
            assert!(body.ends_with(&gl[0]), "{lang:?}: {body}");
            // The info window: why, without how to set Floe up.
            let (title, body) = not_opened_text(lang, true, &gl, false, Some(file));
            assert_eq!(title, E::NoInfoWindow.text(lang));
            assert_eq!(
                body.contains(E::NoOpenGl.text(lang)),
                NOT_GL.is_some(),
                "{lang:?}: {body}"
            );
            assert!(!body.contains("floe pair"), "{lang:?}: {body}");
            // Where the system lets no program make code, that first.
            let (_, body) = not_opened_text(lang, false, &gl, true, Some(file));
            assert!(body.contains(E::NoCodeMade.text(lang)), "{lang:?}: {body}");
            assert!(body.contains("/cfg/floe/floe.conf"), "{lang:?}: {body}");
        }
        // Another failure: what was said, without the words on OpenGL.
        let other = vec!["no display".to_string(), "no adapter".to_string()];
        let (_, body) = not_opened_text(Lang::En, true, &other, false, None);
        assert_eq!(body, "no display\nno adapter");
        let (_, body) = not_opened_text(Lang::En, false, &other, false, None);
        assert!(body.contains("in the settings file floe.conf:"), "{body}");
    }

    #[test]
    fn dragging_the_client_box_sets_side_offset_and_monitor() {
        let (path, dir) = temp_conf("drag");
        let (ctx, mut app) = server_app(&path);
        let before = app.screen_box(0).unwrap();
        // Straight down along the right edge of monitor 1, by a third of the
        // box (360 of its 1080 pixels).
        drag(&ctx, &mut app, 0, egui::vec2(0.0, before.height() / 3.0));
        let p = app.form().screens[0].placement;
        assert_eq!((p.side, p.server_monitor), (Side::Right, Some(1)), "{p:?}");
        assert!((340..=380).contains(&p.offset), "{p:?}");
        // From its centre (5440, ~900) to under monitor 0 (1280, 2160).
        let b = app.screen_box(0).unwrap();
        let scale = b.width() / 1920.0;
        let world = egui::vec2(1280.0 - 5440.0, 2160.0 - 540.0 - p.offset as f32);
        drag(&ctx, &mut app, 0, world * scale);
        let s = &app.form().screens[0];
        assert_eq!(s.of, Of::Server);
        let p = s.placement;
        assert_eq!((p.side, p.server_monitor), (Side::Bottom, Some(0)), "{p:?}");
        assert!(app.save(), "{:?}", app.error());
        let cfg = config::load(&path).unwrap();
        remove(&path, &dir);
        assert_eq!(cfg.side, Some(Side::Bottom));
        assert_eq!(cfg.server_monitor, Some(0));
        assert_eq!(cfg.align, Some(Align::Top));
        assert_eq!(cfg.offset, Some(p.offset));
        assert_eq!(cfg.secret.as_deref(), Some(SECRET));
    }

    /// A 2560x1440 monitor with a 1512x982 one right of it, bottoms lined
    /// up, as a macOS client lists them: the client of the single-client
    /// keys.
    fn desk_shapes() -> Vec<(String, Vec<proto::Monitor>)> {
        vec![(
            layout_conf::DEFAULT_NAME.into(),
            vec![
                proto::Monitor {
                    x: 0,
                    y: 0,
                    w: 2560,
                    h: 1440,
                },
                proto::Monitor {
                    x: 2560,
                    y: 458,
                    w: 1512,
                    h: 982,
                },
            ],
        )]
    }

    /// [`server_app`] with its client left of the whole desktop, drawn with
    /// `shapes`.
    fn left_app(
        path: &Path,
        shapes: Vec<(String, Vec<proto::Monitor>)>,
    ) -> (egui::Context, SettingsApp) {
        let (ctx, mut app) = server_app(path);
        app.give_client_shapes(shapes);
        app.form_mut().screens[0].placement = Placement {
            side: Side::Left,
            ..Placement::default()
        };
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![]);
        (ctx, app)
    }

    /// Clicks `at` with the right button.
    fn right_click(ctx: &egui::Context, app: &mut SettingsApp, at: egui::Pos2) {
        frame(ctx, app, vec![egui::Event::PointerMoved(at)]);
        let right = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(ctx, app, vec![right(true)]);
        frame(ctx, app, vec![right(false)]);
        frame(ctx, app, vec![]);
        frame(ctx, app, vec![]);
    }

    /// Right-clicks screen `i`'s first box.
    fn right_click_screen(ctx: &egui::Context, app: &mut SettingsApp, i: usize) {
        let at = app.screen_box(i).expect("box drawn").center();
        right_click(ctx, app, at);
    }

    /// Clicks `at` with the left button.
    pub(super) fn click(ctx: &egui::Context, app: &mut SettingsApp, at: egui::Pos2) {
        frame(ctx, app, vec![egui::Event::PointerMoved(at)]);
        frame(ctx, app, vec![button(at, true)]);
        frame(ctx, app, vec![button(at, false)]);
        frame(ctx, app, vec![]);
        frame(ctx, app, vec![]);
    }

    /// Each text drawn in a menu (popups over the window) in a frame now,
    /// and where, top first.
    fn menu_texts(ctx: &egui::Context, app: &mut SettingsApp) -> Vec<(String, egui::Rect)> {
        fn find(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Vec(v) => v.iter().for_each(|s| find(s, out)),
                egui::Shape::Text(t) if !t.galley.text().is_empty() => {
                    out.push((
                        t.galley.text().to_string(),
                        t.galley.rect.translate(t.pos.to_vec2()),
                    ));
                }
                _ => {}
            }
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(WINDOW_SIZE[0], WINDOW_SIZE[1]),
            )),
            ..Default::default()
        };
        let mut all = Vec::new();
        // Those of the layout box's menus only: not the notice that a
        // change was saved, also over the window, which shows once a change
        // rested long enough, as on a slow or busy machine it does midway.
        let mut out = ctx.run_ui(input, |ui| {
            layout(app, ui);
            let menus = app.canvas.menu_layers.clone();
            ui.ctx().graphics_mut(|g| {
                for id in menus {
                    if let Some(list) = g.get_mut(id) {
                        for k in 0..list.next_idx().0 {
                            list.mutate_shape(egui::layers::ShapeIdx(k), |c| {
                                find(&c.shape, &mut all)
                            });
                        }
                    }
                }
            });
        });
        // Glyphs drawn first in this frame (a notice that just showed) are
        // in it: dropped unapplied, they fail a debug assertion.
        out.textures_delta.clear();
        all.sort_by(|a, b| a.1.top().total_cmp(&b.1.top()));
        all
    }

    /// Where the menu entry saying `text` is, or why not.
    fn entry(ctx: &egui::Context, app: &mut SettingsApp, text: &str) -> egui::Pos2 {
        let texts = menu_texts(ctx, app);
        match texts.iter().find(|(t, _)| t == text) {
            Some((_, r)) => r.center(),
            None => panic!("no {text:?} in the menu: {texts:?}"),
        }
    }

    fn texts_of(texts: &[(String, egui::Rect)]) -> Vec<&str> {
        texts.iter().map(|(t, _)| t.as_str()).collect()
    }

    /// Types `text` where the keyboard is, then Enter.
    pub(super) fn type_in(ctx: &egui::Context, app: &mut SettingsApp, text: &str) {
        frame(ctx, app, vec![egui::Event::Text(text.into())]);
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(ctx, app, vec![enter]);
        frame(ctx, app, vec![]);
        frame(ctx, app, vec![]);
    }

    /// The screen box point at `(x, y)` of the layout (server pixels), by
    /// the box of screen 0 at `box0` (server pixels) as drawn.
    fn layout_point(app: &SettingsApp, box0: Rect, (x, y): (i32, i32)) -> egui::Pos2 {
        let b = app.screen_box(0).expect("box drawn");
        let scale = b.width() / box0.width() as f32;
        b.min + egui::vec2((x - box0.left) as f32, (y - box0.top) as f32) * scale
    }

    /// Where [`server_app`]'s client is: right of monitor 1.
    const RIGHT_OF_1: Rect = Rect::new(4480, 0, 1920, 1080);

    fn mon(x: i32, y: i32, w: u32, h: u32) -> proto::Monitor {
        proto::Monitor { x, y, w, h }
    }

    #[test]
    fn the_menu_of_a_client_without_known_monitors_splits_it_in_half() {
        let (path, dir) = temp_conf("split-half");
        let (ctx, mut app) = left_app(&path, Vec::new());
        let whole = app.screen_parts_drawn(0);
        assert_eq!(whole.len(), 1);
        assert_eq!(app.screen_names(0), [layout_conf::DEFAULT_NAME]);
        assert_eq!(app.screen_labels(0), [(String::new(), Vec::new())]);
        // Do not split, at place 1, 2, 3, under no heading.
        right_click_screen(&ctx, &mut app, 0);
        let texts = menu_texts(&ctx, &mut app);
        let said = texts_of(&texts);
        assert_eq!(
            said[..4],
            ["Do not split", "At place 1", "At place 2", "At place 3"],
            "{said:?}"
        );
        let at = entry(&ctx, &mut app, "At place 1");
        click(&ctx, &mut app, at);
        assert_eq!(app.form().screens[0].placement.split, Some(1));
        let parts = app.screen_parts_drawn(0);
        assert_eq!(parts.len(), 2, "{parts:?}");
        // Halves of the whole box, one on each side of this computer.
        for p in &parts {
            assert!(
                (p.width() * 2.0 - whole[0].width()).abs() < 3.0,
                "{p:?} {whole:?}"
            );
        }
        assert!(parts[0].right() <= whole[0].right() + 1.0, "{parts:?}");
        assert!(parts[1].left() > whole[0].right() + 50.0, "{parts:?}");
        // Saved as the single-client key.
        assert!(app.save(), "{:?}", app.error());
        let cfg = config::load(&path).unwrap();
        assert_eq!((cfg.side, cfg.split), (Some(Side::Left), Some(1)));
        // And back to whole from the menu.
        right_click_screen(&ctx, &mut app, 0);
        let at = entry(&ctx, &mut app, "Do not split");
        click(&ctx, &mut app, at);
        assert_eq!(app.form().screens[0].placement.split, None);
        assert_eq!(app.screen_parts_drawn(0).len(), 1);
        assert!(app.save(), "{:?}", app.error());
        assert_eq!(config::load(&path).unwrap().split, None);
        remove(&path, &dir);
    }

    /// A split choice that can be picked.
    fn pick_of(to: SplitTo, label: &str) -> SplitChoice {
        SplitChoice {
            to,
            label: label.into(),
            blocked: false,
        }
    }

    /// One that cannot, its label saying why.
    fn taken(to: SplitTo, label: &str) -> SplitChoice {
        SplitChoice {
            blocked: true,
            ..pick_of(to, label)
        }
    }

    #[test]
    fn a_client_with_known_monitors_is_drawn_and_split_by_them() {
        let (path, dir) = temp_conf("split-known");
        let (ctx, mut app) = left_app(&path, desk_shapes());
        // Whole: one box as wide for its height as the client's screen, with
        // each monitor named in it.
        let whole = app.screen_parts_drawn(0);
        assert_eq!(whole.len(), 1);
        let ratio = whole[0].width() / whole[0].height();
        assert!((ratio / (4072.0 / 1440.0) - 1.0).abs() < 0.05, "{whole:?}");
        let labels = app.screen_labels(0);
        let said = |want: &[&str]| {
            labels.iter().any(|(t, l)| {
                let all: Vec<&str> = std::iter::once(t.as_str())
                    .chain(l.iter().map(String::as_str))
                    .collect();
                want.iter().all(|w| all.contains(w))
            })
        };
        assert_eq!(labels.len(), 2, "{labels:?}");
        assert!(said(&["Monitor 1", "2560 \u{d7} 1440"]), "{labels:?}");
        assert!(said(&["Monitor 2", "1512 \u{d7} 982"]), "{labels:?}");
        // Connected: not faded, nothing said of it.
        assert_eq!(app.screen_names(0), [layout_conf::DEFAULT_NAME]);
        // The menu names the one place to cut by its monitors: side by side
        // as they are, there is none above and below each other.
        let screens = app.form().screens.clone();
        let mons: Vec<Rect> = two_monitors().iter().map(|m| m.rect).collect();
        let across = "Left Monitor 1 (2560 \u{d7} 1440) | right Monitor 2 (1512 \u{d7} 982)";
        assert_eq!(
            split_choices(&mons, &screens, 0, &desk_shapes(), Lang::En),
            (
                vec![
                    pick_of(None, "Do not split"),
                    pick_of(Some((Side::Left, 1)), across),
                ],
                None
            )
        );
        assert_eq!(
            split_choices(&mons, &screens, 0, &desk_shapes(), Lang::Ko).0[1].label,
            "왼쪽 모니터 1 (2560 \u{d7} 1440) | 오른쪽 모니터 2 (1512 \u{d7} 982)"
        );
        right_click_screen(&ctx, &mut app, 0);
        let at = entry(&ctx, &mut app, across);
        click(&ctx, &mut app, at);
        assert_eq!(app.form().screens[0].placement.split, Some(1));
        // The big monitor left of this computer, the laptop right of it,
        // each drawn as its own shape and still named.
        let parts = app.screen_parts_drawn(0);
        assert_eq!(parts.len(), 2, "{parts:?}");
        let r0 = parts[0].width() / parts[0].height();
        let r1 = parts[1].width() / parts[1].height();
        assert!((r0 / (2560.0 / 1440.0) - 1.0).abs() < 0.05, "{parts:?}");
        assert!((r1 / (1512.0 / 982.0) - 1.0).abs() < 0.05, "{parts:?}");
        assert!(parts[1].left() > parts[0].right() + 50.0, "{parts:?}");
        let labels = app.screen_labels(0);
        assert_eq!(labels.len(), 2, "{labels:?}");
        assert!(
            labels[0].0.contains("Monitor 1") || labels[0].1.contains(&"Monitor 1".to_string())
        );
        assert!(
            labels[1].0.contains("Monitor 2") || labels[1].1.contains(&"Monitor 2".to_string())
        );
        remove(&path, &dir);
    }

    #[test]
    fn a_client_on_top_is_split_to_the_left_and_right_of_this_computer() {
        let (path, dir) = temp_conf("split-top");
        let (ctx, mut app) = left_app(&path, desk_shapes());
        // Above the whole desktop, its two monitors side by side.
        app.form_mut().screens[0].placement = Placement {
            side: Side::Top,
            align: Align::Proportional,
            offset: 0,
            server_monitor: None,
            split: None,
        };
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![]);
        right_click_screen(&ctx, &mut app, 0);
        let across = "Left Monitor 1 (2560 \u{d7} 1440) | right Monitor 2 (1512 \u{d7} 982)";
        let at = entry(&ctx, &mut app, across);
        click(&ctx, &mut app, at);
        let p = app.form().screens[0].placement;
        assert_eq!(
            (p.side, p.split, p.server_monitor),
            (Side::Left, Some(1), None),
            "{p:?}"
        );
        assert_eq!(app.screen_parts_drawn(0).len(), 2);
        assert!(app.save(), "{:?}", app.error());
        let cfg = config::load(&path).unwrap();
        remove(&path, &dir);
        assert_eq!((cfg.side, cfg.split), (Some(Side::Left), Some(1)));
        // The server takes it so: the big monitor on its left, the laptop
        // on its right.
        let list = &desk_shapes()[0].1;
        let pieces = server::layout::cut(Side::Left, 1, list).expect("cut");
        let area = |side| {
            let a = server::layout::piece_on(&pieces, side).area;
            (a.left, a.top, a.right, a.bottom)
        };
        assert_eq!(area(Side::Left), (0, 0, 2560, 1440));
        assert_eq!(area(Side::Right), (2560, 458, 4072, 1440));
        let mut placed = server::layout::Placement::unnamed(Side::Left);
        placed.split = cfg.split;
        let plan = server::layout::Plan::new(vec![placed]).unwrap();
        let sides: Vec<Side> = plan.roots().iter().map(|r| r.side).collect();
        assert_eq!(sides, [Side::Left, Side::Right]);
    }

    #[test]
    fn a_split_that_would_cover_another_client_says_which_and_cannot_be_picked() {
        let mons: Vec<Rect> = two_monitors().iter().map(|m| m.rect).collect();
        let shapes = vec![(
            "mac".to_string(),
            vec![mon(0, 0, 2560, 1440), mon(2560, 458, 1512, 982)],
        )];
        let at = |name: &str, side| Screen {
            name: name.into(),
            of: Of::Server,
            placement: Placement {
                side,
                ..Placement::default()
            },
        };
        // "pc" right of the desktop: the part right of it would cover it.
        let screens = vec![at("mac", Side::Top), at("pc", Side::Right)];
        assert_eq!(
            split_choices(&mons, &screens, 0, &shapes, Lang::En),
            (
                vec![
                    pick_of(None, "Do not split"),
                    taken(
                        Some((Side::Left, 1)),
                        "Left Monitor 1 (2560 \u{d7} 1440) | right Monitor 2 (1512 \u{d7} 982) \
                         (pc on the right)"
                    ),
                ],
                None
            )
        );
        // Three in a row: each place names every monitor on each side.
        let row = vec![
            mon(0, 0, 1920, 1080),
            mon(1920, 0, 2560, 1440),
            mon(4480, 0, 1512, 982),
        ];
        let (choices, _) = split_choices(
            &mons,
            &[at("mac", Side::Right)],
            0,
            &[("mac".to_string(), row)],
            Lang::Ko,
        );
        let said: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(
            said[1..],
            [
                "왼쪽 모니터 1 | 오른쪽 모니터 2, 모니터 3",
                "왼쪽 모니터 1, 모니터 2 | 오른쪽 모니터 3"
            ]
        );
        // Under it instead: left and right are free.
        let screens = vec![at("mac", Side::Top), at("pc", Side::Bottom)];
        let (choices, why) = split_choices(&mons, &screens, 0, &shapes, Lang::En);
        assert_eq!(choices.len(), 2, "{choices:?}");
        assert_eq!(
            choices[1],
            pick_of(Some((Side::Left, 1)), &choices[1].label)
        );
        assert_eq!(why, None);
        // On both sides: both are said, and nothing hangs in its own way.
        let mut screens = vec![
            at("mac", Side::Top),
            at("pc", Side::Right),
            at("tv", Side::Left),
            at("pad", Side::Top),
        ];
        screens[3].of = Of::Client("mac".into());
        let (choices, _) = split_choices(&mons, &screens, 0, &shapes, Lang::Ko);
        assert!(choices[1].blocked);
        let said = &choices[1].label;
        assert!(
            said.ends_with(" (왼쪽에 tv 있음, 오른쪽에 pc 있음)"),
            "{said}"
        );
    }

    #[test]
    fn the_ways_that_are_free_come_before_those_taken() {
        let mons = [Rect::new(0, 0, 1920, 1080)];
        let four = vec![
            mon(0, 0, 1920, 1080),
            mon(1920, 0, 1920, 1080),
            mon(0, 1080, 1920, 1080),
            mon(1920, 1080, 1920, 1080),
        ];
        let at = |name: &str, side| Screen {
            name: name.into(),
            of: Of::Server,
            placement: Placement {
                side,
                ..Placement::default()
            },
        };
        let screens = [at("mac", Side::Left), at("pc", Side::Right)];
        let shapes = [("mac".to_string(), four)];
        let (choices, why) = split_choices(&mons, &screens, 0, &shapes, Lang::Ko);
        assert_eq!(why, None);
        let said: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(
            said,
            [
                "나누지 않음",
                "위 모니터 1, 모니터 2 | 아래 모니터 3, 모니터 4",
                "왼쪽 모니터 1, 모니터 3 | 오른쪽 모니터 2, 모니터 4 (오른쪽에 pc 있음)",
            ]
        );
        let blocked: Vec<bool> = choices.iter().map(|c| c.blocked).collect();
        assert_eq!(blocked, [false, false, true]);
        // No straight cut that misses every monitor: that is said.
        let around = vec![
            mon(0, 0, 2000, 1000),
            mon(2000, 0, 1000, 2000),
            mon(1000, 2000, 2000, 1000),
            mon(0, 1000, 1000, 2000),
            mon(1000, 1000, 1000, 1000),
        ];
        let shapes = [("mac".to_string(), around)];
        let (choices, why) = split_choices(&mons, &screens[..1], 0, &shapes, Lang::En);
        assert_eq!(choices, [pick_of(None, "Do not split")]);
        assert_eq!(
            why.as_deref(),
            Some("No place to cut without crossing a monitor")
        );
    }

    #[test]
    fn a_taken_way_in_the_menu_does_nothing_when_clicked() {
        let (path, dir) = temp_conf("split-taken");
        let (ctx, mut app) = left_app(&path, desk_shapes());
        app.form_mut().screens.push(Screen {
            name: "pc".into(),
            of: Of::Server,
            placement: Placement {
                side: Side::Right,
                ..Placement::default()
            },
        });
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![]);
        right_click_screen(&ctx, &mut app, 0);
        let texts = menu_texts(&ctx, &mut app);
        let (said, r) = texts
            .iter()
            .find(|(t, _)| t.contains("pc on"))
            .unwrap_or_else(|| panic!("{texts:?}"));
        assert!(said.ends_with("(pc on the right)"), "{said}");
        assert!(r.right() < WINDOW_SIZE[0], "{r:?}");
        click(&ctx, &mut app, r.center());
        assert_eq!(app.form().screens[0].placement.split, None);
        remove(&path, &dir);
    }

    #[test]
    fn the_menu_of_a_client_of_many_monitors_stays_in_the_window() {
        let (path, dir) = temp_conf("split-many");
        let row = (0..proto::MAX_MONITORS as i32).map(|k| mon(k * 1920, 0, 1920, 1080));
        let (ctx, mut app) = left_app(&path, vec![("mac".to_string(), row.collect())]);
        right_click_screen(&ctx, &mut app, 0);
        let texts = menu_texts(&ctx, &mut app);
        // The entries under the places to cut at, which scroll.
        let last = T::Remove.text(Lang::En);
        let (_, r) = texts.iter().find(|(t, _)| t == last).expect("remove");
        assert!(r.bottom() < WINDOW_SIZE[1], "{texts:?}");
        let at = entry(&ctx, &mut app, last);
        click(&ctx, &mut app, at);
        assert!(app.form().screens.is_empty());
        remove(&path, &dir);
    }

    #[test]
    fn a_client_of_one_monitor_says_why_it_cannot_be_split() {
        let (path, dir) = temp_conf("split-one");
        let one = vec![("mac".to_string(), vec![mon(0, 0, 1512, 982)])];
        let (ctx, mut app) = left_app(&path, one);
        right_click_screen(&ctx, &mut app, 0);
        let why = "One monitor: it cannot be split";
        let texts = menu_texts(&ctx, &mut app);
        let said = texts_of(&texts);
        assert_eq!(said[0], why, "{said:?}");
        assert!(!said.contains(&"Do not split"), "{said:?}");
        // It does nothing when clicked.
        let at = entry(&ctx, &mut app, why);
        click(&ctx, &mut app, at);
        assert_eq!(app.form().screens[0].placement.split, None);
        remove(&path, &dir);
    }

    #[test]
    fn a_client_not_connected_is_drawn_and_split_with_the_monitors_seen_last() {
        let (path, dir) = temp_conf("split-kept");
        let mac = vec![(
            "mac".to_string(),
            vec![mon(0, 0, 2560, 1440), mon(2560, 458, 1512, 982)],
        )];
        // Seen connected once: kept beside the settings file.
        let (ctx, mut app) = left_app(&path, mac.clone());
        assert!(app.save(), "{:?}", app.error());
        // Written once the settings folder is there.
        app.give_client_shapes(mac.clone());
        let kept = path.with_file_name(crate::known_screens::FILE);
        assert_eq!(crate::known_screens::read(&kept), mac);
        // Another window, no server running: drawn as it was, faded.
        let mut app = SettingsApp::new(Some(path.clone()))
            .with_system_language(Lang::En)
            .with_monitors(two_monitors());
        app.tab = Tab::Screens;
        app.give_clients(Vec::new(), Vec::new());
        let ctx2 = egui::Context::default();
        frame(&ctx2, &mut app, vec![]);
        frame(&ctx2, &mut app, vec![]);
        drop(ctx);
        assert_eq!(app.screen_labels(0).len(), 2);
        assert_eq!(app.screen_names(0), ["client \u{b7} not connected"]);
        // And split by those monitors.
        right_click_screen(&ctx2, &mut app, 0);
        let across = "Left Monitor 1 (2560 \u{d7} 1440) | right Monitor 2 (1512 \u{d7} 982)";
        let at = entry(&ctx2, &mut app, across);
        click(&ctx2, &mut app, at);
        let p = app.form().screens[0].placement;
        assert_eq!((p.side, p.split), (Side::Left, Some(1)));
        assert_eq!(app.screen_parts_drawn(0).len(), 2);
        // Seen by the running server but gone: faded too.
        app.give_clients(mac.clone(), Vec::new());
        frame(&ctx2, &mut app, vec![]);
        let gone = |app: &SettingsApp| app.screen_names(0)[0].contains("not connected");
        assert!(gone(&app));
        app.give_clients(mac, vec!["MAC".into()]);
        frame(&ctx2, &mut app, vec![]);
        assert!(!gone(&app));
        remove(&path, &dir);
    }

    #[test]
    fn the_client_menu_has_no_heading_and_room_around_its_entries() {
        let (path, dir) = temp_conf("menu-look");
        let (ctx, mut app) = left_app(&path, desk_shapes());
        right_click_screen(&ctx, &mut app, 0);
        let texts = menu_texts(&ctx, &mut app);
        let (first, r) = &texts[0];
        assert_eq!(first, "Do not split", "{texts:?}");
        let menu = ctx
            .layer_id_at(r.center())
            .and_then(|l| ctx.memory(|m| m.area_rect(l.id)))
            .expect("menu");
        // The first entry right under the menu's top: no heading over it.
        assert!(r.top() - menu.top() < 20.0, "{r:?} {menu:?}");
        // Its text inside its highlight, not against its rounded ends.
        let item = ctx
            .interactive_rects_last_pass()
            .into_iter()
            .filter(|b| b.contains(r.center()) && b.height() < 40.0)
            .min_by(|a, b| a.area().total_cmp(&b.area()))
            .expect("entry");
        assert!(r.left() - item.left() >= 10.0, "{r:?} {item:?}");
        assert!(item.bottom() - r.bottom() >= 3.0, "{r:?} {item:?}");
        remove(&path, &dir);
    }

    #[test]
    fn the_client_menu_renames_moves_and_removes_it() {
        let (path, dir) = temp_conf("menu-edit");
        let (ctx, mut app) = server_app(&path);
        // Its name, typed over in the menu.
        right_click_screen(&ctx, &mut app, 0);
        let done = entry(&ctx, &mut app, "Done editing");
        let field = done - egui::vec2(MENU_FIELD_W / 2.0 + 30.0, 0.0);
        click(&ctx, &mut app, field);
        let all = egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        frame(&ctx, &mut app, vec![all]);
        frame(&ctx, &mut app, vec![egui::Event::Text("desk".into())]);
        click(&ctx, &mut app, done);
        assert_eq!(app.form().screens[0].name, "desk");
        assert!(menu_texts(&ctx, &mut app).is_empty());
        // The side it is on: above monitor 1, from its right.
        right_click_screen(&ctx, &mut app, 0);
        let at = entry(&ctx, &mut app, "Side");
        click(&ctx, &mut app, at);
        let texts = menu_texts(&ctx, &mut app);
        // Not left: monitor 0 is there.
        assert!(!texts_of(&texts).contains(&"Left"), "{texts:?}");
        let at = entry(&ctx, &mut app, "Top");
        click(&ctx, &mut app, at);
        let p = app.form().screens[0].placement;
        assert_eq!(
            (p.side, p.server_monitor, p.offset),
            (Side::Top, Some(1), 0)
        );
        // Next to monitor 1 instead: on a side open there.
        right_click_screen(&ctx, &mut app, 0);
        let at = entry(&ctx, &mut app, "Next to monitor");
        click(&ctx, &mut app, at);
        let at = entry(&ctx, &mut app, "Monitor 1 (primary)");
        click(&ctx, &mut app, at);
        let p = app.form().screens[0].placement;
        assert_eq!((p.side, p.server_monitor), (Side::Top, Some(0)));
        // Removed.
        let mons: Vec<Rect> = two_monitors().iter().map(|m| m.rect).collect();
        layout::add(&mons, &mut app.form_mut().screens, "pc".into());
        frame(&ctx, &mut app, vec![]);
        right_click_screen(&ctx, &mut app, 1);
        let at = entry(&ctx, &mut app, "Remove");
        click(&ctx, &mut app, at);
        let names: Vec<&str> = app.form().screens.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["desk"]);
        remove(&path, &dir);
    }

    #[test]
    fn the_empty_layout_and_a_monitor_add_a_client_where_their_menu_opened() {
        let (path, dir) = temp_conf("menu-add");
        let (ctx, mut app) = server_app(&path);
        // Under the client right of monitor 1, clear of its stand: nothing.
        let at = layout_point(&app, RIGHT_OF_1, (5440, 1500));
        right_click(&ctx, &mut app, at);
        let texts = menu_texts(&ctx, &mut app);
        assert_eq!(texts_of(&texts)[0], "Add a client", "{texts:?}");
        // The field has the keyboard: the name and Enter.
        type_in(&ctx, &mut app, "desk");
        let s = app.form().screens.last().unwrap().clone();
        assert_eq!(s.name, "desk");
        assert_eq!(s.of, Of::Server);
        // The closest free edge: under monitor 1.
        assert_eq!(
            (s.placement.server_monitor, s.placement.side),
            (Some(1), Side::Bottom)
        );
        assert!(menu_texts(&ctx, &mut app).is_empty());
        // On monitor 0, a little above its middle: over it.
        let at = layout_point(&app, RIGHT_OF_1, (1280, 600));
        right_click(&ctx, &mut app, at);
        let texts = menu_texts(&ctx, &mut app);
        assert_eq!(
            texts_of(&texts)[0],
            "Add a client next to this",
            "{texts:?}"
        );
        // A name taken is refused in the menu, which stays open.
        type_in(&ctx, &mut app, "DESK");
        assert_eq!(app.form().screens.len(), 3 - 1);
        let texts = menu_texts(&ctx, &mut app);
        assert!(
            texts.iter().any(|(t, _)| t.contains("already a screen")),
            "{texts:?}"
        );
        let field = entry(&ctx, &mut app, "Add") - egui::vec2(MENU_FIELD_W / 2.0 + 20.0, 0.0);
        click(&ctx, &mut app, field);
        let all = egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        frame(&ctx, &mut app, vec![all]);
        type_in(&ctx, &mut app, "pc");
        let s = app.form().screens.last().unwrap().clone();
        assert_eq!(s.name, "pc");
        assert_eq!(
            (s.placement.server_monitor, s.placement.side),
            (Some(0), Side::Top)
        );
        remove(&path, &dir);
    }

    #[test]
    fn a_menu_closes_on_a_click_or_drag_elsewhere_and_on_esc() {
        let (path, dir) = temp_conf("menu-close");
        let (ctx, mut app) = server_app(&path);
        let mons: Vec<Rect> = two_monitors().iter().map(|m| m.rect).collect();
        layout::add(&mons, &mut app.form_mut().screens, "pc".into());
        frame(&ctx, &mut app, vec![]);
        let open = |ctx: &egui::Context, app: &mut SettingsApp| !menu_texts(ctx, app).is_empty();
        // A left click on nothing in the layout box.
        // Over "pc", left of monitor 0: away from where the menus open.
        let nothing = layout_point(&app, RIGHT_OF_1, (-1280, -400));
        right_click_screen(&ctx, &mut app, 0);
        let menu = menu_texts(&ctx, &mut app)
            .iter()
            .fold(egui::Rect::NOTHING, |a, (_, r)| a.union(*r))
            .expand(20.0);
        assert!(
            menu.is_positive() && !menu.contains(nothing),
            "{menu:?} {nothing:?}"
        );
        click(&ctx, &mut app, nothing);
        assert!(!open(&ctx, &mut app), "left click elsewhere");
        // A press there moved a little before it is let go: no click to
        // egui, which would leave the menu open.
        right_click_screen(&ctx, &mut app, 0);
        let moved = nothing + egui::vec2(8.0, 0.0);
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(nothing)]);
        frame(&ctx, &mut app, vec![button(nothing, true)]);
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(moved)]);
        frame(&ctx, &mut app, vec![button(moved, false)]);
        frame(&ctx, &mut app, vec![]);
        assert!(!open(&ctx, &mut app), "press moved elsewhere");
        // A left click on a monitor of this computer.
        right_click_screen(&ctx, &mut app, 0);
        let on_0 = layout_point(&app, RIGHT_OF_1, (100, 100));
        let menu = menu_texts(&ctx, &mut app)
            .iter()
            .fold(egui::Rect::NOTHING, |a, (_, r)| a.union(*r))
            .expand(20.0);
        assert!(!menu.contains(on_0), "{menu:?} {on_0:?}");
        click(&ctx, &mut app, on_0);
        assert!(!open(&ctx, &mut app), "left click on a monitor");
        // A right click on nothing: the menu of that, in its place.
        right_click_screen(&ctx, &mut app, 0);
        right_click(&ctx, &mut app, nothing);
        let texts = menu_texts(&ctx, &mut app);
        assert_eq!(texts_of(&texts)[0], "Add a client", "{texts:?}");
        // Another client's box: its menu, in place of the first one's.
        // Where the first menu does not reach over it.
        right_click_screen(&ctx, &mut app, 0);
        let pc = app.screen_box(1).unwrap().left_center() + egui::vec2(12.0, 0.0);
        right_click(&ctx, &mut app, pc);
        let texts = menu_texts(&ctx, &mut app);
        let said = texts_of(&texts);
        assert!(said.contains(&"pc"), "{said:?}");
        assert!(!said.contains(&layout_conf::DEFAULT_NAME), "{said:?}");
        assert_eq!(said.iter().filter(|t| **t == "Remove").count(), 1);
        // A drag of a box.
        drag(&ctx, &mut app, 0, egui::vec2(0.0, 30.0));
        assert!(!open(&ctx, &mut app), "drag");
        // Esc, which leaves the window open.
        right_click_screen(&ctx, &mut app, 0);
        assert!(open(&ctx, &mut app));
        let esc = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(WINDOW_SIZE[0], WINDOW_SIZE[1]),
            )),
            events: vec![esc],
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| layout(&mut app, ui));
        out.textures_delta.clear();
        let closing = out.viewport_output.values().any(|v| {
            v.commands
                .iter()
                .any(|c| matches!(c, egui::ViewportCommand::Close))
        });
        assert!(!closing);
        frame(&ctx, &mut app, vec![]);
        assert!(!open(&ctx, &mut app), "esc");
        remove(&path, &dir);
    }

    #[test]
    fn the_size_note_shows_only_while_a_client_has_not_said_its_monitors() {
        let (path, dir) = temp_conf("size-note");
        let shown = |ctx: &egui::Context, app: &mut SettingsApp| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(WINDOW_SIZE[0], WINDOW_SIZE[1]),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| layout(app, ui));
            out.textures_delta.clear();
            out.shapes
                .iter()
                .any(|c| has_text(&c.shape, "its real size is known"))
        };
        let (ctx, mut app) = left_app(&path, desk_shapes());
        assert!(!shown(&ctx, &mut app));
        app.give_client_shapes(Vec::new());
        shown(&ctx, &mut app);
        assert!(shown(&ctx, &mut app));
        remove(&path, &dir);
    }

    #[test]
    fn a_client_monitor_says_its_number_and_the_name_where_the_plate_has_no_room() {
        let m = mon(0, 0, 2560, 1440);
        let size = "2560 \u{d7} 1440".to_string();
        // Letters 8 wide at 13, down to 7, in a box `w` wide.
        let fits = |w: f32| {
            move |text: &str| {
                let s = 13.0 * w / (text.chars().count() as f32 * 8.0);
                (s >= 7.0).then_some(s.min(13.0))
            }
        };
        let said = |m, name, first, w| monitor_label(m, name, first, Lang::En, fits(w));
        let two = |s: &str| (s.to_string(), vec![size.clone()]);
        let one = |s: &str| (s.to_string(), Vec::new());
        // The name is on the plate.
        assert_eq!(said(Some((1, 2, m)), None, false, 100.0), two("Monitor 2"));
        assert_eq!(said(Some((1, 2, m)), None, false, 45.0), two("2"));
        assert_eq!(said(Some((0, 1, m)), None, true, 100.0), one(&size));
        assert_eq!(said(Some((0, 1, m)), None, true, 40.0), one(""));
        assert_eq!(said(None, None, true, 100.0), one(""));
        // It is not.
        let mac = Some("mac");
        assert_eq!(
            said(Some((1, 2, m)), mac, false, 100.0),
            two("mac \u{b7} 2")
        );
        assert_eq!(said(Some((1, 2, m)), mac, false, 25.0), two("2"));
        assert_eq!(said(Some((0, 2, m)), mac, true, 25.0), two("mac"));
        assert_eq!(said(Some((0, 1, m)), mac, true, 100.0), two("mac"));
        assert_eq!(said(None, mac, true, 100.0), one("mac"));
        for lang in Lang::ALL {
            let (title, _) = monitor_label(Some((3, 4, m)), None, true, lang, fits(400.0));
            assert!(title.contains('4') && title.len() > 1, "{lang:?}: {title}");
        }
    }

    #[test]
    fn the_name_on_a_plate_goes_where_nothing_covers_it() {
        let rect = |x, y, w, h| egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, h));
        let shown = rect(100.0, 100.0, 80.0, 40.0);
        let room = egui::vec2(50.0, 20.0);
        let with = |side, taken: &[egui::Rect]| {
            plate(shown, side, room, |r| {
                !taken.iter().any(|t| t.shrink(1.0).intersects(r))
            })
        };
        let (top, bottom) = (
            rect(100.0, 60.0, 80.0, 40.0),
            rect(100.0, 140.0, 80.0, 40.0),
        );
        let (left, right) = (
            rect(20.0, 100.0, 80.0, 40.0),
            rect(180.0, 100.0, 80.0, 40.0),
        );
        // Left or right of this computer: over the monitors.
        let p = with(Side::Left, &[right]);
        assert_eq!(p.name, Some(rect(100.0, 80.0, 80.0, 20.0)));
        assert_eq!(p.feet, Some(rect(100.0, 140.0, 80.0, PLATE_FEET)));
        assert_eq!(p.all, rect(100.0, 80.0, 80.0, 60.0 + PLATE_FEET));
        // In a stack: beside them, and no feet over the one below.
        let p = with(Side::Bottom, &[top, bottom]);
        assert_eq!(p.name, Some(rect(180.0, 100.0, 50.0, 40.0)));
        assert_eq!(p.feet, None);
        // That side taken, the other; both, under or over them.
        let p = with(Side::Bottom, &[top, right]);
        assert_eq!(p.name.map(|n| n.right()), Some(100.0));
        let p = with(Side::Left, &[top, left, right]);
        assert_eq!(p.name.map(|n| n.top()), Some(140.0 + PLATE_FEET));
        // Shut in: no name on it, and just the monitors.
        let p = with(Side::Right, &[top, bottom, left, right]);
        assert_eq!((p.name, p.feet, p.all), (None, None, shown));
    }

    #[test]
    fn a_client_shut_in_by_others_says_its_name_in_its_monitors() {
        let (path, dir) = temp_conf("shut-in");
        let (ctx, mut app) = left_app(&path, desk_shapes());
        let next = |name: &str, side| Screen {
            name: name.into(),
            of: Of::Client("mac".into()),
            placement: Placement {
                side,
                ..Placement::default()
            },
        };
        let screens = &mut app.form_mut().screens;
        screens[0].name = "mac".into();
        screens.push(next("pc", Side::Top));
        screens.push(next("pad", Side::Bottom));
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![]);
        // Left of this computer, one over and one under it: the left is free.
        assert_eq!(app.screen_names(0), ["mac"]);
        app.form_mut().screens.push(next("tv", Side::Left));
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![]);
        assert!(app.screen_names(0).is_empty());
        assert!(app.screen_labels(0)[0].0.starts_with("mac"));
        for (i, name) in [(1, "pc"), (2, "pad"), (3, "tv")] {
            assert_eq!(app.screen_names(i), [name]);
        }
        remove(&path, &dir);
    }

    #[test]
    fn a_client_is_dragged_by_the_name_on_its_plate() {
        let (path, dir) = temp_conf("by-name");
        let (ctx, mut app) = left_app(&path, desk_shapes());
        let at = app.screen_box(0).expect("box").center_top() - egui::vec2(0.0, 8.0);
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(at)]);
        frame(&ctx, &mut app, vec![button(at, true)]);
        let to = at - egui::vec2(0.0, 30.0);
        for p in [at - egui::vec2(0.0, 12.0), to] {
            frame(&ctx, &mut app, vec![egui::Event::PointerMoved(p)]);
        }
        let d = app.drag.expect("dragged");
        assert_eq!(d.screen, 0);
        frame(&ctx, &mut app, vec![button(to, false)]);
        frame(&ctx, &mut app, vec![]);
        assert!(app.drag.is_none());
        remove(&path, &dir);
    }

    /// [`left_app`] with the large window open: drawn as a window inside
    /// the other one, as there is no desktop to open one on. Gives the box
    /// of screen 0 in it.
    fn with_big(path: &Path) -> (egui::Context, SettingsApp, egui::Rect) {
        let (ctx, mut app) = left_app(path, desk_shapes());
        app.open_big(&ctx);
        let big = app.big.as_mut().expect("open");
        // Within the frame the tests draw.
        big.size = egui::vec2(600.0, 420.0);
        for _ in 0..4 {
            frame(&ctx, &mut app, vec![]);
        }
        let boxes = &app.big.as_ref().expect("open").canvas.screen_boxes;
        let at = boxes[0].1;
        (ctx, app, at)
    }

    #[test]
    fn a_client_dragged_in_the_large_window_moves_in_both() {
        let (path, dir) = temp_conf("big-drag");
        let (ctx, mut app, at) = with_big(&path);
        let small = app.screen_box(0).expect("small");
        // Drawn at another scale.
        assert!((at.width() - small.width()).abs() > 5.0, "{at:?} {small:?}");
        let from = at.center();
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(from)]);
        frame(&ctx, &mut app, vec![button(from, true)]);
        // Over to the other side of this computer.
        let to = from + egui::vec2(at.width() * 3.0, 0.0);
        for p in [from + egui::vec2(20.0, 0.0), to] {
            frame(&ctx, &mut app, vec![egui::Event::PointerMoved(p)]);
        }
        let d = app.drag.expect("dragged");
        assert!(d.big);
        frame(&ctx, &mut app, vec![]);
        // The same way in the small box, for its scale.
        let moved = app.screen_box(0).expect("small").left() - small.left();
        let want = (to - from).x * small.width() / at.width();
        assert!((moved - want).abs() < 2.0, "{moved} {want}");
        assert_eq!(app.form().screens[0].placement.side, Side::Left);
        frame(&ctx, &mut app, vec![button(to, false)]);
        frame(&ctx, &mut app, vec![]);
        assert!(app.drag.is_none());
        assert_eq!(app.form().screens[0].placement.side, Side::Right);
        remove(&path, &dir);
    }

    #[test]
    fn the_large_window_lets_go_of_its_box_and_closes_for_a_client() {
        let (path, dir) = temp_conf("big-close");
        let (ctx, mut app, at) = with_big(&path);
        // A menu open in it takes Esc.
        right_click(&ctx, &mut app, at.center());
        assert!(app.big.as_ref().is_some_and(|b| b.esc_taken));
        // A box held in it is let go of as it closes.
        app.drag = Some(Drag {
            screen: 0,
            part: 0,
            at: Rect::new(0, 0, 10, 10),
            big: true,
        });
        app.close_big();
        assert!(app.big.is_none() && app.drag.is_none());
        app.open_big(&ctx);
        app.show_big(&ctx);
        assert!(app.big.is_some());
        // A client has no screens to lay out.
        app.form_mut().role = Role::Client;
        app.show_big(&ctx);
        assert!(app.big.is_none());
        remove(&path, &dir);
    }

    #[test]
    fn the_large_window_fits_its_monitor_and_the_shape_of_the_layout() {
        let hd = egui::vec2(1920.0, 1080.0);
        let wide = big_size(Rect::new(0, 0, 16000, 2000), 1920, hd);
        assert_eq!(wide.x, 1536.0);
        assert!(wide.y < 600.0, "{wide:?}");
        let high = big_size(Rect::new(0, 0, 4000, 6000), 1920, hd);
        assert_eq!(high.y, 864.0);
        assert!(high.x < 1000.0, "{high:?}");
        // Two monitors side by side do not need all of that.
        let two = big_size(Rect::new(0, 0, 5760, 2160), 1920, hd);
        assert_eq!(two, egui::vec2(1026.0, 580.0));
        // Neither past a small monitor nor below what it can be made.
        let small = big_size(
            Rect::new(0, 0, 16000, 2000),
            1920,
            egui::vec2(1024.0, 640.0),
        );
        assert!(small.x <= 820.0 && small.y <= 512.0, "{small:?}");
        let tiny = big_size(Rect::new(0, 0, 0, 0), 0, egui::vec2(300.0, 200.0));
        assert_eq!(tiny, BIG_LEAST);
    }

    #[test]
    fn the_large_window_opens_beside_the_settings_window() {
        let rect = |x, y, w, h| egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, h));
        // On the right one of two monitors.
        let on = rect(1920.0, 0.0, 1920.0, 1080.0);
        let size = egui::vec2(1100.0, 700.0);
        let at = big_place(rect(1950.0, 100.0, 680.0, 700.0), on, size);
        assert_eq!(at, egui::pos2(2638.0, 100.0));
        // Nearer its right edge: at the left.
        let at = big_place(rect(3100.0, 100.0, 680.0, 700.0), on, size);
        assert_eq!(at, egui::pos2(1992.0, 100.0));
        // No room on either side: within the monitor, and not under its foot.
        let big = egui::vec2(1536.0, 864.0);
        let at = big_place(rect(2500.0, 300.0, 680.0, 700.0), on, big);
        assert!(
            on.contains_rect(egui::Rect::from_min_size(at, big)),
            "{at:?}"
        );
        assert_eq!(at.y, 1080.0 - 864.0 - BOTTOM_ROOM);
    }

    #[test]
    fn a_split_cannot_be_picked_where_a_server_monitor_lies_on_either_side() {
        let p = |side, server_monitor| Placement {
            side,
            server_monitor,
            ..Placement::default()
        };
        let mons: Vec<Rect> = two_monitors().iter().map(|m| m.rect).collect();
        let one = |pl| {
            vec![Screen {
                name: "mac".into(),
                of: Of::Server,
                placement: pl,
            }]
        };
        // Monitor 1 has monitor 0 on its left; top and bottom are open.
        let free = |pl| {
            let (choices, _) = split_choices(&mons, &one(pl), 0, &[], Lang::En);
            choices.iter().filter(|c| !c.blocked).count()
        };
        assert_eq!(free(p(Side::Right, Some(1))), 1);
        assert_eq!(free(p(Side::Top, Some(1))), 4);
        assert_eq!(free(p(Side::Right, None)), 4);
        // One split where it cannot be shows still, by its number.
        let mut split = p(Side::Right, Some(1));
        split.split = Some(5);
        let (choices, why) = split_choices(&mons, &one(split), 0, &[], Lang::En);
        assert!(choices.contains(&pick_of(Some((Side::Right, 5)), "At place 5")));
        assert_eq!(why, None);
        // None at all: which monitor is in the way, as a line of its own.
        assert_eq!(
            split_choices(&mons, &one(p(Side::Right, Some(1))), 0, &[], Lang::En).1,
            Some("No room: this computer's monitor 1 on the left".to_string())
        );
    }

    #[test]
    fn a_second_screen_is_dragged_next_to_the_first() {
        let (path, dir) = temp_conf("second");
        let (ctx, mut app) = server_app(&path);
        app.new_name = "laptop".into();
        let mons: Vec<Rect> = two_monitors().iter().map(|m| m.rect).collect();
        let name = layout::check_name(&app.form().screens, &app.new_name).unwrap();
        layout::add(&mons, &mut app.form_mut().screens, name);
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![]);
        // The first screen sits right of monitor 1 at (4480, 0); drop the
        // laptop right of it: its own centre goes to (4480 + 1920 + 960, 540).
        let first = app.screen_box(0).unwrap();
        let scale = first.width() / 1920.0;
        let laptop = app.screen_box(1).unwrap();
        let goal = first.center() + egui::vec2(1920.0 * scale, 0.0);
        drag(&ctx, &mut app, 1, goal - laptop.center());
        let s = &app.form().screens[1];
        assert_eq!(s.of, Of::Client(layout_conf::DEFAULT_NAME.into()), "{s:?}");
        assert_eq!(s.placement.side, Side::Right, "{s:?}");
        // Moving the first screen takes the laptop along.
        let laptop_before = app.screen_box(1).unwrap();
        drag(&ctx, &mut app, 0, egui::vec2(0.0, first.height() / 3.0));
        let laptop_after = app.screen_box(1).unwrap();
        assert!(laptop_after.top() > laptop_before.top() + 1.0);
        // Two screens are saved by name, the laptop next to the first.
        assert!(app.save(), "{:?}", app.error());
        let cfg = config::load(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(cfg.side, None, "{text}");
        assert_eq!(cfg.clients.len(), 2, "{text}");
        let laptop = cfg.clients.iter().find(|c| c.name == "laptop").unwrap();
        assert_eq!(laptop.of.as_deref(), Some(layout_conf::DEFAULT_NAME));
        assert_eq!(laptop.side, Some(Side::Right));
        // Back to one screen: the single-client keys again, no named ones.
        layout::remove(&mut app.form_mut().screens, 1);
        frame(&ctx, &mut app, vec![]);
        assert!(app.save(), "{:?}", app.error());
        let cfg = config::load(&path).unwrap();
        remove(&path, &dir);
        assert!(cfg.clients.is_empty());
        assert!(cfg.side.is_some());
    }

    #[test]
    fn a_screen_named_in_hangul_is_saved_and_read_back() {
        let (path, dir) = temp_conf("hangul");
        let (ctx, mut app) = server_app(&path);
        let mons: Vec<Rect> = two_monitors().iter().map(|m| m.rect).collect();
        let name = layout::check_name(&app.form().screens, "노트북").unwrap();
        layout::add(&mons, &mut app.form_mut().screens, name);
        let long = "가나다라마바사아자차카타";
        assert_eq!(long.chars().count(), 12);
        layout::rename(&mut app.form_mut().screens, 1, long).unwrap();
        frame(&ctx, &mut app, vec![]);
        assert!(app.save(), "{:?}", app.error());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(&format!("client.{long}.side = ")), "{text}");
        let cfg = config::load(&path).unwrap();
        let identity = config::server_identity(Some(&path)).unwrap();
        let s = config::server_settings(Config::default(), cfg, None, identity).unwrap();
        let (_, again) = server_app(&path);
        remove(&path, &dir);
        let placed: Vec<_> = s.clients.iter().filter_map(|p| p.name.as_deref()).collect();
        assert!(placed.contains(&long), "{placed:?}");
        let names: Vec<_> = again
            .form()
            .screens
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert!(names.contains(&long), "{names:?}");
    }

    #[test]
    fn a_save_shows_saved_a_moment_and_a_failed_one_why_until_saved_again() {
        let (path, dir) = temp_conf("notice");
        let (_ctx, mut app) = server_app(&path);
        assert_eq!(app.notice(), None);
        assert!(app.save(), "{:?}", app.error());
        assert_eq!(app.notice(), Some(("Saved".to_string(), false, 1.0)));
        let ago = |d: Duration| Instant::now().checked_sub(d);
        app.saved_at = ago(SAVED_SHOWN - Duration::from_millis(100));
        assert_eq!(app.notice(), Some(("Saved".to_string(), false, 1.0)));
        app.saved_at = ago(SAVED_SHOWN + SAVED_FADE / 2);
        let (_, _, half) = app.notice().unwrap();
        assert!(half > 0.2 && half < 0.8, "{half}");
        app.saved_at = ago(SAVED_SHOWN + SAVED_FADE + Duration::from_millis(1));
        assert_eq!(app.notice(), None);
        // Edited since: not saved any more.
        app.saved_at = Some(Instant::now());
        app.form_mut().port = "x".into();
        assert_eq!(app.notice(), None);
        assert!(!app.save());
        let (e, error, shown) = app.notice().unwrap();
        assert!(error && e.starts_with("Port"), "{e}");
        assert_eq!(shown, 1.0);
        app.form_mut().port = "25001".into();
        app.forget_stale_error();
        assert_eq!(app.notice(), None);
        assert!(app.save(), "{:?}", app.error());
        remove(&path, &dir);
        assert_eq!(app.notice(), Some(("Saved".to_string(), false, 1.0)));
    }

    #[test]
    fn what_install_did_shows_over_the_window_and_in_its_card_only_when_it_failed() {
        let (path, dir) = temp_conf("toast");
        let (_ctx, mut app) = server_app(&path);
        app.report("done".into(), false);
        assert_eq!(app.install_note, None);
        assert_eq!(app.notices().len(), 1);
        let (text, failed, shown, _) = &app.notices()[0];
        assert_eq!((text.as_str(), *failed, *shown), ("done", false, 1.0));
        app.report("broke".into(), true);
        assert_eq!(app.install_note.as_deref(), Some("broke"));
        let ago = |d: Duration| Instant::now().checked_sub(d).unwrap();
        // What failed stays well after what went is gone.
        let mut t = app.toast.clone().unwrap();
        assert!(t.failed);
        t.at = ago(DONE_SHOWN + SAVED_FADE);
        assert_eq!(t.opacity(), 1.0);
        t.failed = false;
        assert_eq!(t.opacity(), 0.0);
        t.failed = true;
        t.at = ago(FAILED_SHOWN + SAVED_FADE + Duration::from_millis(1));
        assert_eq!(t.opacity(), 0.0);
        // Saved after it: the newest on top.
        app.toast = Some(Toast {
            text: "broke".into(),
            failed: true,
            at: ago(Duration::from_millis(500)),
        });
        assert!(app.save(), "{:?}", app.error());
        // The times are set anew after save(), here and below: it may take
        // long under load, and "500 ms ago" from before it is then older
        // than a second ago, or gone already.
        assert!(app.saved_at.is_some());
        app.saved_at = Some(Instant::now());
        app.toast.as_mut().unwrap().at = ago(Duration::from_millis(500));
        let said: Vec<_> = app.notices().into_iter().map(|n| n.0).collect();
        assert_eq!(said, ["Saved", "broke"]);
        app.saved_at = Some(ago(Duration::from_secs(1)));
        app.toast.as_mut().unwrap().at = ago(Duration::from_millis(500));
        let said: Vec<_> = app.notices().into_iter().map(|n| n.0).collect();
        assert_eq!(said, ["broke", "Saved"]);
        // Gone with time.
        app.toast = None;
        app.saved_at = Some(ago(SAVED_SHOWN + SAVED_FADE + Duration::from_millis(1)));
        assert!(app.notices().is_empty());
        remove(&path, &dir);
    }

    #[test]
    fn one_window_at_a_time_and_only_this_user_tells_it_anything() {
        let dir = std::env::temp_dir()
            .join(format!("floe-single-{}", std::process::id()))
            .join("own");
        let s = single_in(&dir, "w").unwrap();
        let started = std::time::Instant::now();
        assert_eq!(heard(s.wake.as_ref().unwrap()), None, "nobody asked");
        assert!(started.elapsed() < Duration::from_secs(1), "never blocks");
        assert!(is_open(&dir, "w"));
        assert!(!is_open(&dir, "other"));

        // A second one of the same program asks the open one to come to the
        // front.
        let (again, asked) = answering(&s, || single_in(&dir, "w"));
        assert!(again.is_none());
        assert_eq!(asked, [b'f']);
        assert!(poke(&dir, "w", b'q'));
        assert_eq!(wait_heard(&s), Some(b'q'));

        // One without the key is not listened to.
        let port = s.wake.as_ref().unwrap().0.local_addr().unwrap();
        let mut c = std::net::TcpStream::connect(port).unwrap();
        let mut wrong = vec![b'0'; 32];
        wrong.push(b'q');
        std::io::Write::write_all(&mut c, &wrong).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(heard(s.wake.as_ref().unwrap()), None);
        c.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let got = std::io::Read::read(&mut c, &mut [0u8; 1]);
        assert!(matches!(got, Ok(0)), "taken and closed: {got:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("w.port"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        }

        drop(s);
        assert!(!is_open(&dir, "w"));
        let again = single_in(&dir, "w");
        assert!(again.is_some(), "free once the window closed");
        drop(again);
        assert!(!dir.join("other.lock").exists());
        for f in ["w.lock", "w.port"] {
            std::fs::remove_file(dir.join(f)).unwrap();
        }
        std::fs::remove_dir(&dir).unwrap();
        std::fs::remove_dir(dir.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_closed_window_lets_go_while_a_starting_program_holds_a_copy() {
        let dir = std::env::temp_dir()
            .join(format!("floe-single-copy-{}", std::process::id()))
            .join("own");
        let s = single_in(&dir, "w").unwrap();
        // What a program started from another thread holds until its exec.
        let copy = s._lock.as_ref().unwrap().file().try_clone().unwrap();
        drop(s);
        assert!(!is_open(&dir, "w"));
        let again = single_in(&dir, "w");
        assert!(again.is_some(), "free once the window closed");
        drop(again);
        drop(copy);
        for f in ["w.lock", "w.port"] {
            std::fs::remove_file(dir.join(f)).unwrap();
        }
        std::fs::remove_dir(&dir).unwrap();
        std::fs::remove_dir(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn install_closes_the_windows_of_other_processes_and_leaves_its_own() {
        let dir = std::env::temp_dir()
            .join(format!("floe-close-others-{}", std::process::id()))
            .join("own");
        let settings = single_in(&dir, SETTINGS_WINDOW).unwrap();
        let info = single_in(&dir, INFO_WINDOW).unwrap();
        // The files uninstalling takes away.
        for f in [SETTINGS_LOCK, SETTINGS_PORT, INFO_LOCK, INFO_PORT] {
            assert!(dir.join(f).exists(), "{f}");
        }
        let own = OpenWindows {
            settings: true,
            info: false,
        };
        assert_eq!(
            close_others_in(&dir, own),
            OpenWindows {
                settings: false,
                info: true,
            }
        );
        assert_eq!(wait_heard(&info), Some(b'q'), "the other one closes");
        assert_eq!(wait_heard(&settings), None, "this one stays");
        drop(info);
        // None open but this process's own.
        assert_eq!(close_others_in(&dir, own), OpenWindows::default());
        drop(settings);
        for name in [SETTINGS_WINDOW, INFO_WINDOW] {
            for ext in ["lock", "port"] {
                std::fs::remove_file(dir.join(format!("{name}.{ext}"))).unwrap();
            }
        }
        std::fs::remove_dir(&dir).unwrap();
        std::fs::remove_dir(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_window_gives_way_to_a_newer_program_only() {
        let ours = concat!(env!("CARGO_PKG_VERSION"), " this");
        assert!(gives_way(None, ours), "from before windows said");
        assert!(!gives_way(Some(ours), ours));
        let other = concat!(env!("CARGO_PKG_VERSION"), " other");
        assert!(
            gives_way(Some(other), ours),
            "the same version built from another commit"
        );
        assert!(gives_way(Some("0.1.2 x"), "0.1.3 y"));
        assert!(!gives_way(Some("0.2.0 x"), "0.1.3 y"));
        assert!(!gives_way(Some("0.1.10 x"), "0.1.9 y"));
        assert!(gives_way(Some("0.1.9 x"), "0.1.10 y"));
    }

    #[test]
    fn a_newer_program_closes_the_open_window_and_opens_its_own() {
        let dir = std::env::temp_dir()
            .join(format!("floe-take-over-{}", std::process::id()))
            .join("own");
        let s = single_in(&dir, "w").unwrap();
        assert_eq!(
            answering(&s, || build_of(&dir, "w")).0.as_deref(),
            Some(BUILD)
        );
        // An older program brings it to the front.
        let (older, asked) = answering(&s, || single_as(&dir, "w", "0.0.1 old"));
        assert!(older.is_none());
        assert_eq!(asked, [b'f']);

        // A newer one closes it, as a window does when told `q`, and opens
        // its own.
        let newer = std::thread::scope(|t| {
            let window = t.spawn(move || {
                let b = wait_heard_long(&s);
                drop(s);
                b
            });
            let newer = single_as(&dir, "w", "9999.0.0 new");
            assert_eq!(window.join().unwrap(), Some(b'q'));
            newer
        });
        assert!(newer.is_some());
        assert!(is_open(&dir, "w"));
        drop(newer);

        // One from before windows said which program they run: no answer
        // to `v`, closed with `q`.
        let lock = crate::live::lock_in(&dir, "w.lock", Duration::ZERO)
            .unwrap()
            .unwrap();
        let l = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let key = "0123456789abcdef0123456789abcdef";
        let port = l.local_addr().unwrap().port();
        std::fs::write(dir.join("w.port"), format!("{port} {key}\n")).unwrap();
        let (mine, asked) = std::thread::scope(|t| {
            let window = t.spawn(move || {
                let mut asked = Vec::new();
                for c in l.incoming() {
                    let mut b = [0u8; 33];
                    std::io::Read::read_exact(&mut c.unwrap(), &mut b).unwrap();
                    asked.push(b[32]);
                    if b[32] != b'v' {
                        drop(lock);
                        return asked;
                    }
                }
                asked
            });
            let mine = single_in(&dir, "w");
            (mine, window.join().unwrap())
        });
        assert_eq!(asked, [b'v', b'q']);
        assert!(mine.is_some());
        drop(mine);
        for f in ["w.lock", "w.port"] {
            std::fs::remove_file(dir.join(f)).unwrap();
        }
        std::fs::remove_dir(&dir).unwrap();
        std::fs::remove_dir(dir.parent().unwrap()).unwrap();
    }

    /// Runs `f` while the window holding `s` looks at its port as on its
    /// frames: what `f` gave and what the window heard.
    fn answering<R>(s: &Single, f: impl FnOnce() -> R) -> (R, Vec<u8>) {
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|t| {
            let window = t.spawn(|| {
                let mut asked = Vec::new();
                // A few more looks once `f` is done, for what it asked last.
                let mut more = 10;
                while more > 0 {
                    if done.load(std::sync::atomic::Ordering::Acquire) {
                        more -= 1;
                    }
                    if let Some(b) = s.wake.as_ref().and_then(heard) {
                        asked.push(b);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                asked
            });
            let r = f();
            done.store(true, std::sync::atomic::Ordering::Release);
            (r, window.join().unwrap())
        })
    }

    /// [`heard`] within five seconds.
    fn wait_heard_long(s: &Single) -> Option<u8> {
        for _ in 0..250 {
            if let Some(b) = heard(s.wake.as_ref()?) {
                return Some(b);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    #[test]
    fn open_windows_join() {
        let s = OpenWindows {
            settings: true,
            info: false,
        };
        let i = OpenWindows {
            settings: false,
            info: true,
        };
        assert_eq!(
            s.with(i),
            OpenWindows {
                settings: true,
                info: true,
            }
        );
        assert_eq!(s.with(OpenWindows::default()), s);
        assert_eq!(OpenWindows::default().with(i), i);
    }

    /// [`heard`] within a second.
    fn wait_heard(s: &Single) -> Option<u8> {
        for _ in 0..50 {
            if let Some(b) = heard(s.wake.as_ref()?) {
                return Some(b);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    #[test]
    fn prefers_x11_on_gnome_only() {
        assert!(prefer_x11(Some("ubuntu:GNOME"), true));
        assert!(!prefer_x11(Some("ubuntu:GNOME"), false));
        assert!(!prefer_x11(Some("KDE"), true));
        assert!(!prefer_x11(None, true));
    }

    #[test]
    fn the_window_icon_loads() {
        let icon = window_icon().expect("icon");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }

    #[test]
    fn install_notes_say_whether_it_runs() {
        use crate::install::Started;
        let at = || Ok(PathBuf::from("/h/.local/bin/floe"));
        assert_eq!(
            install_note(Lang::En, at(), Some(Started::Now)),
            "Installed: /h/.local/bin/floe\nStarted"
        );
        assert_eq!(
            install_note(Lang::En, at(), Some(Started::RunningAs("server".into()))),
            "Installed: /h/.local/bin/floe\nNot started: Floe already runs here as Server; \
             quit it in the tray first"
        );
        let ko = install_note(Lang::Ko, at(), Some(Started::RunningAs("client".into())));
        assert!(ko.contains("클라이언트(으)로"), "{ko}");
        use crate::install::Error as I;
        let denied = || "Permission denied (os error 13)".to_string();
        assert_eq!(
            install_note(
                Lang::De,
                Err(I::Make(crate::install::Part::Icon, denied())),
                Some(Started::Failed(I::DidNotQuit)),
            ),
            "Nicht installiert: Symbol nicht angelegt: Permission denied (os error 13)\n\
             Nicht gestartet: das laufende Floe hat sich nicht beendet (eine ältere Version?): \
             im Tray beenden, dann Floe neu starten"
        );
        assert_eq!(
            install_note(Lang::En, Err(I::System("x".into())), None),
            "Not installed: x"
        );
        assert_eq!(
            install_note(
                Lang::Ko,
                Err(I::Make(crate::install::Part::CopyProgram, denied())),
                None
            ),
            "설치하지 못함: 만들지 못함(프로그램 복사): Permission denied (os error 13)"
        );
        // Every language fills the placeholders.
        for lang in Lang::ALL {
            for started in [
                Started::RunningAs("server".into()),
                Started::Failed(crate::install::Error::Unsupported),
            ] {
                let n = install_note(lang, at(), Some(started));
                assert!(!n.contains('{'), "{lang:?}: {n}");
            }
        }
    }

    #[test]
    fn a_name_a_screen_cannot_take_is_refused_in_every_language() {
        use layout::NameError;
        let taken = |name: &str| NameError::Taken {
            name: name.into(),
            by: "laptop".into(),
        };
        let refusals = [
            NameError::Empty,
            NameError::Made("a b".into()),
            NameError::Server("Server".into()),
            taken("laptop"),
            taken("Laptop"),
        ];
        for e in &refusals {
            let all: std::collections::HashSet<String> =
                Lang::ALL.iter().map(|&l| name_error_text(e, l)).collect();
            assert_eq!(all.len(), Lang::ALL.len(), "{e:?}: {all:?}");
            for text in &all {
                assert!(!text.contains('{'), "{text}");
            }
        }
        for lang in Lang::ALL {
            for e in [taken("laptop"), taken("Laptop")] {
                let text = name_error_text(&e, lang);
                assert!(text.contains("\"laptop\""), "{lang:?}: {text}");
            }
            let text = name_error_text(&NameError::Made("a b".into()), lang);
            assert!(text.contains(&config::NAME_MAX.to_string()), "{text}");
        }
    }

    #[test]
    fn the_line_under_the_name_is_in_every_language() {
        // English as the package says it.
        assert_eq!(
            T::Tagline.text(Lang::En),
            format!("{}.", env!("CARGO_PKG_DESCRIPTION"))
        );
        let all: std::collections::HashSet<&str> =
            Lang::ALL.iter().map(|&l| T::Tagline.text(l)).collect();
        assert_eq!(all.len(), Lang::ALL.len());
        for lang in Lang::ALL {
            assert!(T::Tagline.text(lang).contains("KVM"), "{lang:?}");
        }
    }

    fn range(a: usize, b: usize) -> egui::text::CCursorRange {
        egui::text::CCursorRange::two(egui::text::CCursor::new(a), egui::text::CCursor::new(b))
    }

    #[test]
    fn the_menu_copies_and_cuts_the_selected_characters() {
        let text = "héllo wörld 한글";
        assert_eq!(selection_text(text, range(1, 5)).as_deref(), Some("éllo"));
        // Selected from right to left: the same characters.
        assert_eq!(
            selection_text(text, range(14, 7)).as_deref(),
            Some("örld 한글")
        );
        assert_eq!(selection_text(text, range(12, 13)).as_deref(), Some("한"));
        assert_eq!(selection_text(text, range(4, 4)), None);
        // Past the end, as after the text got shorter.
        assert_eq!(selection_text(text, range(13, 40)).as_deref(), Some("글"));
        assert_eq!(selection_text(text, range(20, 30)), None);

        assert_eq!(
            cut_selection(text, range(1, 5)),
            ("h wörld 한글".to_string(), 1)
        );
        assert_eq!(cut_selection(text, range(14, 6)), ("héllo ".to_string(), 6));
        assert_eq!(
            cut_selection(text, range(12, 13)),
            ("héllo wörld 글".to_string(), 12)
        );
        assert_eq!(cut_selection(text, range(3, 3)), (text.to_string(), 3));
        assert_eq!(cut_selection("", range(0, 2)), (String::new(), 0));
    }

    /// One text field with [`text_menu`] in a window egui runs without a
    /// screen. The clipboard requests come back as eframe's glow integration
    /// sends them: in the input two frames on.
    struct Field {
        ctx: egui::Context,
        text: String,
        password: bool,
        time: f64,
        next: Vec<egui::Event>,
        after: Vec<egui::Event>,
        pointer: egui::Pos2,
        rect: egui::Rect,
        id: egui::Id,
    }

    /// What one frame showed and asked for.
    struct Frame {
        /// The selection when the last pass began and when it ended.
        before: Option<(usize, usize)>,
        after: Option<(usize, usize)>,
        focused: bool,
        discard: bool,
        passes: usize,
        /// Whether the shapes sent to the screen have a selection in them.
        painted: bool,
        /// Where the painted selection starts and ends on the screen.
        span: Option<(f32, f32)>,
        /// Whether egui painted its warning on discards in a row.
        warned: bool,
        copied: Vec<String>,
    }

    /// Whether `shape` has text with its selection painted in `fill`.
    fn has_selection(shape: &egui::Shape, fill: egui::Color32) -> bool {
        match shape {
            egui::Shape::Vec(v) => v.iter().any(|s| has_selection(s, fill)),
            egui::Shape::Text(t) => t
                .galley
                .rows
                .iter()
                .any(|r| r.row.visuals.mesh.vertices.iter().any(|v| v.color == fill)),
            _ => false,
        }
    }

    /// Widens `span` to the selection painted in `fill` in `shape`.
    fn selection_span(shape: &egui::Shape, fill: egui::Color32, span: &mut Option<(f32, f32)>) {
        match shape {
            egui::Shape::Vec(v) => v.iter().for_each(|s| selection_span(s, fill, span)),
            egui::Shape::Text(t) => {
                for r in &t.galley.rows {
                    for v in r
                        .row
                        .visuals
                        .mesh
                        .vertices
                        .iter()
                        .filter(|v| v.color == fill)
                    {
                        let x = t.pos.x + r.pos.x + v.pos.x;
                        let (a, b) = span.get_or_insert((x, x));
                        *a = a.min(x);
                        *b = b.max(x);
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether `shape` has text with `needle` in it.
    fn has_text(shape: &egui::Shape, needle: &str) -> bool {
        match shape {
            egui::Shape::Vec(v) => v.iter().any(|s| has_text(s, needle)),
            egui::Shape::Text(t) => t.galley.text().contains(needle),
            _ => false,
        }
    }

    impl Field {
        fn new(text: &str, password: bool) -> Field {
            let mut f = Field {
                ctx: egui::Context::default(),
                text: text.into(),
                password,
                time: 0.0,
                next: Vec::new(),
                after: Vec::new(),
                pointer: egui::Pos2::ZERO,
                rect: egui::Rect::NOTHING,
                id: egui::Id::NULL,
            };
            f.frame(Vec::new());
            f.frame(Vec::new());
            f
        }

        fn selection(&self) -> Option<(usize, usize)> {
            let s = egui::TextEdit::load_state(&self.ctx, self.id)?;
            let r = s.cursor.char_range()?;
            Some((r.secondary.index.0, r.primary.index.0))
        }

        fn frame(&mut self, mut events: Vec<egui::Event>) -> Frame {
            let mut ev = std::mem::take(&mut self.next);
            ev.append(&mut events);
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(self.time),
                focused: true,
                events: ev,
                ..Default::default()
            };
            self.time += 1.0 / 60.0;
            let (text, password) = (&mut self.text, self.password);
            let mut pass = (None, None, false, egui::Rect::NOTHING, egui::Id::NULL);
            let mut out = self.ctx.run_ui(raw, |ui| {
                let id = ui.next_auto_id();
                let range = |ctx: &egui::Context| {
                    let s = egui::TextEdit::load_state(ctx, id)?;
                    let r = s.cursor.char_range()?;
                    Some((r.secondary.index.0, r.primary.index.0))
                };
                let before = range(ui.ctx());
                let edit = egui::TextEdit::singleline(text);
                let r = text_menu(ui, edit, password, ["cut", "copy", "paste"]);
                pass = (before, range(ui.ctx()), r.has_focus(), r.rect, r.id);
            });
            out.textures_delta.clear();
            let (before, after, focused, rect, id) = pass;
            self.rect = rect;
            self.id = id;
            self.next = std::mem::take(&mut self.after);
            let root = &out.viewport_output[&egui::ViewportId::ROOT];
            for c in &root.commands {
                if *c == egui::ViewportCommand::RequestPaste {
                    self.after.push(egui::Event::Paste("XY".into()));
                }
            }
            let fill = self.ctx.global_style().visuals.selection.bg_fill;
            Frame {
                before,
                after,
                focused,
                discard: out.platform_output.requested_discard(),
                passes: out.platform_output.num_completed_passes,
                painted: out.shapes.iter().any(|c| has_selection(&c.shape, fill)),
                span: out.shapes.iter().fold(None, |mut span, c| {
                    selection_span(&c.shape, fill, &mut span);
                    span
                }),
                warned: out
                    .shapes
                    .iter()
                    .any(|c| has_text(&c.shape, "PERF WARNING")),
                copied: out
                    .platform_output
                    .commands
                    .iter()
                    .filter_map(|c| match c {
                        egui::OutputCommand::CopyText(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect(),
            }
        }

        fn button(&mut self, button: egui::PointerButton, pressed: bool) -> Frame {
            let pos = self.pointer;
            self.frame(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers: Default::default(),
                },
            ])
        }

        fn move_to(&mut self, pos: egui::Pos2) -> Frame {
            self.pointer = pos;
            self.frame(vec![egui::Event::PointerMoved(pos)])
        }

        /// Drags from `from` to `to` with the left button.
        fn select(&mut self, from: f32, to: f32) {
            let y = self.rect.center().y;
            self.move_to(egui::pos2(from, y));
            self.button(egui::PointerButton::Primary, true);
            self.move_to(egui::pos2((from + to) / 2.0, y));
            self.move_to(egui::pos2(to, y));
            self.button(egui::PointerButton::Primary, false);
            self.frame(Vec::new());
        }

        /// Right-clicks the field at `x`; every frame of it.
        fn right_click(&mut self, x: f32) -> Vec<Frame> {
            let y = self.rect.center().y;
            let mut v = vec![self.move_to(egui::pos2(x, y))];
            v.push(self.button(egui::PointerButton::Secondary, true));
            v.push(self.frame(Vec::new()));
            v.push(self.frame(Vec::new()));
            v.push(self.button(egui::PointerButton::Secondary, false));
            v.push(self.frame(Vec::new()));
            v
        }

        /// Clicks the menu's entry `n` (cut, copy, paste); the frames from
        /// the release on.
        fn pick(&mut self, n: usize) -> Vec<Frame> {
            let field = self.rect;
            let mut items: Vec<egui::Rect> = self
                .ctx
                .interactive_rects_last_pass()
                .into_iter()
                .filter(|r| *r != field && r.top() >= field.top() && r.height() < 40.0)
                .collect();
            items.sort_by(|a, b| a.top().total_cmp(&b.top()));
            assert_eq!(items.len(), 3, "{items:?}");
            self.move_to(items[n].center());
            self.frame(Vec::new());
            self.button(egui::PointerButton::Primary, true);
            let mut v = vec![self.button(egui::PointerButton::Primary, false)];
            for _ in 0..4 {
                v.push(self.frame(Vec::new()));
            }
            v
        }
    }

    #[test]
    fn a_right_click_keeps_the_selection_and_the_menu_acts_on_it() {
        let mut f = Field::new("hello wörld 한글", false);
        let left = f.rect.left();
        // Right to left, so the selection's ends come reversed.
        f.select(left + 70.0, left + 20.0);
        let sel = f.selection().unwrap();
        assert!(sel.0 > sel.1, "{sel:?}");
        let (from, to) = (sel.1, sel.0);
        let chosen: String = f.text.chars().skip(from).take(to - from).collect();

        let frames = f.right_click(left + 40.0);
        assert_eq!(frames[1].passes, 2, "the press's first pass is thrown away");
        for (i, fr) in frames.iter().enumerate() {
            assert_eq!(
                fr.before,
                Some(sel),
                "frame {i} started on another selection"
            );
            assert_eq!(fr.after, Some(sel), "frame {i}");
            assert!(fr.focused, "frame {i}");
            assert!(fr.painted, "frame {i}: no selection on the screen");
            assert!(!fr.discard, "frame {i}: its last pass was thrown away");
        }

        let frames = f.pick(1);
        assert_eq!(frames[0].copied, vec![chosen.clone()]);
        for (i, fr) in frames.iter().enumerate().skip(1) {
            assert_eq!(fr.after, Some(sel), "frame {i}");
            assert!(fr.focused, "frame {i}");
            assert!(fr.painted, "frame {i}");
            assert!(fr.copied.is_empty(), "frame {i}");
        }
        assert_eq!(f.text, "hello wörld 한글");

        f.right_click(left + 40.0);
        let frames = f.pick(0);
        assert_eq!(frames[0].copied, vec![chosen.clone()]);
        let rest: String = f.text.clone();
        let expect: String = "hello wörld 한글"
            .chars()
            .enumerate()
            .filter(|&(i, _)| i < from || i >= to)
            .map(|(_, c)| c)
            .collect();
        assert_eq!(rest, expect);
        assert_eq!(f.selection(), Some((from, from)));
        assert!(frames.last().unwrap().focused);

        f.right_click(left + 10.0);
        f.pick(2);
        let mut expect: Vec<char> = expect.chars().collect();
        expect.splice(from..from, "XY".chars());
        assert_eq!(f.text, expect.into_iter().collect::<String>());
        assert_eq!(f.selection(), Some((from + 2, from + 2)));
    }

    #[test]
    fn a_paste_from_the_menu_takes_the_place_of_the_selection() {
        let mut f = Field::new("abcdefgh", false);
        let left = f.rect.left();
        f.select(left + 10.0, left + 40.0);
        let (a, b) = f.selection().unwrap();
        assert!(a < b, "{a} {b}");
        f.right_click(left + 20.0);
        f.pick(2);
        let mut expect: Vec<char> = "abcdefgh".chars().collect();
        expect.splice(a..b, "XY".chars());
        assert_eq!(f.text, expect.into_iter().collect::<String>());
    }

    #[test]
    fn the_menu_keeps_a_hidden_secret_off_the_clipboard() {
        let mut f = Field::new("secret-words", true);
        let left = f.rect.left();
        f.select(left + 10.0, left + 50.0);
        let (a, b) = f.selection().unwrap();
        assert!(a < b);
        f.right_click(left + 20.0);
        let frames = f.pick(1);
        assert!(frames.iter().all(|fr| fr.copied.is_empty()));
        assert_eq!(f.text, "secret-words");
        f.right_click(left + 20.0);
        let frames = f.pick(0);
        assert!(frames.iter().all(|fr| fr.copied.is_empty()));
        let expect: String = "secret-words"
            .chars()
            .enumerate()
            .filter(|&(i, _)| i < a || i >= b)
            .map(|(_, c)| c)
            .collect();
        assert_eq!(f.text, expect);
    }

    #[test]
    fn a_right_click_leaves_a_composing_input_method_to_egui() {
        let mut f = Field::new("abcdefgh", false);
        let left = f.rect.left();
        f.select(left + 10.0, left + 40.0);
        f.frame(vec![egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "\u{d55c}".into(),
            active_range_chars: None,
        })]);
        let frames = f.right_click(left + 20.0);
        assert!(frames.iter().all(|fr| fr.passes == 1));
        let (a, b) = f.selection().unwrap();
        assert_eq!(a, b, "egui put the cursor at the pointer");
    }

    #[test]
    fn a_right_click_on_a_field_without_focus_brings_back_no_old_selection() {
        let mut f = Field::new("abcdefgh", false);
        let left = f.rect.left();
        f.select(left + 10.0, left + 40.0);
        f.move_to(egui::pos2(700.0, 500.0));
        f.button(egui::PointerButton::Primary, true);
        f.button(egui::PointerButton::Primary, false);
        f.frame(Vec::new());
        assert!(!f.frame(Vec::new()).focused);
        for (i, fr) in f.right_click(left + 20.0).iter().enumerate() {
            assert!(!fr.painted, "frame {i}");
        }
        let (a, b) = f.selection().unwrap();
        assert_eq!(a, b);
    }

    /// Checks the frames of a right button held on a field with `sel`
    /// selected: the selection stays, no frame is run again right after
    /// another, and egui has nothing to warn about.
    fn check_held(frames: &[Frame], sel: (usize, usize)) {
        for (i, fr) in frames.iter().enumerate() {
            assert_eq!(fr.before, Some(sel), "frame {i} started elsewhere");
            assert_eq!(fr.after, Some(sel), "frame {i}");
            assert!(fr.painted, "frame {i}: no selection on the screen");
            assert_eq!(
                fr.span, frames[0].span,
                "frame {i}: another selection painted"
            );
            assert!(!fr.discard, "frame {i}: its last pass was thrown away");
            assert!(!fr.warned, "frame {i}: egui warned of discards");
            if i > 0 {
                assert!(
                    fr.passes == 1 || frames[i - 1].passes == 1,
                    "frames {} and {i} were both run again",
                    i - 1
                );
            }
        }
    }

    #[test]
    fn a_right_drag_on_the_field_keeps_the_selection_for_the_menu() {
        let mut f = Field::new("hello wörld 한글", false);
        let left = f.rect.left();
        f.select(left + 70.0, left + 20.0);
        let sel = f.selection().unwrap();
        let (from, to) = (sel.1, sel.0);
        let chosen: String = f.text.chars().skip(from).take(to - from).collect();
        let y = f.rect.center().y;

        let mut frames = vec![f.move_to(egui::pos2(left + 40.0, y))];
        frames.push(f.button(egui::PointerButton::Secondary, true));
        for k in 1..=6 {
            frames.push(f.move_to(egui::pos2(left + 40.0 + 10.0 * k as f32, y)));
        }
        frames.push(f.button(egui::PointerButton::Secondary, false));
        frames.push(f.frame(Vec::new()));
        check_held(&frames, sel);

        f.right_click(left + 40.0);
        let frames = f.pick(1);
        assert_eq!(frames[0].copied, vec![chosen]);
        assert_eq!(f.text, "hello wörld 한글");
    }

    #[test]
    fn a_long_right_press_on_the_field_keeps_the_selection_for_the_menu() {
        let mut f = Field::new("hello wörld 한글", false);
        let left = f.rect.left();
        f.select(left + 70.0, left + 20.0);
        let sel = f.selection().unwrap();
        let (from, to) = (sel.1, sel.0);
        let chosen: String = f.text.chars().skip(from).take(to - from).collect();
        let y = f.rect.center().y;

        let mut frames = vec![f.move_to(egui::pos2(left + 40.0, y))];
        frames.push(f.button(egui::PointerButton::Secondary, true));
        // 70 frames of 1/60 s: past the time a press can still be a click.
        for _ in 0..70 {
            frames.push(f.frame(Vec::new()));
        }
        frames.push(f.button(egui::PointerButton::Secondary, false));
        frames.push(f.frame(Vec::new()));
        check_held(&frames, sel);

        f.right_click(left + 40.0);
        let frames = f.pick(1);
        assert_eq!(frames[0].copied, vec![chosen]);
        assert_eq!(f.text, "hello wörld 한글");
    }

    #[test]
    fn the_tray_menu_says_a_failure_to_connect_in_a_few_words() {
        use proto::status::{Failure, LinkState, Rate, Snapshot};
        let s = |failure, error: &str| Snapshot {
            state: LinkState::Error,
            peer: "10.0.0.1:24900".into(),
            error: error.into(),
            failure,
            rate: Rate::Unknown,
            mismatch: None,
            peer_apps: Vec::new(),
        };
        let refused = s(Failure::Refused, "");
        let other = s(
            Failure::Other,
            "Cannot connect to 10.0.0.1:24900: i/o error: Host is down (os error 64), and more words",
        );
        for lang in Lang::ALL {
            let words = tray_menu_labels(lang);
            let v = tray::View::in_labels(tray::Role::Client, &refused, &words);
            assert_eq!(
                Some(v.status_line.clone()),
                cannot_connect(Failure::Refused, lang)
            );
            assert!(v.peer_line.unwrap().ends_with("10.0.0.1:24900"), "{lang:?}");
            let v = tray::View::in_labels(tray::Role::Client, &other, &words);
            assert!(
                !v.status_line.contains("10.0.0.1"),
                "{lang:?}: {}",
                v.status_line
            );
            assert!(
                v.status_line.contains("Host is down"),
                "{lang:?}: {}",
                v.status_line
            );
            for i in (11..=16).chain([tray::CANNOT_CONNECT]) {
                assert!(!words[i].contains("{peer}"), "{lang:?}: {}", words[i]);
            }
        }
        assert_eq!(
            tray::View::in_labels(tray::Role::Client, &refused, &tray_menu_labels(Lang::Ko))
                .status_line,
            "연결할 수 없음(거부됨)"
        );
    }

    #[test]
    fn a_change_typed_in_a_field_is_saved_once_typing_stops() {
        // Not while the field still takes keys, the keyboard kept or not.
        assert!(!settled(Duration::from_millis(1000), true));
        assert!(!settled(Duration::from_millis(1000), false));
        // Saved with the field still having the keyboard: no Enter needed.
        assert!(settled(SETTLE_TYPING, true));
        // Sooner once the keyboard left the field.
        assert!(settled(SETTLE, false));
        assert!(!settled(SETTLE, true));
    }
}
