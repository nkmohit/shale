//! Deterministic labeled RAG retrieval-quality evaluation harness (#274).
//!
//! Measures Recall@5, MRR, nDCG@10, citation validity, negative-query
//! rejection, and p95 latency across 6 query categories:
//! exact keyword, code identifier, conceptual, paraphrased, multilingual/CJK,
//! and negative (no relevant document). A second corpus measures exact code
//! identifier lookups against semantically close prose distractors (#458). Further
//! small corpora check that chunks sharing only common words with a query do not
//! displace the best match by meaning, in several languages.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::sync::Arc;
use std::time::Instant;

use shale_store::{
    EmbedError, KnowledgeEmbedder, KnowledgeRetrievalMode, KnowledgeSearchResult,
    MemorySecretStore, Store, format_cited_context,
};
use tempfile::TempDir;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueryCategory {
    ExactKeyword,
    CodeIdentifier,
    Conceptual,
    Paraphrased,
    Multilingual,
    Negative,
}

struct EvalQuery {
    category: QueryCategory,
    query: &'static str,
    /// Relative paths considered relevant (empty for Negative queries).
    relevant_docs: &'static [&'static str],
}

/// Deterministic concept-cluster embedder simulating a neural embedding model
/// for comparing offline lexical RRF vs semantic+BM25 RRF on paraphrased queries.
struct ConceptClusterEmbedder;

impl ConceptClusterEmbedder {
    fn embed_one(text: &str) -> Vec<f32> {
        let lower = text.to_lowercase();
        let clusters: [&[&str]; 8] = [
            &[
                "wal",
                "sqlite",
                "checkpoint",
                "busy_timeout",
                "concurrency",
                "database lock",
                "concurrent writers",
            ],
            &[
                "keychain",
                "secret",
                "credential",
                "zeroize",
                "password",
                "api key",
                "store tokens safely",
                "safely keep credentials",
            ],
            &[
                "mcp",
                "approval",
                "always allow",
                "schema",
                "tool call",
                "permission",
                "authorize external actions",
            ],
            &[
                "sse",
                "streaming",
                "utf-8",
                "coalesce",
                "frame",
                "chunk",
                "incremental output",
                "split network packets",
            ],
            &[
                "branch",
                "sibling",
                "tree",
                "fork",
                "conversation",
                "alternate reply",
            ],
            &[
                "dns",
                "ssrf",
                "redirect",
                "loopback",
                "metadata",
                "private ip",
                "internal network",
            ],
            &[
                "arena",
                "myers",
                "diff",
                "ttft",
                "winner",
                "compare models",
                "side by side",
            ],
            &["日本語", "検索", "中文", "知识库", "résumé", "naïve"],
        ];
        // Dims 0..16 hold the 8 concept clusters; dims 16..48 provide an
        // orthogonal fallback subspace so unmatched texts do not falsely
        // collide with active concept-cluster axes.
        let mut vec = vec![0.0_f32; 48];
        for (idx, terms) in clusters.iter().enumerate() {
            let hits = terms.iter().filter(|&&t| lower.contains(t)).count();
            if hits > 0 {
                vec[idx * 2] = (hits as f32).sqrt();
                vec[idx * 2 + 1] = 0.25 * (hits as f32);
            }
        }
        let norm: f32 = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for v in &mut vec {
                *v /= norm;
            }
        } else {
            // Distinct low-overlap fallback direction per unmatched text in the
            // orthogonal subspace 16..48.
            for tok in lower.split(|c: char| !c.is_alphanumeric()) {
                if tok.is_empty() {
                    continue;
                }
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                for b in tok.as_bytes() {
                    h ^= u64::from(*b);
                    h = h.wrapping_mul(0x0100_0000_01b3);
                }
                let slot = 16 + ((h as usize) % 32);
                let sign = if ((h >> 8) & 1) == 0 { 1.0 } else { -1.0 };
                vec[slot] += sign;
            }
            let fb_norm: f32 = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
            if fb_norm > 0.0 {
                for v in &mut vec {
                    *v /= fb_norm;
                }
            } else {
                vec[16] = 1.0;
            }
        }
        vec
    }
}

impl KnowledgeEmbedder for ConceptClusterEmbedder {
    fn model_id(&self) -> &str {
        "eval-concept-cluster-48d"
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        Ok(texts.iter().map(|t| Self::embed_one(t)).collect())
    }
}

