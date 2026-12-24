# RFC: Opt-In At-Rest Encryption for Local SQLite Data

- **Status:** Proposed / Evaluated (Deferred to v0.2+ pending prototype gates)
- **Tracking Issue:** [#305](https://github.com/nkmohit/shale/issues/305)
- **Affected Crates:** `shale-store`, `shale-app`, `shale-ui`, `shale-bench`
- **Last Updated:** 2026-12-24

---

## 1. Summary & Motivation

Shale separates high-sensitivity credentials from local workspace data:

- **Credentials (API keys, and the environment values, header values and URL query of MCP servers)** are stored exclusively in the OS keychain (`keyring` v3: macOS Keychain, Windows Credential Manager, Linux D-Bus Secret Service) with a volatile in-memory fallback (`MemorySecretStore`) when no Secret Service daemon is reachable. Secrets are wrapped in `SecretKey` (redacted `Debug`/`Display`, zeroized on drop) and are never persisted to SQLite, FTS5 indexes, logs, or exports. A token in the arguments or the URL path of an MCP server is not recognized as a secret and is stored in SQLite.
- **Workspace content** (conversations, branching message trees, assistant presets, provider metadata, MCP server definitions, cost telemetry, and Local Knowledge Base FTS5/vector indexes) is stored in a single local SQLite 3 database (`shale.db`, WAL mode, `foreign_keys = ON`) inside the user data directory (on Unix `0o600` DB and `-wal`/`-shm` sidecars, `0o700` for the default folder, symlink paths rejected).

Because `shale.db` is currently stored as plaintext SQLite pages on disk, users on shared workstations, corporate compliance environments, or devices whose backups sync unencrypted files frequently ask whether Shale should add **opt-in database-level at-rest encryption** (e.g., SQLCipher keyed from the OS keychain).

This RFC evaluates the threat model, architectural options, binary-size and runtime/FTS5/WAL performance tradeoffs, and key-lifecycle / recovery UX required before deciding whether to ship SQLite at-rest encryption in **v0.2+**.

---

## 2. Threat Model: OS Full-Disk Encryption vs. Database-Level Encryption

A clear security posture requires distinguishing what OS-level full-disk encryption (FDE: macOS FileVault, Windows BitLocker, Linux LUKS/dm-crypt) already mitigates from what database-level encryption adds—and what **neither** can protect against.

| Threat Scenario | Plaintext `shale.db` + `0o600` + No FDE | Plaintext `shale.db` + OS FDE (FileVault / BitLocker / LUKS) | Opt-In SQLCipher (Key in OS Keychain) |
| --- | --- | --- | --- |
| Powered-off laptop / stolen SSD / cold disk imaging | **Exposed** | **Protected** | **Protected** |
| Another non-privileged local OS user reading `shale.db` | **Protected** (`0o700`/`0o600` Unix perms / Windows profile ACLs) | **Protected** | **Protected** |
| Raw `shale.db` copied to unencrypted USB / cloud backup / ticket attachment | **Exposed** | **Exposed** once copied off the encrypted volume | **Protected** (ciphertext only without key) |
| Same-UID process reading filesystem while OS keychain is **locked** | **Exposed** | **Exposed** (disk already mounted) | **Protected** while keychain is locked |
| Same-UID malware / untrusted local MCP server while Shale & keychain are **unlocked** | **Exposed** | **Exposed** | **Not protected** (attacker can query OS keychain or inspect process memory) |
| Root / Administrator compromise on a running machine | **Exposed** | **Exposed** | **Not protected** |

### Key Takeaway

1. **OS Full-Disk Encryption** already covers the highest-probability physical theft threat with hardware AES-NI / ARMv8 crypto acceleration and zero SQLite pager overhead.
2. **Database-level encryption** adds concrete defense-in-depth mainly against **off-volume file exfiltration** (cloud sync, unencrypted backups, accidental file sharing) and **locked-keychain isolation** on shared logins, **not** against live same-user code execution (including untrusted local MCP servers).

---

## 3. Architecture Options Evaluated

### Option A: `rusqlite` `bundled-sqlcipher` (Page-Level AES-256-CBC + HMAC-SHA512)

Replace `rusqlite = { version = "0.44", features = ["bundled", "modern_sqlite"] }` with `bundled-sqlcipher` (or `bundled-sqlcipher-vendored-openssl`) so SQLite encrypts every 4 KiB page and WAL frame transparently through the SQLCipher pager codec.

- **Pros:**
  - Transparent to SQL queries, migrations (`V1`–`V9`), FTS5 virtual tables (`messages_fts`, `knowledge_chunks_fts`), and `VACUUM INTO`.
  - Unencrypted databases remain readable when no `PRAGMA key` is supplied, allowing opt-in migration without breaking existing users.
  - Industry-standard, well-audited SQLite encryption format.
- **Cons:**
  - `rusqlite` cannot link both `bundled` and `bundled-sqlcipher` simultaneously; enabling `bundled-sqlcipher` in the default binary means **every user** pays the binary size, build toolchain, and crypto dependency cost even if encryption stays opt-in.
  - Requires a C crypto provider. On macOS `libsqlite3-sys` uses the Security framework of the system unless the build finds an OpenSSL. On Linux and Windows it needs OpenSSL `libcrypto`, which would be a second native crypto stack next to Shale's `rustls` HTTP stack, with heavier build dependencies (especially for MSVC and the AppImage).
  - Disables SQLite memory-mapped I/O (`PRAGMA mmap_size = 268435456`), because every page must pass through SQLCipher's decrypt + HMAC verification hook.

### Option B: OS FDE + Quiescent Backups Now, Optional Encrypted Portable Backup Archives in v0.2

Keep live `shale.db` on standard bundled SQLite (preserving `mmap_size`, zero OpenSSL dependency, and minimal binary size), ship hardened quiescent `VACUUM INTO` backups (`Store::backup_to_path`, `--backup-db`, `--restore-db`) immediately, and optionally add a **passphrase-encrypted portable backup format** (pure-Rust Argon2id + ChaCha20-Poly1305 or `age`-compatible envelope wrapping a verified `VACUUM INTO` snapshot) in v0.2.

- **Pros:**
  - Directly addresses the #1 gap between OS FDE and database encryption: safely moving or archiving `shale.db` onto USB drives, cloud storage, or new machines.
  - Pure Rust (`< 60 KiB` binary impact), zero C/OpenSSL build dependency, zero runtime latency/RSS/FTS5/WAL impact during normal chat and RAG usage.
  - Clean recovery story: the backup is explicitly passphrase-protected by the user, independent of OS keychain availability.
- **Cons:**
  - Live `shale.db` on disk remains plaintext while the user session is unlocked (relying on OS FDE + `0o700`/`0o600` permissions for the live file).
  - Does not satisfy strict compliance checklists that specifically mandate "application-level encrypted SQLite at rest."

### Option C: Custom SQLite VFS / `SQLite3MultipleCiphers`

Use a custom Rust SQLite VFS shim or `SQLite3MultipleCiphers` (ChaCha20-Poly1305 page codec without OpenSSL).

- **Pros:**
  - Avoids vendoring OpenSSL (`libcrypto`) — smaller binary delta (~300–600 KiB vs 2.5–4.5 MiB for OpenSSL-backed SQLCipher).
  - Supports modern AEAD ciphers (ChaCha20-Poly1305 / AES-256-GCM) with lower CPU overhead on systems without AES-NI.
- **Cons:**
  - Not directly supported by upstream `rusqlite`'s built-in feature flags; requires maintaining custom `libsqlite3-sys` bindings or a third-party crate, increasing supply-chain and maintenance risk.
  - Still disables `PRAGMA mmap_size` and requires the same key-management and recovery UX as Option A.

---

## 4. Quantitative & Performance Impact Analysis

### 4.1 Binary Size & Build Footprint

Except for section 4.4, the numbers in this section are **estimates**, not measurements.

Shale enforces strict release binary-size and cold-start budgets (LTO = `"fat"`, `strip = "symbols"`, `codegen-units = 1`).

| Component | Baseline (`rusqlite` `bundled`) | Option A (`bundled-sqlcipher`) | Option B (Pure-Rust encrypted backups only) |
| --- | --- | --- | --- |
| SQLite engine | ~1.4 MiB | ~1.5 MiB (SQLCipher amalgamation) | ~1.4 MiB |
| Crypto dependency | 0 B (uses `rustls` for HTTP) | macOS: 0 B (system framework). Linux, Windows: **+2.5–4.5 MiB** (static `libcrypto`) | **+40–80 KiB** (pure-Rust AEAD + KDF) |
| Native build requirements | C compiler (`cc`) only | C compiler; on Linux and Windows also Perl and the OpenSSL sources or headers | Pure Rust (`cargo`) |
| Paid by opt-out users? | N/A | **Yes** (linked into main binary) | Negligible |

### 4.2 Startup Latency & Connection Pool Impact

Shale's `Store::open` initializes **1 writer connection + `READ_POOL_SIZE` (4) read-only WAL connections** (plus periodic read-only connections for `quick_check_readonly_path`).

- **With SQLCipher default PBKDF2-HMAC-SHA512 (256,000 iterations):**
  - Each connection open deriving a key from a passphrase takes **~120–350 ms** on desktop CPUs.
  - Opening 5 connections synchronously would add **0.6–1.75 seconds** to cold start, regressing Shale's instant-launch target by an order of magnitude.
- **Mitigation (Mandatory if Option A ships):**
  - Never derive a per-connection PBKDF2 key from a user passphrase on startup.
  - Instead, generate a cryptographically random 256-bit Database Encryption Key (DEK), store it in the OS keychain, and pass it as a **raw hex key** (`PRAGMA key = "x'<64-hex-chars>'"`), which bypasses PBKDF2 completely (`< 1 ms` per connection open).
  - Note: even with a raw hex key, `Store::open` must wait for the OS keychain lookup before opening an encrypted DB—whereas unencrypted Shale currently probes the OS keychain asynchronously via `DeferredSecretStore` so slow/locked keychains never block first frame! For encrypted databases, a locked keychain **must** block DB open and present an unlock/recovery prompt.

### 4.3 FTS5, WAL & Query Latency Impact

Shale currently configures every connection with:
- `PRAGMA journal_mode = WAL;`
- `PRAGMA synchronous = NORMAL;`
- `PRAGMA cache_size = -64000;` (64 MiB page cache)
- `PRAGMA mmap_size = 268435456;` (256 MiB memory-mapped reads)

Under page-level encryption (Option A or Option C):
1. **`mmap_size` must be disabled (`0`)**: SQLCipher cannot use OS mmap directly on encrypted pages; all page reads copy through `read(2)` + page decrypt + HMAC-SHA512 verification into SQLite's user-space pager cache.
2. **FTS5 (`messages_fts`, `knowledge_chunks_fts`) & 100k-message search:** Cold-cache full-text queries and Local Knowledge Base indexing read more B-tree leaf pages; expect **~5–15% higher CPU time** and **~10–25% higher cold-read latency** without mmap (warm-cache queries hitting the 64 MiB SQLite page cache show minimal impact, `< 5%`).
3. **WAL streaming checkpoints & `ReadPool`:** Every WAL frame written during streaming checkpoints and read by `ReadPool` incurs per-page encrypt/HMAC (~10–20 µs per 4 KiB page on AES-NI, ~40–80 µs without hardware AES). Under Shale's coalesced streaming checkpoint cadence, write overhead remains well under 1 ms per checkpoint, but `ReadPool` connections and `quick_check_readonly_path` must all receive the raw DEK immediately after open.
4. **Database size overhead:** SQLCipher reserves 80 bytes of each 4 KiB page by default (16-byte IV + 64-byte HMAC-SHA512), which leaves 4,016 usable bytes. That alone makes `shale.db` about **2.0%** larger. The measured increase in section 4.4 is 3.8%.

### 4.4 Measurements

Measured on 24 December 2026 on an Apple M1 Max with macOS 26.6. A small program outside this repository used `rusqlite` 0.44 once with `bundled` (SQLite 3.55.0) and once with `bundled-sqlcipher` (SQLCipher 4.21.0, SQLite 3.54.1, crypto from the macOS Security framework). It used the release profile and the connection pragmas of `shale-store`, a raw 256-bit key, and 100,000 synthetic messages of 60 words with an FTS5 index. Each program ran twice, and the table gives the median of each run. The files were in the file cache of the system, and other work was running, so read these as orders of magnitude.

| Measurement | SQLite | SQLCipher |
| --- | --- | --- |
| Size of the stripped program | 2,115,440 bytes | 2,150,496 bytes (+35 KB) |
| Database file | 68.8 MB | 71.4 MB (+3.8%) |
| Open 1 writer and 4 readers, first read of each | 0.5 and 0.6 ms | 0.7 and 0.9 ms |
| Search on a new connection | 0.33 and 0.39 ms | 0.77 and 0.93 ms |
| Search with a warm page cache | 0.20 and 0.21 ms | 0.22 and 0.25 ms |
| Commit of one 2 KB message | 0.02 and 0.02 ms | 0.06 and 0.06 ms |
| Read all messages | 44 and 86 ms | 548 and 515 ms |
| `PRAGMA quick_check(1)` | 5.5 and 6.6 s | 8.2 and 8.5 s |

- With a raw key, opening the database and a warm search are not a problem.
- Reads that miss the page cache cost more than section 4.3 estimates: about 2.4 times as much for a search on a new connection, and 6 to 12 times for reading everything.
- **Not measured:** the size of OpenSSL on Linux and Windows, which is the larger part of the size question, and any run on those systems.

---

## 5. Key Management, Rotation & Keychain-Loss Recovery UX

Shipping database encryption without rock-solid recovery UX is a severe data-loss hazard. Any v0.2+ implementation must address five concrete failure modes:

### 5.1 Key Hierarchy

1. **Database Encryption Key (DEK):** 32 random bytes from OS CSPRNG (`getrandom`). Never derived directly from user-typed text so `PRAGMA key = "x'...'"` incurs zero PBKDF2 startup cost.
2. **Primary Storage:** Stored in `SecretStore` under a dedicated account (`shale:db-dek:v1`), kept strictly separate from provider API keys and MCP credentials.
3. **Mandatory Recovery Key:** At the moment a user enables at-rest encryption, Shale must display a **human-readable Recovery Key** (e.g., 24-word mnemonic or hyphenated base32 encoding of the 256-bit DEK with checksum) and require explicit confirmation (e.g., save/copy/verify check) before encrypting `shale.db`.

### 5.2 Keychain-Loss & Headless / Volatile-Fallback Scenarios

Shale explicitly supports environments without a working OS keychain (minimal Linux WMs, SSH/headless hosts, CI) via `SecretBackendStatus::VolatileMemory`.

- **Enabling encryption:** Must be **disabled / blocked** when `SecretBackendStatus::VolatileMemory` is active, because storing a DEK in volatile memory would permanently lock the database on exit.
- **Opening an encrypted DB when the keychain is missing, reset, or migrated to a new machine:**
  - Shale must detect the non-plaintext SQLite header before triggering corrupt-DB quarantine (`open_store_with_recovery` **must never** quarantine an encrypted DB as corrupt!).
  - Surface a dedicated unlock dialog accepting the user's **Recovery Key** (which re-seeds the OS keychain if available, or unlocks for the session).
  - Without the OS keychain entry *and* without the Recovery Key, the database is mathematically unrecoverable—users must be warned of this clearly before opting in.

### 5.3 Key Rotation (`PRAGMA rekey` / `sqlcipher_export`)

- Rotating the DEK requires:
  1. Draining all active engine tasks, background integrity checks, and closing `ReadPool` so only the exclusive writer connection remains open.
  2. Executing a transactional re-key into a sibling staging file (or `PRAGMA rekey`), running `PRAGMA quick_check(1)` with the new key, persisting the new DEK to the OS keychain *and* requiring confirmation of the new Recovery Key before deleting the previous pre-rotation backup.
  3. Ordering matters: persist the new DEK under a versioned slot (or write recovery key) **before** atomically swapping the re-encrypted file so a crash mid-rotation never leaves the file encrypted under an unpersisted key.

### 5.4 Plaintext ↔ Encrypted Migration & Backups

- **Opt-in migration (Plaintext → Encrypted):**
  - Use `ATTACH DATABASE ... KEY ...` + `SELECT sqlcipher_export('encrypted');` into a private `0o700` staging directory, verify with `PRAGMA quick_check(1)` using the new DEK, move the original plaintext DB to a `.pre-encrypt.<UTC>` backup (or securely inform the user to delete old plaintext backups/copies), and atomically rename.
  - Note: on modern SSDs (wear leveling) and CoW filesystems (APFS, Btrfs, ZFS), overwriting a previously plaintext file does not guarantee erasure of historical physical flash blocks—documentation must disclose this honestly.
- **Quiescent backups of encrypted DBs:**
  - `VACUUM INTO` preserves encryption settings when targeting a new file; CLI `--backup-db` / `--restore-db` would need either keychain access or a recovery key / passphrase flag to verify `PRAGMA quick_check(1)` on encrypted backups.

---

## 6. Decision & Phased Roadmap

### Shipped Now (v0.1.x — Issue #305)

1. **Backup and restore of the whole database** in **Settings → Data** and with `--backup-db` and `--restore-db`. See [Database Backup and Restore](ARCHITECTURE.md#database-backup-and-restore).
2. **Honest `SECURITY.md` data-at-rest documentation:** Explicitly documents plaintext `shale.db` storage, Unix `0o700`/`0o600` + symlink protections, OS FDE guidance (FileVault / BitLocker / LUKS), and backup/deletion guarantees.

### Deferred to v0.2+ (Go / No-Go Gates)

Do **not** switch `shale-store` to `bundled-sqlcipher` in `v0.1.x` because of the OpenSSL dependency on Linux and Windows (an estimated +2.5–4.5 MiB for every user), the slower reads measured in section 4.4, cross-platform build complexity, and the recovery-key UI work required to prevent catastrophic data loss on keychain resets.

Before shipping opt-in database encryption in **v0.2+**, require:

1. **Encrypted portable backup archives first (low-risk v0.2 milestone):** Add optional passphrase-encrypted backup export/restore using pure-Rust Argon2id + ChaCha20-Poly1305 wrapping `VACUUM INTO` snapshots (`< 80 KiB` binary delta, zero runtime penalty).
2. **Benchmark & size prototype for live DB encryption:** Prototype SQLCipher (or a zero-OpenSSL AEAD pager codec) on a feature branch and record exact CI measurements in `shale-bench`:
   - Stripped release binary delta (macOS arm64, Linux x86_64, Windows x86_64) — target `< 1.5 MiB` delta if possible.
   - Cold-start delta with raw 256-bit DEK — target `< 15 ms` when keychain is unlocked.
   - 100k-message FTS5 search & RAG indexing p95 regression — target `< 15%`.
3. **Complete recovery & quarantine-safety UX:** Mandatory recovery-key confirmation flow, non-quarantining encrypted-header detection in `open_store_with_recovery`, and explicit gating when `SecretBackendStatus::VolatileMemory` is active.
