//! The Arena: columns, targets, parameters, branch points and badges.

use std::collections::HashSet;

use shale_core::{
    AppCommand, ArenaColumn, ArenaLeaderboard, ArenaSession, ArenaSessionId, ArenaSessionSummary,
    ArenaTarget, ConversationId, DEFAULT_MODEL_ID, DEFAULT_OPENAI_MODEL_ID, MAX_ARENA_COLUMNS,
    MessageId, MessageStatus, ModelParams, ProviderChoiceError, ProviderId, ProviderKind,
};

use super::ShaleUiState;
use super::models::{ModelPickerOption, short_model_label};
use super::presets::describe_model_params;
use crate::theme::count_label;

/// Number of past Arena runs requested per history page.
pub const ARENA_HISTORY_PAGE_SIZE: usize = 100;

/// Arena history list shown in place of the comparison columns while open.
#[derive(Debug, Clone, Default)]
pub struct ArenaHistoryState {
    pub open: bool,
    /// Past runs, newest first. `None` until the engine has answered the first request.
    pub sessions: Option<Vec<ArenaSessionSummary>>,
    /// Whether the latest request failed, so that the list stops waiting for an answer.
    pub load_failed: bool,
    /// Whether the store holds runs older than the ones in `sessions`.
    pub has_more: bool,
    /// Number of runs requested so far; grows by [`ARENA_HISTORY_PAGE_SIZE`].
    pub limit: usize,
    /// Row waiting for the user to confirm a permanent delete.
    pub confirm_delete: Option<ArenaSessionId>,
    /// Run this window asked to reopen. A reply to an older request is ignored.
    pub pending_reopen: Option<ArenaSessionId>,
}

/// Arena cross-session leaderboard shown in place of the comparison columns while open.
#[derive(Debug, Clone, Default)]
pub struct ArenaLeaderboardState {
    pub open: bool,
    /// Latest aggregated standings from the engine. `None` until the first load finishes.
    pub data: Option<ArenaLeaderboard>,
    /// Whether the latest request failed, so the view stops waiting for a reply.
    pub load_failed: bool,
}

/// Auto-computed semantic winner badges for a single Arena comparison column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArenaColumnBadges {
    pub fastest_ttft: bool,
    pub lowest_cost: bool,
    pub highest_tps: bool,
}

/// Conversation branch that the next Arena runs continue, chosen with "Arena from here".
#[derive(Debug, Clone, PartialEq)]
pub struct ArenaBranchPoint {
    pub conversation_id: ConversationId,
    /// Last message sent to the models before the Arena prompt.
    pub leaf_id: MessageId,
    pub title: String,
    pub message_count: usize,
    /// Parameters of this conversation, for columns without their own. The user can open another
    /// conversation before the run.
    pub params: ModelParams,
}

/// Arena request that waits for the user, because its chat ran locally and `columns` are hosted.
///
/// "Send anyway" sends `command` as it was, so the answer covers exactly what was asked.
#[derive(Debug, Clone)]
pub struct PendingArenaLeave {
    pub(crate) command: AppCommand,
    pub(crate) columns: Vec<usize>,
    /// The columns on screen when the question came. Another set needs a new question.
    pub(super) slots: Vec<ArenaTarget>,
}

/// Minimum number of comparison columns enforced in Arena mode (`2..=MAX_ARENA_COLUMNS`).
pub const MIN_ARENA_COLUMNS: usize = 2;

/// Anonymous display label for a column at visual position `display_pos` (`Model A`..`Model D`).
#[must_use]
pub fn blind_model_label(display_pos: usize) -> String {
    let letter = (b'A' + (display_pos.min(25) as u8)) as char;
    format!("Model {letter}")
}

/// Computes a reproducible, uniformly shuffled column display order for `session_id`.
///
/// Deriving the permutation from the session's random UUID keeps position uncorrelated
/// with model order across runs without needing extra randomness state in `shale-ui`.
#[must_use]
pub fn shuffled_arena_order(session_id: ArenaSessionId, len: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..len).collect();
    if len <= 1 {
        return order;
    }
    let bytes = session_id.as_uuid().into_bytes();
    let lo = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let hi = u64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    let mix64 = |mut z: u64| -> u64 {
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut state = mix64(lo) ^ mix64(hi.wrapping_add(0x9e37_79b9_7f4a_7c15));
    let mut next_u64 = || -> u64 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        mix64(state)
    };
    for i in (1..len).rev() {
        let j = (next_u64() as usize) % (i + 1);
        order.swap(i, j);
    }
    order
}

