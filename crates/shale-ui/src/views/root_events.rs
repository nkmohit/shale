//! Engine [`CoreEvent`] ingestion, frame-pacing telemetry sampler, toast timer, and layout metrics.

use std::time::Duration;

use gpui_kit::{Context, Window};
use shale_core::{AppCommand, CoreEvent};

use crate::state::{AppMode, SendMode};
use crate::theme::{
    apply_shale_dark, apply_shale_light, apply_shale_theme_with_typography,
    apply_typography_settings, builtin_all_themes,
};

use super::ShaleRootView;

impl ShaleRootView {
    /// Applies an incoming [`CoreEvent`] from the background engine and synchronizes all widgets.
    pub fn apply_core_event(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, CoreEvent::ArenaStarted { .. }) {
            self.bump_arena_entrance_generation();
        }
        let effect = self.state.apply_core_event(event);
        if let Some(ref edit_id) = self.editing_mcp_server_id
            && !self.state.mcp_servers.iter().any(|(c, _)| c.id == *edit_id)
        {
            self.cancel_edit_mcp_server(window, cx);
        }
        if let Some(count) = effect.reset_scroller {
            self.scroller.update(cx, |s, cx| {
                s.reset(count, cx);
                if let Some(row_ix) = effect.scroll_to_row {
                    s.scroll_to_item(row_ix, cx);
                } else if effect.scroll_to_end && count > 0 {
                    s.scroll_to_end(cx);
                }
            });
        } else if let Some(row_ix) = effect.remeasure_row {
            self.scroller.update(cx, |s, cx| {
                s.remeasure_items(row_ix..row_ix + 1, cx);
            });
        }
        if let Some(theme) = effect.imported_theme {
            apply_shale_theme_with_typography(
                &theme,
                self.state.ui_font_scale,
                self.state.prose_size_px,
                self.state.code_size_px,
                cx,
            );
        }
        if let Some((theme_name, is_dark, scale)) = effect.apply_preferences_theme {
            if let Some(matched) = builtin_all_themes()
                .into_iter()
                .chain(self.state.custom_themes.iter().cloned())
                .find(|t| t.name == theme_name)
            {
                apply_shale_theme_with_typography(
                    &matched,
                    scale,
                    self.state.prose_size_px,
                    self.state.code_size_px,
                    cx,
                );
            } else if is_dark {
                apply_shale_dark(cx);
                apply_typography_settings(
                    self.state.prose_size_px,
                    self.state.code_size_px,
                    scale,
                    cx,
                );
            } else {
                apply_shale_light(cx);
                apply_typography_settings(
                    self.state.prose_size_px,
                    self.state.code_size_px,
                    scale,
                    cx,
                );
            }
            crate::theme::set_always_visible_focus_rings_global(
                self.state.always_visible_focus_rings,
                cx,
            );
        }
        if let Some(mode) = effect.sync_send_mode {
            let submit_on_enter = mode == SendMode::EnterSends;
            self.composer_input
                .update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
            self.arena_composer_input
                .update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
        }
        if let Some(budget) = effect.sync_monthly_budget {
            let formatted = format!("{budget:.2}");
            if self.monthly_budget_input.read(cx).value().as_ref() != formatted.as_str() {
                self.monthly_budget_input
                    .update(cx, |s, cx| s.set_value(formatted, window, cx));
            }
        }
        if effect.sync_knowledge_embeddings {
            let endpoint = self.state.knowledge_embeddings.endpoint_url.clone();
            if self
                .knowledge_embed_endpoint_input
                .read(cx)
                .value()
                .as_ref()
                != endpoint.as_str()
            {
                self.knowledge_embed_endpoint_input
                    .update(cx, |s, cx| s.set_value(endpoint, window, cx));
            }
            let model = self.state.knowledge_embeddings.model.clone();
            if self.knowledge_embed_model_input.read(cx).value().as_ref() != model.as_str() {
                self.knowledge_embed_model_input
                    .update(cx, |s, cx| s.set_value(model, window, cx));
            }
        }
        if effect.sync_provider_urls {
            self.sync_provider_url_widgets(window, cx);
        }
        if effect.sync_model_params {
            self.sync_model_param_widgets(window, cx);
        }
        if let Some((conversation_id, message_id, tool_call_id)) = effect.auto_approve_tool_call {
            self.emit_command(AppCommand::ApproveToolCall {
                conversation_id,
                message_id,
                tool_call_id,
            });
        }
        if let Some(persisted_conv_id) = effect.flush_pending_send
            && let Some(pending) = self.state.pending_send.take()
        {
            let parent_id = self
                .state
                .active_tree
                .as_ref()
                .filter(|t| t.conversation().id == persisted_conv_id)
                .and_then(|t| t.conversation().active_leaf);
            self.emit_command(AppCommand::SendMessage {
                conversation_id: persisted_conv_id,
                parent_id,
                content: pending.content,
                attachments: pending.attachments,
                provider_id: pending.provider_id,
                provider: pending.provider,
                model_id: pending.model_id,
                params: pending.params,
                use_knowledge: pending.use_knowledge,
            });
        }
        if effect.open_quick_ask {
            cx.activate(true);
            window.activate_window();
            if self.state.standalone_quick_ask {
                self.quick_ask_input
                    .update(cx, |input, cx| input.focus(window, cx));
            } else {
                self.open_quick_ask(window, cx);
            }
        }
        self.sync_frame_sampler(window, cx);
        self.ensure_toast_timer(cx);
        cx.notify();
    }

    /// Updates whether the titlebar performance chip is shown, persists preferences,
    /// and starts or stops live GPUI frame-interval sampling accordingly.
    pub fn set_show_perf_chip(&mut self, show: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.state.show_perf_chip = show;
        self.sync_frame_sampler(window, cx);
        self.persist_preferences();
        cx.notify();
    }

    /// Starts or stops the `window.on_next_frame` frame-interval sampler based on
    /// whether the performance chip is enabled. When disabled, no frame callbacks
    /// are scheduled and stale samples are cleared.
    pub(crate) fn sync_frame_sampler(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.show_perf_chip {
            self.frame_sampler_generation = self.frame_sampler_generation.wrapping_add(1);
            self.frame_sampler_scheduled = false;
            self.frame_timing.reset();
            self.state.perf.fps = None;
            self.state.perf.frame_time_ms = None;
            self.state.perf.p95_frame_ms = None;
            return;
        }
        if self.frame_sampler_scheduled {
            return;
        }
        self.frame_sampler_scheduled = true;
        self.frame_sampler_generation = self.frame_sampler_generation.wrapping_add(1);
        let generation = self.frame_sampler_generation;
        self.schedule_next_frame_sample(generation, window, cx);
    }

    pub(super) fn schedule_next_frame_sample(
        &self,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        window.on_next_frame(move |window, app| {
            let _ = weak.update(app, |this, cx| {
                this.on_frame_tick(generation, std::time::Instant::now(), window, cx);
            });
        });
    }

    /// Processes a single frame timestamp from the active `on_next_frame` loop.
    pub(super) fn on_frame_tick(
        &mut self,
        generation: u64,
        now: std::time::Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.show_perf_chip || generation != self.frame_sampler_generation {
            return;
        }
        self.record_frame_timestamp(now, cx);
        self.schedule_next_frame_sample(generation, window, cx);
    }

    /// Feeds a measured frame timestamp into the rolling frame-timing tracker and
    /// publishes updated FPS / frame-time metrics to [`PerfMetrics`] when due.
    pub fn record_frame_timestamp(&mut self, now: std::time::Instant, cx: &mut Context<Self>) {
        if !self.state.show_perf_chip {
            return;
        }
        if self.frame_timing.record_frame_at(now)
            && self
                .frame_timing
                .should_publish(now, std::time::Duration::from_millis(250))
        {
            let (fps, avg_ms, p95_ms) = self.frame_timing.snapshot();
            let changed = self.state.perf.fps.map(f32::round) != fps.map(f32::round)
                || self.state.perf.fps.is_none() != fps.is_none();
            self.state.perf.fps = fps;
            self.state.perf.frame_time_ms = avg_ms;
            self.state.perf.p95_frame_ms = p95_ms;
            if changed {
                cx.notify();
            }
        }
    }

    /// Ensures the single lightweight GPUI toast-expiry timer is running whenever any active
    /// toast has a finite auto-dismiss countdown, and tears it down once none remain.
    pub(crate) fn ensure_toast_timer(&mut self, cx: &mut Context<Self>) {
        if !self.state.has_expiring_notifications() {
            self.toast_timer_task = None;
            return;
        }
        if self.toast_timer_task.is_some() {
            return;
        }
        const TICK_MS: u64 = 250;
        self.toast_timer_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(TICK_MS))
                    .await;
                let keep_running = this
                    .update(cx, |view, cx| {
                        let dismissed = view.state.advance_notification_timers(TICK_MS);
                        let still_expiring = view.state.has_expiring_notifications();
                        if !still_expiring {
                            view.toast_timer_task = None;
                        }
                        if dismissed {
                            cx.notify();
                        }
                        still_expiring
                    })
                    .unwrap_or_default();
                if !keep_running {
                    break;
                }
            }
        }));
    }

    /// Emits [`AppCommand::SavePreferences`] with the current sanitized workspace preferences.
    pub(crate) fn persist_preferences(&self) {
        self.emit_command(AppCommand::SavePreferences {
            preferences: self.state.to_preferences(),
        });
    }

    /// Validates and applies a new global Quick Ask shortcut, persisting preferences
    /// and emitting [`AppCommand::RebindGlobalShortcut`], or surfacing a conflict banner.
    pub(crate) fn apply_global_shortcut_rebind(&mut self, raw: &str, cx: &mut Context<Self>) {
        self.state.recording_global_shortcut = false;
        match crate::state::validate_global_shortcut_input(raw) {
            Ok(canonical) => {
                self.state.global_shortcut_conflict = None;
                self.state.global_quick_ask_shortcut = canonical.clone();
                self.state.global_hotkey_status.shortcut =
                    crate::state::format_global_shortcut_display(&canonical);
                self.persist_preferences();
                self.emit_command(AppCommand::RebindGlobalShortcut {
                    shortcut: canonical,
                });
            }
            Err(conflict) => {
                self.state.global_shortcut_conflict = Some(conflict);
            }
        }
        cx.notify();
    }

    /// Toggles system tray / menu bar residency and persists preferences.
    pub(crate) fn set_keep_in_tray(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.state.keep_in_tray = enabled;
        self.persist_preferences();
        cx.notify();
    }

    /// Requests a fresh probe of the native global hotkey backend / Wayland portal.
    pub(crate) fn refresh_global_hotkey_status(&mut self, cx: &mut Context<Self>) {
        self.emit_command(AppCommand::RefreshGlobalHotkeyStatus);
        cx.notify();
    }

    /// Returns whether reduced motion is active via user preference or OS accessibility settings.
    #[must_use]
    pub(crate) fn is_reduced_motion(&self, cx: &gpui_kit::App) -> bool {
        self.state.reduced_motion || cx.reduce_motion()
    }

    /// Advances the Arena column entrance generation so columns replay their 40 ms stagger.
    pub(crate) fn bump_arena_entrance_generation(&mut self) {
        self.arena_entrance_generation = self.arena_entrance_generation.wrapping_add(1).max(1);
    }

    /// Returns whether the Inspector is effectively collapsed for the current window width.
    #[must_use]
    pub(crate) fn effective_inspector_collapsed(&self, window: &Window) -> bool {
        let vw: f32 = window.viewport_size().width.into();
        self.state.effective_inspector_collapsed_for_width(vw)
    }

    /// Estimates the center Chat pane width from the active viewport and open panels.
    #[must_use]
    pub(crate) fn estimated_center_width(&self, window: &Window) -> f32 {
        let vw: f32 = window.viewport_size().width.into();
        let sidebar_w = if self.state.sidebar_collapsed {
            48.0
        } else {
            240.0
        };
        let inspector_w =
            if self.state.mode == AppMode::Chat && !self.effective_inspector_collapsed(window) {
                320.0
            } else {
                0.0
            };
        (vw - sidebar_w - inspector_w).max(320.0)
    }
}