fn build_eval_corpus(root: &std::path::Path) {
    let docs: [(&str, &str); 16] = [
        (
            "docs/sqlite_wal.md",
            "# SQLite WAL Concurrency\n\nShale opens SQLite in WAL mode with `busy_timeout = 5000` and bounded retry on `SQLITE_BUSY`. Checkpoint frames flush cleanly without blocking readers.\n",
        ),
        (
            "docs/keychain_storage.md",
            "# OS Keychain Credential Isolation\n\nAPI keys and MCP headers live in macOS Keychain, Windows Credential Manager, or Linux Secret Service via `SecretKey`, which zeroizes memory on Drop and redacts logs.\n",
        ),
        (
            "docs/mcp_approvals.md",
            "# Deny-by-Default MCP Tool Approvals\n\nEvery MCP tool call begins in `Pending` state. Persistent `Always Allow` grants are server-scoped and bound to the live tool `input_schema`, revoking automatically on schema drift.\n",
        ),
        (
            "docs/sse_streaming.md",
            "# Byte-Safe SSE Streaming & Coalescing\n\nThe streaming parser handles UTF-8 codepoints split across TCP chunks, CRLF/LF framing, multiline `data:` blocks, and 8 ms UI coalescing ticks.\n",
        ),
        (
            "docs/branching_tree.md",
            "# Non-Destructive Conversation Branching\n\nEditing or regenerating a message inserts a sibling branch in `ConversationTree`. Forking clears token usage and latency so analytics never double-count.\n",
        ),
        (
            "docs/ssrf_protection.md",
            "# SSRF and Redirect Hardening\n\nCloud endpoints require HTTPS, disable automatic HTTP redirects, and validate resolved DNS addresses before connect to block cloud metadata (`169.254.169.254`) and private IP ranges.\n",
        ),
        (
            "docs/arena_diff.md",
            "# 4-Model Side-by-Side Arena\n\nStream up to 4 models concurrently with synced scrolling, Fastest TTFT / Highest tok/s / Lowest Cost badges, and line-level Myers `Diff vs Winner`.\n",
        ),
        (
            "src/tree_ops.rs",
            "pub fn switch_sibling_branch(node_id: u64, delta: isize) -> Option<u64> {\n    // Resolves sibling index and descends preferred_child chain.\n    Some(node_id.saturating_add_signed(delta as i64))\n}\n",
        ),
        (
            "src/sse_coalescer.rs",
            "pub struct StreamDeltaCoalescer {\n    flush_interval_ms: u64,\n}\nimpl StreamDeltaCoalescer {\n    pub fn flush_pending_utf8_chunks(&mut self) -> usize { 8 }\n}\n",
        ),
        (
            "src/bearer_redactor.ts",
            "export function redactBearerTokenHeader(rawHeader: string): string {\n  return rawHeader.replace(/Bearer\\s+\\S+/gi, 'Bearer [REDACTED]');\n}\n",
        ),
        (
            "i18n/ja_search.md",
            "# 日本語フルテキスト検索ガイド\n\nローカルSQLite知識ベースは日本語の検索クエリと行番号引用をサポートしています。\n",
        ),
        (
            "i18n/zh_knowledge.md",
            "# 中文知识库检索说明\n\n本地知识库支持中文子串匹配与混合检索排序，无需联网下载额外模型。\n",
        ),
        (
            "i18n/fr_notes.md",
            "# Résumé de l'architecture naïve\n\nLes fichiers locaux sont découpés par ligne avec des citations exactes.\n",
        ),
        (
            "ops/backup_restore.md",
            "# Quiescent Profile Backup\n\nClose Shale before copying `shale.db`, `shale.db-wal`, and `shale.db-shm` to preserve transactional integrity.\n",
        ),
        (
            "ops/packaging_macos.md",
            "# macOS DMG Signing & Notarization\n\nVerify bundles with `codesign --verify --deep --strict Shale.app` and `xcrun stapler validate`.\n",
        ),
        (
            "ops/packaging_windows.md",
            "# Windows MSI Authenticode Verification\n\nValidate signed installers using `Get-AuthenticodeSignature` on both `shale.exe` and the WiX MSI package.\n",
        ),
    ];

    write_corpus(root, &docs);
}

