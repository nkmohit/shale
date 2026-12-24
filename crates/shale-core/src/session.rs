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
    pub usable: ScreenRect,
}

impl WindowPlacement {
    /// Returns the index in `screens` to open on, and bounds that lie entirely
    /// inside that screen.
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
        let usable = screens.get(index)?.usable;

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
                usable: rect(0.0, 25.0, 1440.0, 875.0),
            },
            Screen {
                id: Some("monitor".into()),
                usable: rect(1440.0, 0.0, 2560.0, 1400.0),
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
