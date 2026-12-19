//! Inspector layout & branch-map cache, global search, Quick Ask, model picker, and toast notifications.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use shale_core::{
    ConversationId, ConversationTree, DEFAULT_MODEL_ID, MessageId, NotificationLevel, ProviderId,
    ProviderKind, SearchHit,
};

use super::settings::normalize_endpoint_url;
use super::{
    INSPECTOR_AUTO_COLLAPSE_WIDTH, ModelPickerOption, QuickAskModelOption, ShaleUiState,
    ToastMessage, default_toast_duration_ms, format_branch_preview, format_model_count,
    short_model_label,
};

/// Cached bounded branch-map layout for the right Inspector panel.
///
/// Keyed by [`ShaleUiState::branch_map_generation`] and active-tree identity so
/// streaming token deltas do not walk `ConversationTree::subtree_map()` or allocate
/// previews and child vectors every frame.
#[derive(Debug, Clone, Default)]
pub(super) struct BranchMapCache {
    valid: bool,
    generation: u64,
    conversation_id: Option<ConversationId>,
    active_leaf: Option<MessageId>,
    tree_len: usize,
    limit: usize,
    nodes: Arc<Vec<shale_core::SubtreeNode>>,
    fork_count: usize,
    rebuild_count: u64,
}

impl BranchMapCache {
    fn is_fresh_for(&self, state: &ShaleUiState, limit: usize) -> bool {
        if !self.valid || self.generation != state.branch_map_generation || self.limit != limit {
            return false;
        }
        match state.active_tree.as_ref() {
            None => {
                self.conversation_id.is_none() && self.active_leaf.is_none() && self.tree_len == 0
            }
            Some(t) => {
                self.conversation_id == Some(t.conversation().id)
                    && self.active_leaf == t.conversation().active_leaf
                    && self.tree_len == t.len()
            }
        }
    }

    fn rebuild_from(&mut self, state: &ShaleUiState, limit: usize) {
        let (nodes, forks) = match state.active_tree.as_ref() {
            None => {
                self.conversation_id = None;
                self.active_leaf = None;
                self.tree_len = 0;
                (Vec::new(), 0)
            }
            Some(tree) => {
                self.conversation_id = Some(tree.conversation().id);
                self.active_leaf = tree.conversation().active_leaf;
                self.tree_len = tree.len();

                if tree.len() <= 200 {
                    let mut nodes = tree.subtree_map();
                    let forks = nodes
                        .iter()
                        .filter(|n| n.sibling_count > 1 && n.sibling_index > 0)
                        .count();
                    nodes.truncate(limit);
                    (nodes, forks)
                } else {
                    let active_leaf = tree.conversation().active_leaf;
                    let total = state.active_message_count();
                    let start = total.saturating_sub(limit);
                    let mut nodes = Vec::with_capacity(limit.min(total));
                    let mut forks = 0usize;
                    for (offset, row_ix) in (start..total).enumerate() {
                        let Some(cached) = state.active_path_node(row_ix) else {
                            continue;
                        };
                        let Some(msg) = tree.get(cached.message_id) else {
                            continue;
                        };
                        let sib_idx = cached.sibling_index;
                        let sib_total = cached.sibling_count;
                        if sib_total > 1 {
                            forks += sib_total - 1;
                        }
                        let preview = format_branch_preview(&msg.content, 56);
                        nodes.push(shale_core::SubtreeNode {
                            message_id: msg.id,
                            parent_id: msg.parent_id,
                            role: msg.role,
                            preview,
                            depth: offset.min(6),
                            sibling_index: sib_idx,
                            sibling_count: sib_total,
                            is_on_active_path: true,
                            is_active_leaf: active_leaf == Some(msg.id),
                            model_id: msg.model_id.clone(),
                            status: msg.status.clone(),
                            children: tree.children_of(Some(msg.id)).to_vec(),
                        });
                    }
                    (nodes, forks)
                }
            }
        };

        self.valid = true;
        self.generation = state.branch_map_generation;
        self.limit = limit;
        self.nodes = Arc::new(nodes);
        self.fork_count = forks;
        self.rebuild_count = self.rebuild_count.saturating_add(1);
    }
}

impl ShaleUiState {
    /// Increments the branch-map generation counter and marks the inspector branch-map cache dirty.
    pub fn invalidate_branch_map_cache(&mut self) {
        self.branch_map_generation = self.branch_map_generation.saturating_add(1);
        self.branch_map_cache.get_mut().valid = false;
    }

