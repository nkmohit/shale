//! Tells the user about work they are not looking at: marks, the notice that leads to it, and
//! optional system notifications.
//!
//! Every window receives every engine event. Each keeps its own marks, but only one window, the
//! one in front or the one used last, shows a notice or posts a system notification. Everything
//! runs in response to an event, a frame or a click; there is no timer and no animation.

use std::collections::HashSet;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, Context, ElementId, Entity, Global, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, SystemNotification, WeakEntity, Window, WindowId,
    div,
};
use shale_core::AppCommand;

use crate::activity::{ActivityEvent, ActivityMark, ActivitySource};
use crate::state::AppMode;
use crate::theme::{ShalePalette, text_tooltip};
use crate::views::{LastActiveWindow, ShaleRootView};

/// The workspace windows, and the system notifications they posted. Quick Ask windows are left
/// out: they show no conversations and no toasts.
#[derive(Default)]
struct Workspaces {
    views: Vec<(AnyWindowHandle, WeakEntity<ShaleRootView>)>,
    posted: HashSet<ActivitySource>,
    /// What a clicked notification is about, until a window has the list of conversations. On
    /// macOS notifications outlive the app, and a click on one starts it.
    requested: Option<RequestedActivity>,
}

struct RequestedActivity {
    source: ActivitySource,
    /// The window that the click brought to the front. `None` if there was no window yet.
    window: Option<WindowId>,
}

impl Global for Workspaces {}

/// Open workspace windows, oldest first. A closed window can leave its view alive for a while.
fn open_workspaces(cx: &App) -> Vec<(AnyWindowHandle, Entity<ShaleRootView>)> {
    let Some(workspaces) = cx.try_global::<Workspaces>() else {
        return Vec::new();
    };
    let open_windows = cx.windows();
    workspaces
        .views
        .iter()
        .filter(|(window, _)| {
            open_windows
                .iter()
                .any(|open| open.window_id() == window.window_id())
        })
        .filter_map(|(window, view)| Some((*window, view.upgrade()?)))
        .collect()
}

/// The workspace window in front, or while there is none, the one used last.
fn front_workspace(cx: &App) -> Option<(AnyWindowHandle, Entity<ShaleRootView>)> {
    let workspaces = open_workspaces(cx);
    let front = cx.active_window().map(|window| window.window_id());
    let last = cx.try_global::<LastActiveWindow>().map(|last| last.0);
    [front, last]
        .into_iter()
        .flatten()
        .find_map(|id| workspaces.iter().find(|(w, _)| w.window_id() == id))
        .or_else(|| workspaces.first())
        .cloned()
}

/// Withdraws the system notification about `source`, if one was posted.
fn withdraw_system_notification(source: ActivitySource, cx: &mut App) {
    let was_posted = cx
        .try_global::<Workspaces>()
        .is_some_and(|workspaces| workspaces.posted.contains(&source));
    if was_posted {
        cx.global_mut::<Workspaces>().posted.remove(&source);
        cx.dismiss_system_notification(&source.notification_tag())
            .detach();
    }
}

/// Makes a click on a system notification open what it is about. It never decides on a tool.
///
/// Call once at startup, after `gpui_kit::init`, whose own handler this replaces.
pub fn register_system_notification_responses(cx: &mut App) {
    cx.on_system_notification_response(|response, cx| {
        let Some(source) = ActivitySource::from_notification_tag(&response.tag) else {
            return;
        };
        withdraw_system_notification(source, cx);
        // An Arena run may be known to one window only, a chat is best shown where it is open.
        let is_target = |view: &Entity<ShaleRootView>| {
            let state = &view.read(cx).state;
            match source {
                ActivitySource::Arena => state.has_mark(source),
                ActivitySource::Conversation(_) => state.shown_source() == Some(source),
            }
        };
        let front = front_workspace(cx);
        let target = front
            .clone()
            .filter(|(_, view)| is_target(view))
            .or_else(|| {
                open_workspaces(cx)
                    .into_iter()
                    .find(|(_, view)| is_target(view))
            })
            .or(front);
        if let Some((window, view)) = target {
            cx.activate(true);
            show_in_window(window, &view, source, cx);
        } else if cx.windows().is_empty() {
            // The click started the app, and its first window is still to come.
            cx.default_global::<Workspaces>().requested = Some(RequestedActivity {
                source,
                window: None,
            });
        }
    });
}

fn show_in_window(
    window: AnyWindowHandle,
    view: &Entity<ShaleRootView>,
    source: ActivitySource,
    cx: &mut App,
) {
    let shown = window.update(cx, |_, window, cx| {
        window.activate_window();
        view.update(cx, |view, cx| view.show_activity(source, window, cx));
    });
    if let Err(err) = shown {
        tracing::warn!(error = %err, "could not open the window of a notification");
    }
}

