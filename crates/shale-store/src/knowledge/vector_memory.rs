//! Compact copies of stored chunk vectors in memory, so that a search can
//! compare its query with every chunk instead of the first
//! [`MAX_VECTOR_FALLBACK_SCAN`](super::MAX_VECTOR_FALLBACK_SCAN) rows.
//!
//! * **Exact results.** Feature-hashed vectors are kept as stored. Neural vectors
//!   are kept with one byte per dimension and the length of the rounding error,
//!   which bounds how far a compact score can be from the exact one. Every chunk
//!   that could be among the best is scored again from its stored vector.
//! * **Hard limit.** Bytes are reserved before vectors are read, and given back
//!   when the last search that uses them is done, not when they are evicted. If
//!   the searched folders do not fit, nothing is loaded and the caller scans SQLite.
//! * **Never outdated.** A set is used only if it matches the rows that the
//!   caller's own read snapshot sees, so no other place has to report changes.
//! * **No text.** Only vectors and row ids are kept, one set per folder. A search
//!   reads the sets of its own folders and takes the passages from SQLite.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};

use crate::db::Store;
use crate::error::StoreResult;

use super::embeddings::{
    cosine_similarity_f32_le, cosine_similarity_quantized, normalize_f32_vector,
};
use super::retrieval::count_eligible_semantic_chunks;
use super::{EMBEDDING_DIM, MIN_SEMANTIC_SIMILARITY, MIN_VECTOR_SIMILARITY};

/// Most bytes that vectors may take in memory, for all windows and chats
/// together. Fits about 128,000 chunks with 768 dimensions or 64,000 with 1,536.
pub const DEFAULT_KNOWLEDGE_VECTOR_MEMORY_BYTES: usize = 96 * 1024 * 1024;

/// Counted per set for its key, struct and allocation overhead.
const SET_OVERHEAD_BYTES: usize = 512;

/// Added to the error bound of a compact score. Covers the `f32` rounding of the
/// dot product, which stays below 2e-5 for vectors of 4,096 dimensions.
const ROUNDING_SLACK: f32 = 1e-3;

/// Which stored vectors a set holds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum VectorKind {
    /// Built-in feature-hashed vectors.
    Hashed,
    /// Neural vectors of one model and dimension count.
    Semantic { model_id: String, dims: usize },
}

impl VectorKind {
    fn bytes_per_chunk(&self) -> usize {
        let row_id = size_of::<i64>();
        match self {
            Self::Hashed => row_id + EMBEDDING_DIM,
            Self::Semantic { dims, .. } => row_id + dims + 2 * size_of::<f32>(),
        }
    }
}

/// Identifies the chunk rows of a folder: their number and the highest `seq`.
///
/// Rows are only inserted and deleted, never updated, and `AUTOINCREMENT` does
/// not reuse a `seq`. With the same maximum no row is new, and with the same
/// count none is missing either.
type FolderVersion = (i64, i64);

fn folder_version(conn: &Connection, folder_id: &str) -> StoreResult<FolderVersion> {
    Ok(conn
        .prepare_cached(
            "SELECT COUNT(*), COALESCE(MAX(seq), 0) FROM knowledge_chunks WHERE folder_id = ?1",
        )?
        .query_row(params![folder_id], |r| Ok((r.get(0)?, r.get(1)?)))?)
}

/// Bytes taken from the limit until this is dropped.
#[derive(Debug)]
struct Reservation {
    bytes: usize,
    used: Arc<AtomicUsize>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// The vectors of one folder.
#[derive(Debug)]
pub(super) struct VectorSet {
    version: FolderVersion,
    /// Matching rows in SQLite, including any with a damaged vector.
    rows: i64,
    /// Row id of each vector, ascending.
    seqs: Vec<i64>,
    /// The vectors one after another, one signed byte per dimension.
    codes: Vec<u8>,
    /// Neural only: the factor that turns codes back into components.
    scales: Vec<f32>,
    /// Neural only: length of the difference between the unit vector and its
    /// compact form.
    errors: Vec<f32>,
    _reservation: Reservation,
}

#[derive(Debug)]
struct CachedSet {
    set: Arc<VectorSet>,
    last_used: Instant,
}

type SetKey = (String, VectorKind);

/// How much memory the vectors of knowledge folders take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnowledgeVectorMemory {
    /// Bytes in use now, including sets that are being loaded and evicted sets
    /// that a running search still reads.
    pub used_bytes: usize,
    /// Highest value of `used_bytes` so far.
    pub peak_bytes: usize,
}

/// Vectors for one search, see [`VectorMemory::load`].
pub(super) struct SearchVectors {
    /// Number of matching vectors in the searched folders.
    pub(super) rows: i64,
    /// One set per folder, or `None` if there is no room for them.
    pub(super) sets: Option<Vec<Arc<VectorSet>>>,
    /// Whether the folders need more than the whole memory limit. If `false` while
    /// `sets` is `None`, other running searches hold the room at the moment.
    pub(super) over_limit: bool,
}

