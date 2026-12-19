//! Lazily-loaded, memory-bounded, folder-invalidated in-memory vector cache
//! for local RAG hybrid retrieval.
//!
//! Stores compact contiguous vector slabs per enabled knowledge folder:
//! - **Lexical vectors**: 256-dimensional quantized `i8` vectors (`256 B/chunk`)
//!   with precomputed inverse L2 norms (`4 B/chunk`) and SQLite `seq` rowids
//!   (`8 B/chunk`), totaling ~268 bytes per chunk (~2.6 MiB for 10k chunks,
//!   ~12.8 MiB for 50k chunks) plus key and entry metadata overhead.
//! - **Semantic vectors**: L2-normalized `f32` vectors (`dim * 4 B/chunk`) plus
//!   SQLite `seq` rowids (`8 B/chunk`), keyed by `(folder_id, model_id, dim)`
//!   plus key and entry metadata overhead.
//!
//! Slabs are loaded lazily from SQLite one folder at a time, shared lock-free
//! across concurrent readers via `Arc`, evicted strictly LRU before allocating
//! incoming slabs under [`MAX_VECTOR_CACHE_BYTES`] so peak live slab memory stays
//! bounded even across multi-folder queries, and invalidated immediately whenever
//! a folder is re-indexed, removed, or toggled. Empty slabs are never cached so
//! distinct model probes cannot grow the cache map unboundedly. Folders whose
//! vectors exceed the cache memory bound fall back automatically to
//! constant-memory streaming SQLite scans.

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};

use super::EMBEDDING_DIM;
use super::embeddings::{cosine_similarity_f32_le, cosine_similarity_quantized};
use super::retrieval::{
    count_eligible_semantic_chunks_for_folder, has_eligible_semantic_chunk_for_folder,
};
use super::{MIN_SEMANTIC_SIMILARITY, MIN_VECTOR_SIMILARITY};

/// Hard memory ceiling for the per-`Store` lazily-loaded knowledge vector cache (64 MiB).
pub const MAX_VECTOR_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Hard safety ceiling on chunks evaluated during Stage 2 vector scoring per query.
///
/// Queries over corpora exceeding this bound set
/// `KnowledgeSearchResult::vector_scan_truncated = true` instead of silently
/// omitting rows.
pub const MAX_VECTOR_SCAN_CHUNKS: usize = 250_000;

/// Approximate heap bytes per lexical chunk slab entry (`256 B` vector + `8 B` rowid + `4 B` inv_norm).
const LEXICAL_BYTES_PER_CHUNK: usize = EMBEDDING_DIM + size_of::<i64>() + size_of::<f32>();

/// Diagnostic snapshot of [`crate::Store`]'s in-memory knowledge vector cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorCacheStats {
    /// Cached folder slabs currently resident for lexical vectors.
    pub lexical_folders: usize,
    /// Cached `(folder, model, dim)` slabs currently resident for semantic vectors.
    pub semantic_folders: usize,
    /// Total chunks currently resident across lexical slabs.
    pub lexical_chunks: usize,
    /// Total chunks currently resident across semantic slabs.
    pub semantic_chunks: usize,
    /// Approximate heap bytes currently occupied by all cached slabs
    /// (including map key and entry overhead).
    pub approx_bytes: usize,
    /// Approximate heap bytes currently live across cached and in-flight query slabs.
    #[serde(default)]
    pub live_bytes: usize,
    /// Peak approximate live slab bytes observed across cached and in-flight query slabs.
    #[serde(default)]
    pub peak_live_bytes: usize,
    /// Configured upper bound on cache memory in bytes.
    pub max_bytes: usize,
    /// Configured hard upper bound on chunks scanned per query.
    pub max_scan_chunks: usize,
    /// Cumulative folder-slab cache hits.
    pub hits: u64,
    /// Cumulative folder-slab cache misses (SQLite loads or streaming fallbacks).
    pub misses: u64,
}

/// Snapshot-visible folder version stamp read from `knowledge_folders`.
///
/// `chunk_revision` is incremented atomically inside every chunk-mutating
/// SQLite transaction (including intermediate batched reindex transactions), so
/// a WAL reader pinned to an older snapshot can never match or overwrite a newer
/// snapshot's vectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FolderStamp {
    pub(super) chunk_count: i64,
    pub(super) last_indexed_at: Option<i64>,
    pub(super) chunk_revision: i64,
}

/// Enabled knowledge folder metadata resolved at the start of a read snapshot.
#[derive(Debug, Clone)]
pub(super) struct EnabledFolderMeta {
    pub(super) id: String,
    pub(super) stamp: FolderStamp,
}

/// Coverage telemetry from Stage 2 vector scoring.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct VectorScanReport {
    pub(super) scanned_chunks: usize,
    pub(super) eligible_chunks: usize,
    pub(super) truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SemanticCacheKey {
    folder_id: String,
    model_id: String,
    dim: usize,
}

/// Tracks actual live bytes across all resident and in-flight `Arc` slabs.
#[derive(Debug, Default)]
struct LiveBytesTracker {
    current: AtomicUsize,
    peak: AtomicUsize,
}

impl LiveBytesTracker {
    fn add(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let next = self
            .current
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes);
        let mut prev = self.peak.load(Ordering::Relaxed);
        while next > prev {
            match self
                .peak
                .compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
    }

    fn sub(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.current.fetch_sub(bytes, Ordering::Relaxed);
    }