fn is_valid_permutation(order: &[usize], len: usize) -> bool {
    if order.len() != len {
        return false;
    }
    let mut seen = vec![false; len];
    for &idx in order {
        let Some(slot) = seen.get_mut(idx) else {
            return false;
        };
        if *slot {
            return false;
        }
        *slot = true;
    }
    true
}

impl ShaleUiState {
    /// Returns `true` when Arena model/provider identities must stay hidden right now.
    ///
    /// Identities are hidden only while blind mode is on, an active session exists without a
    /// picked winner, and the user has not explicitly revealed them for this session.
    #[must_use]
    pub fn is_arena_blind_hidden(&self) -> bool {
        self.arena_blind_mode
            && self
                .arena_session
                .as_ref()
                .is_some_and(|s| s.winner.is_none())
            && !self.arena_blind_revealed
    }

    /// Returns the active Arena session's visual column display order (`display_pos -> col_idx`).
    #[must_use]
    pub fn arena_display_order(&self) -> Vec<usize> {
        let Some(len) = self.arena_session.as_ref().map(|s| s.columns.len()) else {
            return Vec::new();
        };
        if is_valid_permutation(&self.arena_display_order, len) {
            self.arena_display_order.clone()
        } else {
            (0..len).collect()
        }
    }

    /// Returns the visual position (`0..len`) of underlying column `column_index`.
    #[must_use]
    pub fn arena_display_position(&self, column_index: usize) -> Option<usize> {
        let len = self.arena_session.as_ref()?.columns.len();
        if is_valid_permutation(&self.arena_display_order, len) {
            self.arena_display_order
                .iter()
                .position(|&idx| idx == column_index)
        } else {
            (column_index < len).then_some(column_index)
        }
    }

    /// Toggles Arena blind mode.
    ///
    /// Turning blind mode on hides identities and shuffles display order for any unvoted active
    /// session. Turning it off reveals identities and restores natural column order.
    pub fn toggle_arena_blind_mode(&mut self) {
        self.arena_blind_mode = !self.arena_blind_mode;
        self.arena_blind_revealed = false;
        if self.arena_blind_mode {
            if let Some(session) = &self.arena_session
                && session.winner.is_none()
            {
                self.arena_param_editor = None;
                self.arena_display_order = shuffled_arena_order(session.id, session.columns.len());
            }
        } else {
            self.arena_display_order.clear();
        }
        self.announce_arena_blind_mode(self.arena_blind_mode);
    }

    /// Reveals model identities and metrics for the current blind session without voting.
    pub fn reveal_arena_blind_models(&mut self) {
        let was_hidden = self.is_arena_blind_hidden();
        self.arena_blind_revealed = true;
        if was_hidden {
            self.announce_arena_blind_revealed();
        }
    }

    pub(super) fn sync_arena_blind_for_session(&mut self, session: &ArenaSession) {
        self.arena_blind_revealed = false;
        if self.arena_blind_mode && session.winner.is_none() {
            self.arena_param_editor = None;
            self.arena_display_order = shuffled_arena_order(session.id, session.columns.len());
        } else {
            self.arena_display_order.clear();
        }
    }

    pub(super) fn clear_arena_blind_session_state(&mut self) {
        self.arena_blind_revealed = false;
        self.arena_display_order.clear();
    }

    /// Cycles the model assigned to an Arena column through the loaded model catalog.
    ///
    /// Follows [`Self::set_arena_slot_model`]: blocked while streaming or loading, and clears a
    /// completed session instead of relabeling its answers.
    pub fn cycle_arena_column_model(&mut self, col_idx: usize) {
        if self.models.is_empty() {
            return;
        }
        let Some(session) = &self.arena_session else {
            return;
        };
        let Some(col) = session.columns.get(col_idx) else {
            return;
        };
        let current_idx = self
            .models
            .iter()
            .position(|m| m.id == col.model_id && m.provider_kind == col.provider_kind)
            .unwrap_or(0);
        let next = &self.models[(current_idx + 1) % self.models.len()];
        let (provider, model_id) = (next.provider_kind, next.id.clone());
        self.set_arena_slot_model(col_idx, None, provider, model_id);
    }

