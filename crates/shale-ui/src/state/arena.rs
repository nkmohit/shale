//! Multi-model Arena slot management, `Arc<str>` text cache, and winner badge computation.

use std::collections::HashSet;
use std::sync::Arc;

use shale_core::{
    ArenaColumn, ArenaSession, ArenaSessionId, ArenaTarget, DEFAULT_MODEL_ID,
    DEFAULT_OPENAI_MODEL_ID, MAX_ARENA_COLUMNS, MessageStatus, ModelParams, ProviderId,
    ProviderKind,
};

use super::{
    ArenaColumnBadges, MIN_ARENA_COLUMNS, ModelPickerOption, ShaleUiState, short_model_label,
};

/// Cached immutable `Arc<str>` snapshots for a single Arena column so repeated frames
/// share text buffers with GPUI `SharedString` / `TextView` in O(1) without deep-cloning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ArenaColumnTextEntry {
    content: Arc<str>,
    model_id: Arc<str>,
    content_dirty: bool,
    model_dirty: bool,
    content_len: usize,
    model_len: usize,
}

/// Per-session cache of immutable `Arc<str>` snapshots for [`ArenaSession`] prompt and columns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ArenaTextCache {
    session_id: Option<ArenaSessionId>,
    prompt: Arc<str>,
    prompt_dirty: bool,
    prompt_len: usize,
    columns: Vec<ArenaColumnTextEntry>,
    content_allocations: u64,
    prompt_allocations: u64,
}

impl ArenaTextCache {
    fn clear(&mut self) {
        self.session_id = None;
        self.prompt = Arc::from("");
        self.prompt_dirty = false;
        self.prompt_len = 0;
        self.columns.clear();
    }

    fn sync_session_header(&mut self, session: &ArenaSession) {
        if self.session_id != Some(session.id) {
            self.session_id = Some(session.id);
            self.prompt_dirty = true;
            self.columns.clear();
        }
        if self.columns.len() != session.columns.len() {
            let old_len = self.columns.len();
            self.columns
                .resize_with(session.columns.len(), || ArenaColumnTextEntry {
                    content: Arc::from(""),
                    model_id: Arc::from(""),
                    content_dirty: true,
                    model_dirty: true,
                    content_len: 0,
                    model_len: 0,
                });
            if session.columns.len() < old_len {
                // Columns were removed/replaced; mark remaining entries dirty to stay consistent.
                for entry in &mut self.columns {
                    entry.content_dirty = true;
                    entry.model_dirty = true;
                }
            }
        }
    }
}

impl ShaleUiState {
    /// Clears cached `Arc<str>` snapshots for the active Arena session.
    pub fn invalidate_arena_text_cache(&mut self) {
        self.arena_text_cache.get_mut().clear();
    }

    pub(super) fn mark_arena_column_content_dirty(&mut self, column_index: usize) {
        if let Some(entry) = self
            .arena_text_cache
            .get_mut()
            .columns
            .get_mut(column_index)
        {
            entry.content_dirty = true;
        }
    }

    fn mark_arena_column_model_dirty(&mut self, column_index: usize) {
        if let Some(entry) = self
            .arena_text_cache
            .get_mut()
            .columns
            .get_mut(column_index)
        {
            entry.model_dirty = true;
        }
    }

    /// Returns a cached `Arc<str>` for the active Arena session prompt (O(1) clone after first read).
    #[must_use]
    pub fn arena_prompt_shared(&self) -> Option<Arc<str>> {
        let sess = self.arena_session.as_ref()?;
        let mut cache = self.arena_text_cache.borrow_mut();
        cache.sync_session_header(sess);
        if cache.prompt_dirty || cache.prompt_len != sess.prompt.len() {
            cache.prompt = Arc::from(sess.prompt.as_str());
            cache.prompt_len = sess.prompt.len();
            cache.prompt_dirty = false;
            cache.prompt_allocations = cache.prompt_allocations.saturating_add(1);
        }
        Some(Arc::clone(&cache.prompt))
    }

