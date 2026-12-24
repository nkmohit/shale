//! What Shale remembers between launches about the window that was used last:
//! where it was and which chat it showed.
//!
//! This is kept apart from [`crate::AppPreferences`] because every window saves a
//! full copy of the preferences, so an idle window would overwrite the session of
//! the one in use. It also describes this device's screens, not the user's taste.

use serde::{Deserialize, Serialize};

use crate::ids::ConversationId;

/// A rectangle in logical pixels, in the coordinates the platform uses for the
/// screen it belongs to (relative to that screen on macOS, global on Windows).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl ScreenRect {
    fn is_usable(&self) -> bool {
        [self.x, self.y, self.width, self.height]
            .iter()
            .all(|value| value.is_finite())
            && self.width > 0.0
            && self.height > 0.0
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }
}

/// Largest width and height restored on a screen of unknown size, in logical pixels.
/// Wider than an 8K monitor at 100%, and within what graphics cards can draw at 200%.
const MAX_UNCHECKED_SIZE: f32 = 8_192.0;

/// Movement up to this many logical pixels is not the user's. GPUI opens X11 windows
/// 2 device pixels to the right of the requested place, and platforms round to device
/// pixels.
const PLACE_TOLERANCE: f32 = 3.0;

/// Size differences below this are rounding to device pixels.
const SIZE_TOLERANCE: f32 = 1.0;

/// How a window fills its screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowMode {
    #[default]
    Normal,
    Maximized,
    FullScreen,
}

/// Place of a window on a screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowPlacement {
    #[serde(default)]
    pub mode: WindowMode,
    /// Bounds of the window when it is neither maximized nor full-screen.
    pub normal_bounds: ScreenRect,
    /// Stable identifier of the screen, when the platform has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_id: Option<String>,
}

/// A connected screen and the part of it that windows may use.
#[derive(Debug, Clone, PartialEq)]
pub struct Screen {
    pub id: Option<String>,
    /// `None` when the platform does not tell it in the unit of window sizes.
    pub usable: Option<ScreenRect>,
}

impl WindowPlacement {
    /// Returns the index in `screens` to open on, and bounds that lie entirely
    /// inside that screen. If its usable area is unknown, the place is kept and the
    /// size is limited only to sane values.
    ///
    /// The window keeps its place if its screen is still connected and shows any
    /// part of it. Otherwise it is centered, on its own screen if that is still
    /// connected and else on the `primary` one. Returns `None` when there is no
    /// screen to choose or the saved bounds are unusable.
    #[must_use]
    pub fn fit(
        &self,
        screens: &[Screen],
        primary: usize,
        min_size: (f32, f32),
    ) -> Option<(usize, ScreenRect)> {
        let saved = self.normal_bounds;
        if !saved.is_usable() {
            return None;
        }
        let own_screen = self
            .screen_id
            .as_ref()
            .and_then(|id| screens.iter().position(|s| s.id.as_ref() == Some(id)));
        let index = own_screen.unwrap_or(primary);
        let Some(usable) = screens.get(index)?.usable else {
            let bounds = ScreenRect {
                width: saved.width.max(min_size.0).min(MAX_UNCHECKED_SIZE),
                height: saved.height.max(min_size.1).min(MAX_UNCHECKED_SIZE),
                ..saved
            };
            return Some((index, bounds));
        };

        let width = saved.width.max(min_size.0).min(usable.width);
        let height = saved.height.max(min_size.1).min(usable.height);
        let (x, y) = if own_screen.is_some() && saved.overlaps(&usable) {
            (
                saved.x.min(usable.x + usable.width - width).max(usable.x),
                saved.y.min(usable.y + usable.height - height).max(usable.y),
            )
        } else {
            (
                usable.x + (usable.width - width) / 2.0,
                usable.y + (usable.height - height) / 2.0,
            )
        };
        Some((
            index,
            ScreenRect {
                x,
                y,
                width,
                height,
            },
        ))
    }
}

/// A window that Shale reopened, used to tell the user's changes from Shale's own.
///
/// Shale may open a window smaller than it was saved, for example while the large
/// monitor is unplugged. Until the user changes the window, what was saved stays.
#[derive(Debug, Clone, PartialEq)]
pub struct ReopenedWindow {
    opened: ScreenRect,
    opened_on: Option<String>,
    saved: WindowPlacement,
    moved: bool,
    resized: bool,
}