    /// Returns the models that may fill an Arena column the user did not choose.
    ///
    /// Models without a usable card are left out, because their column would be refused.
    fn arena_default_options(&self) -> Vec<ModelPickerOption> {
        let catalog = self.model_picker_catalog();
        catalog
            .options()
            .iter()
            .filter(|opt| {
                // While everything is loading, no card can be ruled out. Nothing is sent then.
                matches!(
                    self.request_provider_id(opt.provider_id, opt.provider, &opt.model_id),
                    Ok(_) | Err(ProviderChoiceError::StillLoading)
                )
            })
            .cloned()
            .collect()
    }

    /// Builds default Arena comparison targets from providers with configured keys
    /// or online local runtimes, falling back to `MIN_ARENA_COLUMNS` catalog models
    /// when no provider is configured yet.
    #[must_use]
    pub fn default_arena_targets(&self) -> Vec<ArenaTarget> {
        let params = self.inherited_arena_params();
        let options = self.arena_default_options();
        // Image models can be picked for a column but are never a default opponent.
        let chat_options = || options.iter().filter(|opt| !opt.supports_image_output);
        let ready: Vec<&ModelPickerOption> =
            chat_options().filter(|opt| opt.is_configured).collect();

        let mut targets: Vec<ArenaTarget> = Vec::new();
        let mut used_providers: HashSet<(Option<ProviderId>, ProviderKind, &str)> = HashSet::new();
        let mut used_models: HashSet<(Option<ProviderId>, ProviderKind, String)> = HashSet::new();

        // Pass 1: pick one model from each distinct configured/online provider (up to MAX_ARENA_COLUMNS).
        for opt in &ready {
            if targets.len() >= MAX_ARENA_COLUMNS {
                break;
            }
            if used_providers.insert((opt.provider_id, opt.provider, opt.provider_label.as_str())) {
                used_models.insert((opt.provider_id, opt.provider, opt.model_id.clone()));
                targets.push(ArenaTarget {
                    provider_id: opt.provider_id,
                    provider_kind: opt.provider,
                    model_id: opt.model_id.clone(),
                    params: params.clone(),
                });
            }
        }

        // Pass 2: if only 1 ready provider exists, fill up to MIN_ARENA_COLUMNS with another
        // model from ready providers so we never fire requests at unconfigured providers.
        if !ready.is_empty() && targets.len() < MIN_ARENA_COLUMNS {
            for opt in &ready {
                if targets.len() >= MIN_ARENA_COLUMNS {
                    break;
                }
                if used_models.insert((opt.provider_id, opt.provider, opt.model_id.clone())) {
                    targets.push(ArenaTarget {
                        provider_id: opt.provider_id,
                        provider_kind: opt.provider,
                        model_id: opt.model_id.clone(),
                        params: params.clone(),
                    });
                }
            }
            // If only a single ready model exists in total, duplicate it so both default slots
            // stay on the configured provider rather than targeting an unconfigured one.
            if targets.len() < MIN_ARENA_COLUMNS
                && let Some(first) = targets.first().cloned()
            {
                targets.push(first);
            }
        }

        // Pass 3: no configured/online providers yet -> pick MIN_ARENA_COLUMNS catalog models
        // starting with the active Chat model so the user has 2 selectable slots.
        if targets.is_empty() {
            // Arena belongs to no chat, so the model of an open folder chat is not used.
            let selection = self.selection_outside_chats();
            let choice = if self.is_folder_preset_chat() {
                self.card_for_request(
                    selection.provider_id,
                    selection.provider,
                    &selection.model_id,
                    selection.params.local_only,
                )
            } else {
                self.active_request_provider_id()
            };
            let is_usable = matches!(choice, Ok(_) | Err(ProviderChoiceError::StillLoading));
            if !selection.model_id.trim().is_empty() && is_usable {
                let active_pid = self.matching_provider_id(&selection).or_else(|| {
                    self.card_for_model(selection.provider, &selection.model_id)
                        .map(|c| c.id)
                });
                used_models.insert((active_pid, selection.provider, selection.model_id.clone()));
                targets.push(ArenaTarget {
                    provider_id: active_pid,
                    provider_kind: selection.provider,
                    model_id: selection.model_id,
                    params: params.clone(),
                });
            }
            for opt in chat_options() {
                if targets.len() >= MIN_ARENA_COLUMNS {
                    break;
                }
                if used_models.insert((opt.provider_id, opt.provider, opt.model_id.clone())) {
                    targets.push(ArenaTarget {
                        provider_id: opt.provider_id,
                        provider_kind: opt.provider,
                        model_id: opt.model_id.clone(),
                        params: params.clone(),
                    });
                }
            }
            while targets.len() < MIN_ARENA_COLUMNS {
                let (provider_kind, model_id) = if targets.is_empty() {
                    (ProviderKind::Anthropic, DEFAULT_MODEL_ID)
                } else {
                    (ProviderKind::OpenAi, DEFAULT_OPENAI_MODEL_ID)
                };
                targets.push(ArenaTarget {
                    provider_id: None,
                    provider_kind,
                    model_id: model_id.into(),
                    params: params.clone(),
                });
            }
        }

        targets
    }