    fn current(&self) -> usize {
        self.current.load(Ordering::Relaxed)
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn reset_peak(&self) {
        let cur = self.current.load(Ordering::Relaxed);
        self.peak.store(cur, Ordering::Relaxed);
    }
}

/// RAII accounting guard owned by each slab so `LiveBytesTracker` reflects true
/// slab lifetimes until the final `Arc` reference drops.
#[derive(Debug)]
struct LiveBytesGuard {
    tracker: Arc<LiveBytesTracker>,
    bytes: usize,
}

impl LiveBytesGuard {
    fn new(tracker: Arc<LiveBytesTracker>, bytes: usize) -> Self {
        tracker.add(bytes);
        Self { tracker, bytes }
    }
}

impl Drop for LiveBytesGuard {
    fn drop(&mut self) {
        self.tracker.sub(self.bytes);
    }
}

enum LoadOutcome<T> {
    Loaded(T),
    Empty,
    Oversized,
}

/// Evicted slab references collected under the cache write lock and dropped
/// after releasing the lock (and before allocating an incoming slab).
#[allow(dead_code)]
enum EvictedSlab {
    Lexical(Arc<FolderLexicalSlab>),
    Semantic(Arc<FolderSemanticSlab>),
}

/// Approximate fixed + key heap overhead for one cached lexical folder entry.
fn lexical_entry_overhead(folder_id: &str) -> usize {
    size_of::<String>()
        .saturating_add(folder_id.len())
        .saturating_add(size_of::<CachedEntry<FolderLexicalSlab>>())
        .saturating_add(size_of::<FolderLexicalSlab>())
}

/// Approximate fixed + key heap overhead for one cached semantic folder entry.
fn semantic_entry_overhead(key: &SemanticCacheKey) -> usize {
    size_of::<SemanticCacheKey>()
        .saturating_add(key.folder_id.len())
        .saturating_add(key.model_id.len())
        .saturating_add(size_of::<CachedEntry<FolderSemanticSlab>>())
        .saturating_add(size_of::<FolderSemanticSlab>())
}

#[derive(Debug)]
struct FolderLexicalSlab {
    stamp: FolderStamp,
    rowids: Vec<i64>,
    inv_norms: Vec<f32>,
    vectors: Vec<i8>,
    approx_bytes: usize,
    _live_guard: LiveBytesGuard,
}

impl FolderLexicalSlab {
    fn len(&self) -> usize {
        self.rowids.len()
    }

    fn is_empty(&self) -> bool {
        self.rowids.is_empty()
    }

    fn load_from_sqlite(
        conn: &Connection,
        folder: &EnabledFolderMeta,
        expected_chunks: usize,
        overhead: usize,
        max_bytes: usize,
        live_tracker: &Arc<LiveBytesTracker>,
    ) -> StoreResult<LoadOutcome<Self>> {
        if max_bytes == 0 || overhead >= max_bytes {
            return Ok(LoadOutcome::Oversized);
        }
        let max_chunks = (max_bytes - overhead) / LEXICAL_BYTES_PER_CHUNK;
        if max_chunks == 0 || expected_chunks > max_chunks {
            return Ok(LoadOutcome::Oversized);
        }

        let initial_cap = expected_chunks.min(max_chunks);
        let mut rowids = Vec::with_capacity(initial_cap);
        let mut inv_norms = Vec::with_capacity(initial_cap);
        let mut vectors = Vec::with_capacity(initial_cap.saturating_mul(EMBEDDING_DIM));

        let mut stmt = conn.prepare_cached(
            "SELECT seq, vector_blob
             FROM knowledge_chunks
             WHERE folder_id = ?1
             ORDER BY seq ASC",
        )?;
        let mut rows = stmt.query(params![folder.id])?;

        while let Some(row) = rows.next()? {
            let rowid: i64 = row.get(0)?;
            let blob = row
                .get_ref(1)?
                .as_blob_or_null()
                .map_err(|e| StoreError::corrupt("knowledge chunk vector_blob", e))?;
            let Some(blob) = blob else { continue };
            if blob.len() != EMBEDDING_DIM {
                continue;
            }
            if rowids.len() >= max_chunks {
                return Ok(LoadOutcome::Oversized);
            }

            let mut norm_sq = 0.0_f32;
            for &raw_byte in blob {
                let v = raw_byte as i8;
                let vf = f32::from(v);
                norm_sq += vf * vf;
                vectors.push(v);
            }
            let denom = norm_sq.sqrt();
            let inv_norm = if denom > f32::EPSILON {
                1.0_f32 / denom
            } else {
                0.0_f32
            };

            rowids.push(rowid);
            inv_norms.push(inv_norm);
        }

        if rowids.is_empty() {
            return Ok(LoadOutcome::Empty);
        }

        rowids.shrink_to_fit();
        inv_norms.shrink_to_fit();
        vectors.shrink_to_fit();

        let approx_bytes = overhead
            .saturating_add(rowids.capacity().saturating_mul(size_of::<i64>()))
            .saturating_add(inv_norms.capacity().saturating_mul(size_of::<f32>()))
            .saturating_add(vectors.capacity().saturating_mul(size_of::<i8>()));
        if approx_bytes > max_bytes {
            return Ok(LoadOutcome::Oversized);
        }

        let live_guard = LiveBytesGuard::new(Arc::clone(live_tracker), approx_bytes);
        Ok(LoadOutcome::Loaded(Self {
            stamp: folder.stamp,
            rowids,
            inv_norms,
            vectors,
            approx_bytes,
            _live_guard: live_guard,
        }))
    }