/// Each definition names the queried identifier but also touches other topics,
/// so its embedding is diluted. The two prose documents per definition stay on
/// the identifier's topic without ever containing the identifier itself, so
/// they have the higher semantic similarity and no exact BM25 match.
fn build_identifier_corpus(root: &std::path::Path) {
    let docs: [(&str, &str); 9] = [
        (
            "src/tree_ops.rs",
            "pub fn switch_sibling_branch(node_id: u64) -> Option<u64> {\n    // Runs in one SQLite WAL checkpoint; no credential or secret is zeroized here.\n    Some(node_id)\n}\n",
        ),
        (
            "docs/tree_overview.md",
            "# Alternate replies\n\nPicking another sibling moves the reader to a different branch.\n",
        ),
        (
            "docs/tree_faq.md",
            "# Reply navigation\n\nEvery branch keeps its sibling order when the reader steps left or right.\n",
        ),
        (
            "src/grants.rs",
            "pub fn revoke_schema_permission(tool: &str) {\n    // Streaming chunk frame handling and DNS redirect loopback checks happen elsewhere.\n    drop(tool);\n}\n",
        ),
        (
            "docs/grants_overview.md",
            "# Grant lifetime\n\nA permission ends as soon as the live schema differs from the stored one.\n",
        ),
        (
            "docs/grants_faq.md",
            "# Why was I asked again?\n\nThe schema changed, so the earlier permission no longer applies.\n",
        ),
        (
            "src/net_guard.ts",
            "export function redirectLoopbackGuard(url: string): boolean {\n  // Independent of SQLite WAL checkpoint state and of the keychain secret credential.\n  return url.length > 0;\n}\n",
        ),
        (
            "docs/net_overview.md",
            "# Outbound requests\n\nA redirect that ends on a loopback address is refused.\n",
        ),
        (
            "docs/net_faq.md",
            "# Blocked addresses\n\nLoopback targets are rejected even when reached through a redirect.\n",
        ),
    ];
    write_corpus(root, &docs);
}

fn write_corpus(root: &std::path::Path, docs: &[(&str, &str)]) {
    for (rel, content) in docs {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&path, content).expect("write eval doc");
    }
}

fn identifier_queries() -> Vec<EvalQuery> {
    let code_query = |query, relevant_docs| EvalQuery {
        category: QueryCategory::CodeIdentifier,
        query,
        relevant_docs,
    };
    vec![
        code_query("switch_sibling_branch", &["src/tree_ops.rs"]),
        code_query("where is switch_sibling_branch", &["src/tree_ops.rs"]),
        code_query("revoke_schema_permission", &["src/grants.rs"]),
        code_query("redirectLoopbackGuard", &["src/net_guard.ts"]),
    ]
}

fn eval_queries() -> Vec<EvalQuery> {
    vec![
        // 1. Exact keyword
        EvalQuery {
            category: QueryCategory::ExactKeyword,
            query: "busy_timeout 5000 SQLITE_BUSY",
            relevant_docs: &["docs/sqlite_wal.md"],
        },
        EvalQuery {
            category: QueryCategory::ExactKeyword,
            query: "169.254.169.254 cloud metadata",
            relevant_docs: &["docs/ssrf_protection.md"],
        },
        EvalQuery {
            category: QueryCategory::ExactKeyword,
            query: "codesign verify deep strict stapler",
            relevant_docs: &["ops/packaging_macos.md"],
        },
        // 2. Code identifiers
        EvalQuery {
            category: QueryCategory::CodeIdentifier,
            query: "switch_sibling_branch preferred_child",
            relevant_docs: &["src/tree_ops.rs"],
        },
        EvalQuery {
            category: QueryCategory::CodeIdentifier,
            query: "StreamDeltaCoalescer flush_pending_utf8_chunks",
            relevant_docs: &["src/sse_coalescer.rs"],
        },
        EvalQuery {
            category: QueryCategory::CodeIdentifier,
            query: "redactBearerTokenHeader",
            relevant_docs: &["src/bearer_redactor.ts"],
        },
        // 3. Conceptual
        EvalQuery {
            category: QueryCategory::Conceptual,
            query: "how are MCP tool permissions revoked when schema changes",
            relevant_docs: &["docs/mcp_approvals.md"],
        },
        EvalQuery {
            category: QueryCategory::Conceptual,
            query: "how does branching avoid double counting token usage when forking",
            relevant_docs: &["docs/branching_tree.md"],
        },
        EvalQuery {
            category: QueryCategory::Conceptual,
            query: "compare multiple models side by side with Myers diff",
            relevant_docs: &["docs/arena_diff.md"],
        },
        // 4. Paraphrased (low lexical overlap)
        EvalQuery {
            category: QueryCategory::Paraphrased,
            query: "how to safely keep credentials without writing them to disk",
            relevant_docs: &["docs/keychain_storage.md"],
        },
        EvalQuery {
            category: QueryCategory::Paraphrased,
            query: "prevent concurrent writers from hitting a database lock",
            relevant_docs: &["docs/sqlite_wal.md"],
        },
        EvalQuery {
            category: QueryCategory::Paraphrased,
            query: "stop outbound requests from reaching internal network hosts",
            relevant_docs: &["docs/ssrf_protection.md"],
        },
        // 5. Multilingual / CJK
        EvalQuery {
            category: QueryCategory::Multilingual,
            query: "日本語 検索",
            relevant_docs: &["i18n/ja_search.md"],
        },
        EvalQuery {
            category: QueryCategory::Multilingual,
            query: "中文 知识库",
            relevant_docs: &["i18n/zh_knowledge.md"],
        },
        EvalQuery {
            category: QueryCategory::Multilingual,
            query: "Résumé naïve citations",
            relevant_docs: &["i18n/fr_notes.md"],
        },
        // 6. Negative (no relevant document in corpus)
        EvalQuery {
            category: QueryCategory::Negative,
            query: "sourdough bread fermentation hydration temperature",
            relevant_docs: &[],
        },
        EvalQuery {
            category: QueryCategory::Negative,
            query: "kubernetes helm chart ingress controller tls",
            relevant_docs: &[],
        },
        EvalQuery {
            category: QueryCategory::Negative,
            query: "apollo lunar module descent propulsion telemetry",
            relevant_docs: &[],
        },
    ]
}

