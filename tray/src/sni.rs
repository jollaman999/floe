//! StatusNotifierItem over D-Bus (KDE Plasma, GNOME with the AppIndicator
//! extension, XFCE, LXQt, waybar and others).

use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};

use super::{APP_NAME, Dot, Entry, Quit, View, icon, menu};

const ICON_SIZES: [u32; 5] = [16, 24, 32, 48, 64];

struct Item {
    view: View,
    quit: Quit,
}

/// dbusmenu reads a single underscore as an access key marker.
fn escape_label(s: &str) -> String {
    s.replace('_', "__")
}

impl ksni::Tray for Item {
    fn id(&self) -> String {
        "floe".into()
    }

    fn title(&self) -> String {
        APP_NAME.into()
    }

    /// No StatusNotifierWatcher on the session bus: the panel has not
    /// started one yet (a login that starts Floe before the panel), or it
    /// went away (the panel restarted). The item stays, and the icon shows
    /// once a watcher is there.
    fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
        match reason {
            ksni::OfflineReason::No => {
                eprintln!(
                    "floe: the tray's StatusNotifierWatcher went away; the icon comes back with it"
                )
            }
            r => eprintln!(
                "floe: no StatusNotifierWatcher yet ({r:?}); the tray icon shows once the panel has one"
            ),
        }
        true
    }

    fn watcher_online(&self) {
        eprintln!("floe: a StatusNotifierWatcher is there: showing the tray icon");
    }

    /// A click on the icon opens the settings window.
    fn activate(&mut self, _x: i32, _y: i32) {
        super::open_settings();
    }

    /// The middle button too: GNOME's tray shows the menu on a single click
    /// and activates on a double one, but sends this without a menu.
    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        super::open_settings();
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn status(&self) -> ksni::Status {
        match self.view.dot {
            Dot::Red => ksni::Status::NeedsAttention,
            Dot::Green | Dot::Gray => ksni::Status::Active,
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        ICON_SIZES
            .iter()
            .map(|&size| ksni::Icon {
                width: size as i32,
                height: size as i32,
                data: icon::cached(size, self.view.dot).argb_be(),
            })
            .collect()
    }

    fn attention_icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon_pixmap()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.view.tooltip.clone(),
            description: self.view.peer_line.clone().unwrap_or_default(),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        menu(&self.view)
            .into_iter()
            .map(|entry| match entry {
                Entry::Line(line) => StandardItem {
                    label: escape_label(&line),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
                Entry::Separator => MenuItem::Separator,
                Entry::Settings => StandardItem {
                    label: super::label(0),
                    activate: Box::new(|_: &mut Self| super::open_settings()),
                    ..Default::default()
                }
                .into(),
                Entry::Info => StandardItem {
                    label: super::label(1),
                    activate: Box::new(|_: &mut Self| super::open_info()),
                    ..Default::default()
                }
                .into(),
                Entry::Update(text) => StandardItem {
                    label: escape_label(&text),
                    activate: Box::new(|_: &mut Self| super::press_update()),
                    ..Default::default()
                }
                .into(),
                Entry::Quit => StandardItem {
                    label: super::label(2),
                    activate: Box::new(|this: &mut Self| this.quit.quit()),
                    ..Default::default()
                }
                .into(),
            })
            .collect()
    }
}

pub struct Handle(ksni::blocking::Handle<Item>);

impl Handle {
    pub fn update(&self, view: View) {
        self.0.update(|item| item.view = view);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.shutdown().wait();
    }
}

/// Registers with the StatusNotifierWatcher on the session bus, or, when
/// there is none yet, as soon as one starts: Floe started at login may come
/// before the panel. Fails when there is no session bus.
pub fn spawn(view: View, quit: Quit) -> Result<Handle, String> {
    Item { view, quit }
        .assume_sni_available(true)
        .spawn()
        .map(Handle)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underscores_are_doubled() {
        assert_eq!(escape_label("my_desk (10.0.0.2)"), "my__desk (10.0.0.2)");
    }
}
