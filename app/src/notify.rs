//! Desktop notifications about file copies, in the settings' language: a
//! copy or drag not sent and why, one coming in and how far it is, one
//! received and ready to paste, one that failed and why, a drag called off.
//! Also one that does not depend on `notify`: the server or client waits for
//! the Accessibility permission on macOS.
//!
//! The file copy says what happened as a [`Notice`] (see
//! `clip::files::notice`); a thread of its own here turns it into a
//! notification, so the copy's threads never wait for the desktop. One
//! notification stands for the copy going on: progress updates it in place
//! and the end replaces it. Progress is shown no more often than [`PACE`]
//! allows. `notify = off` in the settings turns them off.
//!
//! Linux sends them to `org.freedesktop.Notifications` on the session bus,
//! Windows shows them as balloons of the tray icon, macOS through
//! `osascript`.

use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use clip::files::notice::{percent, size_text};
use clip::files::{MAX_ENTRIES, Notice, Reason};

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
    },
    /// Takes the one shown away.
    Close,
}

/// How often the progress of a copy is shown: no sooner than `gap` after
/// the copy started or after the last update, and only when it moved on by
/// `step` percent or more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pace {
    pub gap: Duration,
    pub step: u8,
}

/// Linux updates one notification in place: once a second. A Windows
/// balloon or a macOS banner is a new one each time (and stays in the
/// notification list): every 10 % or 25 %.
pub const PACE: Pace = Pace {
    gap: Duration::from_secs(1),
    step: if cfg!(target_os = "macos") {
        25
    } else if cfg!(windows) {
        10
    } else {
        1
    },
};

/// The copy coming in, as far as shown.
#[derive(Debug, Clone, Copy)]
struct Coming {
    id: u64,
    started: Instant,
    /// The percent last shown and when.
    shown: Option<(u8, Instant)>,
}

/// Turns notices into what to show.
pub struct Planner {
    lang: Lang,
    pace: Pace,
    coming: Option<Coming>,
}

impl Planner {
    pub fn new(lang: Lang, pace: Pace) -> Planner {
        Planner {
            lang,
            pace,
            coming: None,
        }
    }

    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// Whether the progress of copy `id` is on screen; forgets it.
    fn shown_for(&mut self, id: u64) -> bool {
        let c = self.coming.take();
        c.is_some_and(|c| c.id == id && c.shown.is_some())
    }

    /// The server or client waits for the Accessibility permission.
    pub fn permission(&self) -> Show {
        Show::Note {
            title: M::NeedsAccess.text(self.lang).to_owned(),
            body: M::NeedsAccessBody.text(self.lang).to_owned(),
            kind: Kind::Failed,
        }
    }

    fn note(&self, title: M, body: String, kind: Kind) -> Option<Show> {
        Some(Show::Note {
            title: title.text(self.lang).to_owned(),
            body,
            kind,
        })
    }

