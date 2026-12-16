# Local Folder Knowledge Base (On-Device RAG)

Shale includes a **100% local, zero-download Folder Knowledge Base** (`crates/shale-store/src/knowledge.rs`) built directly into its single-file SQLite WAL + FTS5 database. Index any local documentation directory or source repository, search it with **hybrid BM25 + 256-dimensional `i8` on-device vector retrieval fused via Reciprocal Rank Fusion (RRF)**, and inject grounded passages with exact **`[1]`–`[N]` inline file and line-number citations**—with zero external embedding servers, zero Python/ONNX runtimes, and zero native vector extensions.

---

## Architecture Overview

```mermaid
flowchart LR
    DIR["Registered Local Folder (Canonical Root)"] --> WALK["Safe Recursive Walk (No Symlinks, Skip Dotfiles & Build Dirs)"]
    WALK --> HASH["128-bit FNV-1a Content Hash (Skip Unchanged Files)"]
    HASH --> CHUNK["Line-Aware Chunker (35–60 Lines, 8-Line Overlap)"]
    CHUNK --> EMB["256-dim Pure-Rust Feature-Hashed Embedding → Quantized i8 BLOB"]
    CHUNK --> FTS["SQLite FTS5 (knowledge_chunks_fts, porter unicode61)"]
    EMB --> SQL["SQLite WAL V2 (knowledge_chunks.vector_blob)"]

    Q["User Query"] --> Q1["Stage 1: Conjunctive + Disjunctive FTS5 BM25"]
    Q --> Q2["Stage 2: Cosine Similarity Over Quantized i8 Vectors"]
    Q1 --> RRF["Stage 3: Weighted RRF Fusion (0.60 BM25 + 0.40 Vec + 0.02 Cos)"]
    Q2 --> RRF
    RRF --> CITE["format_cited_context → [1] path/to/file.rs:12-48"]
```

---

## Using Local Knowledge Base in the UI

Shale wires the Local Folder Knowledge Base end-to-end across Settings, the right Inspector, the Chat Composer, and inline message citations:

1. **Add & Manage Folders (`Settings → Data`)**:
   - Open Settings (`⌘,` / `Ctrl+,`) and select **Data**.
   - In the **Local Knowledge Base (RAG)** card, paste a local directory path and click **Add folder** (or press `Enter`) to register and incrementally index it (`AppCommand::AddKnowledgeFolder`).
   - Use the card's **RAG** switch to toggle retrieval globally (persisted across restarts), or use per-folder **Reindex** (`AppCommand::ReindexKnowledgeFolder`), enable/disable switch (`AppCommand::ToggleKnowledgeFolder`), and **Remove** (`AppCommand::RemoveKnowledgeFolder`) controls.
2. **Per-Session Controls (Inspector & Composer)**:
   - **Right Inspector (`⌘I` / `Ctrl+I`)**: Once at least one folder is registered, the **LOCAL KNOWLEDGE** section displays indexed file counts along with per-folder **Reindex**, **Remove**, and enable/disable toggles.
   - **Chat Composer**: Clickable folder pills toggle individual folders on or off, and the **Knowledge RAG** toggle button switches RAG retrieval for outgoing messages.
3. **Inline `[1]` Citations in Chat**:
   - When RAG is enabled and at least one folder is enabled, sending a prompt automatically queries SQLite via `Store::query_knowledge`, injects `format_cited_context`, and attaches expandable `[1]` Sources drawers to the assistant message (`CoreEvent::KnowledgeCitationsLoaded`).

---

## Managing Knowledge Folders (`shale_store::Store`)

All folder management, incremental indexing, and hybrid queries run synchronously on `shale_store::Store` (invoked off the UI thread on blocking workers):

