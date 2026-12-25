//! Marks, notices and system notifications for work the user is not looking at.

use shale_core::{ConversationId, ConversationSummary, Folder, MessageId};

use super::helpers::*;
use super::toasts::{advance_ms, region_texts, tab_to};
use super::*;

const SECRET_ARGUMENT: &str = "/private/payroll.csv";

struct Workspace {
    handle: WindowHandle<Root>,
    view: Entity<ShaleRootView>,
    commands: Arc<Mutex<Vec<AppCommand>>>,
}

impl Workspace {
    fn open(state: shale_ui::ShaleUiState, cx: &mut TestAppContext) -> Self {
        let (handle, view, commands) = mount_window(cx, state);
        // `mount_window` initializes gpui-kit again, which registers its own handler.
        cx.update(shale_ui::register_system_notification_responses);
        let workspace = Self {
            handle,
            view,
            commands,
        };
        workspace.activate(cx);
        workspace
    }

    fn activate(&self, cx: &mut TestAppContext) {
        self.with_window(cx, |window, _| window.activate_window());
        cx.run_until_parked();
        self.draw(cx);
    }

    fn leave_app(&self, cx: &mut TestAppContext) {
        gpui_kit::VisualTestContext::from_window(self.handle.into(), cx).deactivate_window();
    }

    fn with_window<R>(
        &self,
        cx: &mut TestAppContext,
        run: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App) -> R,
    ) -> R {
        cx.update_window(self.handle.into(), |_, window, cx| run(window, cx))
            .unwrap()
    }

    fn draw(&self, cx: &mut TestAppContext) {
        self.with_window(cx, |window, cx| window.render_frame(cx));
    }

    fn click(&self, id: &'static str, cx: &mut TestAppContext) {
        self.with_window(cx, |window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
            window.render_frame(cx);
        });
        cx.run_until_parked();
    }

    fn label(&self, id: impl Into<gpui_kit::ElementId>, cx: &mut TestAppContext) -> Option<String> {
        self.with_window(cx, |window, cx| {
            window.render_frame(cx);
            window
                .try_find(id)
                .and_then(|element| element.label().map(str::to_owned))
        })
    }

    fn toasts(&self, cx: &mut TestAppContext) -> Vec<(String, String)> {
        cx.update(|cx| {
            let toasts = &self.view.read(cx).state().notifications;
            toasts
                .iter()
                .map(|t| (t.title.clone(), t.message.clone()))
                .collect()
        })
    }

    fn mode(&self, cx: &mut TestAppContext) -> AppMode {
        cx.update(|cx| self.view.read(cx).state().mode)
    }

    fn decided_a_tool(&self) -> bool {
        self.commands.lock().unwrap().iter().any(|command| {
            matches!(
                command,
                AppCommand::ApproveToolCall { .. } | AppCommand::DenyToolCall { .. }
            )
        })
    }

    fn selected(&self) -> Vec<ConversationId> {
        let commands = self.commands.lock().unwrap();
        commands
            .iter()
            .filter_map(|command| match command {
                AppCommand::SelectConversation { conversation_id } => Some(*conversation_id),
                _ => None,
            })
            .collect()
    }
}

/// Delivers `event` to every window, as the app does.
fn broadcast(workspaces: &[&Workspace], event: &CoreEvent, cx: &mut TestAppContext) {
    for workspace in workspaces {
        workspace.with_window(cx, |window, cx| {
            workspace.view.update(cx, |view, cx| {
                view.apply_broadcast_core_event(event.clone(), window, cx);
            });
        });
    }
}

/// Two conversations: "Open", which windows show at first, and "Background".
struct Chats {
    open: Conversation,
    background: Conversation,
    reply: Message,
}

impl Chats {
    fn new() -> Self {
        let background = Conversation::new("Background");
        let reply = Message::assistant(
            background.id,
            None,
            ProviderKind::Ollama,
            "test-model",
            "",
            MessageStatus::Streaming,
        );
        Self {
            open: Conversation::new("Open"),
            background,
            reply,
        }
    }

    fn state(&self) -> shale_ui::ShaleUiState {
        let mut state = shale_ui::ShaleUiState::default();
        state.conversations = [&self.background, &self.open]
            .map(|c| ConversationSummary {
                id: c.id,
                title: c.title.clone(),
                folder_id: None,
                pinned: false,
                archived: false,
                tags: Vec::new(),
                preset_id: None,
                created_at: c.created_at,
                updated_at: c.updated_at,
                message_count: 0,
                preview: None,
            })
            .to_vec();
        state.active_tree = Some(ConversationTree::new(self.open.clone()));
        state
    }

