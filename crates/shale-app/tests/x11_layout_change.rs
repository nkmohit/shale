//! Presses real keys on an X server while the keyboard layout changes.
//!
//! The test changes the layout of the whole display, so it does nothing unless
//! `SHALE_X11_LAYOUT_TEST` is set. CI sets it for a virtual X server:
//!
//! ```text
//! SHALE_X11_LAYOUT_TEST=1 xvfb-run -a -s "-noreset" cargo test -p shale-app --test x11_layout_change
//! ```
#![allow(clippy::expect_used, clippy::unwrap_used)]
#![cfg(target_os = "linux")]

use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use shale_app::hotkey::{
    DaemonStartOutcome, HotkeyDaemon, HotkeyEvent, QUICK_ASK_SHORTCUT_ID, SessionEnv, X11Backend,
};
use shale_core::GlobalHotkeyState;
use tokio::sync::mpsc::Receiver;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    ConnectionExt as _, GrabMode, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, ModMask,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

const TIMEOUT: Duration = Duration::from_secs(10);
/// How long a key that must do nothing gets to do something.
const SILENCE: Duration = Duration::from_millis(300);

// Keycodes of the evdev rules, named after the character on a US keyboard.
const CONTROL: u8 = 37;
const ALT: u8 = 64;
const NUM_LOCK: u8 = 77;
const US_K: u8 = 45;
/// Types `k` on Dvorak.
const US_V: u8 = 55;
const US_MINUS: u8 = 20;
/// Types `-` on a German keyboard.
const US_SLASH: u8 = 61;

struct Keyboard {
    conn: RustConnection,
    root: u32,
}

impl Keyboard {
    fn send(&self, event_type: u8, keycode: u8) {
        self.conn
            .xtest_fake_input(event_type, keycode, 0, self.root, 0, 0, 0)
            .expect("send key")
            .check()
            .expect("XTEST extension");
    }

    /// Presses the keys in order and releases them in reverse order.
    fn press(&self, keycodes: &[u8]) {
        for keycode in keycodes {
            self.send(KEY_PRESS_EVENT, *keycode);
        }
        for keycode in keycodes.iter().rev() {
            self.send(KEY_RELEASE_EVENT, *keycode);
        }
    }

    /// `variant` is empty for the usual form of a layout.
    fn set_layout(&self, layout: &str, variant: &str) {
        let output = Command::new("setxkbmap")
            .args(["-rules", "evdev", "-model", "pc105"])
            .args(["-layout", layout, "-variant", variant])
            .output()
            .expect("run setxkbmap");
        assert!(
            output.status.success(),
            "setxkbmap {layout} {variant}: {output:?}"
        );
    }

    /// Takes or releases Ctrl+Alt with a key, as another application would.
    fn hold_ctrl_alt(&self, keycode: u8, hold: bool) {
        let modifiers = ModMask::CONTROL | ModMask::M1;
        if hold {
            self.conn
                .grab_key(
                    false,
                    self.root,
                    modifiers,
                    keycode,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .expect("grab")
                .check()
                .expect("grab the key first");
        } else {
            self.conn
                .ungrab_key(keycode, self.root, modifiers)
                .expect("ungrab")
                .check()
                .expect("release the key");
        }
    }
}

struct Shortcut {
    daemon: HotkeyDaemon,
    events: Receiver<HotkeyEvent>,
}

impl Shortcut {
    fn triggers_within(&mut self, time: Duration) -> usize {
        sleep(time);
        std::iter::from_fn(|| self.events.try_recv().ok())
            .filter(|event| matches!(event, HotkeyEvent::Triggered { .. }))
            .count()
    }

    fn state(&self) -> GlobalHotkeyState {
        self.daemon.status_snapshot(QUICK_ASK_SHORTCUT_ID, "").state
    }

    /// The layout change arrives on another thread, so the state follows later.
    fn wait_for_state(&self, expected: GlobalHotkeyState) {
        let deadline = Instant::now() + TIMEOUT;
        while self.state() != expected {
            assert!(Instant::now() < deadline, "still {:?}", self.state());
            sleep(Duration::from_millis(10));
        }
    }

    /// Presses the keys until the shortcut has moved to them, then once more.
    fn assert_fires(&mut self, keyboard: &Keyboard, keycodes: &[u8]) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            keyboard.press(keycodes);
            if self.triggers_within(Duration::from_millis(100)) > 0 {
                break;
            }
            assert!(Instant::now() < deadline, "{keycodes:?} never fired");
        }
        self.triggers_within(SILENCE);
        keyboard.press(keycodes);
        assert_eq!(self.triggers_within(SILENCE), 1, "{keycodes:?}");
    }

    fn assert_silent(&mut self, keyboard: &Keyboard, keycodes: &[u8]) {
        self.triggers_within(Duration::ZERO);
        keyboard.press(keycodes);
        assert_eq!(self.triggers_within(SILENCE), 0, "{keycodes:?}");
    }
}