impl ReopenedWindow {
    /// `opened` are the normal bounds that Shale asked for when it restored `saved`,
    /// and `opened_on` is the screen. Returns `None` if `saved` is unusable.
    #[must_use]
    pub fn new(
        saved: WindowPlacement,
        opened: ScreenRect,
        opened_on: Option<String>,
    ) -> Option<Self> {
        saved.normal_bounds.is_usable().then_some(Self {
            opened,
            opened_on,
            saved,
            moved: false,
            resized: false,
        })
    }

    fn moved_to(&self, current: &WindowPlacement) -> bool {
        let bounds = current.normal_bounds;
        let other_screen = matches!(
            (&self.opened_on, &current.screen_id),
            (Some(opened_on), Some(now_on)) if opened_on != now_on
        );
        self.moved
            || other_screen
            || (bounds.x - self.opened.x).abs() >= PLACE_TOLERANCE
            || (bounds.y - self.opened.y).abs() >= PLACE_TOLERANCE
    }

    fn resized_to(&self, current: &WindowPlacement) -> bool {
        let bounds = current.normal_bounds;
        self.resized
            || (bounds.width - self.opened.width).abs() >= SIZE_TOLERANCE
            || (bounds.height - self.opened.height).abs() >= SIZE_TOLERANCE
    }

    /// Returns the placement to remember while the window is at `current`: the saved
    /// one, with only what the user changed since Shale opened the window.
    #[must_use]
    pub fn chosen_by_user(&self, current: WindowPlacement) -> WindowPlacement {
        let (moved, resized) = (self.moved_to(&current), self.resized_to(&current));
        if !moved && !resized {
            return WindowPlacement {
                mode: current.mode,
                ..self.saved.clone()
            };
        }
        let place = if moved {
            current.normal_bounds
        } else {
            self.opened
        };
        let size = if resized {
            current.normal_bounds
        } else {
            self.saved.normal_bounds
        };
        WindowPlacement {
            normal_bounds: ScreenRect {
                x: place.x,
                y: place.y,
                width: size.width,
                height: size.height,
            },
            ..current
        }
    }

    /// Notes that the window has come to rest at `current`. From then on, going back
    /// to the place or size Shale opened it with counts as the user's choice too.
    pub fn settle(&mut self, current: &WindowPlacement) {
        self.moved = self.moved_to(current);
        self.resized = self.resized_to(current);
    }
}

/// The chat that was open when Shale was last used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LastChat {
    /// Nothing was recorded yet.
    #[default]
    Unknown,
    /// An empty new chat.
    NewChat,
    Open(ConversationId),
}