impl ActivityMark {
    /// Each mark has its own shape, so that it can be told apart without its color.
    fn icon(self) -> IconName {
        match self {
            Self::New => IconName::Bell,
            Self::Failed => IconName::CircleAlert,
            Self::Running => IconName::LoaderCircle,
            Self::NeedsApproval => IconName::TriangleAlert,
        }
    }

    fn color(self, p: ShalePalette) -> Hsla {
        match self {
            Self::New | Self::Running => p.primary,
            Self::Failed => p.danger,
            Self::NeedsApproval => p.warning,
        }
    }

    /// The still icon for this mark, named `label` for screen readers and in its tooltip.
    pub(crate) fn render(
        self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        p: ShalePalette,
    ) -> AnyElement {
        let label = label.into();
        div()
            .id(id)
            .test_support()
            .role(Role::Image)
            .aria_label(label.clone())
            .tooltip(text_tooltip(label))
            .flex_shrink_0()
            .child(Icon::new(self.icon()).xsmall().text_color(self.color(p)))
            .into_any_element()
    }
}

impl ShaleRootView {
    /// Makes this window known to the others and takes over what they know is going on.
    pub(crate) fn join_workspaces(&mut self, cx: &mut Context<Self>) {
        if self.state.standalone_quick_ask {
            return;
        }
        if let Some((_, other)) = open_workspaces(cx).first() {
            let known = &other.read(cx).state.activity;
            self.state.activity.copy_conversations(known);
        }
        let this = (self.window_handle, cx.weak_entity());
        let workspaces = cx.default_global::<Workspaces>();
        workspaces
            .views
            .retain(|(_, view)| view.upgrade().is_some());
        workspaces.views.push(this);
    }

    fn other_workspaces(&self, cx: &Context<Self>) -> Vec<(AnyWindowHandle, Entity<Self>)> {
        let mut workspaces = open_workspaces(cx);
        workspaces.retain(|(_, view)| view.entity_id() != cx.entity_id());
        workspaces
    }

    /// Other windows for which `source` means the same as for this one. Conversations are shared,
    /// but two windows may hold different Arena runs.
    fn workspaces_sharing(
        &self,
        source: ActivitySource,
        cx: &Context<Self>,
    ) -> Vec<(AnyWindowHandle, Entity<Self>)> {
        let mut workspaces = self.other_workspaces(cx);
        if source == ActivitySource::Arena {
            let run = self.state.arena_session.as_ref().map(|run| run.id);
            workspaces.retain(|(_, view)| {
                view.read(cx).state.arena_session.as_ref().map(|r| r.id) == run
            });
        }
        workspaces
    }

    /// Replaces this window's marks after it missed engine events.
    pub fn recover_activity(&mut self, cx: &mut Context<Self>) {
        match self.other_workspaces(cx).first() {
            Some((_, other)) => {
                let known = &other.read(cx).state.activity;
                self.state.activity.copy_conversations(known);
            }
            None => self.state.activity.forget_running(),
        }
        cx.notify();
    }

    /// Removes the marks of what the user is looking at, in every window. Called for each frame,
    /// so it covers every way to get to a conversation or the Arena.
    pub(crate) fn settle_watched_activity(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.state.watched_source() else {
            return;
        };
        self.state.mark_seen(source);
        for (_, other) in self.workspaces_sharing(source, cx) {
            if other.read(cx).state.has_unseen(source) {
                other.update(cx, |view, cx| {
                    view.state.mark_seen(source);
                    cx.notify();
                });
            }
        }
        self.withdraw_settled_notifications(cx);
    }

    /// Tells the user about `event`, unless they are looking at it.
    pub(crate) fn report_activity(
        &mut self,
        event: ActivityEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let source = event.source();
        let sharing = self.workspaces_sharing(source, cx);
        let is_watched = self.state.watched_source() == Some(source)
            || sharing
                .iter()
                .any(|(_, other)| other.read(cx).state.watched_source() == Some(source));
        if is_watched {
            self.state.mark_seen(source);
            return;
        }
        // One window speaks for all that know about it: the front one, or if that has another
        // Arena run, the first that has this one.
        let this = cx.entity();
        let Some((_, front)) = front_workspace(cx) else {
            return;
        };
        let speaker = if front == this || sharing.iter().any(|(_, view)| *view == front) {
            Some(front)
        } else {
            open_workspaces(cx)
                .into_iter()
                .map(|(_, view)| view)
                .find(|view| *view == this || sharing.iter().any(|(_, other)| other == view))
        };
        if speaker != Some(this) {
            return;
        }
        // What this window shows needs no toast: the user sees it when they return.
        if self.state.shown_source() != Some(source) {
            // No other window shows this notice, so none can announce it.
            let announced_elsewhere =
                std::mem::replace(&mut self.state.toasts_announced_elsewhere, false);
            self.state.push_activity_notice(event);
            self.state.toasts_announced_elsewhere = announced_elsewhere;
        }
        // No active window means that another application is in front.
        if self.state.system_notifications && cx.active_window().is_none() {
            let (title, body) = event.system_text();
            cx.default_global::<Workspaces>().posted.insert(source);
            cx.show_system_notification(SystemNotification {
                tag: source.notification_tag().into(),
                title: title.into(),
                body: body.into(),
                actions: Vec::new(),
            });
            window.request_attention();
        }
    }

