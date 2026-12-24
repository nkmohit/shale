//! Knowledge search with 10,000 and 50,000 passages (#300).
//!
//! Runs the same queries twice on one database: with the vectors in memory, and
//! with a memory limit of zero, which is the SQLite scan of at most 12,000 rows
//! that Shale used before and still falls back to. The vectors have the sizes of
//! common embedding models but are computed from the text without a model, so runs
//! are repeatable and need no server.
//!
//! What must hold on every machine (all passages compared, the same results as the
//! scan where that is complete, the memory limit) is checked exactly. Times are
//! only compared with limits of several times the values measured on a busy Mac.

use std::fmt::Write as _;
use std::fs;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use shale_store::{
    CitedPassage, DEFAULT_KNOWLEDGE_VECTOR_MEMORY_BYTES, EmbedError, KnowledgeEmbedder,
    KnowledgeSearchResult, MemorySecretStore, Store, embed_text,
};
use tempfile::TempDir;

use crate::budgets::{KNOWLEDGE_SCALE_LARGE_VECTOR_LIMITS_MS, KNOWLEDGE_SCALE_LIMITS_MS};
use crate::knowledge::{
    DEFAULT_KNOWLEDGE_BENCH_QUERIES, DEFAULT_KNOWLEDGE_TOP_K, generate_knowledge_corpus,
};
use crate::seed::{DEFAULT_SEED, DeterministicRng};
use crate::stats::SummaryStats;

/// Passage counts measured by default.
pub const KNOWLEDGE_SCALE_CHUNKS: [usize; 2] = [10_000, 50_000];
/// Vector sizes measured by default, for example `nomic-embed-text` and
/// `text-embedding-3-small`.
pub const KNOWLEDGE_SCALE_DIMS: [usize; 2] = [768, 1_536];

/// A folder holds at most 10,000 documents, so larger collections use several.
const CHUNKS_PER_FOLDER: usize = 10_000;
const MODEL_ID: &str = "bench-embedding";
/// The passage that is stored last, after the first 12,000.
const LAST_PASSAGE: &str = "obsidian chronometer";
/// Finds [`LAST_PASSAGE`] by feature-hashed vectors only: no word matches.
const MISSPELLED_QUESTION: &str = "obsidiann chronometerr";
/// Finds [`LAST_PASSAGE`] by neural vectors only, like a paraphrase would.
const PARAPHRASED_QUESTION: &str = "which instrument shows the hour";

/// Size of one run.
#[derive(Debug, Clone, Copy)]
pub struct KnowledgeScaleConfig {
    pub seed: u64,
    /// Passages to index. The corpus can have slightly more.
    pub chunks: usize,
    /// Dimensions of the neural vectors.
    pub dims: usize,
    /// Times that each of the 30 queries is measured. With three rounds, the p95
    /// ignores the four slowest searches, such as those that another process slowed
    /// down.
    pub rounds: usize,
}

impl KnowledgeScaleConfig {
    #[must_use]
    pub const fn new(chunks: usize, dims: usize) -> Self {
        Self {
            seed: DEFAULT_SEED,
            chunks,
            dims,
            rounds: 3,
        }
    }
}

/// Searches of one kind, with vectors in memory and with the SQLite scan.
#[derive(Debug, Clone)]
pub struct KnowledgeScaleReport {
    /// `None` for the built-in feature-hashed vectors.
    pub dims: Option<usize>,
    pub chunks: usize,
    /// The first search, which also loads the vectors. The scan has read the same
    /// database just before, so the file is already in the cache of the system, and
    /// the first search after a computer start can be slower.
    pub first_ms: f64,
    pub in_memory_ms: SummaryStats,
    pub scan_ms: SummaryStats,
    /// Passages that the scan compared.
    pub scan_compared: u64,
    /// Memory that the vectors take.
    pub memory_bytes: usize,
    /// Exact checks that failed.
    pub problems: Vec<String>,
}

impl KnowledgeScaleReport {
    /// Limits in ms for the p50 and p95 with vectors in memory.
    #[must_use]
    pub fn limits_ms(&self) -> (f64, f64) {
        if self.dims.is_some_and(|dims| dims > 768) {
            KNOWLEDGE_SCALE_LARGE_VECTOR_LIMITS_MS
        } else {
            KNOWLEDGE_SCALE_LIMITS_MS
        }
    }

    /// Whether every exact check passed and the times are within their limits.
    #[must_use]
    pub fn passed(&self) -> bool {
        let (p50_limit, p95_limit) = self.limits_ms();
        self.problems.is_empty()
            && self.in_memory_ms.p50 < p50_limit
            && self.in_memory_ms.p95 < p95_limit
    }
}