    /// Returns a cached `Arc<str>` for Arena column `idx`'s response text (O(1) clone while unchanged).
    #[must_use]
    pub fn arena_column_content_shared(&self, idx: usize) -> Option<Arc<str>> {
        let sess = self.arena_session.as_ref()?;
        let col = sess.columns.get(idx)?;
        let mut cache = self.arena_text_cache.borrow_mut();
        cache.sync_session_header(sess);
        let needs_alloc = cache
            .columns
            .get(idx)
            .is_some_and(|e| e.content_dirty || e.content_len != col.content.len());
        if needs_alloc {
            if let Some(entry) = cache.columns.get_mut(idx) {
                entry.content = Arc::from(col.content.as_str());
                entry.content_len = col.content.len();
                entry.content_dirty = false;
            }
            cache.content_allocations = cache.content_allocations.saturating_add(1);
        }
        cache.columns.get(idx).map(|e| Arc::clone(&e.content))
    }

    /// Returns a cached `Arc<str>` for Arena column `idx`'s model identifier (O(1) clone while unchanged).
    #[must_use]
    pub fn arena_column_model_id_shared(&self, idx: usize) -> Option<Arc<str>> {
        let sess = self.arena_session.as_ref()?;
        let col = sess.columns.get(idx)?;
        let mut cache = self.arena_text_cache.borrow_mut();
        cache.sync_session_header(sess);
        let entry = cache.columns.get_mut(idx)?;
        if entry.model_dirty
            || entry.model_len != col.model_id.len()
            || entry.model_id.as_ref() != col.model_id.as_str()
        {
            entry.model_id = Arc::from(col.model_id.as_str());
            entry.model_len = col.model_id.len();
            entry.model_dirty = false;
        }
        Some(Arc::clone(&entry.model_id))
    }

    /// Number of times an Arena column content `Arc<str>` snapshot was allocated (diagnostic/test metric).
    #[must_use]
    pub fn arena_content_cache_allocations(&self) -> u64 {
        self.arena_text_cache.borrow().content_allocations
    }

    /// Number of times the Arena prompt `Arc<str>` snapshot was allocated (diagnostic/test metric).
    #[must_use]
    pub fn arena_prompt_cache_allocations(&self) -> u64 {
        self.arena_text_cache.borrow().prompt_allocations
    }

    /// Cycles the model assigned to an Arena column through the loaded model catalog.
    pub fn cycle_arena_column_model(&mut self, col_idx: usize) {
        if self.models.is_empty() {
            return;
        }
        let Some(session) = &mut self.arena_session else {
            return;
        };
        let Some(col) = session.columns.get_mut(col_idx) else {
            return;
        };
        let current_idx = self
            .models
            .iter()
            .position(|m| m.id == col.model_id && m.provider_kind == col.provider_kind)
            .unwrap_or(0);
        let next = &self.models[(current_idx + 1) % self.models.len()];
        col.provider_kind = next.provider_kind;
        col.model_id = next.id.clone();
        self.mark_arena_column_model_dirty(col_idx);
    }

    /// Builds default Arena comparison targets from providers with configured keys
    /// or online local runtimes, falling back to `MIN_ARENA_COLUMNS` catalog models
    /// when no provider is configured yet.
    #[must_use]
    pub fn default_arena_targets(&self) -> Vec<ArenaTarget> {
        let options = self.model_picker_options();
        let ready: Vec<&ModelPickerOption> =
            options.iter().filter(|opt| opt.is_configured).collect();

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
                    params: ModelParams::default(),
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
                        params: ModelParams::default(),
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
            if !self.active_model_id.trim().is_empty() {
                let active_pid = self.matching_active_provider_id().or_else(|| {
                    self.providers
                        .iter()
                        .find(|c| c.kind == self.active_provider)
                        .map(|c| c.id)
                });
                used_models.insert((
                    active_pid,
                    self.active_provider,
                    self.active_model_id.clone(),
                ));
                targets.push(ArenaTarget {
                    provider_id: active_pid,
                    provider_kind: self.active_provider,
                    model_id: self.active_model_id.clone(),
                    params: ModelParams::default(),
                });
            }
            for opt in &options {
                if targets.len() >= MIN_ARENA_COLUMNS {
                    break;
                }
                if used_models.insert((opt.provider_id, opt.provider, opt.model_id.clone())) {
                    targets.push(ArenaTarget {
                        provider_id: opt.provider_id,
                        provider_kind: opt.provider,
                        model_id: opt.model_id.clone(),
                        params: ModelParams::default(),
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
                    params: ModelParams::default(),
                });
            }
        }

        targets
    }

    /// Synchronizes default pre-session Arena slots from configured providers and online local
    /// runtimes unless the user has explicitly customized Arena slots.
    pub fn sync_default_arena_slots(&mut self) {
        if !self.arena_slots_customized && self.arena_session.is_none() {
            self.arena_slots = self.default_arena_targets();
        }
    }