    /// What `n`, at `now`, shows, if anything.
    pub fn plan(&mut self, n: &Notice, now: Instant) -> Option<Show> {
        let lang = self.lang;
        match n {
            Notice::NotSent { why } => self.note(M::NotSent, reason_text(why, lang), Kind::Failed),
            Notice::Receiving {
                id,
                items,
                got,
                total,
            } => {
                let c = match self.coming {
                    Some(c) if c.id == *id => c,
                    _ => Coming {
                        id: *id,
                        started: now,
                        shown: None,
                    },
                };
                self.coming = Some(c);
                let pct = percent(*got, *total);
                let due = match c.shown {
                    None => now.duration_since(c.started) >= self.pace.gap,
                    Some((last, at)) => {
                        now.duration_since(at) >= self.pace.gap
                            && pct >= last.saturating_add(self.pace.step)
                    }
                };
                if !due || *got == 0 {
                    return None;
                }
                self.coming = Some(Coming {
                    shown: Some((pct, now)),
                    ..c
                });
                let body = fill(
                    M::Progress.text(lang),
                    &[
                        ("{a}", &items_text(*items, lang)),
                        ("{b}", &size_text(*total)),
                        ("{n}", &pct.to_string()),
                    ],
                );
                self.note(M::Receiving, body, Kind::Progress(pct))
            }
            Notice::Received {
                id,
                items,
                total,
                dropped,
            } => {
                let shown = self.shown_for(*id);
                if *dropped {
                    // The drop shows it; only the progress goes.
                    return shown.then_some(Show::Close);
                }
                let body = fill(
                    M::ReceivedBody.text(lang),
                    &[
                        ("{a}", &items_text(*items, lang)),
                        ("{b}", &size_text(*total)),
                        ("{k}", paste_key(lang)),
                    ],
                );
                self.note(M::Received, body, Kind::Done)
            }
            Notice::NotReceived { id, why } => {
                let shown = self.shown_for(*id);
                // A copy called off (a newer one, or the other computer)
                // that was never on screen needs no word.
                if *why == Reason::CalledOff && !shown {
                    return None;
                }
                self.note(M::NotReceived, reason_text(why, lang), Kind::Failed)
            }
            Notice::DragCalledOff { why, .. } => {
                self.note(M::DragCalledOff, reason_text(why, lang), Kind::Failed)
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
    ReceivedBody,
    ItemOne,
    ItemMany,
    TooMany,
    NoSpace,
    OverLimit,
    Refused,
    NoChannel,
    Checksum,
    Lost,
    Timeout,
    CalledOff,
    NeedsAccess,
    NeedsAccessBody,
}

impl M {
    fn all(self) -> [&'static str; 8] {
        match self {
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
            M::Refused => [
                "The other computer refused or stopped them (not enough disk space, or over its size limit).",
                "상대 컴퓨터가 거부하거나 중단했습니다(디스크 공간 부족이나 크기 한도 초과).",
                "相手のコンピューターが拒否または中止しました(ディスクの空き不足かサイズ上限超過)。",
                "另一台电脑拒绝或中止了接收（磁盘空间不足或超过大小上限）。",
                "另一台電腦拒絕或中止了接收（磁碟空間不足或超過大小上限）。",
                "Der andere Computer hat sie abgelehnt oder abgebrochen (zu wenig Speicherplatz oder über seiner Größengrenze).",
                "L'autre ordinateur les a refusés ou arrêtés (pas assez d'espace disque, ou au-delà de sa limite de taille).",
                "El otro equipo los rechazó o detuvo (falta espacio en disco o superan su límite de tamaño).",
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
            M::Timeout => [
                "The files took longer than {n} s.",
                "파일이 {n}초 안에 오지 않았습니다.",
                "ファイルが {n} 秒以内に届きませんでした。",
                "文件在 {n} 秒内未到达。",
                "檔案未在 {n} 秒內送達。",
                "Die Dateien brauchten länger als {n} s.",
                "Les fichiers ont mis plus de {n} s.",
                "Los archivos tardaron más de {n} s.",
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

/// `template` with each placeholder replaced.
fn fill(template: &str, with: &[(&str, &str)]) -> String {
    let mut out = template.to_owned();
    for (k, v) in with {
        out = out.replace(k, v);
    }
    out
}

fn items_text(n: usize, lang: Lang) -> String {
    if n == 1 {
        M::ItemOne.text(lang).to_owned()
    } else {
        fill(M::ItemMany.text(lang), &[("{n}", &n.to_string())])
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

/// Why, for the user. What the copy code did not name stays in English.
pub fn reason_text(why: &Reason, lang: Lang) -> String {
    let t = |m: M| m.text(lang).to_owned();
    match why {
        Reason::TooMany => fill(M::TooMany.text(lang), &[("{n}", &MAX_ENTRIES.to_string())]),
        Reason::NoSpace { needs, free } => fill(
            M::NoSpace.text(lang),
            &[("{a}", &size_text(*needs)), ("{b}", &size_text(*free))],
        ),
        Reason::OverLimit { size, limit } => fill(
            M::OverLimit.text(lang),
            &[("{a}", &size_text(*size)), ("{b}", &size_text(*limit))],
        ),
        Reason::Refused => t(M::Refused),
        Reason::NoChannel => t(M::NoChannel),
        Reason::Checksum => t(M::Checksum),
        Reason::ConnectionLost => t(M::Lost),
        Reason::Timeout { secs } => fill(M::Timeout.text(lang), &[("{n}", &secs.to_string())]),
        Reason::CalledOff => t(M::CalledOff),
        Reason::Other(s) => s.clone(),
    }
}

/// What the notification thread is told.
enum Msg {
    Notice(Notice),
    Settings { on: bool, lang: Lang },
    Permission,
}

static TO_THREAD: Mutex<Option<Sender<Msg>>> = Mutex::new(None);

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
    let spawned = thread::Builder::new()
        .name("notify".into())
        .spawn(move || run(rx, backend::open()));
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

/// Reads the settings file again: `notify`, the language, and
/// `max_copy_size` for copies received from now on.
pub fn apply_settings() {
    let cfg = crate::config::path()
        .and_then(|p| crate::config::load_keeping_secret(&p).ok())
        .map(|(c, _)| c)
        .unwrap_or_default();
    clip::files::space::set_max_copy(cfg.max_copy_size);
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

/// Shows notifications on one system.
pub trait Backend {
    fn show(&mut self, s: &Show);
}

fn run(rx: Receiver<Msg>, mut backend: Box<dyn Backend>) {
    let mut planner = Planner::new(crate::i18n::detect(), PACE);
    let mut on = true;
    while let Ok(m) = rx.recv() {
        match m {
            Msg::Settings { on: o, lang } => {
                on = o;
                planner.set_lang(lang);
            }
            Msg::Notice(n) if on => {
                if let Some(s) = planner.plan(&n, Instant::now()) {
                    backend.show(&s);
                }
            }
            Msg::Notice(_) => {}
            Msg::Permission => backend.show(&planner.permission()),
        }
    }
}

#[cfg(target_os = "linux")]
mod backend {
    use std::collections::HashMap;

    use zbus::blocking::Connection;
    use zbus::zvariant::Value;

    use super::{Backend, Kind, Show};

    const DEST: &str = "org.freedesktop.Notifications";
    const PATH: &str = "/org/freedesktop/Notifications";

    /// `org.freedesktop.Notifications`, connected to on the first notice.
    #[derive(Default)]
    pub struct Bus {
        conn: Option<Connection>,
        /// The id of the notification shown last, to replace; 0 for none.
        last: u32,
        /// A failure was logged already.
        failed: bool,
    }

    pub fn open() -> Box<dyn Backend + Send> {
        Box::new(Bus::default())
    }

    impl Bus {
        fn fail(&mut self, e: impl std::fmt::Display) {
            if !self.failed {
                eprintln!("floe: notifications: {e}");
            }
            self.failed = true;
            self.conn = None;
        }

        fn conn(&mut self) -> Option<Connection> {
            if self.conn.is_none() {
                match Connection::session() {
                    Ok(c) => self.conn = Some(c),
                    Err(e) => self.fail(e),
                }
            }
            self.conn.clone()
        }
    }

    /// The arguments of `Notify`, as the specification names them.
    pub(super) fn notify_args<'a>(
        replaces_id: u32,
        title: &'a str,
        body: &'a str,
        kind: Kind,
    ) -> (
        &'static str,
        u32,
        &'static str,
        &'a str,
        &'a str,
        Vec<&'static str>,
        HashMap<&'static str, Value<'static>>,
        i32,
    ) {
        let mut hints = HashMap::new();
        let (category, urgency) = match kind {
            Kind::Progress(pct) => {
                hints.insert("transient", Value::from(true));
                hints.insert("value", Value::from(i32::from(pct)));
                ("transfer", 0u8)
            }
            Kind::Done => ("transfer.complete", 1),
            Kind::Failed => ("transfer.error", 1),
        };
        hints.insert("category", Value::from(category));
        hints.insert("urgency", Value::from(urgency));
        hints.insert("desktop-entry", Value::from(crate::settings_ui::APP_ID));
        ("Floe", replaces_id, "", title, body, Vec::new(), hints, -1)
    }

    impl Backend for Bus {
        fn show(&mut self, s: &Show) {
            let Some(conn) = self.conn() else {
                return;
            };
            let r = match s {
                Show::Close if self.last == 0 => return,
                Show::Close => {
                    let id = std::mem::take(&mut self.last);
                    conn.call_method(Some(DEST), PATH, Some(DEST), "CloseNotification", &(id,))
                        .map(|_| ())
                }
                Show::Note { title, body, kind } => conn
                    .call_method(
                        Some(DEST),
                        PATH,
                        Some(DEST),
                        "Notify",
                        &notify_args(self.last, title, body, *kind),
                    )
                    .and_then(|m| m.body().deserialize::<u32>())
                    .map(|id| self.last = id),
            };
            match r {
                Ok(()) => self.failed = false,
                Err(e) => self.fail(e),
            }
        }
    }
}

#[cfg(windows)]
mod backend {
    use super::{Backend, Kind, Show};

    /// Balloons of the tray icon.
    pub struct Balloons;

    pub fn open() -> Box<dyn Backend + Send> {
        Box::new(Balloons)
    }

    impl Backend for Balloons {
        fn show(&mut self, s: &Show) {
            match s {
                Show::Close => {
                    tray::balloon("", "", false, false);
                }
                Show::Note { title, body, kind } => {
                    let progress = matches!(kind, Kind::Progress(_));
                    if !tray::balloon(title, body, *kind == Kind::Failed, progress) {
                        eprintln!("floe: notification not shown (no tray icon): {title}: {body}");
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod backend {
    use super::{Backend, Show};

    /// `osascript -e 'display notification ...'`.
    pub struct Script;

    pub fn open() -> Box<dyn Backend + Send> {
        Box::new(Script)
    }

    /// `s` as an AppleScript string literal.
    pub(super) fn quoted(s: &str) -> String {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }

    impl Backend for Script {
        fn show(&mut self, s: &Show) {
            // A banner cannot be taken back.
            let Show::Note { title, body, .. } = s else {
                return;
            };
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
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
mod backend {
    use super::{Backend, Show};

    struct Log;

    pub fn open() -> Box<dyn Backend + Send> {
        Box::new(Log)
    }

    impl Backend for Log {
        fn show(&mut self, s: &Show) {
            if let Show::Note { title, body, .. } = s {
                eprintln!("floe: {title}: {body}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
                body: "3 items, 10.0 GiB: 10%".into(),
                kind: Kind::Progress(10),
            })
        );
        // Half a second after the last one: not shown, though a step on.
        assert_eq!(p.plan(&receiving(2 * gib, 10 * gib), s(1500)), None);
        // A second after it but less than a step further on: not shown.
        assert_eq!(p.plan(&receiving(gib + gib / 2, 10 * gib), s(2000)), None);
        assert_eq!(
            body(p.plan(&receiving(2 * gib, 10 * gib), s(2100))).as_deref(),
            Some("3 items, 10.0 GiB: 20%")
        );
        // Past 4 GiB the percent is right.
        assert_eq!(
            body(p.plan(&receiving(9 * gib, 10 * gib), s(4000))).as_deref(),
            Some("3 items, 10.0 GiB: 90%")
        );

        // The same, step 1 (Linux): every second.
        let mut p = Planner::new(Lang::En, PACE_LINUX);
        p.plan(&receiving(0, 100), s(0));
        let shown: Vec<u64> = (1..=10u64)
            .filter(|i| p.plan(&receiving(*i * 9, 100), s(*i * 400)).is_some())
            .collect();
        // Updates at 1.2 s, 2.4 s, 3.6 s: a second apart at least.
        assert_eq!(shown, [3, 6, 9]);
    }

    const PACE_LINUX: Pace = Pace {
        gap: Duration::from_secs(1),
        step: 1,
    };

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
            })
        );
        // Dropped by a drag: the progress goes, nothing else.
        p.plan(&receiving(0, 2000), t0);
        p.plan(&receiving(1000, 2000), t0 + Duration::from_secs(1));
        let dropped = Notice::Received {
            id: ID,
            items: 1,
            total: 2000,
            dropped: true,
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

    #[test]
    fn every_text_is_there_in_every_language_with_its_blanks() {
        let all = [
            M::NotSent,
            M::Receiving,
            M::Received,
            M::NotReceived,
            M::DragCalledOff,
            M::Progress,
            M::ReceivedBody,
            M::ItemOne,
            M::ItemMany,
            M::TooMany,
            M::NoSpace,
            M::OverLimit,
            M::Refused,
            M::NoChannel,
            M::Checksum,
            M::Lost,
            M::Timeout,
            M::CalledOff,
            M::NeedsAccess,
            M::NeedsAccessBody,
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
            }
        );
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
            "Les fichiers ont mis plus de 60 s."
        );
        assert_eq!(
            reason_text(&Reason::Other("disk on fire".into()), Lang::Es),
            "disk on fire"
        );

        let mut p = Planner::new(Lang::Ko, PACE);
        let r = p.plan(
            &Notice::Received {
                id: 1,
                items: 3,
                total: 5 * gib,
                dropped: false,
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

    /// Sends real notifications to the session bus: the ones a copy of
    /// 3 items, 5 GiB makes, in English and Korean. For a throwaway
    /// session with a notification daemon (see the report of this change);
    /// run with `--ignored`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a session bus with a notification daemon"]
    fn real_notifications_go_to_the_session_bus() {
        let mut bus = backend::open();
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
                    bus.show(&s);
                    shows.push(s);
                }
            }
            assert_eq!(shows.len(), 4, "{shows:?}");
        }
    }
}