/// Derives vectors from the built-in feature hashing, so that similar texts are
/// close, and adds a part that is different for each text, because a model also
/// separates passages that share most of their words.
struct TextEmbedder {
    dims: usize,
}

impl TextEmbedder {
    fn vector(&self, text: &str) -> Vec<f32> {
        // A model would see that these mean the same.
        let text = if text == PARAPHRASED_QUESTION || text.contains(LAST_PASSAGE) {
            LAST_PASSAGE
        } else {
            text
        };
        let features = embed_text(text);
        let seed = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
        let mut rng = DeterministicRng::new(seed);
        (0..self.dims)
            .map(|i| {
                let mixed = features[i % 256] + features[(i * 89 + i / 256) % 256];
                let own_part = rng.next_range(0, 2_000) as f32 / 1_000.0 - 1.0;
                mixed + 0.1 * own_part
            })
            .collect()
    }
}

impl KnowledgeEmbedder for TextEmbedder {
    fn model_id(&self) -> &str {
        MODEL_ID
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        Ok(texts.iter().map(|text| self.vector(text)).collect())
    }
}

/// Indexes a corpus and measures feature-hashed and neural searches in it.
pub fn run_knowledge_scale(config: &KnowledgeScaleConfig) -> Result<[KnowledgeScaleReport; 2]> {
    ensure!(
        config.chunks > 0 && config.dims > 0 && config.rounds > 0,
        "nothing to measure"
    );
    let dir = TempDir::new().context("failed to create a temporary directory")?;
    let store = Store::open(
        dir.path().join("scale.sqlite"),
        Arc::new(MemorySecretStore::new()),
    )?;
    let embedder = TextEmbedder { dims: config.dims };

    let folder_count = config.chunks.div_ceil(CHUNKS_PER_FOLDER);
    // The corpus has about 1.19 chunks per document.
    let docs = (config.chunks.div_ceil(folder_count) * 85).div_ceil(100);
    let mut chunks = 0;
    for number in 0..folder_count {
        let name = format!("folder-{number:02}");
        let root = dir.path().join(&name);
        generate_knowledge_corpus(&root, config.seed + number as u64, docs)?;
        if number + 1 == folder_count {
            fs::write(root.join("zzz-last.md"), LAST_PASSAGE)?;
        }
        let folder = store.add_knowledge_folder(&name, &root)?;
        chunks += store
            .index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))?
            .chunks_written;
        fs::remove_dir_all(&root)?;
    }
    ensure!(
        chunks >= config.chunks,
        "the corpus has only {chunks} of {} chunks",
        config.chunks
    );

    // Doubled letters keep full-text search from finding enough passages, so that
    // the vectors are needed.
    let misspelled = DEFAULT_KNOWLEDGE_BENCH_QUERIES.map(|query| {
        let words = query.split_whitespace().map(|word| {
            let last = word.chars().last().unwrap_or_default();
            format!("{word}{last}")
        });
        words.collect::<Vec<_>>().join(" ")
    });
    let hashed: Vec<Query> = misspelled.into_iter().map(|text| (text, None)).collect();
    let semantic: Vec<Query> = DEFAULT_KNOWLEDGE_BENCH_QUERIES
        .iter()
        .map(|text| ((*text).to_owned(), Some(embedder.vector(text))))
        .collect();
    let paraphrase = Some(embedder.vector(PARAPHRASED_QUESTION));
    Ok([
        measure(
            &store,
            chunks,
            config.rounds,
            None,
            &hashed,
            &(MISSPELLED_QUESTION.to_owned(), None),
        )?,
        measure(
            &store,
            chunks,
            config.rounds,
            Some(config.dims),
            &semantic,
            &(PARAPHRASED_QUESTION.to_owned(), paraphrase),
        )?,
    ])
}

/// Text and, for a neural search, its vector.
type Query = (String, Option<Vec<f32>>);

fn search(store: &Store, (text, vector): &Query) -> Result<(KnowledgeSearchResult, f64)> {
    let vector = vector.as_deref().map(|v| (MODEL_ID, v));
    let started = Instant::now();
    let found =
        store.query_knowledge_with_semantic_vector(None, text, DEFAULT_KNOWLEDGE_TOP_K, vector)?;
    Ok((found, started.elapsed().as_secs_f64() * 1_000.0))
}