    fn score_into(
        &self,
        query: &[f32; EMBEDDING_DIM],
        limit: usize,
        acc: &mut TopKAccumulator,
    ) -> usize {
        let count = self.rowids.len().min(limit);
        let (chunks, _) = self.vectors.as_chunks::<EMBEDDING_DIM>();
        for idx in 0..count {
            let inv_norm = self.inv_norms[idx];
            if inv_norm == 0.0 {
                continue;
            }
            let dot = dot_f32_i8_256(query, &chunks[idx]);
            let sim = (dot * inv_norm).clamp(-1.0, 1.0);
            acc.consider(self.rowids[idx], sim);
        }
        count
    }
}

#[derive(Debug)]
struct FolderSemanticSlab {
    stamp: FolderStamp,
    dim: usize,
    rowids: Vec<i64>,
    vectors: Vec<f32>,
    approx_bytes: usize,
    _live_guard: LiveBytesGuard,
}

impl FolderSemanticSlab {
    fn len(&self) -> usize {
        self.rowids.len()
    }

    fn is_empty(&self) -> bool {
        self.rowids.is_empty()
    }

    #[allow(clippy::too_many_arguments)]
    fn load_from_sqlite(
        conn: &Connection,
        folder: &EnabledFolderMeta,
        model_id: &str,
        dim: usize,
        expected_chunks: usize,
        overhead: usize,
        max_bytes: usize,
        live_tracker: &Arc<LiveBytesTracker>,
    ) -> StoreResult<LoadOutcome<Self>> {
        if dim == 0 || expected_chunks == 0 {
            return Ok(LoadOutcome::Empty);
        }
        let bytes_per_chunk = dim
            .saturating_mul(size_of::<f32>())
            .saturating_add(size_of::<i64>());
        if max_bytes == 0 || overhead >= max_bytes || bytes_per_chunk == 0 {
            return Ok(LoadOutcome::Oversized);
        }
        let max_chunks = (max_bytes - overhead) / bytes_per_chunk;
        if max_chunks == 0 || expected_chunks > max_chunks {
            return Ok(LoadOutcome::Oversized);
        }

        let expected_blob_len = dim.saturating_mul(size_of::<f32>());
        let initial_cap = expected_chunks.min(max_chunks);
        let mut rowids = Vec::with_capacity(initial_cap);
        let mut vectors = Vec::with_capacity(initial_cap.saturating_mul(dim));
        let mut decoded = Vec::with_capacity(dim);

        let mut stmt = conn.prepare_cached(
            "SELECT seq, semantic_vector_blob
             FROM knowledge_chunks
             WHERE folder_id = ?1
               AND semantic_model = ?2
               AND semantic_vector_blob IS NOT NULL
             ORDER BY seq ASC",
        )?;
        let mut rows = stmt.query(params![folder.id, model_id])?;

        while let Some(row) = rows.next()? {
            let rowid: i64 = row.get(0)?;
            let blob = row
                .get_ref(1)?
                .as_blob_or_null()
                .map_err(|e| StoreError::corrupt("knowledge chunk semantic_vector_blob", e))?;
            let Some(blob) = blob else { continue };
            if blob.len() != expected_blob_len {
                continue;
            }
            if rowids.len() >= max_chunks {
                return Ok(LoadOutcome::Oversized);
            }

            decoded.clear();
            let mut norm_sq = 0.0_f64;
            let mut valid = true;
            let (chunks, rem) = blob.as_chunks::<4>();
            if !rem.is_empty() {
                continue;
            }
            for &bytes in chunks {
                let v = f32::from_le_bytes(bytes);
                if !v.is_finite() {
                    valid = false;
                    break;
                }
                let vf = f64::from(v);
                norm_sq += vf * vf;
                decoded.push(v);
            }
            if !valid {
                continue;
            }
            let norm = norm_sq.sqrt();
            if !norm.is_finite() || norm <= f64::from(f32::EPSILON) {
                continue;
            }

            rowids.push(rowid);
            if (norm - 1.0).abs() <= 1e-5 {
                vectors.extend_from_slice(&decoded);
            } else {
                for &v in &decoded {
                    vectors.push((f64::from(v) / norm) as f32);
                }
            }
        }

        if rowids.is_empty() {
            return Ok(LoadOutcome::Empty);
        }

        rowids.shrink_to_fit();
        vectors.shrink_to_fit();

        let approx_bytes = overhead
            .saturating_add(rowids.capacity().saturating_mul(size_of::<i64>()))
            .saturating_add(vectors.capacity().saturating_mul(size_of::<f32>()));
        if approx_bytes > max_bytes {
            return Ok(LoadOutcome::Oversized);
        }

        let live_guard = LiveBytesGuard::new(Arc::clone(live_tracker), approx_bytes);
        Ok(LoadOutcome::Loaded(Self {
            stamp: folder.stamp,
            dim,
            rowids,
            vectors,
            approx_bytes,
            _live_guard: live_guard,
        }))
    }

    fn score_into(&self, query_unit: &[f32], limit: usize, acc: &mut TopKAccumulator) -> usize {
        if self.dim == 0 || query_unit.len() != self.dim {
            return 0;
        }
        let count = self.rowids.len().min(limit);
        for idx in 0..count {
            let start = idx * self.dim;
            let vec = &self.vectors[start..start + self.dim];
            let sim = dot_f32_unit(query_unit, vec).clamp(-1.0, 1.0);
            acc.consider(self.rowids[idx], sim);
        }
        count
    }
}

struct CachedEntry<T> {
    slab: Arc<T>,
    last_used: AtomicU64,
}

struct VectorCacheState {
    max_bytes: usize,
    max_scan_chunks: usize,
    total_bytes: usize,
    generation: u64,
    lexical: HashMap<String, CachedEntry<FolderLexicalSlab>>,
    semantic: HashMap<SemanticCacheKey, CachedEntry<FolderSemanticSlab>>,
}

impl VectorCacheState {
    fn new(max_bytes: usize, max_scan_chunks: usize) -> Self {
        Self {
            max_bytes,
            max_scan_chunks,
            total_bytes: 0,
            generation: 0,
            lexical: HashMap::new(),
            semantic: HashMap::new(),
        }
    }