#[test]
fn shortcut_follows_the_layout_on_a_real_x_server() {
    if std::env::var_os("SHALE_X11_LAYOUT_TEST").is_none() {
        println!("skipped: SHALE_X11_LAYOUT_TEST is not set");
        return;
    }
    let (conn, screen) = RustConnection::connect(None).expect("connect to the X server");
    let root = conn.setup().roots[screen].root;
    let keyboard = Keyboard { conn, root };
    keyboard.set_layout("us", "");

    let (daemon, events) = HotkeyDaemon::new(Box::new(X11Backend::new(SessionEnv {
        x11_display: std::env::var("DISPLAY").ok(),
        ..SessionEnv::default()
    })));
    let mut shortcut = Shortcut { daemon, events };
    assert!(matches!(
        shortcut.daemon.start(),
        DaemonStartOutcome::Active { .. }
    ));
    let status = shortcut.daemon.apply_quick_ask_shortcut("Ctrl+Alt+K");
    assert_eq!(status.state, GlobalHotkeyState::Active, "{status:?}");
    shortcut.assert_fires(&keyboard, &[CONTROL, ALT, US_K]);
    shortcut.assert_silent(&keyboard, &[CONTROL, ALT, US_V]);

    // The letter moves to another key.
    keyboard.set_layout("us", "dvorak");
    shortcut.assert_fires(&keyboard, &[CONTROL, ALT, US_V]);
    shortcut.assert_silent(&keyboard, &[CONTROL, ALT, US_K]);
    keyboard.press(&[NUM_LOCK]);
    shortcut.assert_fires(&keyboard, &[CONTROL, ALT, US_V]);
    keyboard.press(&[NUM_LOCK]);

    // The layout has no such letter, and looking again does not change that.
    keyboard.set_layout("ru", "");
    shortcut.wait_for_state(GlobalHotkeyState::Degraded);
    let status = shortcut.daemon.refresh_quick_ask_status("Ctrl+Alt+K");
    assert_eq!(status.state, GlobalHotkeyState::Degraded, "{status:?}");
    let diagnostic = status.diagnostic.expect("reason");
    assert!(diagnostic.contains("no 'K' key"), "{diagnostic}");
    shortcut.assert_silent(&keyboard, &[CONTROL, ALT, US_K]);
    keyboard.set_layout("us", "");
    shortcut.wait_for_state(GlobalHotkeyState::Active);
    shortcut.assert_fires(&keyboard, &[CONTROL, ALT, US_K]);

    // Another application holds the new key. Looking again after it has let go
    // of the key gets the shortcut back.
    keyboard.hold_ctrl_alt(US_V, true);
    keyboard.set_layout("us", "dvorak");
    shortcut.wait_for_state(GlobalHotkeyState::Degraded);
    keyboard.hold_ctrl_alt(US_V, false);
    let status = shortcut.daemon.refresh_quick_ask_status("Ctrl+Alt+K");
    assert_eq!(status.state, GlobalHotkeyState::Active, "{status:?}");
    shortcut.assert_fires(&keyboard, &[CONTROL, ALT, US_V]);

    // Punctuation is taken from the layout too, and only without Shift.
    keyboard.set_layout("de", "");
    shortcut.assert_fires(&keyboard, &[CONTROL, ALT, US_K]);
    let status = shortcut.daemon.apply_quick_ask_shortcut("Alt+-");
    assert_eq!(status.state, GlobalHotkeyState::Active, "{status:?}");
    shortcut.assert_fires(&keyboard, &[ALT, US_SLASH]);
    shortcut.assert_silent(&keyboard, &[ALT, US_MINUS]);
    let status = shortcut.daemon.apply_quick_ask_shortcut("Alt+/");
    assert_eq!(status.state, GlobalHotkeyState::Error, "{status:?}");
    let diagnostic = status.diagnostic.expect("reason");
    assert!(diagnostic.contains("Shift or AltGr"), "{diagnostic}");
    shortcut.assert_fires(&keyboard, &[ALT, US_SLASH]);

    shortcut.daemon.shutdown().expect("clean shutdown");
    shortcut.assert_silent(&keyboard, &[ALT, US_SLASH]);
    keyboard.set_layout("us", "");
}
