//! StatusNotifierItem over D-Bus (KDE Plasma, GNOME with the AppIndicator
//! extension, XFCE, LXQt, waybar and others).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};

use super::{APP_NAME, Dot, Entry, Quit, View, icon, menu};

const ICON_SIZES: [u32; 5] = [16, 24, 32, 48, 64];

struct Item {
    view: View,
    quit: Quit,
    /// [`spawn`] is done: a watcher missing from now on was there before.
    started: Arc<AtomicBool>,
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
    /// went away (the panel restarted). Or there is one that says no panel
    /// shows its items. The item stays, and the icon shows once a panel is
    /// there.
    fn tray_unavailable(&self, reason: ksni::Error) -> bool {
        match reason {
            ksni::Error::NoWatcher if self.started.load(Ordering::Acquire) => {
                eprintln!(
                    "floe: the tray's StatusNotifierWatcher went away; the icon comes back with it"
                )
            }
            ksni::Error::NoHost => eprintln!(
                "floe: the StatusNotifierWatcher has no panel to show icons; the tray icon shows once it has one"
            ),
            r => eprintln!(
                "floe: no StatusNotifierWatcher yet ({r}); the tray icon shows once the panel has one"
            ),
        }
        true
    }

    fn tray_available(&self) {
        eprintln!("floe: a StatusNotifierWatcher is there: showing the tray icon");
    }

    /// A click on the icon opens the settings window.
    fn activate(&mut self, _x: i32, _y: i32, _token: Option<String>) {
        super::open_settings();
    }

    /// The middle button too: GNOME's tray shows the menu on a single click
    /// and activates on a double one, but sends this without a menu.
    fn secondary_activate(&mut self, _x: i32, _y: i32, _token: Option<String>) {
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
                    activate: Box::new(|_: &mut Self, _| super::open_settings()),
                    ..Default::default()
                }
                .into(),
                Entry::Info => StandardItem {
                    label: super::label(1),
                    activate: Box::new(|_: &mut Self, _| super::open_info()),
                    ..Default::default()
                }
                .into(),
                Entry::Update(text) => StandardItem {
                    label: escape_label(&text),
                    activate: Box::new(|_: &mut Self, _| super::press_update()),
                    ..Default::default()
                }
                .into(),
                Entry::Quit => StandardItem {
                    label: super::label(2),
                    activate: Box::new(|this: &mut Self, _| this.quit.quit()),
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
    let started = Arc::new(AtomicBool::new(false));
    let item = Item {
        view,
        quit,
        started: started.clone(),
    };
    // On a thread that ends right after, so that the connection has a runtime
    // of its own: see `proto::bus`.
    let handle = thread::Builder::new()
        .name("tray-open".into())
        .spawn(|| {
            // No use for an activation token, so no wait for one at a click.
            item.xdg_token_timeout(Duration::ZERO)
                .assume_sni_available(true)
                .spawn()
        })
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|_| "the tray panicked".to_string())?
        .map_err(|e| e.to_string())?;
    started.store(true, Ordering::Release);
    Ok(Handle(handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underscores_are_doubled() {
        assert_eq!(escape_label("my_desk (10.0.0.2)"), "my__desk (10.0.0.2)");
    }
}