#[derive(Debug)]
struct EvalSummary {
    recall_at_5: f64,
    mrr: f64,
    ndcg_at_10: f64,
    paraphrased_recall_at_5: f64,
    negative_rejection_rate: f64,
    p95_latency_ms: f64,
}

fn evaluate_mode(
    store: &Store,
    folder_id: &str,
    queries: &[EvalQuery],
    embedder: Option<&dyn KnowledgeEmbedder>,
) -> EvalSummary {
    let mut positive_count = 0usize;
    let mut recall_hits = 0usize;
    let mut mrr_sum = 0.0_f64;
    let mut ndcg_sum = 0.0_f64;

    let mut paraphrased_total = 0usize;
    let mut paraphrased_hits = 0usize;

    let mut negative_total = 0usize;
    let mut negative_clean = 0usize;

    let mut latencies_ms = Vec::with_capacity(queries.len());

    for q in queries {
        let t0 = Instant::now();
        let res = match embedder {
            Some(emb) => store
                .query_knowledge_with_embedder(
                    Some(&[folder_id.to_owned()]),
                    q.query,
                    10,
                    Some(emb),
                )
                .expect("semantic search"),
            None => store
                .query_knowledge(Some(&[folder_id.to_owned()]), q.query, 10)
                .expect("lexical search"),
        };
        latencies_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);

        // Citation validity invariant across every returned passage.
        for p in &res.passages {
            assert!(!p.relative_path.is_empty());
            assert!(p.start_line >= 1 && p.start_line <= p.end_line);
            assert!(!p.excerpt.trim().is_empty());
        }

        if q.category == QueryCategory::Negative {
            negative_total += 1;
            if res.passages.is_empty() {
                negative_clean += 1;
            }
            continue;
        }

        positive_count += 1;
        let top5_hit = res
            .passages
            .iter()
            .take(5)
            .any(|p| q.relevant_docs.contains(&p.relative_path.as_str()));
        if top5_hit {
            recall_hits += 1;
        }

        if q.category == QueryCategory::Paraphrased {
            paraphrased_total += 1;
            if top5_hit {
                paraphrased_hits += 1;
            }
        }

        if let Some(pos) = res
            .passages
            .iter()
            .position(|p| q.relevant_docs.contains(&p.relative_path.as_str()))
        {
            mrr_sum += 1.0 / ((pos + 1) as f64);
        }

        // Binary relevance nDCG@10.
        let mut dcg = 0.0_f64;
        for (rank_ix, p) in res.passages.iter().take(10).enumerate() {
            if q.relevant_docs.contains(&p.relative_path.as_str()) {
                dcg += 1.0 / ((rank_ix as f64) + 2.0).log2();
            }
        }
        let ideal_k = q.relevant_docs.len().min(10);
        let idcg: f64 = (0..ideal_k)
            .map(|ix| 1.0 / ((ix as f64) + 2.0).log2())
            .sum();
        if idcg > 0.0 {
            ndcg_sum += dcg / idcg;
        }
    }

    latencies_ms.sort_by(|a, b| a.total_cmp(b));
    let p95_ix = ((latencies_ms.len() as f64) * 0.95).ceil() as usize;
    let p95_latency_ms = latencies_ms
        .get(p95_ix.saturating_sub(1))
        .copied()
        .unwrap_or(0.0);

    EvalSummary {
        recall_at_5: (recall_hits as f64) / (positive_count as f64),
        mrr: mrr_sum / (positive_count as f64),
        ndcg_at_10: ndcg_sum / (positive_count as f64),
        paraphrased_recall_at_5: (paraphrased_hits as f64) / (paraphrased_total as f64),
        negative_rejection_rate: (negative_clean as f64) / (negative_total as f64),
        p95_latency_ms,
    }
}