    /// Synchronizes default pre-session Arena slots from configured providers and online local
    /// runtimes unless the user has explicitly customized Arena slots.
    pub fn sync_default_arena_slots(&mut self) {
        if self.arena_slots_customized || self.arena_session.is_some() {
            return;
        }
        let targets = self.default_arena_targets();
        // An all-local comparison keeps its prompt private. Do not add a hosted column to it
        // because a key was added or a server stopped. The user can add one.
        let gains_hosted_column = !self.arena_slots.is_empty()
            && self.arena_slots.iter().all(|t| self.is_local_target(t))
            && !targets.iter().all(|t| self.is_local_target(t));
        if !(self.providers_loaded && gains_hosted_column) {
            self.arena_slots = targets;
        }
    }

    /// Picks the default Arena slots afresh, for the first time provider keys are known.
    pub(super) fn reset_default_arena_slots(&mut self) {
        if !self.arena_slots_customized && self.arena_session.is_none() {
            self.arena_slots = self.default_arena_targets();
        }
    }

    /// Returns the parameters that Quick Ask uses, and an Arena column without its own override:
    /// those of this window, falling back to the active preset's system prompt when none is set.
    /// An open chat has its own prompt, also if that is empty.
    #[must_use]
    pub fn inherited_arena_params(&self) -> ModelParams {
        let is_set = |prompt: &String| !prompt.trim().is_empty();
        let selection = self.selection_outside_chats();
        let mut params = selection.params;
        params.system_prompt = params.system_prompt.filter(is_set);
        let has_own_prompt = self.workspace_selection.is_some() && !self.is_folder_preset_chat();
        if params.system_prompt.is_none() && !has_own_prompt {
            params.system_prompt = selection
                .preset_id
                .and_then(|id| self.preset(id))
                .map(|preset| preset.system_prompt.clone())
                .filter(is_set);
        }
        params
    }

    /// Returns what a column without its own override runs with on `target`.
    ///
    /// A run that continues a chat uses the parameters of that chat. Otherwise a hosted column
    /// gets no prompt that must stay on this computer or the local network.
    fn inherited_params_for(&self, target: &ArenaTarget) -> ModelParams {
        if let Some(point) = &self.arena_branch_point {
            return self.arena_branch_params(point);
        }
        let mut params = self.inherited_arena_params();
        if params.local_only && !self.is_local_target(target) {
            params.local_only = false;
            params.system_prompt = None;
        }
        params
    }

    /// Returns column `idx`'s own parameters, or `None` when it inherits the chat parameters.
    #[must_use]
    pub fn arena_param_override(&self, idx: usize) -> Option<&ModelParams> {
        self.arena_param_overrides.get(idx)?.as_ref()
    }

    /// Overrides column `idx`'s parameters for the next run, or restores inheritance with `None`.
    ///
    /// Returns `false` for an unknown column or while an Arena session is streaming.
    pub fn set_arena_param_override(&mut self, idx: usize, params: Option<ModelParams>) -> bool {
        if self.is_arena_streaming() {
            return false;
        }
        let slots = self.resolved_arena_targets();
        if idx >= slots.len() {
            return false;
        }
        self.arena_slots = slots;
        // Default slots are rebuilt when providers change, which would move the override to a
        // different model.
        self.arena_slots_customized = true;
        if self.arena_param_overrides.len() <= idx {
            self.arena_param_overrides.resize(idx + 1, None);
        }
        self.arena_param_overrides[idx] = params;
        true
    }