| Method | Signature / Return | Purpose |
| --- | --- | --- |
| `Store::add_knowledge_folder` | `(name, root_path) -> StoreResult<KnowledgeFolder>` | Validates that `root_path` is an existing directory, canonicalizes it via `fs::canonicalize`, and registers it enabled by default (UUID v7 `id`). |
| `Store::list_knowledge_folders` | `() -> StoreResult<Vec<KnowledgeFolder>>` | Lists all registered folders ordered case-insensitively by `name` then `id`, including cached `doc_count`, `chunk_count`, and `last_indexed_at`. |
| `Store::get_knowledge_folder` | `(folder_id) -> StoreResult<KnowledgeFolder>` | Fetches metadata for a single registered folder. |
| `Store::toggle_knowledge_folder` | `(folder_id, enabled) -> StoreResult<()>` | Enables or disables a folder for `query_knowledge` without deleting its index. |
| `Store::index_knowledge_folder` | `(folder_id) -> StoreResult<IndexStats>` | Performs incremental indexing outside the SQLite write lock, then commits deletions, upserts, and folder stats in a single transaction. |
| `Store::remove_knowledge_folder` | `(folder_id) -> StoreResult<bool>` | Atomically deletes all chunks (firing external-content FTS5 `DELETE` triggers), documents, and the folder row. |
| `Store::query_knowledge` | `(folder_ids: Option<&[String]>, query, top_k) -> StoreResult<KnowledgeSearchResult>` | Runs hybrid BM25 + vector RRF retrieval across all enabled folders (or a specified enabled subset) and returns ranked `CitedPassage` entries plus `elapsed_ms`. |

---

## File Discovery, Supported Formats & Incremental Indexing

### Skipped Directories, Ignore Rules & Symlink Safety

During `index_knowledge_folder`, Shale walks the canonical folder root in deterministic sorted order with strict safety boundaries:

- **No symlink traversal**: Both directory and file symlinks (`file_type.is_symlink()`) are unconditionally skipped, preventing symlink cycles and preventing reads outside the registered root directory.
- **`.gitignore` & `.shaleignore` support**: Respects ignore patterns from `.gitignore` and `.shaleignore` files encountered while walking the directory tree.
- **Hidden files, directories & sensitive-file denylist**: Dotfiles/dotdirs (such as `.env`, `.ssh`, `.git`, `.vscode`) and sensitive secret/key/vault filenames (such as `*.secret.*`, `*.secrets.*`, `.env*`, private keys) are skipped automatically.
- **Always-skipped build/dependency directories** (`SKIPPED_DIRS`):
  `.git`, `.hg`, `.svn`, `.venv`, `target`, `node_modules`, `dist`, `build`, `vendor`, `__pycache__`.
- **Pre-indexing secret redaction (`redact_secrets`)**: Before chunking, embedding, or persisting to SQLite, Shale scrubs PEM private key blocks and high-confidence inline API keys, GitHub tokens, and bearer credentials.

### Supported Extensions & File Size Cap

| Category | Supported Extensions | Notes |
| --- | --- | --- |
| Source code | `rs`, `ts`, `tsx`, `js`, `jsx`, `py`, `go`, `java`, `c`, `cpp`, `h`, `hpp`, `sql`, `sh`, `css`, `html` | UTF-8 validated; any file containing NUL (`0x00`) bytes is rejected as binary |
| Documentation & config | `md`, `markdown`, `txt`, `rst`, `toml`, `json`, `yaml`, `yml` | Whitespace-only files are skipped |
| PDF documents | `pdf` | Pure-Rust best-effort text-stream extractor (`extract_pdf_text`) parsing uncompressed `BT..ET` / `stream..endstream` text objects; compressed/binary `FlateDecode` streams are skipped safely without panicking |

- **2 MiB per-file cap (`MAX_INDEXABLE_FILE_BYTES = 2 * 1024 * 1024`)**: Empty files (`0 B`) and files larger than `2 MiB` are counted in `IndexStats.files_skipped` and never loaded into the index.

### Incremental Hashing & Atomic Commits

Every eligible file is read, hashed, chunked, and embedded **outside** the SQLite write lock so concurrent readers stay responsive:

1. **Deterministic 128-bit FNV-1a `content_hash`**: If a file's relative path already exists in `knowledge_documents` with the same hash, it is skipped (`IndexStats.files_skipped`).
2. **Atomic update on edit**: Modified files have their old `knowledge_chunks` deleted and replaced in one SQLite transaction.
3. **Deleted-file pruning**: Files previously stored in `knowledge_documents` that no longer appear on disk are pruned from `knowledge_chunks`, `knowledge_chunks_fts`, and `knowledge_documents` (`IndexStats.files_removed`).
4. **Automatic FTS5 optimization**: Whenever a run writes `>= 64` chunks or removes `>= 32` files, Shale runs `INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts) VALUES('optimize')`.