    fn evict_until_fits(&mut self, incoming_bytes: usize, evicted: &mut Vec<EvictedSlab>) {
        if incoming_bytes > self.max_bytes {
            return;
        }
        while self.total_bytes.saturating_add(incoming_bytes) > self.max_bytes {
            let oldest_lexical = self
                .lexical
                .iter()
                .map(|(k, v)| (v.last_used.load(Ordering::Relaxed), k.clone()))
                .min_by_key(|(tick, _)| *tick);
            let oldest_semantic = self
                .semantic
                .iter()
                .map(|(k, v)| (v.last_used.load(Ordering::Relaxed), k.clone()))
                .min_by_key(|(tick, _)| *tick);

            match (oldest_lexical, oldest_semantic) {
                (Some((lex_tick, lex_key)), Some((sem_tick, sem_key))) => {
                    if lex_tick <= sem_tick {
                        if let Some(removed) = self.lexical.remove(&lex_key) {
                            self.total_bytes =
                                self.total_bytes.saturating_sub(removed.slab.approx_bytes);
                            evicted.push(EvictedSlab::Lexical(removed.slab));
                        }
                    } else if let Some(removed) = self.semantic.remove(&sem_key) {
                        self.total_bytes =
                            self.total_bytes.saturating_sub(removed.slab.approx_bytes);
                        evicted.push(EvictedSlab::Semantic(removed.slab));
                    }
                }
                (Some((_, lex_key)), None) => {
                    if let Some(removed) = self.lexical.remove(&lex_key) {
                        self.total_bytes =
                            self.total_bytes.saturating_sub(removed.slab.approx_bytes);
                        evicted.push(EvictedSlab::Lexical(removed.slab));
                    }
                }
                (None, Some((_, sem_key))) => {
                    if let Some(removed) = self.semantic.remove(&sem_key) {
                        self.total_bytes =
                            self.total_bytes.saturating_sub(removed.slab.approx_bytes);
                        evicted.push(EvictedSlab::Semantic(removed.slab));
                    }
                }
                (None, None) => {
                    self.total_bytes = 0;
                    break;
                }
            }
        }
    }

    fn insert_lexical(
        &mut self,
        folder_id: String,
        slab: Arc<FolderLexicalSlab>,
        tick: u64,
    ) -> Vec<EvictedSlab> {
        let mut evicted = Vec::new();
        if slab.is_empty() || slab.approx_bytes > self.max_bytes {
            return evicted;
        }
        if let Some(existing) = self.lexical.get(&folder_id)
            && existing.slab.stamp.chunk_revision > slab.stamp.chunk_revision
        {
            return evicted;
        }
        if let Some(prev) = self.lexical.remove(&folder_id) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.slab.approx_bytes);
            evicted.push(EvictedSlab::Lexical(prev.slab));
        }
        self.evict_until_fits(slab.approx_bytes, &mut evicted);
        if self.total_bytes.saturating_add(slab.approx_bytes) <= self.max_bytes {
            self.total_bytes = self.total_bytes.saturating_add(slab.approx_bytes);
            self.lexical.insert(
                folder_id,
                CachedEntry {
                    slab,
                    last_used: AtomicU64::new(tick),
                },
            );
        }
        evicted
    }

    fn insert_semantic(
        &mut self,
        key: SemanticCacheKey,
        slab: Arc<FolderSemanticSlab>,
        tick: u64,
    ) -> Vec<EvictedSlab> {
        let mut evicted = Vec::new();
        if slab.is_empty() || slab.approx_bytes > self.max_bytes {
            return evicted;
        }
        if let Some(existing) = self.semantic.get(&key)
            && existing.slab.stamp.chunk_revision > slab.stamp.chunk_revision
        {
            return evicted;
        }
        if let Some(prev) = self.semantic.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.slab.approx_bytes);
            evicted.push(EvictedSlab::Semantic(prev.slab));
        }
        self.evict_until_fits(slab.approx_bytes, &mut evicted);
        if self.total_bytes.saturating_add(slab.approx_bytes) <= self.max_bytes {
            self.total_bytes = self.total_bytes.saturating_add(slab.approx_bytes);
            self.semantic.insert(
                key,
                CachedEntry {
                    slab,
                    last_used: AtomicU64::new(tick),
                },
            );
        }
        evicted
    }
}