    /// Overrides every column whose recorded parameters differ from the inherited ones, so that
    /// running `session` again reproduces it.
    pub(super) fn pin_arena_params_from_session(&mut self, session: &ArenaSession) {
        let overrides = session
            .columns
            .iter()
            .map(|col| {
                let inherited = self.inherited_params_for(&ArenaTarget {
                    provider_id: col.provider_id,
                    provider_kind: col.provider_kind,
                    model_id: col.model_id.clone(),
                    params: ModelParams::default(),
                });
                (col.params != inherited).then(|| col.params.clone())
            })
            .collect();
        self.arena_param_overrides = overrides;
        self.arena_overrides_are_from_a_chat = session.context.is_some();
    }

    /// Makes the next Arena runs start without a chat, or with the chat of `point`. Parameters
    /// that a past run had from its chat go with that chat.
    pub(crate) fn change_arena_branch_point(&mut self, point: Option<ArenaBranchPoint>) {
        self.arena_branch_point = point;
        if std::mem::take(&mut self.arena_overrides_are_from_a_chat) {
            self.arena_param_overrides.clear();
        }
    }

    /// Shows a past Arena session and makes its models and parameters the next run's columns.
    ///
    /// A run that continued a conversation will continue it from the same message again.
    pub(super) fn reopen_arena_session(
        &mut self,
        session: ArenaSession,
        context_message_count: Option<usize>,
    ) {
        self.pending_arena_over_budget_confirm = false;
        self.pending_arena_retry_column = None;
        let point = session
            .context
            .zip(context_message_count)
            .map(|(context, message_count)| ArenaBranchPoint {
                conversation_id: context.conversation_id,
                leaf_id: context.leaf_id,
                title: self
                    .conversations
                    .iter()
                    .find(|c| c.id == context.conversation_id)
                    .map_or_else(|| "New chat".to_owned(), |c| c.title.clone()),
                message_count,
                // The columns bring the parameters that the chat had then.
                params: ModelParams::default(),
            });
        self.change_arena_branch_point(point);
        self.pin_arena_params_from_session(&session);
        self.sync_arena_blind_for_session(&session);
        self.arena_session = Some(session);
        self.arena_slots = self.resolved_arena_targets();
        self.arena_slots_customized = true;
        self.arena_param_editor = None;
        self.arena_history.open = false;
        self.arena_history.pending_reopen = None;
        self.arena_leaderboard.open = false;
        self.invalidate_arena_text_cache();
    }

    /// Describes where column `idx`'s parameters come from and their values, for the Arena header.
    #[must_use]
    pub fn arena_params_label(&self, idx: usize, params: &ModelParams) -> String {
        let source = if self.arena_param_override(idx).is_some() {
            "Custom".to_owned()
        } else if self.system_prompt_scope_label().1 {
            "Chat settings".to_owned()
        } else {
            self.active_preset()
                .map_or_else(|| "Chat settings".to_owned(), |p| p.name.clone())
        };
        format!("{source} · {}", describe_model_params(params))
    }

    /// Returns the exact [`ArenaTarget`] list that Arena Run will dispatch.
    ///
    /// Every target carries its column override, or else the active preset's parameters and
    /// system prompt. Both are resolved here instead of being stored with the slots, so switching
    /// presets always applies to the next run.
    #[must_use]
    pub fn resolved_arena_targets(&self) -> Vec<ArenaTarget> {
        let mut targets = self.arena_models_for_next_run();
        for (idx, target) in targets.iter_mut().enumerate() {
            target.params = self
                .arena_param_override(idx)
                .cloned()
                .unwrap_or_else(|| self.inherited_params_for(target));
        }
        targets
    }

    /// Returns the provider and model of each column in the next run, without final parameters.
    fn arena_models_for_next_run(&self) -> Vec<ArenaTarget> {
        if let Some(sess) = &self.arena_session {
            return sess
                .columns
                .iter()
                .enumerate()
                .map(|(idx, col)| {
                    let matched_slot = self.arena_slots.get(idx).filter(|slot| {
                        slot.provider_kind == col.provider_kind && slot.model_id == col.model_id
                    });
                    let matched_pid = col
                        .provider_id
                        .or_else(|| matched_slot.and_then(|slot| slot.provider_id))
                        .or_else(|| {
                            self.card_for_unnamed_model(col.provider_kind, &col.model_id)
                                .map(|c| c.id)
                        });
                    ArenaTarget {
                        provider_id: matched_pid,
                        provider_kind: col.provider_kind,
                        model_id: col.model_id.clone(),
                        params: ModelParams::default(),
                    }
                })
                .collect();
        }
        if !self.arena_slots.is_empty() {
            return self.arena_slots.clone();
        }
        self.default_arena_targets()
    }

