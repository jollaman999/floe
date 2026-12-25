//! The other side runs another Floe: refused in the handshake for another
//! protocol version, or connected with another release. What the info and
//! settings windows, the tray and the notification say about it, in the
//! settings' language.

use proto::status::Mismatch;

use crate::i18n::Lang;

/// This Floe's version.
const OURS: &str = env!("CARGO_PKG_VERSION");
/// The most characters of the peer's name the version line shows.
const NAME_MAX: usize = 64;

/// The texts, in [`Lang::ALL`] order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum M {
    /// `{peer}`, `{theirs}` and `{ours}` stand for the peer and the two
    /// versions.
    Differs,
    UpdateHere,
    UpdateThere,
    /// The tray line; `{peer}` stands for the peer.
    Tray,
    Title,
    PeerVersion,
    Recommended,
    /// Names a protocol version no release speaks.
    Protocol,
}

impl M {
    fn text(self, lang: Lang) -> &'static str {
        use M::*;
        let all: [&str; 8] = match self {
            Differs => [
                "Floe on the other computer ({peer}) is another version (there {theirs}, here {ours}).",
                "상대 컴퓨터({peer})의 Floe 가 다른 버전입니다(상대 {theirs}, 이 컴퓨터 {ours}).",
                "相手のコンピューター（{peer}）の Floe はバージョンが違います（相手 {theirs}、このコンピューター {ours}）。",
                "对方电脑（{peer}）的 Floe 版本不同（对方 {theirs}，本机 {ours}）。",
                "對方電腦（{peer}）的 Floe 版本不同（對方 {theirs}，本機 {ours}）。",
                "Floe auf dem anderen Computer ({peer}) hat eine andere Version (dort {theirs}, hier {ours}).",
                "Floe sur l'autre ordinateur ({peer}) est d'une autre version (là-bas {theirs}, ici {ours}).",
                "Floe en el otro equipo ({peer}) es de otra versión (allí {theirs}, aquí {ours}).",
            ],
            UpdateHere => [
                "Update this computer.",
                "이 컴퓨터를 업데이트하세요.",
                "このコンピューターを更新してください。",
                "请更新本机。",
                "請更新本機。",
                "Diesen Computer aktualisieren.",
                "Mettez à jour cet ordinateur.",
                "Actualiza este equipo.",
            ],
            UpdateThere => [
                "Update the other computer.",
                "상대 컴퓨터를 업데이트하세요.",
                "相手のコンピューターを更新してください。",
                "请更新对方电脑。",
                "請更新對方電腦。",
                "Den anderen Computer aktualisieren.",
                "Mettez à jour l'autre ordinateur.",
                "Actualiza el otro equipo.",
            ],
            Tray => [
                "Floe at {peer} is another version",
                "{peer} 의 Floe 가 다른 버전",
                "{peer} の Floe はバージョンが違います",
                "{peer} 的 Floe 版本不同",
                "{peer} 的 Floe 版本不同",
                "Floe auf {peer} hat eine andere Version",
                "Floe sur {peer} est d'une autre version",
                "Floe en {peer} es de otra versión",
            ],
            Title => [
                "Floe versions differ",
                "Floe 버전이 다릅니다",
                "Floe のバージョンが違います",
                "Floe 版本不一致",
                "Floe 版本不一致",
                "Floe-Versionen unterscheiden sich",
                "Les versions de Floe diffèrent",
                "Las versiones de Floe no coinciden",
            ],
            PeerVersion => [
                "Other side's version",
                "상대 버전",
                "相手のバージョン",
                "对方版本",
                "對方版本",
                "Version der Gegenseite",
                "Version de l'autre côté",
                "Versión del otro lado",
            ],
            Recommended => [
                "update recommended",
                "업데이트 권장",
                "更新をおすすめします",
                "建议更新",
                "建議更新",
                "Aktualisierung empfohlen",
                "mise à jour conseillée",
                "se recomienda actualizar",
            ],
            Protocol => [
                "protocol",
                "프로토콜",
                "プロトコル",
                "协议",
                "協定",
                "Protokoll",
                "protocole",
                "protocolo",
            ],
        };
        let i = Lang::ALL.iter().position(|l| *l == lang).unwrap_or(0);
        all[i]
    }
}

/// The releases that speak protocol `version`, or the version itself when
/// none was released.
fn release_name(version: u16, lang: Lang) -> String {
    proto::release_of(version)
        .map(str::to_string)
        .unwrap_or_else(|| format!("{} {version}", M::Protocol.text(lang)))
}