/// Thread-safe, lazily-loaded, memory-bounded per-folder vector index cache on [`crate::Store`].
pub(crate) struct VectorIndexCache {
    state: RwLock<VectorCacheState>,
    live_bytes: Arc<LiveBytesTracker>,
    access_clock: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Default for VectorIndexCache {
    fn default() -> Self {
        Self::new(MAX_VECTOR_CACHE_BYTES, MAX_VECTOR_SCAN_CHUNKS)
    }
}

impl VectorIndexCache {
    pub(crate) fn new(max_bytes: usize, max_scan_chunks: usize) -> Self {
        Self {
            state: RwLock::new(VectorCacheState::new(max_bytes, max_scan_chunks)),
            live_bytes: Arc::new(LiveBytesTracker::default()),
            access_clock: AtomicU64::new(1),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    fn next_tick(&self) -> u64 {
        self.access_clock.fetch_add(1, Ordering::Relaxed)
    }

    /// Reads the current invalidation generation.
    ///
    /// Callers MUST capture this generation BEFORE establishing a SQLite WAL
    /// read snapshot so any invalidation triggered by a concurrent write batch
    /// that commits after the snapshot is pinned strictly advances the
    /// generation and prevents stale slab publication.
    pub(super) fn generation(&self) -> StoreResult<u64> {
        let state = self.state.read().map_err(|_| StoreError::LockPoisoned)?;
        Ok(state.generation)
    }

    /// Pre-evicts LRU cache entries before allocating an incoming slab of size
    /// `incoming_bytes` and drops the evicted `Arc`s outside the cache lock so
    /// their backing memory is reclaimed prior to allocation.
    fn evict_for_incoming(&self, incoming_bytes: usize) -> StoreResult<()> {
        let evicted = {
            let mut state = self.state.write().map_err(|_| StoreError::LockPoisoned)?;
            let mut evicted = Vec::new();
            state.evict_until_fits(incoming_bytes, &mut evicted);
            evicted
        };
        drop(evicted);
        Ok(())
    }

    /// Invalidates all cached lexical and semantic slabs for `folder_id` and
    /// bumps the cache generation so in-flight loads cannot insert stale data.
    pub(crate) fn invalidate_folder(&self, folder_id: &str) {
        let evicted = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.generation = state.generation.wrapping_add(1);
            let mut evicted = Vec::new();
            if let Some(removed) = state.lexical.remove(folder_id) {
                state.total_bytes = state.total_bytes.saturating_sub(removed.slab.approx_bytes);
                evicted.push(EvictedSlab::Lexical(removed.slab));
            }
            let matching_keys: Vec<SemanticCacheKey> = state
                .semantic
                .keys()
                .filter(|k| k.folder_id == folder_id)
                .cloned()
                .collect();
            for key in matching_keys {
                if let Some(removed) = state.semantic.remove(&key) {
                    state.total_bytes = state.total_bytes.saturating_sub(removed.slab.approx_bytes);
                    evicted.push(EvictedSlab::Semantic(removed.slab));
                }
            }
            evicted
        };
        drop(evicted);
    }

    /// Evicts every cached vector slab immediately.
    pub(crate) fn clear(&self) {
        let evicted = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.generation = state.generation.wrapping_add(1);
            let mut evicted = Vec::with_capacity(state.lexical.len() + state.semantic.len());
            for (_, entry) in state.lexical.drain() {
                evicted.push(EvictedSlab::Lexical(entry.slab));
            }
            for (_, entry) in state.semantic.drain() {
                evicted.push(EvictedSlab::Semantic(entry.slab));
            }
            state.total_bytes = 0;
            evicted
        };
        drop(evicted);
    }

    /// Current approximate heap bytes occupied by cached slabs.
    pub(crate) fn approx_bytes(&self) -> usize {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total_bytes
    }

    /// Returns a diagnostic snapshot of cache occupancy, live bytes, bounds,
    /// and hit/miss counters.
    pub(crate) fn stats(&self) -> VectorCacheStats {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lexical_chunks = state.lexical.values().map(|e| e.slab.len()).sum();
        let semantic_chunks = state.semantic.values().map(|e| e.slab.len()).sum();
        VectorCacheStats {
            lexical_folders: state.lexical.len(),
            semantic_folders: state.semantic.len(),
            lexical_chunks,
            semantic_chunks,
            approx_bytes: state.total_bytes,
            live_bytes: self.live_bytes.current(),
            peak_live_bytes: self.live_bytes.peak(),
            max_bytes: state.max_bytes,
            max_scan_chunks: state.max_scan_chunks,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
        }
    }

    /// Updates memory and scan limits (used in unit tests to verify LRU eviction,
    /// peak live byte ceilings, and scan-truncation signaling deterministically).
    #[cfg(test)]
    pub(crate) fn set_limits_for_test(&self, max_bytes: usize, max_scan_chunks: usize) {
        let evicted = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.generation = state.generation.wrapping_add(1);
            state.max_bytes = max_bytes;
            state.max_scan_chunks = max_scan_chunks;
            let mut evicted = Vec::new();
            state.evict_until_fits(0, &mut evicted);
            evicted
        };
        drop(evicted);
        self.live_bytes.reset_peak();
    }