    /// Picks the best next model target when adding a new Arena column.
    #[must_use]
    pub fn next_arena_model_target(&self) -> ArenaTarget {
        let current = self.resolved_arena_targets();
        let existing_providers: HashSet<(Option<ProviderId>, ProviderKind)> = current
            .iter()
            .map(|t| (t.provider_id, t.provider_kind))
            .collect();
        let existing_models: HashSet<(ProviderKind, &str)> = current
            .iter()
            .map(|t| (t.provider_kind, t.model_id.as_str()))
            .collect();

        let options = self.arena_default_options();
        let chosen = options
            .iter()
            .find(|opt| {
                opt.is_configured && !existing_providers.contains(&(opt.provider_id, opt.provider))
            })
            .or_else(|| {
                options.iter().find(|opt| {
                    opt.is_configured
                        && !existing_models.contains(&(opt.provider, opt.model_id.as_str()))
                })
            })
            .or_else(|| {
                options
                    .iter()
                    .find(|opt| !existing_models.contains(&(opt.provider, opt.model_id.as_str())))
            })
            .or_else(|| options.first());

        if let Some(opt) = chosen {
            ArenaTarget {
                provider_id: opt.provider_id,
                provider_kind: opt.provider,
                model_id: opt.model_id.clone(),
                params: self.inherited_arena_params(),
            }
        } else {
            let selection = self.selection_outside_chats();
            ArenaTarget {
                provider_id: self.matching_provider_id(&selection),
                provider_kind: selection.provider,
                model_id: selection.model_id,
                params: self.inherited_arena_params(),
            }
        }
    }

    /// Makes the next Arena runs continue the open conversation from `leaf_id`.
    ///
    /// Clears a finished comparison so its answers are not mistaken for answers in this context.
    /// Returns `false` if the message is not in the open conversation or is still streaming.
    pub fn set_arena_branch_point(&mut self, leaf_id: MessageId) -> bool {
        let Some(tree) = self.active_tree.as_ref() else {
            return false;
        };
        let path = tree.active_path(leaf_id);
        if path.is_empty() || path.iter().any(|m| m.status.is_in_progress()) {
            return false;
        }
        let point = ArenaBranchPoint {
            conversation_id: tree.conversation().id,
            leaf_id,
            title: tree.conversation().title.clone(),
            message_count: path.len(),
            params: self.model_params.clone(),
        };
        self.change_arena_branch_point(Some(point));
        if self.arena_session.is_some() && !self.is_arena_streaming() {
            self.arena_slots = self.resolved_arena_targets();
            self.arena_session = None;
            self.clear_arena_blind_session_state();
            self.invalidate_arena_text_cache();
        }
        true
    }

    /// The question whether a chat that ran locally may go to hosted Arena columns, if it still
    /// fits what is on screen. `prompt` is the text in the Arena composer.
    pub(crate) fn active_arena_leave(&self, prompt: &str) -> Option<&PendingArenaLeave> {
        self.pending_arena_leave
            .as_ref()
            .filter(|pending| match &pending.command {
                AppCommand::RunArenaFromConversation {
                    conversation_id,
                    leaf_id,
                    prompt: sent,
                    ..
                } => {
                    prompt.trim() == sent
                        && pending.slots == self.arena_slots
                        && self.arena_branch_point.as_ref().is_some_and(|point| {
                            (point.conversation_id, point.leaf_id) == (*conversation_id, *leaf_id)
                        })
                }
                AppCommand::RetryArenaColumn {
                    session_id,
                    column_index,
                    ..
                } => self.arena_session.as_ref().is_some_and(|session| {
                    session.id == *session_id
                        && session
                            .columns
                            .get(*column_index)
                            .is_some_and(|col| !col.status.is_in_progress())
                }),
                _ => false,
            })
    }