/// The right to load vectors, which one search at a time has.
pub(super) type LoadingTurn<'a> = MutexGuard<'a, ()>;

#[derive(Debug)]
pub(crate) struct VectorMemory {
    sets: Mutex<HashMap<SetKey, CachedSet>>,
    /// Held while loading, so that two searches never load the same folder twice.
    loading: Mutex<()>,
    limit: AtomicUsize,
    used: Arc<AtomicUsize>,
    peak: AtomicUsize,
}

impl Default for VectorMemory {
    fn default() -> Self {
        Self {
            sets: Mutex::default(),
            loading: Mutex::default(),
            limit: AtomicUsize::new(DEFAULT_KNOWLEDGE_VECTOR_MEMORY_BYTES),
            used: Arc::default(),
            peak: AtomicUsize::new(0),
        }
    }
}

impl Store {
    /// Runs `search` in a read snapshot. If it returns `None`, because
    /// [`VectorMemory::load`] has to wait for another search, its connection is
    /// given back first, and it runs again once it has the turn to load.
    ///
    /// Waiting inside the snapshot would let a few searches occupy every read
    /// connection, so that nothing else could be read until the loads are done.
    pub(super) fn with_vectors<'a, T>(
        &'a self,
        search: impl Fn(&Connection, &mut Option<LoadingTurn<'a>>) -> StoreResult<Option<T>>,
    ) -> StoreResult<T> {
        let mut turn = None;
        loop {
            if let Some(found) = self.with_read_snapshot(|conn| search(conn, &mut turn))? {
                return Ok(found);
            }
            // The guard may not be taken twice by one thread.
            drop(turn.take());
            turn = Some(lock(&self.knowledge_vectors.loading));
        }
    }
}