#[test]
fn labeled_rag_eval_measures_recall_mrr_ndcg_and_semantic_lift() {
    let dir = TempDir::new().expect("tempdir");
    build_eval_corpus(dir.path());

    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store");
    let folder = store
        .add_knowledge_folder("Eval Corpus", dir.path())
        .expect("add folder");

    let embedder = ConceptClusterEmbedder;
    let stats = store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))
        .expect("reindex with embedder");
    assert_eq!(stats.files_indexed, 16);

    let queries = eval_queries();

    // 1. Default offline BM25 + 256-dim lexical RRF
    let lexical = evaluate_mode(&store, &folder.id, &queries, None);
    // 2. Hybrid BM25 + Semantic embedding RRF
    let semantic = evaluate_mode(&store, &folder.id, &queries, Some(&embedder));

    // Confirm semantic mode actually activates when embedder is supplied.
    let probe = store
        .query_knowledge_with_embedder(
            Some(std::slice::from_ref(&folder.id)),
            "how to safely keep credentials",
            5,
            Some(&embedder),
        )
        .expect("probe");
    assert_ne!(probe.retrieval_mode, KnowledgeRetrievalMode::LexicalHybrid);

    println!(
        "RAG_EVAL lexical:  Recall@5={:.3} MRR={:.3} nDCG@10={:.3} Paraphrased@5={:.3} NegReject={:.3} p95={:.3}ms",
        lexical.recall_at_5,
        lexical.mrr,
        lexical.ndcg_at_10,
        lexical.paraphrased_recall_at_5,
        lexical.negative_rejection_rate,
        lexical.p95_latency_ms
    );
    println!(
        "RAG_EVAL semantic: Recall@5={:.3} MRR={:.3} nDCG@10={:.3} Paraphrased@5={:.3} NegReject={:.3} p95={:.3}ms",
        semantic.recall_at_5,
        semantic.mrr,
        semantic.ndcg_at_10,
        semantic.paraphrased_recall_at_5,
        semantic.negative_rejection_rate,
        semantic.p95_latency_ms
    );

    // Offline lexical RRF must achieve strong precision on keyword/code/conceptual/CJK queries.
    assert!(
        lexical.recall_at_5 >= 0.85,
        "lexical Recall@5 too low: {:.3}",
        lexical.recall_at_5
    );
    assert!(
        lexical.mrr >= 0.80,
        "lexical MRR too low: {:.3}",
        lexical.mrr
    );
    assert!(
        lexical.ndcg_at_10 >= 0.80,
        "lexical nDCG@10 too low: {:.3}",
        lexical.ndcg_at_10
    );

    // Semantic hybrid RRF must maintain strong overall and paraphrased recall.
    assert!(
        semantic.paraphrased_recall_at_5 >= lexical.paraphrased_recall_at_5,
        "semantic paraphrased Recall@5 ({:.3}) should be >= lexical ({:.3})",
        semantic.paraphrased_recall_at_5,
        lexical.paraphrased_recall_at_5
    );
    assert!(
        semantic.recall_at_5 >= 0.85,
        "semantic Recall@5 too low: {:.3}",
        semantic.recall_at_5
    );
    // Out-of-domain negative queries must be rejected cleanly in both modes
    // without regressing in-domain recall or ranking (#294).
    assert!(
        lexical.negative_rejection_rate >= 0.67,
        "lexical negative rejection too low: {:.3}",
        lexical.negative_rejection_rate
    );
    assert!(
        semantic.negative_rejection_rate >= lexical.negative_rejection_rate,
        "semantic negative rejection ({:.3}) regressed below lexical ({:.3})",
        semantic.negative_rejection_rate,
        lexical.negative_rejection_rate
    );
}

#[test]
fn exact_identifier_queries_outrank_semantically_close_distractors() {
    let dir = TempDir::new().expect("tempdir");
    build_identifier_corpus(dir.path());

    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store");
    let folder = store
        .add_knowledge_folder("Identifier Corpus", dir.path())
        .expect("add folder");
    let embedder = ConceptClusterEmbedder;
    store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))
        .expect("index with embedder");

    let queries = identifier_queries();
    let lexical = evaluate_mode(&store, &folder.id, &queries, None);
    let semantic = evaluate_mode(&store, &folder.id, &queries, Some(&embedder));
    let summaries = [("lexical", &lexical), ("semantic", &semantic)];
    for (mode, summary) in summaries {
        println!(
            "RAG_EVAL identifiers {mode}: Recall@5={:.3} MRR={:.3} nDCG@10={:.3}",
            summary.recall_at_5, summary.mrr, summary.ndcg_at_10
        );
    }

    // MRR is 1.0 only when the definition is the first result for every query.
    for (mode, summary) in summaries {
        assert!(
            (summary.mrr - 1.0).abs() < 1e-9,
            "{mode} mode ranked a distractor above an exact identifier hit: MRR {:.3}",
            summary.mrr
        );
    }
}

/// Embeds each document, found by a text it contains, as a chosen vector, so that
/// a test can give unrelated chunks the non-zero similarity real models give them.
struct ChosenVectorEmbedder(Vec<(String, Vec<f32>)>);

const CHOSEN_VECTOR_MODEL: &str = "eval-chosen-vectors";