    /// Text of the question in [`Self::active_arena_leave`]. It names every hosted column.
    pub(crate) fn arena_leave_question(&self, pending: &PendingArenaLeave) -> String {
        let targets: Vec<(usize, &ArenaTarget)> = match &pending.command {
            AppCommand::RunArenaFromConversation { targets, .. } => {
                targets.iter().enumerate().collect()
            }
            AppCommand::RetryArenaColumn {
                column_index,
                target,
                ..
            } => vec![(*column_index, target)],
            _ => Vec::new(),
        };
        if self.is_arena_blind_hidden() {
            let target_desc = match &pending.command {
                AppCommand::RetryArenaColumn { .. } => {
                    let mut entries: Vec<(usize, String)> = targets
                        .into_iter()
                        .filter(|(index, _)| pending.columns.contains(index))
                        .map(|(index, _)| {
                            let display_pos = self.arena_display_position(index).unwrap_or(index);
                            (display_pos, blind_model_label(display_pos))
                        })
                        .collect();
                    entries.sort_by_key(|(pos, _)| *pos);
                    entries
                        .into_iter()
                        .map(|(_, label)| label)
                        .collect::<Vec<_>>()
                        .join(", ")
                }
                _ => {
                    format!(
                        "{} (reveal models to inspect providers)",
                        count_label(
                            pending.columns.len() as u64,
                            "hosted model",
                            "hosted models"
                        )
                    )
                }
            };
            return format!(
                "This chat ran on this computer or your local network, so nothing was sent. \
                 Sending it gives the whole chat to a hosted provider: {target_desc}. Send anyway?"
            );
        }
        let hosted: Vec<String> = targets
            .into_iter()
            .filter(|(index, _)| pending.columns.contains(index))
            .map(|(index, target)| {
                let card = self
                    .providers
                    .iter()
                    .find(|card| Some(card.id) == target.provider_id);
                let provider = card.map_or_else(
                    || target.provider_kind.display_name(),
                    |card| card.display_name.as_str(),
                );
                format!("column {} ({}, {provider})", index + 1, target.model_id)
            })
            .collect();
        format!(
            "This chat ran on this computer or your local network, so nothing was sent. \
             Sending it gives the whole chat to a hosted provider: {}. Send anyway?",
            hosted.join(", ")
        )
    }

    /// Parameters of the conversation that the next Arena runs continue. While it is open, a
    /// change made after "Arena from here" counts.
    pub(crate) fn arena_branch_params(&self, point: &ArenaBranchPoint) -> ModelParams {
        let is_open = self
            .active_tree
            .as_ref()
            .is_some_and(|tree| tree.conversation().id == point.conversation_id);
        if is_open {
            self.model_params.clone()
        } else {
            point.params.clone()
        }
    }

    /// Returns `true` while any column of the active Arena session is pending or streaming.
    #[must_use]
    pub fn is_arena_streaming(&self) -> bool {
        self.arena_session
            .as_ref()
            .is_some_and(|s| s.columns.iter().any(|col| col.status.is_in_progress()))
    }

    /// Appends a new comparison slot/column in Arena mode (up to [`MAX_ARENA_COLUMNS`]).
    ///
    /// Returns `false` while an Arena session is actively streaming or not everything is loaded.
    /// On a completed session, clears `arena_session` and keeps the updated `arena_slots` ready
    /// for the next Run so backend column indices are never mutated out from under a
    /// persisted session.
    pub fn add_arena_slot(&mut self) -> bool {
        if self.is_arena_streaming() || !self.is_everything_loaded() {
            return false;
        }
        let mut slots = self.resolved_arena_targets();
        if slots.len() >= MAX_ARENA_COLUMNS {
            return false;
        }
        let target = self.next_arena_model_target();
        slots.push(target);
        self.arena_slots = slots;
        self.arena_session = None;
        self.clear_arena_blind_session_state();
        self.invalidate_arena_text_cache();
        self.arena_slots_customized = true;
        true
    }

    /// Removes the Arena slot/column at `idx`, enforcing at least [`MIN_ARENA_COLUMNS`] columns.
    ///
    /// Returns `false` while an Arena session is actively streaming or not everything is loaded.
    /// On a completed session, clears `arena_session` and keeps the updated `arena_slots` ready
    /// for the next Run so backend `PickArenaWinner` / stream column indices can never
    /// desynchronize.
    pub fn remove_arena_slot(&mut self, idx: usize) -> bool {
        if self.is_arena_streaming() || !self.is_everything_loaded() {
            return false;
        }
        let mut slots = self.resolved_arena_targets();
        if slots.len() <= MIN_ARENA_COLUMNS || idx >= slots.len() {
            return false;
        }
        slots.remove(idx);
        if idx < self.arena_param_overrides.len() {
            self.arena_param_overrides.remove(idx);
        }
        self.arena_param_editor = None;
        self.arena_slots = slots;
        self.arena_session = None;
        self.clear_arena_blind_session_state();
        self.invalidate_arena_text_cache();
        self.arena_slots_customized = true;
        true
    }