impl VectorMemory {
    /// Returns the `kind` vectors of `folder_ids`, reading those that are not in
    /// memory yet. `conn` must be inside a read snapshot.
    ///
    /// Never waits. Returns `None` if vectors must be loaded while another search
    /// has the turn, see [`Store::with_vectors`]. The turn is given up as
    /// soon as vectors are found, and kept if there are none, because the caller
    /// may then load another kind.
    pub(super) fn load<'a>(
        &'a self,
        conn: &Connection,
        folder_ids: &[String],
        kind: &VectorKind,
        turn: &mut Option<LoadingTurn<'a>>,
    ) -> StoreResult<Option<SearchVectors>> {
        let mut folders: Vec<(SetKey, FolderVersion)> = Vec::with_capacity(folder_ids.len());
        for folder_id in folder_ids {
            let version = folder_version(conn, folder_id)?;
            if version.0 > 0 {
                folders.push(((folder_id.clone(), kind.clone()), version));
            }
        }

        let mut found = self.current_sets(&folders);
        if found.iter().any(Option::is_none) {
            if turn.is_none() {
                *turn = match self.loading.try_lock() {
                    Ok(guard) => Some(guard),
                    Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
                    Err(TryLockError::WouldBlock) => return Ok(None),
                };
            }
            // Another search may have loaded them just before.
            found = self.current_sets(&folders);

            let mut rows = Vec::with_capacity(folders.len());
            for (((folder_id, _), version), set) in folders.iter().zip(&found) {
                rows.push(match (set, kind) {
                    (Some(set), _) => set.rows,
                    (None, VectorKind::Hashed) => version.0,
                    (None, VectorKind::Semantic { model_id, dims }) => {
                        count_eligible_semantic_chunks(
                            conn,
                            Some(std::slice::from_ref(folder_id)),
                            model_id,
                            Some(dims.saturating_mul(size_of::<f32>())),
                        )?
                    }
                });
            }
            let total_rows = rows.iter().sum();
            let no_room = |over_limit| SearchVectors {
                rows: total_rows,
                sets: None,
                over_limit,
            };
            let bytes_for = |rows: i64| {
                usize::try_from(rows)
                    .unwrap_or(usize::MAX)
                    .saturating_mul(kind.bytes_per_chunk())
                    .saturating_add(SET_OVERHEAD_BYTES)
            };
            // Load all or nothing. Loading a part would evict it again for the
            // rest, on every search.
            let needed = rows
                .iter()
                .fold(0_usize, |sum, &rows| sum.saturating_add(bytes_for(rows)));
            if needed > self.limit.load(Ordering::Acquire) {
                *turn = None;
                return Ok(Some(no_room(true)));
            }
            for (((key, version), &rows), slot) in folders.iter().zip(&rows).zip(&mut found) {
                if slot.is_some() {
                    continue;
                }
                let Some(reservation) = self.reserve(bytes_for(rows), &folders) else {
                    *turn = None;
                    return Ok(Some(no_room(false)));
                };
                let set = Arc::new(read_set(conn, key, *version, rows, reservation)?);
                let cached = CachedSet {
                    set: Arc::clone(&set),
                    last_used: Instant::now(),
                };
                lock(&self.sets).insert(key.clone(), cached);
                *slot = Some(set);
            }
        }

        let sets: Vec<Arc<VectorSet>> = found.into_iter().flatten().collect();
        let rows = sets.iter().map(|set| set.rows).sum();
        if rows > 0 {
            *turn = None;
        }
        Ok(Some(SearchVectors {
            rows,
            sets: Some(sets),
            over_limit: false,
        }))
    }

    /// The sets in memory that match the given versions.
    fn current_sets(&self, folders: &[(SetKey, FolderVersion)]) -> Vec<Option<Arc<VectorSet>>> {
        let mut sets = lock(&self.sets);
        folders
            .iter()
            .map(|(key, version)| {
                let cached = sets.get_mut(key).filter(|c| c.set.version == *version)?;
                cached.last_used = Instant::now();
                Some(Arc::clone(&cached.set))
            })
            .collect()
    }

    /// Takes `bytes` from the limit, evicting the sets that were not used for the
    /// longest time. Returns `None` if running searches still read too many
    /// evicted sets. Never evicts a set of `wanted` that is up to date.
    fn reserve(&self, bytes: usize, wanted: &[(SetKey, FolderVersion)]) -> Option<Reservation> {
        loop {
            let limit = self.limit.load(Ordering::Acquire);
            let reserved = self
                .used
                .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                    used.checked_add(bytes).filter(|&total| total <= limit)
                });
            if let Ok(before) = reserved {
                self.peak.fetch_max(before + bytes, Ordering::AcqRel);
                return Some(Reservation {
                    bytes,
                    used: Arc::clone(&self.used),
                });
            }
            let mut sets = lock(&self.sets);
            let oldest = sets
                .iter()
                .filter(|(key, cached)| {
                    !wanted
                        .iter()
                        .any(|(k, version)| k == *key && cached.set.version == *version)
                })
                .min_by_key(|(_, cached)| cached.last_used)
                .map(|(key, _)| key.clone())?;
            sets.remove(&oldest);
        }
    }

    /// Drops the vectors of a folder that changed, was turned off or was removed.
    pub(super) fn forget_folder(&self, folder_id: &str) {
        lock(&self.sets).retain(|(id, _), _| id != folder_id);
    }

    pub(super) fn release_idle(&self, idle_for: Duration) {
        lock(&self.sets).retain(|_, cached| cached.last_used.elapsed() < idle_for);
    }

    pub(super) fn set_limit(&self, bytes: usize) {
        // Not during a load, which has already compared its size with the limit.
        let _loading = lock(&self.loading);
        self.limit.store(bytes, Ordering::Release);
        lock(&self.sets).clear();
    }

    pub(super) fn usage(&self) -> KnowledgeVectorMemory {
        KnowledgeVectorMemory {
            used_bytes: self.used.load(Ordering::Acquire),
            peak_bytes: self.peak.load(Ordering::Acquire),
        }
    }
}

/// Every update of the guarded values is complete in itself, so they are still
/// valid after a panic.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_set(
    conn: &Connection,
    (folder_id, kind): &SetKey,
    version: FolderVersion,
    rows: i64,
    reservation: Reservation,
) -> StoreResult<VectorSet> {
    let capacity = usize::try_from(rows).unwrap_or(0);
    let mut set = VectorSet {
        version,
        rows,
        seqs: Vec::with_capacity(capacity),
        codes: Vec::new(),
        scales: Vec::new(),
        errors: Vec::new(),
        _reservation: reservation,
    };
    match kind {
        VectorKind::Hashed => {
            set.codes.reserve_exact(capacity * EMBEDDING_DIM);
            let mut stmt = conn.prepare_cached(
                "SELECT seq, vector_blob FROM knowledge_chunks
                 WHERE folder_id = ?1 AND length(vector_blob) = ?2
                 ORDER BY seq",
            )?;
            let mut found = stmt.query(params![folder_id, EMBEDDING_DIM as i64])?;
            while let Some(row) = found.next()? {
                if let Ok(blob) = row.get_ref(1)?.as_blob() {
                    set.codes.extend_from_slice(blob);
                    set.seqs.push(row.get(0)?);
                }
            }
        }
        VectorKind::Semantic { model_id, dims } => {
            set.codes.reserve_exact(capacity * dims);
            set.scales.reserve_exact(capacity);
            set.errors.reserve_exact(capacity);
            let mut stmt = conn.prepare_cached(
                "SELECT seq, semantic_vector_blob FROM knowledge_chunks
                 WHERE folder_id = ?1 AND semantic_model = ?2
                   AND semantic_vector_blob IS NOT NULL
                   AND length(semantic_vector_blob) = ?3
                 ORDER BY seq",
            )?;
            let blob_len = i64::try_from(dims * size_of::<f32>()).unwrap_or(i64::MAX);
            let mut found = stmt.query(params![folder_id, model_id, blob_len])?;
            while let Some(row) = found.next()? {
                if let Ok(blob) = row.get_ref(1)?.as_blob()
                    && let Some((scale, error)) = push_compact(&mut set.codes, blob)
                {
                    set.scales.push(scale);
                    set.errors.push(error);
                    set.seqs.push(row.get(0)?);
                }
            }
        }
    }
    Ok(set)
}