/// Session of the window that was used last.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowPlacement>,
    pub last_chat: LastChat,
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN_SIZE: (f32, f32) = (900.0, 600.0);

    fn rect(x: f32, y: f32, width: f32, height: f32) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    fn screens() -> Vec<Screen> {
        vec![
            Screen {
                id: Some("laptop".into()),
                usable: Some(rect(0.0, 25.0, 1440.0, 875.0)),
            },
            Screen {
                id: Some("monitor".into()),
                usable: Some(rect(1440.0, 0.0, 2560.0, 1400.0)),
            },
        ]
    }

    fn placement(screen_id: &str, normal_bounds: ScreenRect) -> WindowPlacement {
        WindowPlacement {
            mode: WindowMode::Normal,
            normal_bounds,
            screen_id: Some(screen_id.into()),
        }
    }

    #[test]
    fn visible_window_keeps_its_exact_place() {
        let saved = rect(1500.0, 40.0, 1000.0, 700.0);
        assert_eq!(
            placement("monitor", saved).fit(&screens(), 0, MIN_SIZE),
            Some((1, saved))
        );
    }

    #[test]
    fn window_of_a_removed_screen_is_centered_on_the_primary_one() {
        let saved = placement("projector", rect(100.0, 100.0, 1000.0, 700.0));
        assert_eq!(
            saved.fit(&screens(), 0, MIN_SIZE),
            Some((0, rect(220.0, 112.5, 1000.0, 700.0)))
        );
    }

    #[test]
    fn window_outside_its_screen_is_centered_on_it() {
        // For example after the screen changed to a lower resolution.
        let saved = placement("laptop", rect(3000.0, 2000.0, 1000.0, 700.0));
        assert_eq!(
            saved.fit(&screens(), 1, MIN_SIZE),
            Some((0, rect(220.0, 112.5, 1000.0, 700.0)))
        );
    }

    #[test]
    fn window_partly_outside_its_screen_is_moved_and_shrunk_into_it() {
        for (saved, expected) in [
            (
                rect(1000.0, 600.0, 1000.0, 700.0),
                rect(440.0, 200.0, 1000.0, 700.0),
            ),
            (
                rect(-500.0, -300.0, 1000.0, 700.0),
                rect(0.0, 25.0, 1000.0, 700.0),
            ),
            (
                rect(10.0, 30.0, 2400.0, 1300.0),
                rect(0.0, 25.0, 1440.0, 875.0),
            ),
            // Smaller than Shale allows.
            (rect(10.0, 30.0, 50.0, 50.0), rect(10.0, 30.0, 900.0, 600.0)),
        ] {
            assert_eq!(
                placement("laptop", saved).fit(&screens(), 0, MIN_SIZE),
                Some((0, expected)),
                "{saved:?}"
            );
        }
    }

    #[test]
    fn placement_follows_what_each_screen_reports() {
        let unknown = None;
        let saved = rect(300.0, 40.0, 1400.0, 800.0);
        // (case, usable area of the window's screen or `None` if it is gone,
        //  saved bounds, restored bounds). The primary screen is 1440x875.
        type Case = (
            &'static str,
            Option<Option<ScreenRect>>,
            ScreenRect,
            ScreenRect,
        );
        let cases: [Case; 10] = [
            (
                "scale 1, known",
                Some(Some(rect(0.0, 0.0, 1920.0, 1040.0))),
                saved,
                saved,
            ),
            (
                // Same monitor, reported in logical pixels.
                "scale 1.25, known",
                Some(Some(rect(0.0, 0.0, 1536.0, 824.0))),
                saved,
                rect(136.0, 24.0, 1400.0, 800.0),
            ),
            (
                // GPUI reports 960x540 on Wayland here, so the app passes `None`.
                "scale 1.5, unknown",
                Some(unknown),
                saved,
                saved,
            ),
            (
                "turned, known",
                Some(Some(rect(0.0, 0.0, 1080.0, 1880.0))),
                saved,
                rect(0.0, 40.0, 1080.0, 800.0),
            ),
            (
                "turned, unknown",
                Some(unknown),
                rect(0.0, 0.0, 1000.0, 1800.0),
                rect(0.0, 0.0, 1000.0, 1800.0),
            ),
            ("removed", None, saved, rect(20.0, 62.5, 1400.0, 800.0)),
            (
                "left of and above the primary screen",
                Some(Some(rect(-2560.0, -300.0, 2560.0, 1400.0))),
                rect(-2000.0, -200.0, 1400.0, 800.0),
                rect(-2000.0, -200.0, 1400.0, 800.0),
            ),
            (
                "over the edge of a screen at a negative place",
                Some(Some(rect(-2560.0, -300.0, 2560.0, 1400.0))),
                rect(-900.0, 500.0, 1400.0, 800.0),
                rect(-1400.0, 300.0, 1400.0, 800.0),
            ),
            (
                "too small, unknown",
                Some(unknown),
                rect(0.0, 0.0, 50.0, 700.0),
                rect(0.0, 0.0, 900.0, 700.0),
            ),
            (
                "absurdly large, unknown",
                Some(unknown),
                rect(0.0, 0.0, 1.0e9, 1.0e9),
                rect(0.0, 0.0, MAX_UNCHECKED_SIZE, MAX_UNCHECKED_SIZE),
            ),
        ];
        for (case, own_screen, saved, expected) in cases {
            let mut screens = vec![Screen {
                id: Some("primary".into()),
                usable: Some(rect(0.0, 25.0, 1440.0, 875.0)),
            }];
            if let Some(usable) = own_screen {
                screens.push(Screen {
                    id: Some("own".into()),
                    usable,
                });
            }
            assert_eq!(
                placement("own", saved).fit(&screens, 0, MIN_SIZE),
                Some((screens.len() - 1, expected)),
                "{case}"
            );
        }
    }

    #[test]
    fn only_changes_by_the_user_replace_the_saved_placement() {
        // Saved on a monitor that is gone, so Shale opened it smaller on the laptop.
        let saved = placement("monitor", rect(1500.0, 40.0, 2400.0, 1300.0));
        let opened = rect(0.0, 25.0, 1440.0, 875.0);
        for (case, now, expected) in [
            ("untouched", placement("laptop", opened), saved.clone()),
            (
                "maximized",
                WindowPlacement {
                    mode: WindowMode::Maximized,
                    ..placement("laptop", opened)
                },
                WindowPlacement {
                    mode: WindowMode::Maximized,
                    ..saved.clone()
                },
            ),
            (
                "moved",
                placement("laptop", rect(60.0, 80.0, 1440.0, 875.0)),
                placement("laptop", rect(60.0, 80.0, 2400.0, 1300.0)),
            ),
            (
                "moved to the same place on another screen",
                placement("projector", opened),
                placement("projector", rect(0.0, 25.0, 2400.0, 1300.0)),
            ),
            (
                "resized",
                placement("laptop", rect(0.0, 25.0, 1000.0, 700.0)),
                placement("laptop", rect(0.0, 25.0, 1000.0, 700.0)),
            ),
        ] {
            let window = ReopenedWindow::new(saved.clone(), opened, Some("laptop".into()))
                .expect("usable bounds");
            assert_eq!(window.chosen_by_user(now), expected, "{case}");
        }
    }

    #[test]
    fn returning_to_the_opened_size_is_a_choice_of_the_user() {
        let saved = placement("monitor", rect(1500.0, 40.0, 2400.0, 1300.0));
        let opened = placement("laptop", rect(0.0, 25.0, 1440.0, 875.0));
        let mut window = ReopenedWindow::new(saved, opened.normal_bounds, opened.screen_id.clone())
            .expect("usable bounds");
        window.settle(&placement("laptop", rect(0.0, 25.0, 1000.0, 700.0)));
        assert_eq!(window.chosen_by_user(opened.clone()), opened);
    }

    #[test]
    fn untouched_x11_window_does_not_drift_over_many_launches() {
        // GPUI adds 2 device pixels and rounds to them.
        for scale in [1.0_f32, 1.25, 1.5, 2.0] {
            let start = placement("monitor", rect(1500.0, 40.0, 1000.0, 700.0));
            let mut saved = start.clone();
            for _ in 0..50 {
                let (_, opened) = saved.fit(&screens(), 0, MIN_SIZE).expect("a screen exists");
                let shown = ScreenRect {
                    x: ((opened.x * scale).round() + 2.0) / scale,
                    ..opened
                };
                let mut window = ReopenedWindow::new(saved, opened, Some("monitor".into()))
                    .expect("usable bounds");
                let current = placement("monitor", shown);
                window.settle(&current);
                saved = window.chosen_by_user(current);
            }
            assert_eq!(saved, start, "scale {scale}");
        }
    }

    #[test]
    fn nothing_is_restored_without_a_screen_or_usable_bounds() {
        let good = rect(0.0, 0.0, 1000.0, 700.0);
        assert_eq!(placement("laptop", good).fit(&[], 0, MIN_SIZE), None);
        for bad in [
            rect(f32::NAN, 0.0, 1000.0, 700.0),
            rect(0.0, 0.0, f32::INFINITY, 700.0),
            rect(0.0, 0.0, 0.0, 700.0),
        ] {
            assert_eq!(placement("laptop", bad).fit(&screens(), 0, MIN_SIZE), None);
        }
    }

    #[test]
    fn session_round_trips_and_an_empty_one_loads() {
        for last_chat in [
            LastChat::Unknown,
            LastChat::NewChat,
            LastChat::Open(ConversationId::new()),
        ] {
            let session = SessionState {
                window: Some(WindowPlacement {
                    mode: WindowMode::FullScreen,
                    ..placement("monitor", rect(1500.5, 40.0, 1000.0, 700.0))
                }),
                last_chat,
            };
            let json = serde_json::to_string(&session).expect("serialize");
            assert_eq!(
                serde_json::from_str::<SessionState>(&json).expect("deserialize"),
                session
            );
        }
        assert_eq!(
            serde_json::from_str::<SessionState>("{}").expect("deserialize"),
            SessionState::default()
        );
    }
}