    /// Withdraws system notifications that no longer apply in any window: the user looked at the
    /// chat, or its tool was cancelled.
    pub(crate) fn withdraw_settled_notifications(&self, cx: &mut Context<Self>) {
        let posted: Vec<ActivitySource> = match cx.try_global::<Workspaces>() {
            Some(workspaces) if !workspaces.posted.is_empty() => {
                workspaces.posted.iter().copied().collect()
            }
            _ => return,
        };
        let others = self.other_workspaces(cx);
        let watched = self.state.watched_source();
        for source in posted {
            let is_marked = self.state.has_mark(source)
                || others
                    .iter()
                    .any(|(_, other)| other.read(cx).state.has_mark(source));
            // A waiting tool stays marked, but once its chat is on screen the user knows.
            if !is_marked || (watched == Some(source) && source != ActivitySource::Arena) {
                withdraw_system_notification(source, cx);
            }
        }
    }

    /// Opens what a notice is about, in the window that already shows it if there is one.
    pub(crate) fn open_from_notice(
        &mut self,
        source: ActivitySource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.shown_source() != Some(source) {
            let elsewhere = self
                .workspaces_sharing(source, cx)
                .into_iter()
                .find(|(_, other)| other.read(cx).state.shown_source() == Some(source));
            if let Some((other_window, other)) = elsewhere {
                show_in_window(other_window, &other, source, cx);
                self.state.mark_seen(source);
                cx.notify();
                return;
            }
        }
        self.show_activity(source, window, cx);
    }

    /// Opens what a notification from an earlier session is about, once the conversations are
    /// loaded.
    pub(crate) fn open_requested_activity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.conversations_loaded || self.state.standalone_quick_ask {
            return;
        }
        let Some(requested) = cx
            .try_global::<Workspaces>()
            .and_then(|workspaces| workspaces.requested.as_ref())
        else {
            return;
        };
        // Another window may only take over if the one that the user sees was closed.
        let this_window = window.window_handle().window_id();
        let belongs_to_other_window = requested.window.is_some_and(|wanted| {
            wanted != this_window && cx.windows().iter().any(|open| open.window_id() == wanted)
        });
        if belongs_to_other_window {
            return;
        }
        if let Some(requested) = cx.global_mut::<Workspaces>().requested.take() {
            self.show_activity(requested.source, window, cx);
        }
    }

    /// Shows `source` in this window, and for a waiting tool scrolls to its approval card. The
    /// decision stays with the buttons on that card.
    fn show_activity(
        &mut self,
        source: ActivitySource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match source {
            ActivitySource::Arena => self.set_mode(AppMode::Arena, window, cx),
            ActivitySource::Conversation(id) => {
                let is_known = self.state.conversations.iter().any(|c| c.id == id);
                let is_open = self.state.active_conversation_id() == Some(id);
                if !is_known && !is_open {
                    // Deleted since the notification was posted, unless the app has just started
                    // and does not know its conversations yet.
                    if !self.state.conversations_loaded {
                        cx.default_global::<Workspaces>().requested = Some(RequestedActivity {
                            source,
                            window: Some(window.window_handle().window_id()),
                        });
                    }
                    return;
                }
                self.set_mode(AppMode::Chat, window, cx);
                let message_id = self.state.waiting_approval_message(id);
                if is_open {
                    if let Some(row) = message_id.and_then(|m| self.state.active_row_index(m)) {
                        self.scroller.update(cx, |s, cx| s.scroll_to_item(row, cx));
                    }
                } else {
                    self.state.highlighted_message_id = None;
                    self.state.pending_scroll_message_id = message_id;
                    self.state.pending_scroll_may_switch_branch = message_id.is_some();
                    self.state.pending_create_request_id = None;
                    self.emit_command(AppCommand::SelectConversation {
                        conversation_id: id,
                    });
                }
            }
        }
        self.state.mark_seen(source);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Summary of all marks for the collapsed sidebar, which has no rows to put them on. Opens
    /// the sidebar.
    pub(crate) fn render_rail_activity(&self, cx: &mut Context<Self>) -> Option<Button> {
        let counts = self.state.mark_counts();
        let (most_urgent, _) = *counts.first()?;
        let label: Vec<String> = counts
            .iter()
            .map(|(mark, count)| format!("{}: {count}", mark.label()))
            .collect();
        let label = label.join(", ");
        let p = ShalePalette::from_app(cx);
        Some(
            Button::new("rail-activity")
                .ghost()
                .xsmall()
                .icon(Icon::new(most_urgent.icon()).text_color(most_urgent.color(p)))
                .accessibility_label(format!("{label}. Show sidebar"))
                .tooltip(label)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.state.sidebar_collapsed = false;
                    this.persist_preferences();
                    cx.notify();
                })),
        )
    }
}
