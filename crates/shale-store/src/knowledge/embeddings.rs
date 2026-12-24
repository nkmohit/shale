//! Built-in 256-dim lexical feature-hashed vectors, tokenization, and optional semantic embeddings.

use std::time::{Duration, Instant};

use crate::KnowledgeEmbedder;

use super::{
    EMBED_BATCH_SIZE, EMBED_PROBE_TEXT, EMBED_STALL_AFTER, EMBED_STALL_BUDGET, EMBEDDING_DIM,
    EmbedError, LineChunk, MAX_CONSECUTIVE_EMBED_FAILURES, STOP_WORDS,
};

// ---------------------------------------------------------------------------
// Built-in lexical feature-hashing vectors (word + identifier + n-gram hashing)
// ---------------------------------------------------------------------------

/// Computes an L2-normalized 256-dimensional **lexical feature-hashed vector**
/// combining whole words, split `camelCase`/`snake_case` sub-tokens, word
/// bigrams, and character/CJK n-grams.
///
/// This is a deterministic, zero-dependency lexical fallback (not a learned
/// neural semantic embedding). For paraphrased/semantic retrieval, configure a
/// [`KnowledgeEmbedder`] backed by an Ollama or OpenAI-compatible
/// `/v1/embeddings` endpoint.
#[must_use]
pub fn embed_text(text: &str) -> [f32; EMBEDDING_DIM] {
    let mut raw = [0.0_f32; EMBEDDING_DIM];
    accumulate_features(&mut raw, text, 1.0);
    finalize_embedding(raw)
}

pub(super) fn embed_chunk(relative_path: &str, content: &str) -> [f32; EMBEDDING_DIM] {
    let mut raw = [0.0_f32; EMBEDDING_DIM];
    accumulate_features(&mut raw, content, 1.0);
    accumulate_features(&mut raw, relative_path, 1.35);
    finalize_embedding(raw)
}

pub(super) fn accumulate_features(
    buckets: &mut [f32; EMBEDDING_DIM],
    text: &str,
    weight_scale: f32,
) {
    let tokens = tokenize_with_identifiers(text);
    let mut prev_content_tok: Option<&str> = None;

    for tok in &tokens {
        let chars: Vec<char> = tok.chars().collect();
        if chars.iter().any(|&c| is_cjk(c)) {
            // CJK text is typically unspaced; emit character bigrams as primary
            // lexical features so 2-character CJK queries match strongly inside
            // longer sentences, alongside unigrams and trigrams.
            let mut ngram_buf = [0u8; 16];
            if chars.len() == 1 {
                let len = chars[0].encode_utf8(&mut ngram_buf).len();
                hash_add(buckets, b"u:", &ngram_buf[..len], 1.5 * weight_scale);
            } else {
                for &ch in &chars {
                    let len = ch.encode_utf8(&mut ngram_buf).len();
                    hash_add(buckets, b"u:", &ngram_buf[..len], 0.45 * weight_scale);
                }
                for win in chars.windows(2) {
                    let mut len = 0usize;
                    for &ch in win {
                        let encoded = ch.encode_utf8(&mut ngram_buf[len..]);
                        len += encoded.len();
                    }
                    hash_add(buckets, b"g:", &ngram_buf[..len], 1.8 * weight_scale);
                }
                if chars.len() >= 3 {
                    for win in chars.windows(3) {
                        let mut len = 0usize;
                        for &ch in win {
                            let encoded = ch.encode_utf8(&mut ngram_buf[len..]);
                            len += encoded.len();
                        }
                        hash_add(buckets, b"t:", &ngram_buf[..len], 0.75 * weight_scale);
                    }
                }
            }
            prev_content_tok = Some(tok.as_str());
            continue;
        }

        let is_stop = is_stop_word(tok);
        let word_weight = if is_stop { 0.15 } else { 2.0 } * weight_scale;
        hash_add(buckets, b"w:", tok.as_bytes(), word_weight);

        if !is_stop {
            if let Some(prev) = prev_content_tok {
                hash_add_pair(
                    buckets,
                    b"b:",
                    prev.as_bytes(),
                    tok.as_bytes(),
                    1.3 * weight_scale,
                );
            }
            prev_content_tok = Some(tok.as_str());

            // Character trigrams capture morphological variants, partial
            // identifiers, and minor typos.
            if chars.len() >= 3 {
                let mut padded = Vec::with_capacity(chars.len() + 2);
                padded.push('^');
                padded.extend_from_slice(&chars);
                padded.push('$');

                let mut trigram_buf = [0u8; 16];
                for win in padded.windows(3) {
                    let mut len = 0usize;
                    for &ch in win {
                        let encoded = ch.encode_utf8(&mut trigram_buf[len..]);
                        len += encoded.len();
                    }
                    hash_add(buckets, b"t:", &trigram_buf[..len], 0.65 * weight_scale);
                }
            }
        }
    }
}