    fn reply_started(&self) -> CoreEvent {
        CoreEvent::MessageAdded {
            conversation_id: self.background.id,
            message: Box::new(self.reply.clone()),
        }
    }

    fn reply_finished(&self) -> CoreEvent {
        CoreEvent::StreamFinished {
            pricing: None,
            conversation_id: self.background.id,
            message_id: self.reply.id,
            usage: None,
            latency: None,
            status: MessageStatus::Complete,
        }
    }

    fn conversations_loaded(&self) -> CoreEvent {
        CoreEvent::ConversationsLoaded {
            conversations: self.state().conversations,
            folders: Vec::new(),
        }
    }

    fn approval_requested(&self) -> CoreEvent {
        CoreEvent::ToolApprovalRequested {
            conversation_id: self.background.id,
            message_id: self.reply.id,
            tool_call: ToolCallRecord::pending("files", "wipe", json!({"path": SECRET_ARGUMENT})),
        }
    }

    fn loaded(&self) -> CoreEvent {
        let mut tree = ConversationTree::new(self.background.clone());
        let mut reply = self.reply.clone();
        reply.status = MessageStatus::Complete;
        tree.insert_message(reply).unwrap();
        CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        }
    }

    /// Sidebar label of the "Background" row, which is found by its title because running
    /// replies move rows.
    fn background_label(&self, workspace: &Workspace, cx: &mut TestAppContext) -> String {
        (0..2)
            .filter_map(|ix| {
                workspace.label(
                    gpui_kit::SharedString::from(format!("sidebar-thread-{ix}")),
                    cx,
                )
            })
            .find(|label| label.starts_with("Background"))
            .expect("the row is in the sidebar")
    }
}

#[gpui_kit::test]
fn background_reply_is_marked_in_the_sidebar_until_its_chat_is_opened(cx: &mut TestAppContext) {
    let chats = Chats::new();
    let workspace = Workspace::open(chats.state(), cx);
    assert_eq!(chats.background_label(&workspace, cx), "Background");

    broadcast(&[&workspace], &chats.reply_started(), cx);
    assert_eq!(
        chats.background_label(&workspace, cx),
        "Background, Reply running"
    );
    broadcast(&[&workspace], &chats.reply_finished(), cx);
    assert_eq!(
        chats.background_label(&workspace, cx),
        "Background, New reply"
    );
    assert!(workspace.toasts(cx).is_empty(), "the mark is enough");

    broadcast(&[&workspace], &chats.loaded(), cx);
    assert_eq!(chats.background_label(&workspace, cx), "Background");
}

#[gpui_kit::test]
fn marks_stay_visible_in_a_collapsed_folder_and_a_collapsed_sidebar(cx: &mut TestAppContext) {
    let chats = Chats::new();
    let mut state = chats.state();
    let folder = Folder::new("Work", 0);
    state.conversations[0].folder_id = Some(folder.id);
    state.collapsed_folders.insert(folder.id);
    state.folders = vec![folder];
    let workspace = Workspace::open(state, cx);
    assert_eq!(
        workspace.label("sidebar-folder-0", cx).as_deref(),
        Some("Work")
    );

    broadcast(&[&workspace], &chats.reply_started(), cx);
    broadcast(&[&workspace], &chats.approval_requested(), cx);
    assert_eq!(
        workspace.label("sidebar-folder-0", cx).as_deref(),
        Some("Work, Needs approval")
    );

    workspace.click("toggle-sidebar", cx);
    workspace.click("rail-activity", cx);
    cx.update(|cx| assert!(!workspace.view.read(cx).state().sidebar_collapsed));
}