    /// Returns `true` if at least one enabled folder has eligible semantic
    /// chunks matching `(model_id, dim)` without loading any slabs into memory.
    pub(super) fn has_eligible_semantic_chunks(
        &self,
        conn: &Connection,
        enabled_folders: &[EnabledFolderMeta],
        model_id: &str,
        dim: usize,
    ) -> StoreResult<bool> {
        if dim == 0 || enabled_folders.is_empty() {
            return Ok(false);
        }

        // Fast path: check resident slabs under a shared read lock (zero SQL on warm queries).
        {
            let state = self.state.read().map_err(|_| StoreError::LockPoisoned)?;
            for folder in enabled_folders {
                let key = SemanticCacheKey {
                    folder_id: folder.id.clone(),
                    model_id: model_id.to_owned(),
                    dim,
                };
                if let Some(entry) = state.semantic.get(&key)
                    && entry.slab.stamp == folder.stamp
                    && !entry.slab.is_empty()
                {
                    return Ok(true);
                }
            }
        }

        // Cold path: indexed LIMIT 1 probe per folder — allocates no slabs and mutates no cache.
        let expected_blob_len = dim.saturating_mul(size_of::<f32>());
        for folder in enabled_folders {
            if has_eligible_semantic_chunk_for_folder(
                conn,
                &folder.id,
                model_id,
                expected_blob_len,
            )? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Scores lexical 256-dim quantized vectors across `enabled_folders`, lazily
    /// loading, scoring, and releasing one folder slab at a time while enforcing
    /// both the cache byte bound and hard chunk-scan safety bound.
    pub(super) fn scan_lexical(
        &self,
        conn: &Connection,
        enabled_folders: &[EnabledFolderMeta],
        query_vec: &[f32; EMBEDDING_DIM],
        top_n: usize,
        snapshot_gen: u64,
    ) -> StoreResult<(Vec<(i64, f32)>, VectorScanReport)> {
        let (max_bytes, max_scan_chunks) = {
            let state = self.state.read().map_err(|_| StoreError::LockPoisoned)?;
            (state.max_bytes, state.max_scan_chunks)
        };

        let mut acc = TopKAccumulator::new(top_n, MIN_VECTOR_SIMILARITY);
        let mut remaining_budget = max_scan_chunks;
        let mut scanned_chunks = 0usize;
        let mut eligible_chunks = 0usize;
        let mut truncated = false;

        for folder in enabled_folders {
            let folder_chunks_meta = usize::try_from(folder.stamp.chunk_count).unwrap_or(0);
            if remaining_budget == 0 {
                let cached_len = {
                    let state = self.state.read().map_err(|_| StoreError::LockPoisoned)?;
                    state.lexical.get(&folder.id).and_then(|entry| {
                        (entry.slab.stamp == folder.stamp).then_some(entry.slab.len())
                    })
                };
                let folder_eligible = cached_len.unwrap_or(folder_chunks_meta);
                eligible_chunks = eligible_chunks.saturating_add(folder_eligible);
                if folder_eligible > 0 {
                    truncated = true;
                }
                continue;
            }

            // Fast path: check resident slab under a shared read lock.
            let cached_slab = {
                let state = self.state.read().map_err(|_| StoreError::LockPoisoned)?;
                state.lexical.get(&folder.id).and_then(|entry| {
                    if entry.slab.stamp == folder.stamp {
                        entry.last_used.store(self.next_tick(), Ordering::Relaxed);
                        Some(Arc::clone(&entry.slab))
                    } else {
                        None
                    }
                })
            };

            if let Some(slab) = cached_slab {
                self.hits.fetch_add(1, Ordering::Relaxed);
                let slab_len = slab.len();
                eligible_chunks = eligible_chunks.saturating_add(slab_len);
                let scored = slab.score_into(query_vec, remaining_budget, &mut acc);
                scanned_chunks = scanned_chunks.saturating_add(scored);
                remaining_budget = remaining_budget.saturating_sub(scored);
                if scored < slab_len {
                    truncated = true;
                }
                drop(slab);
                continue;
            }

            self.misses.fetch_add(1, Ordering::Relaxed);
            let overhead = lexical_entry_overhead(&folder.id);
            let estimated_bytes =
                overhead.saturating_add(folder_chunks_meta.saturating_mul(LEXICAL_BYTES_PER_CHUNK));

            let load_outcome = if max_bytes > 0 && estimated_bytes <= max_bytes {
                if folder_chunks_meta > 0 {
                    self.evict_for_incoming(estimated_bytes)?;
                }
                FolderLexicalSlab::load_from_sqlite(
                    conn,
                    folder,
                    folder_chunks_meta,
                    overhead,
                    max_bytes,
                    &self.live_bytes,
                )?
            } else {
                LoadOutcome::Oversized
            };

            match load_outcome {
                LoadOutcome::Loaded(loaded) => {
                    let slab = Arc::new(loaded);
                    let evicted = {
                        let mut state = self.state.write().map_err(|_| StoreError::LockPoisoned)?;
                        if state.generation == snapshot_gen {
                            state.insert_lexical(
                                folder.id.clone(),
                                Arc::clone(&slab),
                                self.next_tick(),
                            )
                        } else {
                            Vec::new()
                        }
                    };
                    drop(evicted);

                    let slab_len = slab.len();
                    eligible_chunks = eligible_chunks.saturating_add(slab_len);
                    let scored = slab.score_into(query_vec, remaining_budget, &mut acc);
                    scanned_chunks = scanned_chunks.saturating_add(scored);
                    remaining_budget = remaining_budget.saturating_sub(scored);
                    if scored < slab_len {
                        truncated = true;
                    }
                    drop(slab);
                }
                LoadOutcome::Empty => {
                    // Empty folders are never cached.
                }
                LoadOutcome::Oversized => {
                    // Folder exceeds cache byte cap: stream directly from SQLite in constant RAM.
                    let (streamed, more_rows) = stream_lexical_folder_from_sqlite(
                        conn,
                        &folder.id,
                        query_vec,
                        remaining_budget,
                        &mut acc,
                    )?;
                    let folder_eligible = folder_chunks_meta.max(streamed);
                    eligible_chunks = eligible_chunks.saturating_add(folder_eligible);
                    scanned_chunks = scanned_chunks.saturating_add(streamed);
                    remaining_budget = remaining_budget.saturating_sub(streamed);
                    if more_rows || streamed < folder_eligible {
                        truncated = true;
                    }
                }
            }
        }

        Ok((
            acc.finish(),
            VectorScanReport {
                scanned_chunks,
                eligible_chunks,
                truncated,
            },
        ))
    }

    /// Scores neural semantic vectors across `enabled_folders` matching
    /// `(model_id, query_unit.len())` one folder at a time:
    /// - Enforces `max_scan_chunks` before loading subsequent folders (counting
    ///   remaining eligible chunks without allocating slabs).
    /// - Pre-evicts LRU slabs before allocating an incoming slab and releases
    ///   each folder's `Arc` immediately after scoring so peak live slab memory
    ///   across multi-folder queries stays bounded by `max_bytes`.
    /// - Skips empty slabs so distinct model probes never accumulate entries.
    /// - Refuses to publish slabs loaded from stale WAL snapshots.
    pub(super) fn scan_semantic(
        &self,
        conn: &Connection,
        enabled_folders: &[EnabledFolderMeta],
        query_unit: &[f32],
        model_id: &str,
        top_n: usize,
        snapshot_gen: u64,
    ) -> StoreResult<(Vec<(i64, f32)>, VectorScanReport)> {
        let dim = query_unit.len();
        if dim == 0 {
            return Ok((Vec::new(), VectorScanReport::default()));
        }

        let (max_bytes, max_scan_chunks) = {
            let state = self.state.read().map_err(|_| StoreError::LockPoisoned)?;
            (state.max_bytes, state.max_scan_chunks)
        };
        let expected_blob_len = dim.saturating_mul(size_of::<f32>());
        let bytes_per_chunk = expected_blob_len.saturating_add(size_of::<i64>());

        let mut acc = TopKAccumulator::new(top_n, MIN_SEMANTIC_SIMILARITY);
        let mut remaining_budget = max_scan_chunks;
        let mut scanned_chunks = 0usize;
        let mut eligible_chunks = 0usize;
        let mut truncated = false;

        for folder in enabled_folders {
            let key = SemanticCacheKey {
                folder_id: folder.id.clone(),
                model_id: model_id.to_owned(),
                dim,
            };

            if remaining_budget == 0 {
                // Hard scan limit reached: count remaining eligible chunks without
                // allocating or retaining any additional folder slabs.
                let cached_len = {
                    let state = self.state.read().map_err(|_| StoreError::LockPoisoned)?;
                    state.semantic.get(&key).and_then(|entry| {
                        (entry.slab.stamp == folder.stamp).then_some(entry.slab.len())
                    })
                };
                let folder_eligible = match cached_len {
                    Some(len) => len,
                    None => usize::try_from(count_eligible_semantic_chunks_for_folder(
                        conn,
                        &folder.id,
                        model_id,
                        expected_blob_len,
                    )?)
                    .unwrap_or(0),
                };
                eligible_chunks = eligible_chunks.saturating_add(folder_eligible);
                if folder_eligible > 0 {
                    truncated = true;
                }
                continue;
            }

            // Fast path: check resident slab under a shared read lock.
            let cached_slab = {
                let state = self.state.read().map_err(|_| StoreError::LockPoisoned)?;
                state.semantic.get(&key).and_then(|entry| {
                    if entry.slab.stamp == folder.stamp {
                        entry.last_used.store(self.next_tick(), Ordering::Relaxed);
                        Some(Arc::clone(&entry.slab))
                    } else {
                        None
                    }
                })
            };

            if let Some(slab) = cached_slab {
                self.hits.fetch_add(1, Ordering::Relaxed);
                let slab_len = slab.len();
                eligible_chunks = eligible_chunks.saturating_add(slab_len);
                let scored = slab.score_into(query_unit, remaining_budget, &mut acc);
                scanned_chunks = scanned_chunks.saturating_add(scored);
                remaining_budget = remaining_budget.saturating_sub(scored);
                if scored < slab_len {
                    truncated = true;
                }
                drop(slab);
                continue;
            }

            self.misses.fetch_add(1, Ordering::Relaxed);
            let expected_chunks = usize::try_from(count_eligible_semantic_chunks_for_folder(
                conn,
                &folder.id,
                model_id,
                expected_blob_len,
            )?)
            .unwrap_or(0);
            if expected_chunks == 0 {
                // Skip empty semantic folders without allocating or caching negative keys.
                continue;
            }

            let overhead = semantic_entry_overhead(&key);
            let estimated_bytes =
                overhead.saturating_add(expected_chunks.saturating_mul(bytes_per_chunk));

            let load_outcome = if max_bytes > 0 && estimated_bytes <= max_bytes {
                self.evict_for_incoming(estimated_bytes)?;
                FolderSemanticSlab::load_from_sqlite(
                    conn,
                    folder,
                    model_id,
                    dim,
                    expected_chunks,
                    overhead,
                    max_bytes,
                    &self.live_bytes,
                )?
            } else {
                LoadOutcome::Oversized
            };

            match load_outcome {
                LoadOutcome::Loaded(loaded) => {
                    let slab = Arc::new(loaded);
                    let evicted = {
                        let mut state = self.state.write().map_err(|_| StoreError::LockPoisoned)?;
                        if state.generation == snapshot_gen {
                            state.insert_semantic(key, Arc::clone(&slab), self.next_tick())
                        } else {
                            Vec::new()
                        }
                    };
                    drop(evicted);

                    let slab_len = slab.len();
                    eligible_chunks = eligible_chunks.saturating_add(slab_len);
                    let scored = slab.score_into(query_unit, remaining_budget, &mut acc);
                    scanned_chunks = scanned_chunks.saturating_add(scored);
                    remaining_budget = remaining_budget.saturating_sub(scored);
                    if scored < slab_len {
                        truncated = true;
                    }
                    drop(slab);
                }
                LoadOutcome::Empty => {
                    // All blobs were invalid/zero-norm; never cache empty slabs.
                }
                LoadOutcome::Oversized => {
                    // Folder exceeds cache byte cap: stream directly from SQLite in constant RAM.
                    let (streamed, more_rows) = stream_semantic_folder_from_sqlite(
                        conn,
                        &folder.id,
                        model_id,
                        query_unit,
                        remaining_budget,
                        &mut acc,
                    )?;
                    let folder_eligible = expected_chunks.max(streamed);
                    eligible_chunks = eligible_chunks.saturating_add(folder_eligible);
                    scanned_chunks = scanned_chunks.saturating_add(streamed);
                    remaining_budget = remaining_budget.saturating_sub(streamed);
                    if more_rows || streamed < folder_eligible {
                        truncated = true;
                    }
                }
            }
        }

        Ok((
            acc.finish(),
            VectorScanReport {
                scanned_chunks,
                eligible_chunks,
                truncated,
            },
        ))
    }
}

/// Deterministic top-K similarity accumulator with early rejection threshold.
struct TopKAccumulator {
    top_n: usize,
    min_threshold: f32,
    min_kept: f32,
    items: Vec<(i64, f32)>,
}

impl TopKAccumulator {
    fn new(top_n: usize, min_threshold: f32) -> Self {
        Self {
            top_n,
            min_threshold,
            min_kept: min_threshold,
            items: Vec::with_capacity(top_n.saturating_mul(2).saturating_add(1)),
        }
    }

    #[inline]
    fn consider(&mut self, rowid: i64, sim: f32) {
        if self.top_n == 0 || sim < self.min_kept {
            return;
        }
        self.items.push((rowid, sim));
        if self.items.len() > self.top_n.saturating_mul(2) {
            self.compact();
        }
    }

    fn compact(&mut self) {
        self.items
            .sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        self.items.truncate(self.top_n);
        if self.items.len() == self.top_n
            && let Some(&(_, lowest)) = self.items.last()
        {
            self.min_kept = lowest.max(self.min_threshold);
        }
    }

    fn finish(mut self) -> Vec<(i64, f32)> {
        if self.top_n == 0 {
            return Vec::new();
        }
        self.items
            .sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        self.items.truncate(self.top_n);
        self.items
    }
}

/// SIMD-friendly 8-lane unrolled dot product between an L2-normalized 256-dim
/// `f32` query vector and a 256-dim quantized `i8` chunk vector.
#[inline]
fn dot_f32_i8_256(query: &[f32; EMBEDDING_DIM], vec: &[i8; EMBEDDING_DIM]) -> f32 {
    let mut acc = [0.0_f32; 8];
    let (q_chunks, _) = query.as_chunks::<8>();
    let (v_chunks, _) = vec.as_chunks::<8>();
    for (q_chunk, v_chunk) in q_chunks.iter().zip(v_chunks.iter()) {
        for lane in 0..8 {
            acc[lane] += q_chunk[lane] * f32::from(v_chunk[lane]);
        }
    }
    ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]))
}