    /// Returns the monotonic generation counter for inspector branch-map topology.
    #[must_use]
    pub const fn branch_map_generation(&self) -> u64 {
        self.branch_map_generation
    }

    /// Returns the cached bounded inspector branch map and fork count in `O(1)` time on cache hits.
    #[must_use]
    pub fn cached_branch_map(&self, limit: usize) -> (Arc<Vec<shale_core::SubtreeNode>>, usize) {
        let is_fresh = self.branch_map_cache.borrow().is_fresh_for(self, limit);
        if !is_fresh {
            self.branch_map_cache.borrow_mut().rebuild_from(self, limit);
        }
        let cache = self.branch_map_cache.borrow();
        (Arc::clone(&cache.nodes), cache.fork_count)
    }

    /// Returns how many times the inspector branch-map cache has been rebuilt.
    #[must_use]
    pub fn branch_map_cache_rebuilds(&self) -> u64 {
        self.branch_map_cache.borrow().rebuild_count
    }

    /// Returns whether the right inspector is effectively collapsed for a given viewport width.
    #[must_use]
    pub fn effective_inspector_collapsed_for_width(&self, viewport_width: f32) -> bool {
        if self.inspector_collapsed {
            return true;
        }
        viewport_width < INSPECTOR_AUTO_COLLAPSE_WIDTH && !self.inspector_user_pinned_open
    }

    /// Toggles the right inspector for the given viewport width, respecting narrow auto-collapse
    /// and manual user overrides.
    pub fn toggle_inspector_for_width(&mut self, viewport_width: f32) {
        let currently_collapsed = self.effective_inspector_collapsed_for_width(viewport_width);
        if currently_collapsed {
            self.inspector_collapsed = false;
            self.inspector_user_pinned_open = viewport_width < INSPECTOR_AUTO_COLLAPSE_WIDTH;
        } else {
            self.inspector_collapsed = true;
            self.inspector_user_pinned_open = false;
        }
    }

    /// Synchronizes responsive inspector override state when the window is resized.
    ///
    /// Returning to a wide viewport clears any narrow-mode manual pin so that shrinking
    /// below the breakpoint later will auto-hide the inspector again.
    pub fn sync_responsive_inspector_for_width(&mut self, viewport_width: f32) {
        if viewport_width >= INSPECTOR_AUTO_COLLAPSE_WIDTH {
            self.inspector_user_pinned_open = false;
        }
    }

    /// Returns the deterministic correlation key for a provider's model-refresh progress toast.
    #[must_use]
    pub fn refresh_models_toast_key(provider_id: ProviderId) -> String {
        format!("refresh-models:{provider_id}")
    }

    /// Appends a transient notification toast, coalescing identical active toasts with a count
    /// badge and capping the visible stack to 3 items.
    pub fn push_notification(
        &mut self,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
    ) {
        let title = title.into();
        let message = message.into();
        let duration = Some(default_toast_duration_ms(level));
        if let Some(idx) = self.notifications.iter().position(|t| {
            t.key.is_none() && t.level == level && t.title == title && t.message == message
        }) {
            let mut existing = self.notifications.remove(idx);
            existing.count = existing.count.saturating_add(1);
            existing.remaining_ms = duration;
            existing.paused = false;
            self.notifications.push(existing);
            return;
        }
        while self.notifications.len() >= 3 {
            self.notifications.remove(0);
        }
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.saturating_add(1);
        self.notifications.push(ToastMessage {
            id,
            key: None,
            level,
            title,
            message,
            count: 1,
            remaining_ms: duration,
            paused: false,
        });
    }

    /// Inserts or replaces a keyed progress notification toast in place.
    pub fn upsert_keyed_notification(
        &mut self,
        key: impl Into<String>,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
        duration_ms: Option<u64>,
    ) {
        let key = key.into();
        let title = title.into();
        let message = message.into();
        if let Some(idx) = self
            .notifications
            .iter()
            .position(|t| t.key.as_deref() == Some(key.as_str()))
        {
            let mut existing = self.notifications.remove(idx);
            existing.level = level;
            existing.title = title;
            existing.message = message;
            existing.count = 1;
            existing.remaining_ms = duration_ms;
            existing.paused = false;
            self.notifications.push(existing);
            return;
        }
        while self.notifications.len() >= 3 {
            self.notifications.remove(0);
        }
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.saturating_add(1);
        self.notifications.push(ToastMessage {
            id,
            key: Some(key),
            level,
            title,
            message,
            count: 1,
            remaining_ms: duration_ms,
            paused: false,
        });
    }

