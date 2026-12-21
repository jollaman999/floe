//! macOS: the menu bar item made, changed and taken away, read back from
//! AppKit. AppKit is used on the main thread only, and the test harness runs
//! each test on a thread of its own, so this test has no harness: it runs
//! on the main thread, as Floe does.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use proto::status::Status;
    use tray::{Role, menu_bar};

    /// The item once `done` says so, running the event loop until then.
    fn wait_for(
        what: &str,
        done: impl Fn(&Option<menu_bar::Item>) -> bool,
    ) -> Option<menu_bar::Item> {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let item = menu_bar::item();
            if done(&item) {
                return item;
            }
            assert!(Instant::now() < until, "{what}: still {item:?}");
            menu_bar::pump(Duration::from_millis(100));
        }
    }

    let line = |s: &str, on: bool| (s.to_string(), on);
    let status = Arc::new(Status::new());
    let exit = Arc::new(AtomicBool::new(false));
    let tray = tray::spawn(Role::Server, status.clone(), exit.clone()).expect("menu bar item");
    assert!(menu_bar::accessory(), "the program has a Dock icon");

    let item = menu_bar::item().expect("the item is shown at once");
    println!("shown: {item:?}");
    assert_eq!(
        item.menu,
        [
            line("Waiting for the client", false),
            line("-", false),
            line("Settings", true),
            line("About Floe", true),
            line("Quit", true),
        ]
    );
    assert_eq!(item.tooltip, "Floe server · Waiting for the client");
    assert!(item.template);
    assert_eq!(item.points, (25.0, 18.0));
    assert_eq!(item.pixels, [(25, 18), (50, 36)]);

    // A client connects: a line more, and the picture of another state.
    status.set_connected("desk (10.0.0.2)");
    let connected = wait_for("connected", |i| {
        i.as_ref().is_some_and(|i| i.menu.len() == 6)
    })
    .unwrap();
    println!("connected: {connected:?}");
    assert!(
        connected.menu[0].0.starts_with("Connected"),
        "{connected:?}"
    );
    assert!(!connected.menu[0].1);
    assert_eq!(connected.menu[1], line("Client: desk (10.0.0.2)", false));
    assert_eq!(connected.menu[2..], item.menu[1..]);
    assert!(connected.tooltip.starts_with("Floe server · Connected"));
    assert_ne!(connected.picture, item.picture);
    assert!(connected.template);

    // And goes: the line goes again.
    status.set_waiting();
    let waiting = wait_for("waiting again", |i| {
        i.as_ref().is_some_and(|i| i.menu.len() == 5)
    })
    .unwrap();
    assert_eq!(waiting.menu, item.menu);
    assert_eq!(waiting.tooltip, item.tooltip);

    // Quit in the menu.
    assert!(!exit.load(Ordering::Acquire));
    menu_bar::press(4);
    assert!(exit.load(Ordering::Acquire));
    assert!(status.quit_requested());

    // Dropped, the item goes once the main thread runs.
    drop(tray);
    wait_for("taken away", Option::is_none);
    println!("menu bar item: made, changed, quit and taken away");
}