/// SIMD-friendly 8-lane unrolled dot product between two L2-normalized `f32`
/// semantic vectors of equal dimensionality.
#[inline]
fn dot_f32_unit(query: &[f32], vec: &[f32]) -> f32 {
    let mut acc = [0.0_f32; 8];
    let (q_chunks, q_rem) = query.as_chunks::<8>();
    let (v_chunks, v_rem) = vec.as_chunks::<8>();
    for (qc, vc) in q_chunks.iter().zip(v_chunks.iter()) {
        for lane in 0..8 {
            acc[lane] += qc[lane] * vc[lane];
        }
    }
    let mut tail = 0.0_f32;
    for (&q, &v) in q_rem.iter().zip(v_rem.iter()) {
        tail += q * v;
    }
    (((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]))) + tail
}

/// Constant-memory SQLite streaming fallback when a single folder's lexical
/// vectors exceed the cache byte budget.
fn stream_lexical_folder_from_sqlite(
    conn: &Connection,
    folder_id: &str,
    query_vec: &[f32; EMBEDDING_DIM],
    max_scan: usize,
    acc: &mut TopKAccumulator,
) -> StoreResult<(usize, bool)> {
    let limit_plus_one = i64::try_from(max_scan.saturating_add(1)).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(
        "SELECT seq, vector_blob
         FROM knowledge_chunks
         WHERE folder_id = ?1
         ORDER BY seq ASC
         LIMIT ?2",
    )?;
    let mut rows = stmt.query(params![folder_id, limit_plus_one])?;

    let mut scanned = 0usize;
    let mut more_rows = false;
    while let Some(row) = rows.next()? {
        if scanned >= max_scan {
            more_rows = true;
            break;
        }
        let rowid: i64 = row.get(0)?;
        let blob = row
            .get_ref(1)?
            .as_blob_or_null()
            .map_err(|e| StoreError::corrupt("knowledge chunk vector_blob", e))?;
        let Some(blob) = blob else { continue };
        if blob.len() != EMBEDDING_DIM {
            continue;
        }
        let sim = cosine_similarity_quantized(query_vec, blob);
        acc.consider(rowid, sim);
        scanned += 1;
    }
    Ok((scanned, more_rows))
}