---

## Line-Aware Chunking (`chunk_document`)

`shale_store::knowledge::chunk_document` splits every document into overlapping `LineChunk` records preserving exact **1-indexed** `start_line..=end_line` coordinates:

| Parameter | Value | Purpose |
| --- | --- | --- |
| `MIN_CHUNK_LINES` | `35` | Minimum lines before searching for a natural split point |
| `TARGET_CHUNK_LINES` | `45` | Preferred chunk length |
| `MAX_CHUNK_LINES` | `60` | Hard upper bound on lines per chunk |
| `CHUNK_OVERLAP_LINES` | `8` | Overlapping context lines shared between consecutive chunks |
| `MAX_CHUNK_CHARS` | `8,000` | Character ceiling per stored chunk (protects against minified files) |
| `MAX_EXCERPT_CHARS` | `4,000` | Maximum characters returned per `CitedPassage.excerpt` (UTF-8-safe ellipsis) |

### Boundary-Aware Splitting

Between `MIN_CHUNK_LINES` and `MAX_CHUNK_LINES`, the chunker scores candidate split lines to keep functions, classes, and Markdown sections intact (highest priority wins, ties broken by proximity to `TARGET_CHUNK_LINES`):

1. **Priority 4**: Blank line immediately before a Markdown heading (`#`) or code symbol declaration (`fn`, `pub fn`, `pub(crate) fn`, `pub async fn`, `async fn`, `struct`, `pub struct`, `enum`, `pub enum`, `trait`, `pub trait`, `impl`, `def`, `async def`, `class`, `function`, `export function`, `export async function`, `export class`, `export interface`, `interface`, `func`, `type`).
2. **Priority 3**: Heading or symbol start without a preceding blank line.
3. **Priority 2**: Paragraph break (blank line).
4. **Priority 1**: Line following a top-level closing brace (`}`).

---

## Pure-Rust 256-Dim `i8` On-Device Embeddings

Shale computes deterministic, zero-dependency 256-dimensional vectors (`EMBEDDING_DIM = 256`) using signed feature hashing (`fnv1a_64` bucket index + sign bit):

1. **Code-aware tokenization (`tokenize_with_identifiers`)**: Splits text into lowercased whole words **and** decomposes `camelCase`, `PascalCase`, `snake_case`, and alpha/numeric transitions (`parseHttp2Header` → `parsehttp2header`, `parse`, `http`, `2`, `header`).
2. **Multi-granularity features**:
   - **Whole words & sub-tokens (`w:`)**: Weight `2.0` (`0.15` for common English stop words).
   - **Content-word bigrams (`b:`)**: Consecutive non-stop-word pairs at weight `1.3`.
   - **Character trigrams (`t:`)**: Padded `^word$` 3-character windows at weight `0.65`, capturing morphological variants, partial identifiers, and minor typos.
   - **Path boosting**: During indexing (`embed_chunk`), the file's normalized `relative_path` is folded into the chunk vector at `1.35×` weight so filename and directory terms rank strongly.
3. **Sublinear damping & L2 normalization (`embed_text`)**: Applies `sign(v) * ln(1 + |v|)` so repeated terms cannot dominate cosine similarity, then L2-normalizes to unit length.
4. **Compact 256-byte `i8` quantization (`quantize_embedding`)**: Scales each vector by `127.0 / max_abs` into `[-127, 127]` (`i8`) and stores it in `knowledge_chunks.vector_blob` (exactly **256 bytes per chunk**—4× smaller than `f32`).
5. **Exact cosine scoring (`cosine_similarity_quantized`)**: Computes dot product and norm directly over the quantized 256-byte BLOB against the L2-normalized `f32` query vector, clamped to `[-1.0, 1.0]`.

---

## Hybrid Retrieval & Reciprocal Rank Fusion (RRF)

`Store::query_knowledge` combines lexical precision with sub-token/trigram recall in three stages:

1. **Stage 1a — Conjunctive FTS5 BM25**: Runs a sanitized, quoted FTS5 query (`sanitize_fts_query`) against `knowledge_chunks_fts` (matching both `content` and `relative_path` with `tokenize='porter unicode61'`), ordered by SQLite BM25 `rank ASC` (limit `(top_k * 8).clamp(40, 200)`).
2. **Stage 1b — Disjunctive FTS5 Fallback**: If conjunctive hits do not fill the candidate budget, runs a stop-word-filtered `OR` query (up to `MAX_OR_TERMS = 12` terms) so natural-language questions still match relevant chunks.
3. **Stage 2 — On-Device Vector Scan**: Automatically scans enabled chunk `vector_blob`s when the total enabled chunk count is `<= 4,000` (`VECTOR_FULL_SCAN_THRESHOLD`) or when FTS5 returns fewer than `max(top_k * 3, 15)` hits (capped at `MAX_VECTOR_FALLBACK_SCAN = 12,000` rows for very large indexes; pure-vector-only hits require cosine similarity `>= 0.16`).
4. **Stage 3 — Weighted Reciprocal Rank Fusion**: Computes `rrf_fts = 1 / (60 + fts_rank)` and `rrf_vec = 1 / (60 + vec_rank)` (when `cosine_sim > 0.05`) and fuses them as:
   ```text
   score = 0.60 * rrf_fts + 0.40 * rrf_vec + 0.02 * max(cosine_sim, 0.0)
   ```
   Results are sorted by descending `score` with deterministic tie-breaking on `(relative_path, start_line)` and truncated to `top_k`.

---

## Inline `[1]`–`[N]` Citations (`format_cited_context`)

Retrieved passages are numbered `1..=N` (`CitedPassage.citation_index`) and formatted for prompt injection via `shale_store::knowledge::format_cited_context(passages, max_chars)`:

```text
Use the following local knowledge passages to answer accurately. Cite sources inline using bracketed numbers like [1] or [2] matching the numbered blocks below.

[1] crates/shale-store/src/knowledge.rs:684-725
...passage excerpt...

[2] docs/ARCHITECTURE.md:108-136
...passage excerpt...
```

- Single-line passages format as `[1] path/to/file.rs:42`; multi-line passages format as `[1] path/to/file.rs:12-48`.
- `max_chars` is enforced strictly on Unicode scalar boundaries—multi-byte UTF-8 characters are never split, and truncated passages end cleanly with `…`.

---

## SQLite WAL + FTS5 Schema V2

Migration V2 (`local_knowledge_base` in `crates/shale-store/src/migrations.rs`) adds four objects to Shale's existing SQLite database:

| Object | Kind | Purpose |
| --- | --- | --- |
| `knowledge_folders` | Table | Stores `id`, `name`, canonical `root_path`, `enabled`, `doc_count`, `chunk_count`, and `last_indexed_at` (`idx_knowledge_folders_enabled`). |
| `knowledge_documents` | Table | Tracks per-file `relative_path`, 128-bit `content_hash`, `byte_size`, `modified_unix`, and `line_count` with `ON DELETE CASCADE` (`UNIQUE(folder_id, relative_path)`). |
| `knowledge_chunks` | Table | Stores `seq` (stable FTS5 rowid), `id`, `folder_id`, `document_id`, `relative_path`, `start_line`, `end_line`, `content`, and 256-byte `vector_blob`. |
| `knowledge_chunks_fts` | Virtual Table (FTS5) | External-content FTS5 index (`content='knowledge_chunks'`, `content_rowid='seq'`, `tokenize='porter unicode61'`) over `content` and `relative_path`, kept consistent by `INSERT`, `UPDATE`, and `DELETE` triggers. |

---

## Security & Privacy Guarantees

- **100% offline indexing & storage**: Files are read locally, hashed, chunked, embedded, and stored inside your local `shale.db`. Indexing never makes network requests and never uploads full repositories or folders to any third-party service.
- **Selective prompt disclosure**: Only the top-`K` retrieved excerpts you attach to a turn are sent to the active LLM provider (and stay 100% on-machine when paired with local Ollama or LM Studio models).
- **Root containment & secret avoidance**: Symlinks are never followed, dotfiles/dotdirs (such as `.env` and `.git`) are skipped automatically, binary files (NUL bytes) and files over `2 MiB` are ignored, and all SQL queries are parameterized with sanitized FTS5 expressions to prevent query injection or FTS5 syntax errors.