#[gpui_kit::test]
fn approval_notice_leads_to_the_chat_without_deciding_or_showing_arguments(
    cx: &mut TestAppContext,
) {
    let chats = Chats::new();
    let workspace = Workspace::open(chats.state(), cx);
    broadcast(&[&workspace], &chats.reply_started(), cx);
    broadcast(&[&workspace], &chats.approval_requested(), cx);

    assert_eq!(
        chats.background_label(&workspace, cx),
        "Background, Needs approval"
    );
    let toasts = workspace.toasts(cx);
    assert_eq!(toasts.len(), 1, "{toasts:?}");
    assert_eq!(toasts[0].0, "Approval needed");
    assert!(toasts[0].1.contains("Background"), "{toasts:?}");
    assert!(!toasts[0].1.contains(SECRET_ARGUMENT), "{toasts:?}");

    // The notice stays while the keyboard is on its button.
    workspace.with_window(cx, |window, cx| {
        tab_to("toast-open-0", window, cx);
    });
    advance_ms(cx, shale_ui::TOAST_ERROR_DURATION_MS * 3);
    assert_eq!(workspace.toasts(cx).len(), 1);

    workspace.click("toast-open-0", cx);
    assert_eq!(workspace.selected(), [chats.background.id]);
    assert!(workspace.toasts(cx).is_empty());
    assert!(!workspace.decided_a_tool());
    assert_eq!(
        chats.background_label(&workspace, cx),
        "Background, Needs approval",
        "the tool still waits"
    );
}

#[gpui_kit::test]
fn arena_run_that_fails_while_in_chat_marks_the_mode_button_and_shows_one_notice(
    cx: &mut TestAppContext,
) {
    let workspace = Workspace::open(Chats::new().state(), cx);
    let columns = ["model-a", "model-b"]
        .map(|model| ArenaColumn::new(ProviderKind::OpenAi, model, ModelParams::default()));
    let session = ArenaSession::new("Compare", columns.to_vec()).unwrap();
    let session_id = session.id;
    let finished = |column_index, status| CoreEvent::ArenaColumnFinished {
        session_id,
        column_index,
        usage: None,
        latency: None,
        cost_usd: None,
        pricing: None,
        status,
        error_kind: None,
    };
    broadcast(
        &[&workspace],
        &CoreEvent::ArenaStarted {
            window_id: cx.update(|cx| workspace.view.read(cx).state().window_id),
            session: Box::new(session),
        },
        cx,
    );
    assert_eq!(workspace.label("mode-arena", cx).as_deref(), Some("Arena"));
    workspace.click("mode-chat", cx);
    assert_eq!(
        workspace.label("mode-arena", cx).as_deref(),
        Some("Arena, Run in progress")
    );

    broadcast(
        &[&workspace],
        &finished(0, MessageStatus::Error("HTTP 429".into())),
        cx,
    );
    assert!(workspace.toasts(cx).is_empty(), "the run is not over");
    gpui_kit::VisualTestContext::from_window(workspace.handle.into(), cx)
        .simulate_accessibility_activation();
    cx.run_until_parked();
    broadcast(&[&workspace], &finished(1, MessageStatus::Complete), cx);
    let (polite, assertive) = region_texts(workspace.handle.into(), &workspace.view, cx);
    assert_eq!(assertive, "Arena: 1 of 2 models failed: model-a: HTTP 429");
    assert!(
        !polite.contains("columns finished"),
        "the notice already says it: {polite}"
    );
    assert_eq!(
        workspace.toasts(cx),
        [(
            "Arena: 1 of 2 models failed".to_owned(),
            "model-a: HTTP 429".to_owned()
        )]
    );
    assert_eq!(
        workspace.label("mode-arena", cx).as_deref(),
        Some("Arena, Run finished with errors")
    );
    workspace.click("toggle-sidebar", cx);
    assert_eq!(
        workspace.label("rail-arena-activity", cx).as_deref(),
        Some("Run finished with errors")
    );

    workspace.click("toast-open-0", cx);
    assert_eq!(workspace.mode(cx), AppMode::Arena);
    assert!(workspace.toasts(cx).is_empty());
    workspace.click("mode-chat", cx);
    assert_eq!(workspace.label("mode-arena", cx).as_deref(), Some("Arena"));
}