    /// Returns the exact [`ArenaTarget`] list that Arena Run will dispatch.
    #[must_use]
    pub fn resolved_arena_targets(&self) -> Vec<ArenaTarget> {
        if let Some(sess) = &self.arena_session {
            return sess
                .columns
                .iter()
                .enumerate()
                .map(|(idx, col)| {
                    let matched_pid = self
                        .arena_slots
                        .get(idx)
                        .filter(|slot| {
                            slot.provider_kind == col.provider_kind && slot.model_id == col.model_id
                        })
                        .and_then(|slot| slot.provider_id)
                        .or_else(|| {
                            self.providers
                                .iter()
                                .find(|c| c.kind == col.provider_kind)
                                .map(|c| c.id)
                        });
                    ArenaTarget {
                        provider_id: matched_pid,
                        provider_kind: col.provider_kind,
                        model_id: col.model_id.clone(),
                        params: col.params.clone(),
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

        let options = self.model_picker_options();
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
                params: ModelParams::default(),
            }
        } else {
            ArenaTarget {
                provider_id: self.matching_active_provider_id(),
                provider_kind: self.active_provider,
                model_id: self.active_model_id.clone(),
                params: ModelParams::default(),
            }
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
    /// Returns `false` while an Arena session is actively streaming. On a completed session,
    /// clears `arena_session` and keeps the updated `arena_slots` ready for the next Run so
    /// backend column indices are never mutated out from under a persisted session.
    pub fn add_arena_slot(&mut self) -> bool {
        if self.is_arena_streaming() {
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
        self.invalidate_arena_text_cache();
        self.arena_slots_customized = true;
        true
    }

    /// Removes the Arena slot/column at `idx`, enforcing at least [`MIN_ARENA_COLUMNS`] columns.
    ///
    /// Returns `false` while an Arena session is actively streaming. On a completed session,
    /// clears `arena_session` and keeps the updated `arena_slots` ready for the next Run so
    /// backend `PickArenaWinner` / stream column indices can never desynchronize.
    pub fn remove_arena_slot(&mut self, idx: usize) -> bool {
        if self.is_arena_streaming() {
            return false;
        }
        let mut slots = self.resolved_arena_targets();
        if slots.len() <= MIN_ARENA_COLUMNS || idx >= slots.len() {
            return false;
        }
        slots.remove(idx);
        self.arena_slots = slots;
        self.arena_session = None;
        self.invalidate_arena_text_cache();
        self.arena_slots_customized = true;
        true
    }

    /// Sets the model for Arena slot/column `idx` (works both before and after running a session,
    /// but is blocked while an Arena session is actively streaming).
    pub fn set_arena_slot_model(
        &mut self,
        idx: usize,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: impl Into<String>,
    ) -> bool {
        if self.is_arena_streaming() {
            return false;
        }
        let model_id = model_id.into();
        let current_len = self
            .arena_session
            .as_ref()
            .map_or(self.arena_slots.len(), |s| s.columns.len());
        if idx >= current_len {
            return false;
        }
        if self.arena_slots.len() != current_len {
            self.arena_slots = self.resolved_arena_targets();
        }
        if let Some(slot) = self.arena_slots.get_mut(idx) {
            slot.provider_id = provider_id;
            slot.provider_kind = provider;
            slot.model_id = model_id.clone();
        }
        if let Some(sess) = &mut self.arena_session
            && let Some(col) = sess.columns.get_mut(idx)
        {
            col.provider_kind = provider;
            col.model_id = model_id;
            self.mark_arena_column_model_dirty(idx);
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
/// across all eligible (non-failed, non-cancelled) columns of an [`ArenaSession`].
#[must_use]
pub fn compute_arena_badges(session: &ArenaSession) -> Vec<ArenaColumnBadges> {
    let is_eligible =
        |c: &ArenaColumn| !matches!(c.status, MessageStatus::Error(_) | MessageStatus::Cancelled);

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
        .filter_map(|c| c.latency.map(|l| l.tokens_per_sec))
        .filter(|t| t.is_finite() && *t > 0.0)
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
                    col.latency.is_some_and(|l| {
                        l.tokens_per_sec.is_finite() && (l.tokens_per_sec - m).abs() < 0.05
                    })
                }),
            }
        })
        .collect()
}