/// Appends the compact form of a stored neural vector to `codes` and returns its
/// scale and error. Returns `None`, like the exact score, for a damaged vector.
fn push_compact(codes: &mut Vec<u8>, blob: &[u8]) -> Option<(f32, f32)> {
    let (components, _) = blob.as_chunks::<4>();
    let stored: Vec<f32> = components.iter().map(|b| f32::from_le_bytes(*b)).collect();
    let unit = normalize_f32_vector(&stored)?;
    let scale = unit.iter().fold(0.0_f32, |max, v| max.max(v.abs())) / 127.0;
    let mut error_sq = 0.0_f64;
    for v in unit {
        let code = (v / scale).round().clamp(-127.0, 127.0);
        error_sq += (f64::from(v) - f64::from(code) * f64::from(scale)).powi(2);
        codes.push(code as i8 as u8);
    }
    Some((scale, error_sq.sqrt() as f32))
}

/// Dot product in independent lanes, which the compiler turns into SIMD code.
fn dot_compact(query: &[f32], codes: &[u8]) -> f32 {
    const LANES: usize = 16;
    let component = |code: u8| f32::from(code as i8);
    let (query_blocks, query_rest) = query.as_chunks::<LANES>();
    let (code_blocks, code_rest) = codes.as_chunks::<LANES>();
    let mut sums = [0.0_f32; LANES];
    for (q, c) in query_blocks.iter().zip(code_blocks) {
        for lane in 0..LANES {
            sums[lane] += q[lane] * component(c[lane]);
        }
    }
    let rest = query_rest.iter().zip(code_rest);
    sums.iter().sum::<f32>() + rest.map(|(q, &c)| q * component(c)).sum::<f32>()
}

/// The best `top_n` chunks by feature-hashed similarity, as the SQLite scan
/// returns them, but from all chunks of `sets`.
pub(super) fn best_hashed(
    sets: &[Arc<VectorSet>],
    query: &[f32; EMBEDDING_DIM],
    top_n: usize,
) -> Vec<(i64, f32)> {
    let mut best: Vec<(i64, f32)> = Vec::new();
    for set in sets {
        let (vectors, _) = set.codes.as_chunks::<EMBEDDING_DIM>();
        for (&seq, vector) in set.seqs.iter().zip(vectors) {
            let similarity = cosine_similarity_quantized(query, vector);
            if similarity >= MIN_VECTOR_SIMILARITY {
                best.push((seq, similarity));
            }
        }
    }
    // Stable, so equal scores keep the order of the scan.
    best.sort_by(|a, b| b.1.total_cmp(&a.1));
    best.truncate(top_n);
    best
}

/// A chunk whose exact similarity lies between `lower` and `upper`.
struct Bounds {
    /// Position in scan order, which decides between equal similarities.
    position: usize,
    seq: i64,
    lower: f32,
    upper: f32,
}

/// The best `top_n` chunks by neural similarity with their exact scores, as the
/// SQLite scan returns them, but from all chunks of `sets`.
///
/// `sets` and `conn` must come from the same snapshot.
pub(super) fn best_semantic(
    conn: &Connection,
    sets: &[Arc<VectorSet>],
    query_unit: &[f32],
    top_n: usize,
) -> StoreResult<Vec<(i64, f32)>> {
    if top_n == 0 {
        return Ok(Vec::new());
    }
    let mut candidates: Vec<Bounds> = Vec::new();
    let mut position = 0;
    for set in sets {
        let vectors = set.codes.chunks_exact(query_unit.len());
        for (row, (&seq, codes)) in set.seqs.iter().zip(vectors).enumerate() {
            position += 1;
            // The error vector has length `errors[row]`, and the query has length
            // one, so their dot product cannot be larger than that.
            let compact = dot_compact(query_unit, codes) * set.scales[row];
            let bound = set.errors[row] + ROUNDING_SLACK;
            if compact + bound >= MIN_SEMANTIC_SIMILARITY {
                candidates.push(Bounds {
                    position,
                    seq,
                    lower: compact - bound,
                    upper: compact + bound,
                });
            }
        }
    }
    // `top_n` chunks score at least `floor`, so a chunk that cannot reach it is out.
    if candidates.len() > top_n {
        let (_, floor, _) =
            candidates.select_nth_unstable_by(top_n - 1, |a, b| b.lower.total_cmp(&a.lower));
        let floor = floor.lower;
        candidates.retain(|c| c.upper >= floor);
    }
    candidates.sort_unstable_by(|a, b| b.upper.total_cmp(&a.upper));

    let mut stored =
        conn.prepare_cached("SELECT semantic_vector_blob FROM knowledge_chunks WHERE seq = ?1")?;
    // Best first: (similarity, position, seq).
    let mut best: Vec<(f32, usize, i64)> = Vec::with_capacity(top_n + 1);
    for candidate in candidates {
        if best.len() == top_n
            && best
                .last()
                .is_some_and(|&(lowest, ..)| candidate.upper < lowest)
        {
            break;
        }
        let similarity = stored
            .query_row(params![candidate.seq], |r| {
                let blob = r.get_ref(0)?.as_blob_or_null()?;
                Ok(blob.and_then(|blob| cosine_similarity_f32_le(query_unit, blob)))
            })
            .optional()?
            .flatten();
        let Some(similarity) = similarity.filter(|s| *s >= MIN_SEMANTIC_SIMILARITY) else {
            continue;
        };
        let place = best.partition_point(|&(other, position, _)| {
            other > similarity || (other == similarity && position < candidate.position)
        });
        best.insert(place, (similarity, candidate.position, candidate.seq));
        best.truncate(top_n);
    }
    Ok(best.into_iter().map(|(s, _, seq)| (seq, s)).collect())
}