pub(super) fn finalize_embedding(mut raw: [f32; EMBEDDING_DIM]) -> [f32; EMBEDDING_DIM] {
    // Sublinear damping prevents a single repeated word from dominating cosine.
    let mut norm_sq = 0.0_f32;
    for val in &mut raw {
        if *val != 0.0 {
            let damped = val.signum() * (1.0 + val.abs()).ln();
            *val = damped;
            norm_sq += damped * damped;
        }
    }
    let norm = norm_sq.sqrt();
    if norm > 0.0 {
        for val in &mut raw {
            *val /= norm;
        }
    }
    raw
}

/// Quantizes a 256-dimensional lexical feature-hashed vector into a compact
/// 256-byte `i8` blob preserving full 8-bit dynamic range for cosine similarity.
#[must_use]
pub fn quantize_embedding(vec: &[f32; EMBEDDING_DIM]) -> [u8; EMBEDDING_DIM] {
    let max_abs = vec
        .iter()
        .fold(0.0_f32, |acc, &v| if v.abs() > acc { v.abs() } else { acc });
    let mut out = [0u8; EMBEDDING_DIM];
    if max_abs <= f32::EPSILON {
        return out;
    }
    let scale = 127.0_f32 / max_abs;
    for (slot, &val) in out.iter_mut().zip(vec.iter()) {
        let q = (val * scale).round().clamp(-127.0, 127.0) as i8;
        *slot = q as u8;
    }
    out
}

