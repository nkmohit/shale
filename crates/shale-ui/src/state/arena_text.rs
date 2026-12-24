//! Cached texts of the Arena columns.

use std::sync::Arc;

use shale_core::{ArenaSession, ArenaSessionId};

use super::ShaleUiState;

/// Cached immutable `Arc<str>` snapshots for a single Arena column so repeated frames
/// share text buffers with GPUI `SharedString` / `TextView` in O(1) without deep-cloning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ArenaColumnTextEntry {
    pub(super) content: Arc<str>,
    pub(super) model_id: Arc<str>,
    content_dirty: bool,
    model_dirty: bool,
    pub(super) content_len: usize,
    model_len: usize,
}

/// Per-session cache of immutable `Arc<str>` snapshots for [`ArenaSession`] prompt and columns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ArenaTextCache {
    pub(super) session_id: Option<ArenaSessionId>,
    pub(super) prompt: Arc<str>,
    prompt_dirty: bool,
    prompt_len: usize,
    pub(super) columns: Vec<ArenaColumnTextEntry>,
    content_allocations: u64,
    prompt_allocations: u64,
}

impl ArenaTextCache {
    pub(super) fn clear(&mut self) {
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

    pub(super) fn mark_arena_column_model_dirty(&mut self, column_index: usize) {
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
}