#[cfg(test)]
mod tests {
    use super::super::embeddings::{embed_chunk, embed_text, quantize_embedding};
    use super::super::retrieval::{
        scan_semantic_vector_candidates, scan_vector_candidates, searched_folder_ids,
    };
    use super::super::{
        KnowledgeSearchResult, KnowledgeVectorCoverage, MAX_VECTOR_FALLBACK_SCAN,
        encode_semantic_vector,
    };
    use super::*;
    use crate::MemorySecretStore;

    const DIMS: usize = 100;
    const WORDS: [&str; 12] = [
        "scheduler",
        "keychain",
        "parseHttpHeader",
        "retention",
        "checkpoint",
        "timeline",
        "budget_alert",
        "数据库索引",
        "migration",
        "virtualized",
        "tokenizer",
        "telemetry",
    ];

    /// Repeatable numbers between -1 and 1.
    struct Numbers(u64);

    impl Numbers {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005);
            self.0 = self.0.wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 40) as f32 / (1_u64 << 23) as f32 - 1.0
        }

        fn vector(&mut self, dims: usize) -> Vec<f32> {
            (0..dims).map(|_| self.next()).collect()
        }
    }

    fn open_store(path: Option<&std::path::Path>) -> Store {
        let secrets = Arc::new(MemorySecretStore::new());
        match path {
            Some(path) => Store::open(path, secrets),
            None => Store::open_in_memory(secrets),
        }
        .expect("open store")
    }

    fn add_folder(store: &Store, id: &str, enabled: bool) {
        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO knowledge_folders (id, name, root_path, enabled)
                     VALUES (?1, ?1, ?1, ?2)",
                    params![id, enabled],
                )?;
                conn.execute(
                    "INSERT INTO knowledge_documents
                        (id, folder_id, relative_path, content_hash, byte_size, modified_unix, line_count)
                     VALUES (?1, ?1, 'notes.md', '', 0, 0, 1)",
                    params![id],
                )?;
                Ok(())
            })
            .expect("add folder");
    }

    /// One chunk: its text and, optionally, a model with a stored vector.
    type Chunk = (String, Option<(&'static str, Vec<u8>)>);

    fn add_chunks(store: &Store, folder: &str, chunks: &[Chunk]) {
        store
            .with_tx(|tx| {
                for (content, semantic) in chunks {
                    let hashed = quantize_embedding(&embed_chunk("notes.md", content));
                    let (model, blob) = semantic.as_ref().map(|(m, b)| (m, b)).unzip();
                    tx.execute(
                        "INSERT INTO knowledge_chunks
                            (id, folder_id, document_id, relative_path, start_line, end_line,
                             content, vector_blob, semantic_vector_blob, semantic_model)
                         VALUES (lower(hex(randomblob(16))), ?1, ?1, 'notes.md', 1, 1, ?2, ?3, ?4, ?5)",
                        params![folder, content, hashed.as_slice(), blob, model],
                    )?;
                }
                tx.execute(
                    "UPDATE knowledge_folders SET chunk_count = chunk_count + ?2 WHERE id = ?1",
                    params![folder, chunks.len() as i64],
                )?;
                Ok(())
            })
            .expect("add chunks");
    }

    fn stored(vector: &[f32]) -> Vec<u8> {
        encode_semantic_vector(vector).expect("valid vector")
    }

    /// Chunks of every sort: close and distant topics, equal vectors, vectors with
    /// one dominant component (the worst case for one byte per dimension), another
    /// model, another dimension count, no vector, and damaged vectors.
    fn mixed_chunks(numbers: &mut Numbers, topics: &[Vec<f32>], count: usize) -> Vec<Chunk> {
        (0..count)
            .map(|i| {
                let content = format!(
                    "{} notes about {} and {} number {}",
                    WORDS[i % 12],
                    WORDS[(i / 5) % 12],
                    WORDS[(i / 31) % 12],
                    i % 400
                );
                let topic = &topics[i % topics.len()];
                // From nearly the same as the topic to only loosely related.
                let spread = [0.02, 0.2, 0.7, 1.5][(i / 7) % 4];
                let mut vector: Vec<f32> =
                    topic.iter().map(|t| t + spread * numbers.next()).collect();
                let semantic = match i % 23 {
                    0 => None,
                    1 => Some(("other-model", stored(&vector))),
                    2 => Some(("model", stored(&vector[..DIMS / 2]))),
                    3 => Some(("model", stored(topic))),
                    4 => Some(("model", [f32::NAN; DIMS].map(f32::to_le_bytes).concat())),
                    5 | 6 => {
                        vector[i % DIMS] += 25.0;
                        Some(("model", stored(&vector)))
                    }
                    _ => Some(("model", stored(&vector))),
                };
                (content, semantic)
            })
            .collect()
    }

    /// Loads while no other search does.
    fn load_now(
        store: &Store,
        conn: &Connection,
        folders: &[String],
        kind: &VectorKind,
    ) -> StoreResult<SearchVectors> {
        let loaded = store
            .knowledge_vectors
            .load(conn, folders, kind, &mut None)?;
        Ok(loaded.expect("no other search is loading"))
    }

    fn search(
        store: &Store,
        folders: Option<&[String]>,
        text: &str,
        vector: Option<&[f32]>,
    ) -> KnowledgeSearchResult {
        store
            .query_knowledge_with_semantic_vector(folders, text, 8, vector.map(|v| ("model", v)))
            .expect("search")
    }

    /// The SQLite scans that are compared with here are complete, because the
    /// collection has fewer chunks than their limit.
    #[test]
    fn vectors_in_memory_rank_a_mixed_collection_like_the_full_scan() {
        let store = open_store(None);
        let mut numbers = Numbers(7);
        let topics: Vec<Vec<f32>> = (0..9).map(|_| numbers.vector(DIMS)).collect();
        for (id, enabled) in [("a", true), ("b", false), ("c", true)] {
            add_folder(&store, id, enabled);
            add_chunks(&store, id, &mixed_chunks(&mut numbers, &topics, 1_500));
        }

        let mut vectors: Vec<Vec<f32>> = topics.clone();
        vectors.extend((0..6).map(|_| numbers.vector(DIMS)));
        vectors.extend(topics.iter().map(|topic| {
            let near = topic.iter().map(|t| t + 0.6 * numbers.next());
            near.collect()
        }));
        let texts = [
            "how does the scheduler use the keychain",
            "checkpiont telemetri",
            "数据库",
            "nothing similar",
        ];
        let selections: [Option<&[&str]>; 5] = [
            None,
            Some(&["b"]),
            Some(&["c", "a"]),
            Some(&["a", "b", "c"]),
            Some(&["missing", "a"]),
        ];

        let mut hits = 0;
        for selection in selections {
            let owned = selection.map(|ids| ids.iter().map(|id| (*id).to_owned()).collect());
            let folders: Option<&Vec<String>> = owned.as_ref();
            let folders = folders.map(Vec::as_slice);
            store
                .with_read_snapshot(|conn| {
                    let searched = searched_folder_ids(conn, folders)?;
                    let load = |kind| {
                        let loaded = load_now(&store, conn, &searched, &kind)?;
                        Ok::<_, crate::StoreError>(loaded.sets.expect("fits"))
                    };
                    for top_n in [1, 36, 120] {
                        let semantic = load(VectorKind::Semantic {
                            model_id: "model".into(),
                            dims: DIMS,
                        })?;
                        for vector in &vectors {
                            let unit = normalize_f32_vector(vector).expect("unit");
                            let scan = scan_semantic_vector_candidates(
                                conn,
                                &unit,
                                "model",
                                folders,
                                top_n,
                                MAX_VECTOR_FALLBACK_SCAN,
                            )?;
                            assert_eq!(best_semantic(conn, &semantic, &unit, top_n)?, scan.0);
                            hits += scan.0.len();
                        }
                        let hashed = load(VectorKind::Hashed)?;
                        for text in texts {
                            let query = embed_text(text);
                            let scan = scan_vector_candidates(
                                conn,
                                &query,
                                folders,
                                top_n,
                                MAX_VECTOR_FALLBACK_SCAN,
                            )?;
                            assert_eq!(best_hashed(&hashed, &query, top_n), scan.0);
                            hits += scan.0.len();
                        }
                    }
                    Ok(())
                })
                .expect("compare");
        }
        assert!(hits > 10_000, "the comparison must cover real hits: {hits}");

        // The complete search: same passages, order, scores and coverage.
        let run = || {
            let mut results = Vec::new();
            for selection in selections {
                let ids: Option<Vec<String>> =
                    selection.map(|ids| ids.iter().map(|id| (*id).to_owned()).collect());
                for (i, text) in texts.iter().enumerate() {
                    for vector in [None, Some(&vectors[i]), Some(&vectors[i + 15])] {
                        let found = search(&store, ids.as_deref(), text, vector.map(Vec::as_slice));
                        for passage in &found.passages {
                            // Folder b is off by default.
                            let searched = selection.unwrap_or(&["a", "c"]);
                            assert!(searched.contains(&passage.folder_id.as_str()));
                        }
                        let coverage = found.vector_coverage;
                        assert!(coverage.is_complete());
                        results.push((found.passages, found.retrieval_mode, coverage));
                    }
                }
            }
            results
        };
        let from_memory = run();
        assert!(store.knowledge_vector_memory().used_bytes > 0);
        store.set_knowledge_vector_memory_limit(0);
        assert_eq!(from_memory, run());
        assert_eq!(store.knowledge_vector_memory().used_bytes, 0);
    }

    #[test]
    fn chunks_beyond_the_scan_limit_are_found_and_a_partial_scan_is_reported() {
        let store = open_store(None);
        add_folder(&store, "big", true);
        let mut numbers = Numbers(3);
        let target = numbers.vector(8);
        let total = MAX_VECTOR_FALLBACK_SCAN as usize + 50;
        let mut chunks: Vec<Chunk> = (1..total)
            .map(|i| {
                let vector = stored(&numbers.vector(8));
                (format!("entry {i}"), Some(("model", vector)))
            })
            .collect();
        chunks.push((
            "obsidian chronometer".into(),
            Some(("model", stored(&target))),
        ));
        add_chunks(&store, "big", &chunks);

        // Neither query shares a word with the last chunk, so only a comparison of
        // vectors can find it.
        let queries = [
            ("obsidiann chronometerr", None),
            ("a question", Some(target.as_slice())),
        ];
        let found = |text, vector| {
            let result = search(&store, None, text, vector);
            let last = |p: &super::super::CitedPassage| p.excerpt == "obsidian chronometer";
            (result.passages.iter().any(last), result.vector_coverage)
        };
        let coverage = |compared| KnowledgeVectorCoverage {
            compared,
            total: total as u64,
            over_limit: compared < total as u64,
        };
        for (text, vector) in queries {
            assert_eq!(found(text, vector), (true, coverage(total as u64)));
        }
        store.set_knowledge_vector_memory_limit(1_000);
        for (text, vector) in queries {
            assert_eq!(found(text, vector), (false, coverage(12_000)));
        }
    }

    #[test]
    fn memory_limit_holds_while_parallel_searches_load_different_folders() {
        const FOLDERS: usize = 6;
        const ROWS: usize = 400;
        let dir = tempfile::tempdir().expect("tempdir");
        let store = open_store(Some(&dir.path().join("shale.db")));
        let mut numbers = Numbers(11);
        let topics = [numbers.vector(DIMS)];
        let ids: Vec<String> = (0..FOLDERS).map(|i| format!("folder-{i}")).collect();
        for id in &ids {
            add_folder(&store, id, true);
            let chunk = |numbers: &mut Numbers| {
                let vector = topics[0]
                    .iter()
                    .map(|t| t + numbers.next())
                    .collect::<Vec<_>>();
                (format!("about {id}"), Some(("model", stored(&vector))))
            };
            let chunks: Vec<Chunk> = (0..ROWS).map(|_| chunk(&mut numbers)).collect();
            add_chunks(&store, id, &chunks);
        }
        let run = |id: &String| {
            let folders = std::slice::from_ref(id);
            search(&store, Some(folders), "unrelated", Some(&topics[0])).passages
        };
        store.set_knowledge_vector_memory_limit(0);
        let expected: Vec<_> = ids.iter().map(run).collect();

        // Room for two of the six folders.
        let kind = VectorKind::Semantic {
            model_id: "model".into(),
            dims: DIMS,
        };
        let set_bytes = ROWS * kind.bytes_per_chunk() + SET_OVERHEAD_BYTES;
        let limit = 2 * set_bytes + 100;
        store.set_knowledge_vector_memory_limit(limit);
        let start = std::sync::Barrier::new(FOLDERS);
        std::thread::scope(|scope| {
            for worker in 0..FOLDERS {
                let (start, ids, expected, run) = (&start, &ids, &expected, &run);
                scope.spawn(move || {
                    start.wait();
                    for round in 0..15 {
                        let i = (worker + round) % FOLDERS;
                        assert_eq!(run(&ids[i]), expected[i]);
                    }
                });
            }
        });
        let memory = store.knowledge_vector_memory();
        assert!(memory.peak_bytes >= set_bytes, "{memory:?}");
        assert!(memory.peak_bytes <= limit, "{memory:?} over {limit}");

        // What a set allocates is what it reserved, and evicting a set that a
        // search still reads does not make room.
        store
            .with_read_snapshot(|conn| {
                let memory = &store.knowledge_vectors;
                let load = |i: usize| load_now(&store, conn, &ids[i..=i], &kind);
                let first = load(0)?.sets.expect("fits");
                let second = load(1)?.sets.expect("fits");
                let set = &first[0];
                let allocated = set.seqs.capacity() * size_of::<i64>()
                    + set.codes.capacity()
                    + (set.scales.capacity() + set.errors.capacity()) * size_of::<f32>();
                assert_eq!(allocated + SET_OVERHEAD_BYTES, set_bytes);
                let third = load(2)?;
                assert!(third.sets.is_none());
                assert!(!third.over_limit, "it would fit without the other two");
                let all = load_now(&store, conn, &ids, &kind)?;
                assert!(all.sets.is_none() && all.over_limit);
                assert_eq!(memory.usage().used_bytes, 2 * set_bytes);
                drop((first, second));
                assert!(load(2)?.sets.is_some());
                Ok(())
            })
            .expect("load");
    }

    #[test]
    fn searches_that_wait_for_vectors_hold_no_read_connection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = open_store(Some(&dir.path().join("shale.db")));
        add_folder(&store, "docs", true);
        let vector = [1.0, 0.5, -0.5];
        let chunk = ("first".to_owned(), Some(("model", stored(&vector))));
        add_chunks(&store, "docs", &[chunk]);

        let loading = lock(&store.knowledge_vectors.loading);
        std::thread::scope(|scope| {
            let store = &store;
            let searches: Vec<_> = (0..store.read_pool_size() * 2)
                .map(|i| {
                    // Both kinds of vectors have to be loaded.
                    let vector = (i % 2 == 0).then_some(vector.as_slice());
                    let text = if i % 2 == 0 { "unrelated" } else { "firstt" };
                    scope.spawn(move || search(store, None, text, vector).passages.len())
                })
                .collect();
            // Time to reach the lock. If it is too short, the test still passes.
            std::thread::sleep(Duration::from_millis(200));
            let (sender, receiver) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let read = store.with_read_conn(|_| Ok(()));
                sender.send(read.is_ok()).ok();
            });
            let other_read = receiver.recv_timeout(Duration::from_secs(20));
            // Before any assertion, so that a failure does not leave threads waiting.
            drop(loading);
            assert_eq!(other_read, Ok(true), "a read waited for the vectors");
            for search in searches {
                assert_eq!(search.join().expect("search"), 1);
            }
        });
    }

    #[test]
    fn changed_disabled_removed_and_idle_folders_are_dropped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("shale.db");
        let store = open_store(Some(&path));
        add_folder(&store, "docs", true);
        let vector = [1.0, 0.5, -0.5];
        let chunk = |text: &str| (text.to_owned(), Some(("model", stored(&vector))));
        add_chunks(&store, "docs", &[chunk("first")]);
        let texts = |store: &Store| {
            let found = search(store, None, "unrelated", Some(&vector)).passages;
            let mut texts: Vec<String> = found.into_iter().map(|p| p.excerpt).collect();
            texts.sort();
            texts
        };
        let used = |store: &Store| store.knowledge_vector_memory().used_bytes;
        assert_eq!(texts(&store), ["first"]);

        // Changes by another process, which cannot drop anything here: the count
        // stays the same, but the row is a new one.
        let other = open_store(Some(&path));
        other
            .with_conn(|conn| Ok(conn.execute("DELETE FROM knowledge_chunks", [])?))
            .expect("delete");
        add_chunks(&other, "docs", &[chunk("second")]);
        assert_eq!(texts(&store), ["second"]);
        add_chunks(&other, "docs", &[chunk("third")]);
        assert_eq!(texts(&store), ["second", "third"]);

        store.release_idle_knowledge_vectors(Duration::from_secs(3_600));
        assert!(used(&store) > 0);
        store.release_idle_knowledge_vectors(Duration::ZERO);
        assert_eq!(used(&store), 0);

        assert_eq!(texts(&store).len(), 2);
        store.toggle_knowledge_folder("docs", false).expect("off");
        assert_eq!(used(&store), 0);
        assert!(texts(&store).is_empty());

        store.toggle_knowledge_folder("docs", true).expect("on");
        assert_eq!(texts(&store).len(), 2);
        assert!(store.remove_knowledge_folder("docs").expect("remove"));
        assert_eq!(used(&store), 0);
        assert!(texts(&store).is_empty());
    }
}