/// Computes exact cosine similarity between an L2-normalized 256-dim lexical
/// query vector and a quantized 256-byte lexical chunk vector blob.
#[must_use]
pub fn cosine_similarity_quantized(query: &[f32; EMBEDDING_DIM], blob: &[u8]) -> f32 {
    if blob.len() != EMBEDDING_DIM {
        return 0.0;
    }
    let mut dot = 0.0_f32;
    let mut norm_sq = 0.0_f32;
    for (&q, &raw_byte) in query.iter().zip(blob.iter()) {
        let v = f32::from(raw_byte as i8);
        dot += q * v;
        norm_sq += v * v;
    }
    let denom = norm_sq.sqrt();
    if denom > f32::EPSILON {
        (dot / denom).clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// L2-normalizes a variable-dimension `f32` semantic embedding vector.
///
/// Returns `None` if `vec` is empty, contains any non-finite (`NaN`/`Inf`)
/// component, or has zero norm.
#[must_use]
pub fn normalize_f32_vector(vec: &[f32]) -> Option<Vec<f32>> {
    if vec.is_empty() {
        return None;
    }
    let mut norm_sq = 0.0_f64;
    for &v in vec {
        if !v.is_finite() {
            return None;
        }
        let vf = f64::from(v);
        norm_sq += vf * vf;
    }
    let norm = norm_sq.sqrt();
    if !norm.is_finite() || norm <= f64::from(f32::EPSILON) {
        return None;
    }
    let mut out = Vec::with_capacity(vec.len());
    for &v in vec {
        out.push((f64::from(v) / norm) as f32);
    }
    Some(out)
}

/// Encodes a variable-dimension semantic embedding as an L2-normalized
/// little-endian `f32` BLOB for storage in `knowledge_chunks.semantic_vector_blob`.
///
/// Returns `None` if `vec` is empty, non-finite, or has zero norm.
#[must_use]
pub fn encode_semantic_vector(vec: &[f32]) -> Option<Vec<u8>> {
    let unit = normalize_f32_vector(vec)?;
    let mut bytes = Vec::with_capacity(unit.len().saturating_mul(4));
    for v in unit {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    Some(bytes)
}

/// Computes exact cosine similarity between an L2-normalized `f32` query vector
/// and a stored little-endian `f32` semantic vector BLOB of matching dimension.
///
/// Returns `None` if `blob` has a mismatched dimensionality, contains non-finite
/// values, or has zero norm.
#[must_use]
pub fn cosine_similarity_f32_le(query_unit: &[f32], blob: &[u8]) -> Option<f32> {
    if query_unit.is_empty() || blob.len() != query_unit.len().saturating_mul(4) {
        return None;
    }
    let (chunks, remainder) = blob.as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    let mut dot = 0.0_f64;
    let mut norm_sq = 0.0_f64;
    for (&q, &chunk) in query_unit.iter().zip(chunks) {
        let v = f32::from_le_bytes(chunk);
        if !v.is_finite() || !q.is_finite() {
            return None;
        }
        let qf = f64::from(q);
        let vf = f64::from(v);
        dot += qf * vf;
        norm_sq += vf * vf;
    }
    let denom = norm_sq.sqrt();
    if denom.is_finite() && denom > f64::from(f32::EPSILON) {
        Some(((dot / denom) as f32).clamp(-1.0, 1.0))
    } else {
        None
    }
}

/// Embedding endpoint health, tracked across all files of one indexing run.
///
/// A probe alone cannot bound a run: an endpoint may answer a short probe quickly
/// and still time out on every real chunk. Failures of real chunks therefore trip
/// the breaker too, unless they are quick refusals of one input.
#[derive(Debug, Default)]
pub(super) struct EmbedRun {
    unavailable: bool,
    /// [`EmbedError::Unavailable`] failures since the endpoint last answered.
    consecutive_unavailable: usize,
    /// Time lost to failed requests that took at least [`EMBED_STALL_AFTER`].
    stalled: Duration,
    /// Set once a full batch stalls, so later batches do not wait for it again.
    single_requests_only: bool,
}

impl EmbedRun {
    /// Returns `true` once the rest of the run must not call the endpoint.
    pub(super) fn endpoint_unavailable(&self) -> bool {
        self.unavailable
    }

    fn batch_size(&self) -> usize {
        if self.single_requests_only {
            1
        } else {
            EMBED_BATCH_SIZE
        }
    }

    /// Sends real chunks to the endpoint and records how that went.
    fn embed(
        &mut self,
        emb: &dyn KnowledgeEmbedder,
        texts: &[&str],
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        let started = Instant::now();
        let result = embed_exact(emb, texts);
        match &result {
            Ok(_) => self.consecutive_unavailable = 0,
            // Embedders may abort an in-flight request on cancellation, which says
            // nothing about the endpoint.
            Err(_) if is_cancelled() => {}
            Err(err) => self.record_failure(err, texts.len(), started.elapsed()),
        }
        result
    }

    pub(super) fn record_failure(
        &mut self,
        err: &EmbedError,
        text_count: usize,
        elapsed: Duration,
    ) {
        match err {
            EmbedError::Rejected(_) => self.consecutive_unavailable = 0,
            EmbedError::Unavailable(_) => self.consecutive_unavailable += 1,
        }
        if elapsed >= EMBED_STALL_AFTER {
            self.stalled += elapsed;
            self.single_requests_only |= text_count > 1;
        }
        if self.consecutive_unavailable >= MAX_CONSECUTIVE_EMBED_FAILURES
            || self.stalled >= EMBED_STALL_BUDGET
        {
            self.unavailable = true;
        }
    }

    /// Trips the breaker if the endpoint cannot embed a short input either.
    fn probe(&mut self, emb: &dyn KnowledgeEmbedder, is_cancelled: &dyn Fn() -> bool) {
        if !is_cancelled() && !endpoint_answers_probe(emb) && !is_cancelled() {
            self.unavailable = true;
        }
    }
}

/// Computes optional semantic vector BLOBs for all chunks of a file in bounded
/// batches, leaving `None` for every chunk that could not be embedded.
///
/// A failed batch does not say whether the endpoint is down or one input is
/// unacceptable (for example longer than the model's context window), and
/// servers report the latter inconsistently (HTTP 400, HTTP 500, or a dropped
/// connection). A short probe request settles it:
/// - probe answered: the batch is retried chunk by chunk, so only the offending
///   chunks lose their vectors;
/// - probe failed: the breaker in `run` trips, so the rest of the indexing run
///   skips the unavailable endpoint.
///
/// `run` also trips when real chunks keep failing although probes succeed.
///
/// `is_cancelled` is checked before every request. Once it returns `true` the
/// result is incomplete, and the caller must discard it.
pub(super) fn compute_semantic_chunk_blobs(
    relative_path: &str,
    chunks: &[LineChunk],
    embedder: Option<&dyn KnowledgeEmbedder>,
    run: &mut EmbedRun,
    is_cancelled: &dyn Fn() -> bool,
) -> Vec<Option<(Vec<u8>, String)>> {
    let mut results: Vec<Option<(Vec<u8>, String)>> = vec![None; chunks.len()];
    if run.unavailable {
        return results;
    }
    let Some(emb) = embedder else {
        return results;
    };
    let model_id = emb.model_id().trim();
    if model_id.is_empty() {
        return results;
    }

    let formatted: Vec<String> = chunks
        .iter()
        .map(|c| format!("{relative_path}\n{}", c.content))
        .collect();

    let mut start = 0;
    while start < formatted.len() && !run.unavailable && !is_cancelled() {
        let end = formatted.len().min(start + run.batch_size());
        let refs: Vec<&str> = formatted[start..end].iter().map(String::as_str).collect();
        let slots = &mut results[start..end];
        start = end;
        let batch_err = match run.embed(emb, &refs, is_cancelled) {
            Ok(vectors) => {
                store_vectors(slots, &vectors, model_id);
                continue;
            }
            Err(_) if is_cancelled() => break,
            Err(err) => err,
        };
        tracing::warn!(
            model = model_id,
            path = relative_path,
            error = %batch_err,
            "semantic embedding batch failed"
        );
        if !run.unavailable {
            run.probe(emb, is_cancelled);
        }
        if !run.unavailable {
            embed_individually(
                emb,
                relative_path,
                &refs,
                slots,
                model_id,
                run,
                is_cancelled,
            );
        }
    }

    if run.unavailable {
        tracing::warn!(
            model = model_id,
            path = relative_path,
            "semantic embedding endpoint unavailable; using lexical vectors for the rest of this run"
        );
    }
    results
}

/// Embeds each text in its own request, leaving `None` for those that fail.
///
/// Stops once `run` considers the endpoint unavailable. It is probed again after
/// every [`MAX_CONSECUTIVE_EMBED_FAILURES`] failures in a row.
fn embed_individually(
    emb: &dyn KnowledgeEmbedder,
    relative_path: &str,
    texts: &[&str],
    slots: &mut [Option<(Vec<u8>, String)>],
    model_id: &str,
    run: &mut EmbedRun,
    is_cancelled: &dyn Fn() -> bool,
) {
    let mut consecutive_failures = 0_usize;
    for (text, slot) in texts.iter().zip(slots.chunks_mut(1)) {
        if is_cancelled() {
            return;
        }
        match run.embed(emb, &[*text], is_cancelled) {
            Ok(vectors) => {
                store_vectors(slot, &vectors, model_id);
                consecutive_failures = 0;
            }
            Err(_) if is_cancelled() => return,
            Err(err) => {
                tracing::warn!(
                    model = model_id,
                    path = relative_path,
                    error = %err,
                    "semantic chunk embedding failed; using lexical vectors for this chunk"
                );
                consecutive_failures += 1;
                if !run.unavailable && consecutive_failures == MAX_CONSECUTIVE_EMBED_FAILURES {
                    run.probe(emb, is_cancelled);
                    consecutive_failures = 0;
                }
                if run.unavailable {
                    return;
                }
            }
        }
    }
}

/// Calls the embedder and treats a wrong number of returned vectors as an error,
/// because they could no longer be matched to their inputs.
fn embed_exact(emb: &dyn KnowledgeEmbedder, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
    let vectors = emb.embed_batch(texts)?;
    if vectors.len() == texts.len() {
        Ok(vectors)
    } else {
        Err(EmbedError::Rejected(format!(
            "expected {} vectors, received {}",
            texts.len(),
            vectors.len()
        )))
    }
}

/// Returns `true` if the endpoint can embed a short input that any model accepts.
fn endpoint_answers_probe(emb: &dyn KnowledgeEmbedder) -> bool {
    embed_exact(emb, &[EMBED_PROBE_TEXT]).is_ok()
}

fn store_vectors(slots: &mut [Option<(Vec<u8>, String)>], vectors: &[Vec<f32>], model_id: &str) {
    for (slot, vector) in slots.iter_mut().zip(vectors) {
        *slot = encode_semantic_vector(vector).map(|blob| (blob, model_id.to_owned()));
    }
}

pub(super) fn hash_add(
    buckets: &mut [f32; EMBEDDING_DIM],
    prefix: &[u8],
    bytes: &[u8],
    weight: f32,
) {
    let h = fnv1a_64_pair(prefix, bytes);
    let idx = (h as usize) & (EMBEDDING_DIM - 1);
    let sign = if ((h >> 8) & 1) == 0 {
        1.0_f32
    } else {
        -1.0_f32
    };
    buckets[idx] += sign * weight;
}

pub(super) fn hash_add_pair(
    buckets: &mut [f32; EMBEDDING_DIM],
    prefix: &[u8],
    a: &[u8],
    b: &[u8],
    weight: f32,
) {
    let mut h = fnv1a_64_pair(prefix, a);
    h ^= u64::from(b' ');
    h = h.wrapping_mul(0x100000001b3);
    for &byte in b {
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x100000001b3);
    }
    let idx = (h as usize) & (EMBEDDING_DIM - 1);
    let sign = if ((h >> 8) & 1) == 0 {
        1.0_f32
    } else {
        -1.0_f32
    };
    buckets[idx] += sign * weight;
}

pub(super) fn fnv1a_64_pair(prefix: &[u8], bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in prefix.iter().chain(bytes.iter()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Deterministic 128-bit FNV-1a content hash rendered as 32 lowercase hex chars.
pub(super) fn content_hash_hex(bytes: &[u8]) -> String {
    let mut hash: u128 = 0x6c62272e07bb014262b821756295c58d;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(0x0000000001000000000000000000013b);
    }
    format!("{hash:032x}")
}

/// Tokenizes prose and source code identifiers, emitting lowercased words as
/// well as split `camelCase`, `snake_case`, and CJK script-run sub-tokens.
pub(super) fn tokenize_with_identifiers(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if raw.is_empty() {
            continue;
        }
        let whole_lower = raw.to_lowercase();
        let mut sub_tokens = Vec::new();
        for snake_part in raw.split('_') {
            if snake_part.is_empty() {
                continue;
            }
            split_camel_case(snake_part, &mut sub_tokens);
        }

        if sub_tokens.len() > 1 {
            if !whole_lower.chars().any(is_cjk)
                && whole_lower.chars().count() >= 2
                && whole_lower.chars().any(char::is_alphanumeric)
            {
                out.push(whole_lower);
            }
            for sub in sub_tokens {
                if sub.chars().count() >= 2 || sub.chars().any(is_cjk) {
                    out.push(sub);
                }
            }
        } else if let Some(single) = sub_tokens.into_iter().next()
            && (single.chars().count() >= 2 || single.chars().any(is_cjk))
        {
            out.push(single);
        }
    }
    out
}

pub(super) fn split_camel_case(ident: &str, out: &mut Vec<String>) {
    let chars: Vec<char> = ident.chars().collect();
    if chars.is_empty() {
        return;
    }
    let mut start = 0usize;
    for i in 1..chars.len() {
        let prev = chars[i - 1];
        let curr = chars[i];
        let next = chars.get(i + 1).copied();
        let boundary = (is_cjk(prev) != is_cjk(curr))
            || (prev.is_lowercase() && curr.is_uppercase())
            || (prev.is_alphabetic() && curr.is_numeric())
            || (prev.is_numeric() && curr.is_alphabetic())
            || (prev.is_uppercase() && curr.is_uppercase() && next.is_some_and(char::is_lowercase));
        if boundary {
            let part: String = chars[start..i]
                .iter()
                .flat_map(|c| c.to_lowercase())
                .collect();
            if !part.is_empty() {
                out.push(part);
            }
            start = i;
        }
    }
    let tail: String = chars[start..]
        .iter()
        .flat_map(|c| c.to_lowercase())
        .collect();
    if !tail.is_empty() {
        out.push(tail);
    }
}

pub(super) fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x3040..=0x309F
            | 0x30A0..=0x30FF
            | 0x31F0..=0x31FF
            | 0xAC00..=0xD7AF
            | 0x1100..=0x11FF
            | 0x20000..=0x2A6DF
    )
}

pub(super) fn is_stop_word(word: &str) -> bool {
    STOP_WORDS.binary_search(&word).is_ok()
}