impl KnowledgeEmbedder for ChosenVectorEmbedder {
    fn model_id(&self) -> &str {
        CHOSEN_VECTOR_MODEL
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        let embed = |text: &&str| {
            let document = self.0.iter().find(|(content, _)| text.contains(content));
            // Anything that is not a document is the query itself.
            document.map_or_else(|| vec![1.0, 0.0], |(_, vector)| vector.clone())
        };
        Ok(texts.iter().map(embed).collect())
    }
}

/// `top_k` of the app's own knowledge queries.
const APP_TOP_K: usize = 6;
/// Characters the app allows for the passages in a prompt.
const APP_CONTEXT_CHARS: usize = 8_000;

/// The app's results in semantic mode for `query` over `documents` given as
/// `(path, content, cosine to the query)`.
fn semantic_search(query: &str, documents: &[(String, String, f32)]) -> KnowledgeSearchResult {
    let dir = TempDir::new().expect("tempdir");
    let files: Vec<(&str, &str)> = documents
        .iter()
        .map(|(path, content, _)| (path.as_str(), content.as_str()))
        .collect();
    write_corpus(dir.path(), &files);
    let embedder = ChosenVectorEmbedder(
        documents
            .iter()
            .map(|(_, content, cosine)| {
                let vector = vec![*cosine, (1.0 - cosine * cosine).sqrt()];
                (content.clone(), vector)
            })
            .collect(),
    );

    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store");
    let folder = store
        .add_knowledge_folder("Ranking Corpus", dir.path())
        .expect("add folder");
    store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&embedder))
        .expect("index with embedder");
    let result = store
        .query_knowledge_with_embedder(None, query, APP_TOP_K, Some(&embedder))
        .expect("semantic search");
    assert_ne!(result.retrieval_mode, KnowledgeRetrievalMode::LexicalHybrid);
    result
}

/// Paths of [`semantic_search`], best first.
fn ranked_paths(query: &str, documents: &[(String, String, f32)]) -> Vec<String> {
    let paths: Vec<String> = semantic_search(query, documents)
        .passages
        .into_iter()
        .map(|passage| passage.relative_path)
        .collect();
    println!("RANKED {query}: {paths:?}");
    paths
}

/// Eight unrelated pages that all contain `text`, with cosines 0.30 to 0.37.
fn pages_sharing(text: &str) -> Vec<(String, String, f32)> {
    (0..8_u8)
        .map(|index| {
            let letter = char::from(b'a' + index);
            (
                format!("pages/{letter}.md"),
                format!("{text} ({letter}{letter}{letter})"),
                0.30 + 0.01 * f32::from(index),
            )
        })
        .collect()
}

fn document(path: &str, content: &str, cosine: f32) -> (String, String, f32) {
    (path.into(), content.into(), cosine)
}

/// Review case for #458: the answer shares no word with the question, and more
/// than `top_k` pages share an ordinary one.
#[test]
fn common_word_matches_do_not_displace_best_match_by_meaning() {
    let cases = [
        // One common word.
        (
            "how do I stop the app from eating RAM",
            "Choose how the app looks on this page",
            "Reduce resident footprint: cap the texture atlas",
        ),
        // Several common words in the same pages.
        (
            "why do my app settings and window colors keep eating RAM",
            "The app settings page changes window colors",
            "Reduce resident footprint: cap the texture atlas",
        ),
        // German, whose stop words are not on the built-in English list.
        (
            "wie verhindere ich dass die App so viel Speicher frisst",
            "Hier legst du fest wie die App aussieht",
            "Residenten Bedarf senken: Texturatlas begrenzen",
        ),
        // Russian.
        (
            "почему приложение съедает так много памяти",
            "На этой странице приложение меняет цвета",
            "Снизить резидентный объём: ограничить атлас текстур",
        ),
        // Chinese and Korean, matched by substring.
        (
            "应用 内存 过高",
            "在此页面选择应用外观",
            "减少常驻占用：限制纹理图集",
        ),
        (
            "앱이 메모리를 너무 많이 써요",
            "이 화면에서 앱이 보이는 방식을 고릅니다",
            "상주 용량 줄이기: 텍스처 아틀라스 제한",
        ),
    ];
    for (query, shared_text, answer) in cases {
        let mut documents = pages_sharing(shared_text);
        documents.push(document("answer.md", answer, 0.78));
        let paths = ranked_paths(query, &documents);
        assert_eq!(paths[0], "answer.md", "{query}: {paths:?}");
        assert_eq!(paths.len(), APP_TOP_K);
    }
}