    /// Replaces an active keyed progress toast with its final resolved notification.
    ///
    /// Returns `true` if a matching keyed toast was found and updated.
    pub fn resolve_keyed_notification(
        &mut self,
        key: &str,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
    ) -> bool {
        let Some(idx) = self
            .notifications
            .iter()
            .position(|t| t.key.as_deref() == Some(key))
        else {
            return false;
        };
        let mut resolved = self.notifications.remove(idx);
        resolved.key = None;
        resolved.level = level;
        resolved.title = title.into();
        resolved.message = message.into();
        resolved.count = 1;
        resolved.remaining_ms = Some(default_toast_duration_ms(level));
        resolved.paused = false;
        self.notifications.push(resolved);
        true
    }

    pub(super) fn resolve_refresh_models_toast_on_update(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_count: usize,
    ) {
        let matched = if let Some(pid) = provider_id {
            let key = Self::refresh_models_toast_key(pid);
            let exists = self
                .notifications
                .iter()
                .any(|t| t.key.as_deref() == Some(key.as_str()));
            exists.then(|| {
                let name = self
                    .providers
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| p.display_name.clone())
                    .unwrap_or_else(|| provider.display_name().to_owned());
                (key, name)
            })
        } else {
            self.providers.iter().find_map(|p| {
                if p.kind != provider {
                    return None;
                }
                let key = Self::refresh_models_toast_key(p.id);
                self.notifications
                    .iter()
                    .any(|t| t.key.as_deref() == Some(key.as_str()))
                    .then(|| (key, p.display_name.clone()))
            })
        };

