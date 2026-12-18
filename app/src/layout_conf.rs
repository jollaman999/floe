//! The adapter between the screen layout and the settings file: the only place
//! that knows how client screens are read from and written to floe.conf.
//!
//! One client screen next to the server is kept in the single-client keys
//! (`side`, `align`, `offset`, `server_monitor`), which any client takes. More
//! screens, or one next to another client, are kept by name in
//! `client.NAME.side`, `.of`, `.align`, `.offset` and `.server_monitor`.

use server::Align;

use crate::config::Config;
use crate::layout::{Of, Placement, Screen};

/// The name the screen of the single-client keys is shown with.
pub const DEFAULT_NAME: &str = "client";

/// Keys of one screen, after `client.NAME.`.
const CLIENT_KEYS: [&str; 5] = ["side", "of", "align", "offset", "server_monitor"];

/// The single-client keys.
const SINGLE_KEYS: [&str; 4] = ["side", "align", "offset", "server_monitor"];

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
            },
        });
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

/// The keys to write (`Some`) or take out of the file (`None`) for `screens`,
/// or why they cannot be saved. Errors start with `layout`. Old
/// `client.NAME.*` keys are not listed: see [`is_client_key`].
pub fn changes(screens: &[Screen]) -> Result<Vec<(String, Option<String>)>, String> {
    let offset = |p: &Placement| {
        if p.align == Align::Proportional {
            0
        } else {
            p.offset
        }
    };
    match screens {
        [] => Err("layout: add a client screen".into()),
        [s] if s.of == Of::Server && s.name == DEFAULT_NAME => {
            let p = s.placement;
            Ok(vec![
                ("side".into(), Some(p.side.to_string())),
                ("align".into(), Some(p.align.to_string())),
                ("offset".into(), Some(offset(&p).to_string())),
                (
                    "server_monitor".into(),
                    p.server_monitor.map(|n| n.to_string()),
                ),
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
            Ok(out)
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
        };
        assert_eq!(
            changes(&[screen(DEFAULT_NAME, Of::Server, p)]).unwrap(),
            pairs(&[
                ("side", Some("bottom")),
                ("align", Some("center")),
                ("offset", Some("-40")),
                ("server_monitor", Some("0")),
            ])
        );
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
        assert!(changes(&[]).unwrap_err().starts_with("layout: add"));
    }

    #[test]
    fn client_keys_are_told_from_others() {
        assert!(is_client_key("client.laptop.side"));
        assert!(is_client_key("client.my.laptop.of"));
        assert!(!is_client_key("side"));
        assert!(!is_client_key("client.laptop.colour"));
    }
}