    /// Sets the model for Arena slot/column `idx`.
    ///
    /// Returns `false` while an Arena session is actively streaming, when not everything is loaded,
    /// or when `idx` is out of bounds. On a completed session, picking a different model or provider
    /// clears `arena_session` and keeps the updated `arena_slots` ready for the next Run so
    /// existing responses, metrics, badges, and promotions are never relabeled under another model.
    pub fn set_arena_slot_model(
        &mut self,
        idx: usize,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: impl Into<String>,
    ) -> bool {
        if self.is_arena_streaming() || !self.is_everything_loaded() {
            return false;
        }
        let model_id: String = model_id.into();
        let provider_id = self.picked_provider_id(provider_id, provider, &model_id);
        let current_len = self
            .arena_session
            .as_ref()
            .map_or(self.arena_slots.len(), |s| s.columns.len());
        if idx >= current_len {
            return false;
        }
        if self.arena_session.is_some() {
            let mut slots = self.resolved_arena_targets();
            let Some(slot) = slots.get_mut(idx) else {
                return false;
            };
            if slot.provider_id == provider_id
                && slot.provider_kind == provider
                && slot.model_id == model_id
            {
                return true;
            }
            slot.provider_id = provider_id;
            slot.provider_kind = provider;
            slot.model_id = model_id;
            self.arena_slots = slots;
            self.arena_session = None;
            self.clear_arena_blind_session_state();
            self.pending_arena_over_budget_confirm = false;
            self.pending_arena_retry_column = None;
            self.invalidate_arena_text_cache();
            self.arena_slots_customized = true;
            return true;
        }
        if let Some(slot) = self.arena_slots.get_mut(idx) {
            slot.provider_id = provider_id;
            slot.provider_kind = provider;
            slot.model_id = model_id;
        }
        self.arena_slots_customized = true;
        true
    }

    /// Returns a compact display label for an Arena slot/column model.
    #[must_use]
    pub fn arena_model_short_name(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> String {
        if let Some(pid) = provider_id
            && let Some(list) = self.models_by_provider_id.get(&pid)
            && let Some(model) = list.iter().find(|m| m.id == model_id)
        {
            return model.display_name.clone();
        }
        self.models
            .iter()
            .find(|m| m.id == model_id && m.provider_kind == provider)
            .or_else(|| self.models.iter().find(|m| m.id == model_id))
            .map_or_else(|| short_model_label(model_id), |m| m.display_name.clone())
    }
}

/// Computes automatic semantic winner badges (`Fastest TTFT`, `Lowest Cost`, `Highest tok/s`)
/// across all eligible (non-failed, non-cancelled, not ended early) columns of an [`ArenaSession`].
#[must_use]
pub fn compute_arena_badges(session: &ArenaSession) -> Vec<ArenaColumnBadges> {
    let is_eligible = |c: &ArenaColumn| {
        !matches!(
            c.status,
            MessageStatus::Error(_) | MessageStatus::Cancelled | MessageStatus::EndedEarly(_)
        )
    };

    let min_ttft = session
        .columns
        .iter()
        .filter(|c| is_eligible(c))
        .filter_map(|c| c.latency.map(|l| l.ttft_ms))
        .min();
    let min_cost = session
        .columns
        .iter()
        .filter(|c| is_eligible(c))
        .filter_map(|c| c.cost_usd)
        .filter(|c| c.is_finite())
        .min_by(|a, b| a.total_cmp(b));
    let max_tps = session
        .columns
        .iter()
        .filter(|c| is_eligible(c))
        .filter_map(|c| c.latency.and_then(|l| l.measured_tokens_per_sec()))
        .max_by(|a, b| a.total_cmp(b));

    session
        .columns
        .iter()
        .map(|col| {
            if !is_eligible(col) {
                return ArenaColumnBadges::default();
            }
            ArenaColumnBadges {
                fastest_ttft: min_ttft.is_some() && col.latency.map(|l| l.ttft_ms) == min_ttft,
                lowest_cost: min_cost.is_some_and(|m| {
                    col.cost_usd
                        .is_some_and(|c| c.is_finite() && (c - m).abs() < 1e-9)
                }),
                highest_tps: max_tps.is_some_and(|m| {
                    col.latency
                        .and_then(|l| l.measured_tokens_per_sec())
                        .is_some_and(|t| (t - m).abs() < 0.05)
                }),
            }
        })
        .collect()
}