/// A rare word, name or number still beats a closer match by meaning (#458),
/// also when the query contains common words, and the closer match comes next.
#[test]
fn rare_words_and_numbers_outrank_closer_meaning_among_common_words() {
    let cases = [
        (
            "why does the app fail with error 4096",
            "Choose how the app looks on this page",
            "Code 4096: the disk is full",
        ),
        (
            "how do I connect the app to Zephyr",
            "Choose how the app looks on this page",
            "Zephyr listens on a local socket",
        ),
        (
            "wie verbinde ich die App mit Zephyr",
            "Hier legst du fest wie die App aussieht",
            "Zephyr lauscht auf einem lokalen Socket",
        ),
        (
            "应用 泄漏",
            "在此页面选择应用外观",
            "已知的泄漏出现在旧版驱动中",
        ),
    ];
    for (query, shared_text, exact) in cases {
        let mut documents = pages_sharing(shared_text);
        documents.push(document("exact.md", exact, 0.55));
        documents.push(document("meaning.md", "Paraphrase: qqq", 0.70));
        documents.push(document("other.md", "Unrelated: zzz", 0.60));
        let paths = ranked_paths(query, &documents);
        assert_eq!(paths[..2], ["exact.md", "meaning.md"], "{query}: {paths:?}");
    }
}

/// A code name is exact however many chunks mention it, so those chunks come
/// first, but they leave a place for the best match by meaning.
#[test]
fn widespread_code_name_ranks_first_and_leaves_room_for_best_match_by_meaning() {
    let mut documents = pages_sharing("The page draws a ThreadView");
    documents.push(document("answer.md", "Cap the texture atlas", 0.78));
    let paths = ranked_paths("ThreadView keeps eating RAM", &documents);
    assert_eq!(paths.len(), APP_TOP_K);
    assert_eq!(paths[APP_TOP_K - 1], "answer.md", "{paths:?}");
}

/// Review cases for #458: a name or number that more than one in 50 chunks
/// contain still ranks those chunks above every chunk without it.
#[test]
fn words_shared_by_several_chunks_outrank_chunks_without_them() {
    // (query, text of the exact chunks, their number, text shared by 40 pages, total)
    let zephyr = "Zephyr listens on a local socket";
    let code = "Code 4096: the disk is full";
    let app = "Choose how the app looks on this page";
    let cases = [
        ("Zephyr", zephyr, 3, app, 100),
        ("what is Zephyr", zephyr, 3, app, 100),
        ("Zephyr", zephyr, 15, app, 100),
        ("4096", code, 3, app, 100),
        ("reindex", "Call reindex to rebuild", 4, app, 52),
        ("how do I connect the app to Zephyr", zephyr, 3, app, 100),
        ("why does the app fail with error 4096", code, 3, app, 100),
        (
            "wie verbinde ich die App mit Zephyr",
            "Zephyr lauscht auf einem lokalen Socket",
            3,
            "Hier legst du fest wie die App aussieht",
            100,
        ),
        (
            "泄漏",
            "已知的泄漏出现在旧版驱动中",
            3,
            "在此页面选择应用外观",
            100,
        ),
        (
            "应用 泄漏",
            "已知的泄漏出现在旧版驱动中",
            3,
            "在此页面选择应用外观",
            100,
        ),
    ];
    for (query, exact_text, exact_count, shared_text, total) in cases {
        let mut documents = vec![document("meaning.md", "Paraphrase: qqq", 0.70)];
        for index in 0..exact_count {
            documents.push((
                format!("exact/{index:02}.md"),
                format!("{exact_text} (x{index:02})"),
                0.48 + 0.001 * index as f32,
            ));
        }
        // Closer in meaning than the exact chunks, but without the word.
        for index in 0..7_u8 {
            let cosine = 0.51 + 0.01 * f32::from(index);
            documents.push((format!("near/{index}.md"), format!("Near n{index}"), cosine));
        }
        for index in documents.len()..total {
            let text = if index % 5 < 2 {
                shared_text
            } else {
                "Unrelated"
            };
            documents.push((
                format!("rest/{index}.md"),
                format!("{text} (r{index:03})"),
                0.30,
            ));
        }

        let paths = ranked_paths(query, &documents);
        // The closest match by meaning comes right after them, or takes the last place.
        let expected_exact = exact_count.min(APP_TOP_K - 1);
        assert!(
            paths[..expected_exact]
                .iter()
                .all(|path| path.starts_with("exact/")),
            "{query}: {paths:?}"
        );
        assert_eq!(paths[expected_exact], "meaning.md", "{query}: {paths:?}");
    }
}