struct Pass {
    first_ms: f64,
    times: SummaryStats,
    /// Lowest number of passages compared by a search that needed vectors.
    compared: u64,
    results: Vec<Vec<CitedPassage>>,
    found_last: bool,
    memory_bytes: usize,
}

fn run_pass(
    store: &Store,
    memory_limit: usize,
    rounds: usize,
    queries: &[Query],
    last_question: &Query,
) -> Result<Pass> {
    store.set_knowledge_vector_memory_limit(memory_limit);
    let (last, first_ms) = search(store, last_question)?;
    let mut compared = last.vector_coverage.compared;
    let mut results = Vec::new();
    let mut times = Vec::new();
    for round in 0..rounds {
        for query in queries {
            let (found, elapsed) = search(store, query)?;
            times.push(elapsed);
            if found.vector_coverage.total > 0 {
                compared = compared.min(found.vector_coverage.compared);
            }
            if round == 0 {
                results.push(found.passages);
            }
        }
    }
    Ok(Pass {
        first_ms,
        times: SummaryStats::from_samples(&times),
        compared,
        results,
        found_last: last.passages.iter().any(|p| p.excerpt == LAST_PASSAGE),
        memory_bytes: store.knowledge_vector_memory().used_bytes,
    })
}

fn measure(
    store: &Store,
    chunks: usize,
    rounds: usize,
    dims: Option<usize>,
    queries: &[Query],
    last_question: &Query,
) -> Result<KnowledgeScaleReport> {
    let scan = run_pass(store, 0, rounds, queries, last_question)?;
    let in_memory = run_pass(
        store,
        DEFAULT_KNOWLEDGE_VECTOR_MEMORY_BYTES,
        rounds,
        queries,
        last_question,
    )?;

    let mut problems = Vec::new();
    if in_memory.compared != chunks as u64 {
        problems.push(format!("compared only {} chunks", in_memory.compared));
    }
    if !in_memory.found_last {
        problems.push("did not find the last passage".to_owned());
    }
    let memory = store.knowledge_vector_memory();
    if memory.peak_bytes > DEFAULT_KNOWLEDGE_VECTOR_MEMORY_BYTES {
        problems.push(format!("vectors took {} bytes", memory.peak_bytes));
    }
    if scan.compared == chunks as u64 {
        if in_memory.results != scan.results {
            problems.push("results differ from the complete scan".to_owned());
        }
    } else if scan.found_last {
        problems.push("the partial scan found the last passage, so it proves nothing".to_owned());
    }
    Ok(KnowledgeScaleReport {
        dims,
        chunks,
        first_ms: in_memory.first_ms,
        in_memory_ms: in_memory.times,
        scan_ms: scan.times,
        scan_compared: scan.compared,
        memory_bytes: in_memory.memory_bytes,
        problems,
    })
}

/// Formats reports as a Markdown table.
#[must_use]
pub fn format_knowledge_scale_markdown(reports: &[KnowledgeScaleReport]) -> String {
    let mut out = String::from(
        "| Passages | Vectors | Memory | First search | In memory p50 / p95 | SQLite scan p50 / p95 | Compared by the scan | Status |\n\
         | ---: | --- | ---: | ---: | ---: | ---: | ---: | --- |\n",
    );
    for report in reports {
        let vectors = report
            .dims
            .map_or("feature-hashed, 256".to_owned(), |d| format!("neural, {d}"));
        let status = if report.passed() {
            "PASS".to_owned()
        } else if report.problems.is_empty() {
            "FAIL: too slow".to_owned()
        } else {
            format!("FAIL: {}", report.problems.join("; "))
        };
        let _ = writeln!(
            out,
            "| {} | {vectors} | {:.1} MiB | {:.1} ms | {:.1} / {:.1} ms | {:.1} / {:.1} ms | {} | {status} |",
            report.chunks,
            report.memory_bytes as f64 / (1024.0 * 1024.0),
            report.first_ms,
            report.in_memory_ms.p50,
            report.in_memory_ms.p95,
            report.scan_ms.p50,
            report.scan_ms.p95,
            report.scan_compared,
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keeps the benchmark working and checks the ranking with a small corpus. No
    /// times are checked here.
    #[test]
    fn small_collection_passes_every_exact_check() -> Result<()> {
        let reports = run_knowledge_scale(&KnowledgeScaleConfig {
            rounds: 1,
            ..KnowledgeScaleConfig::new(200, 256)
        })?;
        for report in &reports {
            assert_eq!(report.problems, Vec::<String>::new());
            assert!(report.memory_bytes > 0);
            assert_eq!(report.scan_compared, report.chunks as u64);
        }
        Ok(())
    }
}