/// Constant-memory SQLite streaming fallback when a single folder's semantic
/// vectors exceed the cache byte budget.
fn stream_semantic_folder_from_sqlite(
    conn: &Connection,
    folder_id: &str,
    model_id: &str,
    query_unit: &[f32],
    max_scan: usize,
    acc: &mut TopKAccumulator,
) -> StoreResult<(usize, bool)> {
    let expected_blob_len = query_unit.len().saturating_mul(size_of::<f32>());
    let limit_plus_one = i64::try_from(max_scan.saturating_add(1)).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(
        "SELECT seq, semantic_vector_blob
         FROM knowledge_chunks
         WHERE folder_id = ?1
           AND semantic_model = ?2
           AND semantic_vector_blob IS NOT NULL
           AND length(semantic_vector_blob) = ?3
         ORDER BY seq ASC
         LIMIT ?4",
    )?;
    let mut rows = stmt.query(params![
        folder_id,
        model_id,
        i64::try_from(expected_blob_len).unwrap_or(i64::MAX),
        limit_plus_one,
    ])?;

    let mut scanned = 0usize;
    let mut more_rows = false;
    while let Some(row) = rows.next()? {
        if scanned >= max_scan {
            more_rows = true;
            break;
        }
        let rowid: i64 = row.get(0)?;
        let blob = row
            .get_ref(1)?
            .as_blob_or_null()
            .map_err(|e| StoreError::corrupt("knowledge chunk semantic_vector_blob", e))?;
        let Some(blob) = blob else { continue };
        let Some(sim) = cosine_similarity_f32_le(query_unit, blob) else {
            continue;
        };
        acc.consider(rowid, sim);
        scanned += 1;
    }
    Ok((scanned, more_rows))
}