/// Review cases for #458: everyday questions with a word that happens to be rare
/// in the user's files, over chunks of normal size. Being in the result list is
/// not enough, the answer must be in the text that the model receives.
#[test]
fn best_match_by_meaning_reaches_the_prompt_for_everyday_questions() {
    // Each question with one of its words, which 5 of the 250 pages contain.
    let questions = [
        ("can I move my chats to a new laptop", "my"),
        ("why is it so slow when I open a long thread", "slow"),
        ("where do the old messages go after I delete them", "old"),
        ("how much does one answer cost me", "much"),
        ("what happens if the internet drops", "happens"),
    ];
    const ANSWERS: usize = 9;
    const TOTAL: usize = 250;
    const PAGE_CHARS: usize = 1_500;
    // Axis 0 is shared by all pages, axes 1 to 9 belong to one answer each, one
    // axis is used only by pages and one only by queries.
    const PAGE_AXIS: usize = ANSWERS + 1;
    const QUERY_AXIS: usize = ANSWERS + 2;
    const SHARED: f32 = 0.6;
    let unit_vector = |shared: f32, axis: usize| {
        let mut vector = vec![0.0_f32; ANSWERS + 3];
        vector[0] = shared;
        vector[axis] = (1.0 - shared * shared).sqrt();
        vector
    };

    let mut pages = Vec::new();
    let mut vectors = Vec::new();
    for index in 0..TOTAL {
        let (path, topic, vector) = if index < ANSWERS {
            let path = format!("goal/{index}.md");
            (path, "Archive export", unit_vector(0.5, index + 1))
        } else {
            let topic = questions
                .get((index - ANSWERS) / 5)
                .map_or("Unrelated", |(_, word)| word);
            // Cosines of 0.30 to 0.54 to every query.
            let shared = 0.5 + 0.4 * (index % 97) as f32 / 97.0;
            (
                format!("p/{index}.md"),
                topic,
                unit_vector(shared, PAGE_AXIS),
            )
        };
        let marker = format!("{topic} (m{index:03})");
        let mut content = format!("{marker} {}", "lorem ipsum dolor ".repeat(PAGE_CHARS / 18));
        content.truncate(content.trim_end().len());
        pages.push((path, content));
        vectors.push((marker, vector));
    }

    let dir = TempDir::new().expect("tempdir");
    let files: Vec<(&str, &str)> = pages
        .iter()
        .map(|(path, content)| (path.as_str(), content.as_str()))
        .collect();
    write_corpus(dir.path(), &files);
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store");
    let folder = store
        .add_knowledge_folder("Everyday Corpus", dir.path())
        .expect("add folder");
    store
        .index_knowledge_folder_with_embedder(&folder.id, Some(&ChosenVectorEmbedder(vectors)))
        .expect("index with embedder");

    let mut slowest_ms = 0;
    for (question, _) in questions {
        for answer in 0..ANSWERS {
            for cosine in [0.60_f32, 0.70, 0.80] {
                let mut query = vec![0.0_f32; ANSWERS + 3];
                query[0] = SHARED;
                query[answer + 1] = (cosine - SHARED * 0.5) / 0.75_f32.sqrt();
                let used: f32 = query.iter().map(|value| value * value).sum();
                query[QUERY_AXIS] = (1.0 - used).sqrt();
                let search = || {
                    store
                        .query_knowledge_with_semantic_vector(
                            None,
                            question,
                            APP_TOP_K,
                            Some((CHOSEN_VECTOR_MODEL, &query)),
                        )
                        .expect("semantic search")
                };
                let result = search();
                slowest_ms = slowest_ms.max(result.elapsed_ms);
                assert_eq!(result.passages, search().passages, "order must be stable");

                let cited = format_cited_context(&result.passages, APP_CONTEXT_CHARS);
                let (path, content) = &pages[answer];
                let sent: Vec<&str> = cited
                    .passages
                    .iter()
                    .map(|passage| passage.relative_path.as_str())
                    .collect();
                assert!(
                    cited.text.contains(content.as_str()),
                    "{question}: {path} at cosine {cosine} is not whole in the prompt: {sent:?}"
                );
                assert!(sent[0].starts_with("p/"), "{question}: {sent:?}");
            }
        }
    }
    println!("RAG_EVAL everyday questions: slowest {slowest_ms} ms");
}

/// Long exact matches full of markup grow when escaped, but still leave room in
/// the prompt for the best match by meaning.
#[test]
fn long_markup_passages_leave_room_for_best_match_by_meaning() {
    let markup = "<b>&</b>".repeat(480);
    let mut documents: Vec<(String, String, f32)> = (0..6)
        .map(|index| {
            let path = format!("exact/{index}.md");
            (path, format!("Zephyr {index} {markup}"), 0.40)
        })
        .collect();
    documents.push(document("answer.md", "Paraphrase: qqq", 0.70));
    let result = semantic_search("Zephyr", &documents);
    let cited = format_cited_context(&result.passages, APP_CONTEXT_CHARS);
    assert!(cited.passages[0].relative_path.starts_with("exact/"));
    assert_eq!(cited.passages[1].relative_path, "answer.md");
    assert!(cited.text.contains("Paraphrase: qqq"));
}
