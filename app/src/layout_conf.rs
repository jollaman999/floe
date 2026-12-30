//! The adapter between the screen layout and the settings file: the only place
//! that knows how client screens are read from and written to floe.conf.
//!
//! One client screen next to the server is kept in the single-client keys
//! (`side`, `align`, `offset`, `server_monitor`, `split`), which any client
//! takes. More screens, or one next to another client, are kept by name in
//! `client.NAME.side`, `.of`, `.align`, `.offset`, `.server_monitor` and
//! `.split`.
//!
//! Those keys hold the layout of the profile in use. The profiles file
//! names it with `profile`, and each other profile keeps the same keys
//! there after `profile.NAME.`.

use server::Align;

use crate::config::{Config, DEFAULT_PROFILE};
use crate::layout::{Of, Placement, Screen};

/// The name the screen of the single-client keys is shown with.
pub const DEFAULT_NAME: &str = "client";

/// Keys of one screen, after `client.NAME.`.
const CLIENT_KEYS: [&str; 6] = ["side", "of", "align", "offset", "server_monitor", "split"];

/// The single-client keys.
const SINGLE_KEYS: [&str; 5] = ["side", "align", "offset", "server_monitor", "split"];

/// The client screens the settings in `cfg` describe.
pub fn screens_from(cfg: &Config) -> Vec<Screen> {
    let d = Placement::default();
    let mut out = Vec::new();
    if let Some(side) = cfg.side {
        out.push(Screen {
            name: DEFAULT_NAME.to_string(),
            of: Of::Server,
            placement: Placement {
                side,
                align: cfg.align.unwrap_or(d.align),
                offset: cfg.offset.unwrap_or(d.offset),
                server_monitor: cfg.server_monitor,
                split: cfg.split,
            },
        });
    }
    for c in &cfg.clients {
        let Some(side) = c.side else {
            continue;
        };
        let of = match c.of.as_deref() {
            None => Of::Server,
            Some(n) if n.eq_ignore_ascii_case("server") => Of::Server,
            Some(n) => Of::Client(n.to_string()),
        };
        out.push(Screen {
            name: c.name.clone(),
            of,
            placement: Placement {
                side,
                align: c.align.unwrap_or(d.align),
                offset: c.offset.unwrap_or(d.offset),
                server_monitor: c.server_monitor,
                split: c.split,
            },
        });
    }
    out
}

/// The name of the profile in use in `cfg`, and each other profile with
/// its screens, in the order of the file. A profile under the name of the
/// one in use is left out: the layout keys are what the server takes.
pub fn profiles_from(cfg: &Config) -> (String, Vec<(String, Vec<Screen>)>) {
    let active = cfg
        .profile
        .clone()
        .unwrap_or_else(|| DEFAULT_PROFILE.to_string());
    let others = cfg
        .profiles
        .iter()
        .filter(|p| p.name != active)
        .map(|p| (p.name.clone(), screens_from(&p.layout)))
        .collect();
    (active, others)
}

/// Whether `key` is `profile` or one of the `profile.NAME.*` keys, which
/// [`profile_changes`] writes anew and the settings file does not keep.
pub fn is_profile_key(key: &str) -> bool {
    key == "profile" || key.starts_with("profile.")
}

/// The keys to write (`Some`) or take out of the profiles file (`None`) for
/// the profile in use named `active` and the other profiles `others`.
/// Nothing is written of profiles while the only one is the default. Old
/// `profile.NAME.*` keys are not listed: see [`is_profile_key`].
pub fn profile_changes(
    active: &str,
    others: &[(String, Vec<Screen>)],
) -> Vec<(String, Option<String>)> {
    let named = !others.is_empty() || active != DEFAULT_PROFILE;
    let mut out = vec![("profile".to_string(), named.then(|| active.to_string()))];
    for (name, screens) in others {
        for (k, v) in changes(screens).into_iter().flatten() {
            if let Some(v) = v {
                out.push((format!("profile.{name}.{k}"), Some(v)));
            }
        }
    }
    out
}

/// Whether `key` is one of the `client.NAME.*` keys: [`changes`] writes the
/// whole set, so the caller takes the old ones out first.
pub fn is_client_key(key: &str) -> bool {
    key.strip_prefix("client.")
        .and_then(|rest| rest.rsplit_once('.'))
        .is_some_and(|(_, k)| CLIENT_KEYS.contains(&k))
}

/// Whether `key` is one of those of a layout of one screen.
pub fn is_side_key(key: &str) -> bool {
    SINGLE_KEYS.contains(&key)
}