/// What the info and settings windows say of `m`: which versions, and
/// which computer to update.
pub fn mismatch_text(m: &Mismatch, lang: Lang) -> String {
    let differs = M::Differs
        .text(lang)
        .replace("{peer}", &m.peer)
        .replace("{theirs}", &release_name(m.theirs, lang))
        .replace("{ours}", OURS);
    let update = if m.newer() {
        M::UpdateHere
    } else {
        M::UpdateThere
    };
    format!("{differs} {}", update.text(lang))
}

/// The tray's line for a peer of another version, `{peer}` standing for it.
pub fn tray_label(lang: Lang) -> String {
    M::Tray.text(lang).to_string()
}

/// The notification's title and text for `m`.
pub fn notice(m: &Mismatch, lang: Lang) -> (String, String) {
    (M::Title.text(lang).to_string(), mismatch_text(m, lang))
}

/// The info window's line on the Floe version of each connected peer: its
/// label and value, with an update recommended where it is not this one.
pub fn peers_line(peers: &[(String, String)], lang: Lang) -> Option<(&'static str, String)> {
    let lines: Vec<String> = peers
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(who, v)| {
            let who = proto::plain(who, NAME_MAX);
            if v == OURS {
                format!("{who}: {v}")
            } else {
                format!("{who}: {v} ({})", M::Recommended.text(lang))
            }
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some((M::PeerVersion.text(lang), lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mismatch(theirs: u16) -> Mismatch {
        Mismatch {
            peer: "10.0.0.2".into(),
            theirs,
        }
    }

    #[test]
    fn the_text_names_both_versions_and_whom_to_update() {
        let older = mismatch(5);
        assert_eq!(
            mismatch_text(&older, Lang::Ko),
            format!(
                "상대 컴퓨터(10.0.0.2)의 Floe 가 다른 버전입니다(상대 0.1.2/0.1.3, 이 컴퓨터 {OURS}). \
                 상대 컴퓨터를 업데이트하세요."
            )
        );
        let newer = mismatch(proto::PROTOCOL_VERSION + 1);
        assert_eq!(
            mismatch_text(&newer, Lang::En),
            format!(
                "Floe on the other computer (10.0.0.2) is another version (there protocol {}, \
                 here {OURS}). Update this computer.",
                proto::PROTOCOL_VERSION + 1
            )
        );
        assert_eq!(notice(&newer, Lang::En).0, "Floe versions differ");
    }

    #[test]
    fn every_language_fills_in_every_text() {
        for lang in Lang::ALL {
            for m in [mismatch(2), mismatch(proto::PROTOCOL_VERSION + 1)] {
                let t = mismatch_text(&m, lang);
                assert!(t.contains("10.0.0.2") && t.contains(OURS), "{lang:?}: {t}");
                assert!(!t.contains('{'), "{lang:?}: {t}");
                let update = if m.newer() {
                    M::UpdateHere
                } else {
                    M::UpdateThere
                };
                assert!(t.ends_with(update.text(lang)), "{lang:?}: {t}");
            }
            assert!(tray_label(lang).contains("{peer}"), "{lang:?}");
            let (title, _) = notice(&mismatch(2), lang);
            assert!(!title.is_empty());
        }
        // Each language its own words.
        let words: std::collections::HashSet<_> =
            Lang::ALL.iter().map(|l| M::UpdateThere.text(*l)).collect();
        assert_eq!(words.len(), Lang::ALL.len());
    }

    #[test]
    fn another_release_is_recommended_an_update() {
        let peers = [
            ("desk".to_string(), OURS.to_string()),
            ("laptop".to_string(), "0.0.1".to_string()),
            ("old".to_string(), String::new()),
        ];
        assert_eq!(
            peers_line(&peers, Lang::En),
            Some((
                "Other side's version",
                format!("desk: {OURS}\nlaptop: 0.0.1 (update recommended)")
            ))
        );
        assert_eq!(peers_line(&peers[2..], Lang::En), None);
        assert_eq!(peers_line(&[], Lang::Ko), None);
        // The name is the client's own words.
        let peers = [(format!("거실\u{202e}\n{}", "x".repeat(500)), OURS.into())];
        let (_, line) = peers_line(&peers, Lang::En).unwrap();
        assert_eq!(line, format!("거실  {}: {OURS}", "x".repeat(NAME_MAX - 4)));
    }
}