        if let Some((key, provider_name)) = matched {
            self.resolve_keyed_notification(
                &key,
                NotificationLevel::Success,
                "Models refreshed",
                format!("{provider_name} · {}", format_model_count(model_count)),
            );
        }
    }

    pub(super) fn find_refresh_models_toast_key_by_name(
        &self,
        provider_name: &str,
    ) -> Option<String> {
        let needle = format!("Querying {provider_name} catalog");
        if let Some(key) = self.notifications.iter().find_map(|t| {
            let k = t.key.as_deref()?;
            (k.starts_with("refresh-models:") && t.message == needle).then(|| k.to_owned())
        }) {
            return Some(key);
        }
        self.providers.iter().find_map(|p| {
            if p.display_name != provider_name && p.kind.display_name() != provider_name {
                return None;
            }
            let key = Self::refresh_models_toast_key(p.id);
            self.notifications
                .iter()
                .any(|t| t.key.as_deref() == Some(key.as_str()))
                .then_some(key)
        })
    }

    /// Sets whether a toast's auto-dismiss timer is paused (e.g. while hovered).
    /// Returns `true` if the pause state changed.
    pub fn set_notification_paused(&mut self, id: u64, paused: bool) -> bool {
        if let Some(toast) = self.notifications.iter_mut().find(|t| t.id == id)
            && toast.paused != paused
        {
            toast.paused = paused;
            return true;
        }
        false
    }

    /// Returns `true` if any active toast has a finite auto-dismiss countdown.
    #[must_use]
    pub fn has_expiring_notifications(&self) -> bool {
        self.notifications.iter().any(|t| t.remaining_ms.is_some())
    }

    /// Advances active (non-paused) toast timers by `elapsed_ms` and removes expired toasts.
    /// Returns `true` if at least one toast was dismissed.
    pub fn advance_notification_timers(&mut self, elapsed_ms: u64) -> bool {
        let before = self.notifications.len();
        for toast in &mut self.notifications {
            if !toast.paused
                && let Some(rem) = &mut toast.remaining_ms
            {
                *rem = rem.saturating_sub(elapsed_ms);
            }
        }
        self.notifications.retain(|t| t.remaining_ms != Some(0));
        self.notifications.len() != before
    }

    /// Dismisses a single toast notification by its monotonic identifier.
    pub fn dismiss_notification(&mut self, id: u64) {
        self.notifications.retain(|t| t.id != id);
    }

    /// Returns global search hits filtered by active role and `Has Code` chips.
    #[must_use]
    pub fn filtered_search_hits(&self) -> Vec<SearchHit> {
        self.search_hits
            .iter()
            .filter(|hit| {
                let role_ok = self.global_search_role_filter.is_none_or(|r| hit.role == r);
                let code_ok = !self.global_search_has_code_only
                    || search_hit_has_code(hit, self.active_tree.as_ref());
                role_ok && code_ok
            })
            .cloned()
            .collect()
    }

    /// Returns `true` when the currently selected Quick Ask cloud provider has no API key configured.
    #[must_use]
    pub fn is_quick_ask_provider_missing_key(&self) -> bool {
        !self.quick_ask.provider.is_local()
            && !self.is_provider_ready(self.quick_ask.provider_id, self.quick_ask.provider)
    }

    /// Clears a stale missing-key Quick Ask error once the selected provider is ready.
    fn clear_stale_quick_ask_missing_key_error(&mut self) {
        if !self.quick_ask.is_streaming
            && !self.is_quick_ask_provider_missing_key()
            && self
                .quick_ask
                .error
                .as_deref()
                .is_some_and(|e| e.contains("API key is not configured"))
        {
            self.quick_ask.error = None;
        }
    }

    /// Returns the display label for the currently selected Quick Ask provider.
    #[must_use]
    pub fn quick_ask_provider_label(&self) -> String {
        if let Some(pid) = self.quick_ask.provider_id
            && let Some(cfg) = self.providers.iter().find(|c| c.id == pid)
        {
            return cfg.display_name.clone();
        }
        self.quick_ask.provider.display_name().to_owned()
    }

    /// Returns a compact display label for the currently selected Quick Ask model.
    #[must_use]
    pub fn quick_ask_model_short_name(&self) -> String {
        if let Some(pid) = self.quick_ask.provider_id
            && let Some(list) = self.models_by_provider_id.get(&pid)
            && let Some(model) = list.iter().find(|m| m.id == self.quick_ask.model_id)
        {
            return model.display_name.clone();
        }
        self.models
            .iter()
            .find(|m| m.id == self.quick_ask.model_id && m.provider_kind == self.quick_ask.provider)
            .or_else(|| self.models.iter().find(|m| m.id == self.quick_ask.model_id))
            .map_or_else(
                || short_model_label(&self.quick_ask.model_id),
                |m| m.display_name.clone(),
            )
    }

    /// Resolves the default `(provider_id, provider, model_id)` for Quick Ask:
    /// prefers the active model when ready, otherwise the first configured/reachable provider,
    /// and finally falls back to the active model (never hardcoding OpenAI `gpt-4.1-mini`).
    #[must_use]
    pub fn resolve_quick_ask_default_model(&self) -> (Option<ProviderId>, ProviderKind, String) {
        let active_pid = self.matching_active_provider_id();
        if !self.active_model_id.trim().is_empty()
            && self.is_provider_ready(active_pid, self.active_provider)
        {
            return (
                active_pid,
                self.active_provider,
                self.active_model_id.clone(),
            );
        }
        if let Some(configured) = self.first_configured_model_selection() {
            return configured;
        }
        if !self.active_model_id.trim().is_empty() {
            (
                active_pid,
                self.active_provider,
                self.active_model_id.clone(),
            )
        } else {
            (None, self.active_provider, DEFAULT_MODEL_ID.into())
        }
    }

    /// Synchronizes Quick Ask's target model to the resolved default unless the user
    /// explicitly chose a model inside Quick Ask, and clears any stale missing-key error
    /// once the active Quick Ask provider is ready.
    pub fn sync_quick_ask_model(&mut self) {
        if !self.quick_ask.custom_model_selected || self.quick_ask.model_id.trim().is_empty() {
            let (provider_id, provider, model_id) = self.resolve_quick_ask_default_model();
            self.quick_ask.provider_id = provider_id;
            self.quick_ask.provider = provider;
            self.quick_ask.model_id = model_id;
        }
        self.clear_stale_quick_ask_missing_key_error();
    }

    /// Explicitly selects a model inside Quick Ask and closes its inline picker.
    pub fn select_quick_ask_model(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: impl Into<String>,
    ) {
        self.quick_ask.provider_id = provider_id;
        self.quick_ask.provider = provider;
        self.quick_ask.model_id = model_id.into();
        self.quick_ask.custom_model_selected = true;
        self.quick_ask.model_picker_open = false;
    }

    /// Returns the ordered list of selectable models for Quick Ask's inline model picker,
    /// placing configured/reachable providers ahead of unconfigured ones.
    #[must_use]
    pub fn quick_ask_model_options(&self) -> Vec<QuickAskModelOption> {
        let mut ready = Vec::new();
        let mut unready = Vec::new();
        let mut seen: HashSet<(Option<ProviderId>, ProviderKind, String)> = HashSet::new();
        let mut seen_kind_model: HashSet<(ProviderKind, String)> = HashSet::new();

        for cfg in &self.providers {
            if let Some(list) = self.models_by_provider_id.get(&cfg.id) {
                let is_configured = self.is_provider_ready(Some(cfg.id), cfg.kind);
                for model in list {
                    let key = (Some(cfg.id), cfg.kind, model.id.clone());
                    if !seen.insert(key) {
                        continue;
                    }
                    seen_kind_model.insert((cfg.kind, model.id.clone()));
                    let option = QuickAskModelOption {
                        provider_id: Some(cfg.id),
                        provider: cfg.kind,
                        provider_label: cfg.display_name.clone(),
                        model_id: model.id.clone(),
                        display_name: model.display_name.clone(),
                        is_configured,
                    };
                    if is_configured {
                        ready.push(option);
                    } else {
                        unready.push(option);
                    }
                }
            }
        }

        for model in &self.models {
            if seen_kind_model.contains(&(model.provider_kind, model.id.clone())) {
                continue;
            }
            let matched_cfg = self
                .providers
                .iter()
                .find(|c| c.kind == model.provider_kind);
            let provider_id = matched_cfg.map(|c| c.id);
            let provider_label = matched_cfg.map_or_else(
                || model.provider_kind.display_name().to_owned(),
                |c| c.display_name.clone(),
            );
            let is_configured = self.is_provider_ready(provider_id, model.provider_kind);
            let key = (provider_id, model.provider_kind, model.id.clone());
            if !seen.insert(key) {
                continue;
            }
            let option = QuickAskModelOption {
                provider_id,
                provider: model.provider_kind,
                provider_label,
                model_id: model.id.clone(),
                display_name: model.display_name.clone(),
                is_configured,
            };
            if is_configured {
                ready.push(option);
            } else {
                unready.push(option);
            }
        }

        ready.extend(unready);
        ready
    }

    /// Returns the provider-grouped list of selectable models for the filterable model picker.
    ///
    /// Configured / online-local provider groups appear before unconfigured / offline ones,
    /// and all models belonging to the same provider stay contiguous under one group header.
    #[must_use]
    pub fn model_picker_options(&self) -> Vec<ModelPickerOption> {
        let mut groups: Vec<(bool, Vec<ModelPickerOption>)> = Vec::new();
        let mut group_indices: HashMap<(Option<ProviderId>, ProviderKind, String), usize> =
            HashMap::new();
        let mut seen: HashSet<(Option<ProviderId>, ProviderKind, String)> = HashSet::new();
        let mut seen_kind_model: HashSet<(ProviderKind, String)> = HashSet::new();

        let mut push_option =
            |provider_id: Option<ProviderId>,
             provider: ProviderKind,
             provider_label: String,
             model_id: String,
             display_name: String,
             skip_if_seen_kind: bool,
             readiness_override: Option<(bool, &'static str)>| {
                if skip_if_seen_kind && seen_kind_model.contains(&(provider, model_id.clone())) {
                    return;
                }
                let key = (provider_id, provider, model_id.clone());
                if !seen.insert(key) {
                    return;
                }
                seen_kind_model.insert((provider, model_id.clone()));
                let (is_configured, status_label) = readiness_override.unwrap_or_else(|| {
                    (
                        self.is_provider_ready(provider_id, provider),
                        self.provider_readiness_label(provider_id, provider),
                    )
                });
                let group_key = (provider_id, provider, provider_label.clone());
                let group_idx = if let Some(&idx) = group_indices.get(&group_key) {
                    idx
                } else {
                    let idx = groups.len();
                    group_indices.insert(group_key, idx);
                    groups.push((is_configured, Vec::new()));
                    idx
                };
                if let Some((_, items)) = groups.get_mut(group_idx) {
                    items.push(ModelPickerOption {
                        provider_id,
                        provider,
                        provider_label,
                        model_id,
                        display_name,
                        is_configured,
                        status_label,
                    });
                }
            };

        for cfg in &self.providers {
            if let Some(list) = self.models_by_provider_id.get(&cfg.id) {
                for model in list {
                    push_option(
                        Some(cfg.id),
                        cfg.kind,
                        cfg.display_name.clone(),
                        model.id.clone(),
                        model.display_name.clone(),
                        false,
                        None,
                    );
                }
            }
            if cfg.kind.is_local() {
                for runtime in self
                    .discovered_runtimes
                    .iter()
                    .filter(|r| r.online && r.kind == cfg.kind)
                {
                    for model in &runtime.models {
                        push_option(
                            Some(cfg.id),
                            cfg.kind,
                            cfg.display_name.clone(),
                            model.id.clone(),
                            model.display_name.clone(),
                            false,
                            Some((true, "Local · Online")),
                        );
                    }
                }
            }
            if cfg.kind != ProviderKind::OpenAiCompatible {
                for model in self.models.iter().filter(|m| m.provider_kind == cfg.kind) {
                    push_option(
                        Some(cfg.id),
                        cfg.kind,
                        cfg.display_name.clone(),
                        model.id.clone(),
                        model.display_name.clone(),
                        true,
                        None,
                    );
                }
            }
        }

        for runtime in self.discovered_runtimes.iter().filter(|r| r.online) {
            let matched_cfg = if runtime.kind == ProviderKind::OpenAiCompatible {
                let runtime_url = normalize_endpoint_url(&runtime.base_url);
                if runtime_url.is_empty() {
                    None
                } else {
                    self.providers.iter().find(|c| {
                        c.kind == ProviderKind::OpenAiCompatible
                            && normalize_endpoint_url(&c.base_url) == runtime_url
                    })
                }
            } else {
                self.providers.iter().find(|c| c.kind == runtime.kind)
            };
            let provider_id = matched_cfg.map(|c| c.id);
            let provider_label = matched_cfg
                .map_or_else(|| runtime.display_name.clone(), |c| c.display_name.clone());
            for model in &runtime.models {
                push_option(
                    provider_id,
                    runtime.kind,
                    provider_label.clone(),
                    model.id.clone(),
                    model.display_name.clone(),
                    true,
                    Some((true, "Local · Online")),
                );
            }
        }

        for model in &self.models {
            let matched_cfg = self
                .providers
                .iter()
                .find(|c| c.kind == model.provider_kind);
            let provider_id = matched_cfg.map(|c| c.id);
            let provider_label = matched_cfg.map_or_else(
                || model.provider_kind.display_name().to_owned(),
                |c| c.display_name.clone(),
            );
            push_option(
                provider_id,
                model.provider_kind,
                provider_label,
                model.id.clone(),
                model.display_name.clone(),
                true,
                None,
            );
        }

        let mut ready_out = Vec::new();
        let mut unready_out = Vec::new();
        for (is_ready, items) in groups {
            if is_ready {
                ready_out.extend(items);
            } else {
                unready_out.extend(items);
            }
        }
        ready_out.extend(unready_out);
        ready_out
    }

    /// Filters [`Self::model_picker_options`] by whitespace-separated case-insensitive tokens,
    /// matching model display name, model ID, provider label, or readiness status.
    #[must_use]
    pub fn filtered_model_picker_options(&self, query: &str) -> Vec<ModelPickerOption> {
        let trimmed = query.trim().to_lowercase();
        let all = self.model_picker_options();
        if trimmed.is_empty() {
            return all;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        all.into_iter()
            .filter(|opt| {
                let display_l = opt.display_name.to_lowercase();
                let id_l = opt.model_id.to_lowercase();
                let provider_l = opt.provider_label.to_lowercase();
                let kind_l = opt.provider.display_name().to_lowercase();
                let status_l = opt.status_label.to_lowercase();
                tokens.iter().all(|tok| {
                    display_l.contains(tok)
                        || id_l.contains(tok)
                        || provider_l.contains(tok)
                        || kind_l.contains(tok)
                        || status_l.contains(tok)
                })
            })
            .collect()
    }
}

/// Returns `true` if a [`SearchHit`] contains code markers in its snippet or backing message.
#[must_use]
pub fn search_hit_has_code(hit: &SearchHit, active_tree: Option<&ConversationTree>) -> bool {
    if hit.snippet.contains("```") || hit.snippet.contains('`') {
        return true;
    }
    if let Some(tree) = active_tree
        && let Some(msg) = tree.get(hit.message_id)
    {
        return msg.content.contains("```") || msg.content.contains('`');
    }
    false
}