/// The keys to write (`Some`) or take out of the file (`None`) for `screens`;
/// `None` for no screen, as a server needs one. Old `client.NAME.*` keys
/// are not listed: see [`is_client_key`].
pub fn changes(screens: &[Screen]) -> Option<Vec<(String, Option<String>)>> {
    let offset = |p: &Placement| {
        if p.align == Align::Proportional {
            0
        } else {
            p.offset
        }
    };
    match screens {
        [] => None,
        [s] if s.of == Of::Server && s.name == DEFAULT_NAME => {
            let p = s.placement;
            Some(vec![
                ("side".into(), Some(p.side.to_string())),
                ("align".into(), Some(p.align.to_string())),
                ("offset".into(), Some(offset(&p).to_string())),
                (
                    "server_monitor".into(),
                    p.server_monitor.map(|n| n.to_string()),
                ),
                ("split".into(), p.split.map(|n| n.to_string())),
            ])
        }
        _ => {
            let mut out: Vec<(String, Option<String>)> =
                SINGLE_KEYS.iter().map(|k| (k.to_string(), None)).collect();
            for s in screens {
                let key = |k: &str| format!("client.{}.{k}", s.name);
                let p = s.placement;
                out.push((key("side"), Some(p.side.to_string())));
                match &s.of {
                    Of::Server => {
                        if let Some(n) = p.server_monitor {
                            out.push((key("server_monitor"), Some(n.to_string())));
                        }
                        if let Some(n) = p.split {
                            out.push((key("split"), Some(n.to_string())));
                        }
                    }
                    Of::Client(name) => out.push((key("of"), Some(name.clone()))),
                }
                if p.align != Align::Proportional {
                    out.push((key("align"), Some(p.align.to_string())));
                    if offset(&p) != 0 {
                        out.push((key("offset"), Some(offset(&p).to_string())));
                    }
                }
            }
            Some(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use server::Side;

    fn screen(name: &str, of: Of, p: Placement) -> Screen {
        Screen {
            name: name.into(),
            of,
            placement: p,
        }
    }

    fn pairs(c: &[(&str, Option<&str>)]) -> Vec<(String, Option<String>)> {
        c.iter()
            .map(|(k, v)| (k.to_string(), v.map(str::to_string)))
            .collect()
    }

    #[test]
    fn one_screen_comes_from_the_single_client_keys() {
        let cfg =
            config::parse("side = top\nalign = bottom\noffset = 30\nserver_monitor = 1\n").unwrap();
        assert_eq!(
            screens_from(&cfg),
            [screen(
                DEFAULT_NAME,
                Of::Server,
                Placement {
                    side: Side::Top,
                    align: Align::Bottom,
                    offset: 30,
                    server_monitor: Some(1),
                    split: None,
                }
            )]
        );
        assert_eq!(screens_from(&Config::default()), []);
    }

    #[test]
    fn named_screens_come_from_the_client_keys() {
        let cfg = config::parse(
            "client.laptop.side = right\nclient.tablet.side = bottom\nclient.tablet.of = laptop\n\
             client.tablet.align = center\nclient.tablet.offset = -20\n",
        )
        .unwrap();
        let s = screens_from(&cfg);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].name, "laptop");
        assert_eq!(s[0].of, Of::Server);
        assert_eq!(s[1].of, Of::Client("laptop".into()));
        assert_eq!(s[1].placement.align, Align::Center);
        assert_eq!(s[1].placement.offset, -20);
    }

    #[test]
    fn one_screen_goes_to_the_single_client_keys() {
        let p = Placement {
            side: Side::Bottom,
            align: Align::Center,
            offset: -40,
            server_monitor: Some(0),
            split: None,
        };
        assert_eq!(
            changes(&[screen(DEFAULT_NAME, Of::Server, p)]).unwrap(),
            pairs(&[
                ("side", Some("bottom")),
                ("align", Some("center")),
                ("offset", Some("-40")),
                ("server_monitor", Some("0")),
                ("split", None),
            ])
        );
    }

    /// The settings file lines `changes` writes for `screens`.
    fn written(screens: &[Screen]) -> String {
        let mut text = String::new();
        for (k, v) in changes(screens).unwrap() {
            if let Some(v) = v {
                text.push_str(&format!("{k} = {v}\n"));
            }
        }
        text
    }

    #[test]
    fn a_split_screen_is_written_and_read_back() {
        let one = [screen(
            DEFAULT_NAME,
            Of::Server,
            Placement {
                side: Side::Left,
                split: Some(1),
                ..Placement::default()
            },
        )];
        let text = written(&one);
        assert!(text.contains("split = 1\n"), "{text}");
        assert_eq!(screens_from(&config::parse(&text).unwrap()), one);
        let named = [
            screen(
                "mac",
                Of::Server,
                Placement {
                    side: Side::Right,
                    split: Some(2),
                    ..Placement::default()
                },
            ),
            screen("pc", Of::Client("mac".into()), Placement::default()),
        ];
        let text = written(&named);
        assert!(text.contains("client.mac.split = 2\n"), "{text}");
        assert!(!text.contains("client.pc.split"), "{text}");
        assert_eq!(screens_from(&config::parse(&text).unwrap()), named);
        assert!(is_client_key("client.mac.split"));
        // Unsplit again: the key goes.
        let whole = [screen(DEFAULT_NAME, Of::Server, Placement::default())];
        assert!(changes(&whole).unwrap().contains(&("split".into(), None)));
        assert!(!written(&whole).contains("split"));
        // As a profile's key too.
        let c = profile_changes(DEFAULT_PROFILE, &[("Desk".into(), one.to_vec())]);
        assert!(
            c.contains(&("profile.Desk.split".into(), Some("1".into()))),
            "{c:?}"
        );
        let mut text = String::from("side = right\n");
        for (k, v) in c.into_iter().filter_map(|(k, v)| Some((k, v?))) {
            text.push_str(&format!("{k} = {v}\n"));
        }
        let cfg = config::parse(&text).unwrap();
        assert_eq!(profiles_from(&cfg).1, [("Desk".to_string(), one.to_vec())]);
    }

    #[test]
    fn more_screens_go_to_named_keys_and_read_back() {
        let p = Placement::default();
        let screens = [
            screen(
                "laptop",
                Of::Server,
                Placement {
                    server_monitor: Some(1),
                    ..p
                },
            ),
            screen(
                "tablet",
                Of::Client("laptop".into()),
                Placement {
                    side: Side::Bottom,
                    align: Align::Center,
                    offset: 30,
                    ..p
                },
            ),
        ];
        let c = changes(&screens).unwrap();
        assert_eq!(c[0], ("side".into(), None));
        let mut text = String::new();
        for (k, v) in &c {
            if let Some(v) = v {
                text.push_str(&format!("{k} = {v}\n"));
            }
        }
        assert_eq!(screens_from(&config::parse(&text).unwrap()), screens);
        assert_eq!(changes(&[]), None);
    }

    #[test]
    fn a_file_without_profiles_has_the_default_one() {
        let cfg = config::parse("side = left\n").unwrap();
        let (active, others) = profiles_from(&cfg);
        assert_eq!(active, DEFAULT_PROFILE);
        assert!(others.is_empty());
        assert_eq!(
            profile_changes(&active, &others),
            pairs(&[("profile", None)])
        );
    }

    #[test]
    fn profiles_go_to_profile_keys_and_read_back() {
        let p = Placement::default();
        let home = vec![screen(
            DEFAULT_NAME,
            Of::Server,
            Placement {
                side: Side::Top,
                align: Align::Center,
                offset: 12,
                server_monitor: Some(1),
                split: None,
            },
        )];
        let office = vec![
            screen("laptop", Of::Server, p),
            screen(
                "tablet",
                Of::Client("laptop".into()),
                Placement {
                    side: Side::Bottom,
                    ..p
                },
            ),
        ];
        let others = vec![("Home".to_string(), home), ("Office 2".to_string(), office)];
        let c = profile_changes(DEFAULT_PROFILE, &others);
        assert_eq!(c[0], ("profile".into(), Some(DEFAULT_PROFILE.into())));
        assert!(c[1..].iter().all(|(k, v)| is_profile_key(k) && v.is_some()));
        let mut text = String::from("side = right\n");
        for (k, v) in &c {
            if let Some(v) = v {
                text.push_str(&format!("{k} = {v}\n"));
            }
        }
        let cfg = config::parse(&text).unwrap();
        assert_eq!(profiles_from(&cfg), (DEFAULT_PROFILE.to_string(), others));
        assert_eq!(screens_from(&cfg)[0].placement.side, Side::Right);
    }

    #[test]
    fn client_keys_are_told_from_others() {
        assert!(is_client_key("client.laptop.side"));
        assert!(is_client_key("client.my.laptop.of"));
        assert!(!is_client_key("side"));
        assert!(!is_client_key("client.laptop.colour"));
    }
}