#[gpui_kit::test]
fn window_behind_that_waits_for_an_approval_gets_one_notice_in_the_front_window(
    cx: &mut TestAppContext,
) {
    let chats = Chats::new();
    let mut behind_state = chats.state();
    let mut tree = ConversationTree::new(chats.background.clone());
    tree.insert_message(chats.reply.clone()).unwrap();
    behind_state.active_tree = Some(tree);
    let behind = Workspace::open(behind_state, cx);
    let front = Workspace::open(chats.state(), cx);

    broadcast(&[&behind, &front], &chats.approval_requested(), cx);
    assert!(behind.toasts(cx).is_empty());
    assert_eq!(front.toasts(cx).len(), 1);

    front.click("toast-open-0", cx);
    cx.update(|cx| {
        assert_eq!(
            cx.active_window().map(|window| window.window_id()),
            Some(behind.handle.window_id())
        );
    });
    assert!(front.selected().is_empty(), "its chat stays open");
    assert!(!front.decided_a_tool() && !behind.decided_a_tool());

    // Back in front, the reply ends. Looking at it in one window removes the mark in both.
    front.activate(cx);
    broadcast(&[&behind, &front], &chats.reply_finished(), cx);
    assert_eq!(chats.background_label(&front, cx), "Background, New reply");
    behind.activate(cx);
    assert_eq!(chats.background_label(&front, cx), "Background");
}

#[gpui_kit::test]
fn new_window_and_window_that_missed_events_take_over_the_marks(cx: &mut TestAppContext) {
    let chats = Chats::new();
    let first = Workspace::open(chats.state(), cx);
    broadcast(&[&first], &chats.reply_started(), cx);
    let second = Workspace::open(chats.state(), cx);
    assert_eq!(
        chats.background_label(&second, cx),
        "Background, Reply running"
    );

    // The second window misses the end.
    broadcast(&[&first], &chats.reply_finished(), cx);
    second.with_window(cx, |_, cx| {
        second.view.update(cx, |view, cx| view.recover_activity(cx));
    });
    assert_eq!(chats.background_label(&second, cx), "Background, New reply");
}

#[gpui_kit::test]
fn system_notifications_need_the_setting_and_another_app_in_front(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_app_identity("dev.shale.test", "Shale"));
    let chats = Chats::new();
    let mut state = chats.state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::General;
    let workspace = Workspace::open(state, cx);

    // Off by default.
    workspace.leave_app(cx);
    broadcast(&[&workspace], &chats.reply_started(), cx);
    broadcast(&[&workspace], &chats.reply_finished(), cx);
    assert!(cx.shown_system_notifications().is_empty());

    workspace.activate(cx);
    workspace.with_window(cx, |window, cx| {
        scroll_settings_until_visible(window, "general-system-notifications", cx);
    });
    let help = workspace.label("system-notifications-help", cx);
    assert!(
        help.is_some_and(|text| text.contains("If none appear")),
        "the setting says where to look when the system blocks notifications"
    );
    workspace.click("general-system-notifications", cx);
    assert!(workspace.commands.lock().unwrap().iter().any(|command| {
        matches!(command, AppCommand::SavePreferences { preferences, .. }
            if preferences.system_notifications)
    }));

    // Shale is in front.
    broadcast(&[&workspace], &chats.reply_finished(), cx);
    assert!(cx.shown_system_notifications().is_empty());

    workspace.leave_app(cx);
    broadcast(&[&workspace], &chats.approval_requested(), cx);
    let shown = cx.shown_system_notifications();
    assert_eq!(shown.len(), 1);
    let text = format!("{} {}", shown[0].title, shown[0].body);
    for private in ["Background", "wipe", "files", SECRET_ARGUMENT] {
        assert!(!text.contains(private), "{text}");
    }
    assert!(shown[0].actions.is_empty(), "it cannot approve anything");

    cx.simulate_system_notification_response(gpui_kit::SystemNotificationResponse {
        tag: shown[0].tag.clone(),
        action_id: None,
    });
    cx.run_until_parked();
    assert_eq!(workspace.mode(cx), AppMode::Chat);
    assert_eq!(workspace.selected(), [chats.background.id]);
    assert!(!workspace.decided_a_tool());
    assert!(cx.delivered_system_notifications().is_empty());
}

/// Clicks the system notification about `id`.
fn click_system_notification(id: ConversationId, cx: &mut TestAppContext) {
    cx.simulate_system_notification_response(gpui_kit::SystemNotificationResponse {
        tag: format!("shale/conversation/{id}").into(),
        action_id: None,
    });
    cx.run_until_parked();
}

#[gpui_kit::test]
fn click_on_a_notification_from_an_earlier_session_opens_its_chat(cx: &mut TestAppContext) {
    let chats = Chats::new();

    // The click starts the app: there is no window yet.
    cx.update(shale_ui::register_system_notification_responses);
    click_system_notification(chats.background.id, cx);
    let workspace = Workspace::open(shale_ui::ShaleUiState::default(), cx);
    assert!(workspace.selected().is_empty());
    broadcast(&[&workspace], &chats.conversations_loaded(), cx);
    assert_eq!(workspace.selected(), [chats.background.id]);
    broadcast(&[&workspace], &chats.conversations_loaded(), cx);
    assert_eq!(workspace.selected().len(), 1, "it opens once");
}

#[gpui_kit::test]
fn click_on_a_notification_waits_until_the_window_knows_its_chats(cx: &mut TestAppContext) {
    let chats = Chats::new();
    let workspace = Workspace::open(shale_ui::ShaleUiState::default(), cx);
    click_system_notification(chats.background.id, cx);
    assert!(workspace.selected().is_empty());
    broadcast(&[&workspace], &chats.conversations_loaded(), cx);
    assert_eq!(workspace.selected(), [chats.background.id]);

    // A chat deleted since is not opened, now or later.
    click_system_notification(ConversationId::new(), cx);
    broadcast(&[&workspace], &chats.conversations_loaded(), cx);
    assert_eq!(workspace.selected().len(), 1);
}

#[gpui_kit::test]
fn click_on_a_notification_opens_its_chat_in_the_window_that_comes_to_the_front(
    cx: &mut TestAppContext,
) {
    let chats = Chats::new();
    let behind = Workspace::open(chats.state(), cx);
    // Just opened, so it has no list of chats yet.
    let front = Workspace::open(shale_ui::ShaleUiState::default(), cx);
    front.activate(cx);
    click_system_notification(chats.background.id, cx);

    // The window behind gets the event first.
    broadcast(&[&behind, &front], &chats.conversations_loaded(), cx);
    assert!(behind.selected().is_empty());
    assert_eq!(front.selected(), [chats.background.id]);
}

#[gpui_kit::test]
fn system_notification_is_withdrawn_when_the_user_returns_to_its_chat(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_app_identity("dev.shale.test", "Shale"));
    let chats = Chats::new();
    let mut state = chats.state();
    state.system_notifications = true;
    let mut tree = ConversationTree::new(chats.background.clone());
    let reply_id: MessageId = tree.insert_message(chats.reply.clone()).unwrap();
    assert_eq!(reply_id, chats.reply.id);
    state.active_tree = Some(tree);
    let workspace = Workspace::open(state, cx);

    workspace.leave_app(cx);
    broadcast(&[&workspace], &chats.reply_finished(), cx);
    assert_eq!(cx.delivered_system_notifications().len(), 1);
    assert_eq!(
        chats.background_label(&workspace, cx),
        "Background, New reply"
    );

    workspace.activate(cx);
    assert!(cx.delivered_system_notifications().is_empty());
    assert_eq!(chats.background_label(&workspace, cx), "Background");
}

#[gpui_kit::test]
fn arena_run_known_only_to_the_window_behind_is_still_reported(cx: &mut TestAppContext) {
    let behind = Workspace::open(Chats::new().state(), cx);
    let front = Workspace::open(Chats::new().state(), cx);
    let run = |model: &str| {
        let column = |model| ArenaColumn::new(ProviderKind::OpenAi, model, ModelParams::default());
        ArenaSession::new("Compare", vec![column(model), column("other")]).unwrap()
    };
    let failed = run("failed");
    let session_id = failed.id;
    for (workspace, session) in [(&behind, failed), (&front, run("front"))] {
        let session = Box::new(session);
        let window_id = cx.update(|cx| workspace.view.read(cx).state().window_id);
        broadcast(
            &[workspace],
            &CoreEvent::ArenaStarted { window_id, session },
            cx,
        );
    }
    behind.with_window(cx, |window, cx| {
        behind
            .view
            .update(cx, |view, cx| view.set_mode(AppMode::Chat, window, cx));
    });
    for column_index in 0..2 {
        let event = CoreEvent::ArenaColumnFinished {
            session_id,
            column_index,
            usage: None,
            latency: None,
            cost_usd: None,
            pricing: None,
            status: MessageStatus::Error("HTTP 429".into()),
            error_kind: None,
        };
        broadcast(&[&behind, &front], &event, cx);
    }
    // The front window watches its own run, which says nothing about this one.
    front.draw(cx);
    assert_eq!(behind.toasts(cx).len(), 1);
    assert!(front.toasts(cx).is_empty());
    assert_eq!(
        behind.label("mode-arena", cx).as_deref(),
        Some("Arena, Run finished with errors")
    );
}
