//! Hardened, bounded, cancellable release asset downloader with mandatory
//! SHA-256 verification and atomic no-clobber persistence.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use reqwest::dns::Resolve;
use shale_net::DnsPolicy;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::http::{HardenedClient, HttpSendError, ProxyMode, build_hardened_client};

use super::checksum::{decode_sha256_hex, is_safe_artifact_filename, verify_file_sha256};
use super::endpoint::{
    MAX_ASSET_REDIRECTS, is_redirect_status, resolve_redirect_location,
    validate_asset_redirect_url, validate_endpoint_url,
};
use super::{UpdateError, format_reqwest_error, read_error_summary};

/// Hard cap on downloaded release installer bytes (256 MiB).
pub const MAX_UPDATE_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;

/// Connect timeout applied to release asset downloads.
pub const UPDATE_DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-hop / per-chunk idle timeout applied while streaming a release asset.
pub const UPDATE_DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum asset filename length in bytes (leaves headroom for ` (9999)` suffix).
const MAX_ASSET_NAME_BYTES: usize = 200;

/// Highest numbered suffix tried when a file with the same name already exists.
const MAX_NUMBERED_FILE_ATTEMPTS: u32 = 9_999;

/// Bounded chunk queue depth between async HTTP reads and blocking file writes.
const WRITER_CHANNEL_CAPACITY: usize = 16;

/// Compound archive extensions kept intact when numbering duplicate filenames.
const COMPOUND_ARCHIVE_SUFFIXES: &[&str] = &[".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2"];

/// Monotonic counter keeping concurrent `.part` filenames distinct within one process.
static PART_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Progress stage reported while downloading and verifying an update installer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateDownloadPhase {
    /// Bytes are actively streaming to the private temporary `.part` file.
    Downloading {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    /// Download finished streaming and `verify_file_sha256` is running.
    Verifying,
}

/// Metadata for a release installer that passed SHA-256 verification and was
/// atomically saved to disk without overwriting any existing file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedUpdateFile {
    /// Final on-disk path of the verified installer.
    pub path: PathBuf,
    /// Lowercase 64-character SHA-256 digest that matched `expected_sha256`.
    pub sha256: String,
    /// Verified file size in bytes.
    pub bytes: u64,
}

/// Configuration for [`download_verified_asset_with_options`].
#[derive(Clone)]
pub struct UpdateDownloadOptions {
    /// Permits loopback HTTP/HTTPS mock servers (testing only; `false` by default).
    pub allow_loopback: bool,
    /// Maximum allowed download size in bytes (defaults to [`MAX_UPDATE_DOWNLOAD_BYTES`]).
    pub max_bytes: u64,
    /// Per-hop / per-chunk idle timeout (defaults to [`UPDATE_DOWNLOAD_IDLE_TIMEOUT`]).
    pub idle_timeout: Duration,
    /// Connect timeout (defaults to [`UPDATE_DOWNLOAD_CONNECT_TIMEOUT`]).
    pub connect_timeout: Duration,
    /// Optional custom DNS resolver wrapped in [`crate::ValidatingDnsResolver`] (tests).
    pub resolver: Option<Arc<dyn Resolve>>,
    /// Optional explicit proxy URL overriding system proxy settings (tests).
    pub explicit_proxy: Option<String>,
}

impl Default for UpdateDownloadOptions {
    fn default() -> Self {
        Self {
            allow_loopback: false,
            max_bytes: MAX_UPDATE_DOWNLOAD_BYTES,
            idle_timeout: UPDATE_DOWNLOAD_IDLE_TIMEOUT,
            connect_timeout: UPDATE_DOWNLOAD_CONNECT_TIMEOUT,
            resolver: None,
            explicit_proxy: None,
        }
    }
}

impl std::fmt::Debug for UpdateDownloadOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateDownloadOptions")
            .field("allow_loopback", &self.allow_loopback)
            .field("max_bytes", &self.max_bytes)
            .field("idle_timeout", &self.idle_timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("has_resolver", &self.resolver.is_some())
            .field("has_explicit_proxy", &self.explicit_proxy.is_some())
            .finish()
    }
}

/// Returns `true` if `endpoint` is a syntactically valid loopback update endpoint
/// (used solely to keep test overrides scoped to loopback).
#[must_use]
pub fn update_endpoint_is_loopback(endpoint: &str) -> bool {
    validate_endpoint_url(endpoint, true).is_ok_and(|validated| validated.is_loopback)
}

/// Downloads a verified release asset using default production security settings
/// (`https://` only, allowlisted GitHub release hosts, [`DnsPolicy::PublicSite`],
/// [`MAX_UPDATE_DOWNLOAD_BYTES`] cap, private `.part` file, `verify_file_sha256`,
/// and atomic no-clobber persistence).
///
/// # Errors
/// Returns an [`UpdateError`] on invalid URL/filename/checksum, SSRF/redirect
/// violations, network/HTTP errors, oversized responses, cancellation, SHA-256
/// mismatch (after deleting the `.part` file), or filesystem I/O failures.
pub async fn download_verified_asset(
    asset_url: &str,
    asset_name: &str,
    expected_sha256: &str,
    destination_dir: &Path,
    cancel: CancellationToken,
    on_progress: impl FnMut(UpdateDownloadPhase),
) -> Result<VerifiedUpdateFile, UpdateError> {
    download_verified_asset_with_options(
        asset_url,
        asset_name,
        expected_sha256,
        destination_dir,
        &UpdateDownloadOptions::default(),
        cancel,
        on_progress,
    )
    .await
}

/// Downloads a release asset into a private `.part` file inside `destination_dir`,
/// verifies it with [`verify_file_sha256`], immediately deletes the `.part` file
/// on mismatch/error/cancellation, and atomically persists it without overwriting
/// any existing file.
///
/// # Errors
/// Returns an [`UpdateError`] on invalid URL/filename/checksum, SSRF/redirect
/// violations, network/HTTP errors, oversized responses, cancellation, SHA-256
/// mismatch (after deleting the `.part` file), or filesystem I/O failures.
pub async fn download_verified_asset_with_options(
    asset_url: &str,
    asset_name: &str,
    expected_sha256: &str,
    destination_dir: &Path,
    options: &UpdateDownloadOptions,
    cancel: CancellationToken,
    mut on_progress: impl FnMut(UpdateDownloadPhase),
) -> Result<VerifiedUpdateFile, UpdateError> {
    if cancel.is_cancelled() {
        return Err(UpdateError::Cancelled);
    }

    let valid_name = validate_asset_filename(asset_name)?.to_owned();
    let (_, expected_lower) = decode_sha256_hex(expected_sha256)?;
    let initial_url = validate_asset_redirect_url(asset_url, options.allow_loopback)?;
    let validated_initial = validate_endpoint_url(&initial_url, options.allow_loopback)?;

    let client = build_download_client(validated_initial.is_loopback, options).await?;
    let mut resp = open_asset_response(&client, &initial_url, options, &cancel).await?;

    let limit_usize = usize::try_from(options.max_bytes).unwrap_or(usize::MAX);
    let total_bytes = resp.content_length();
    if let Some(content_len) = total_bytes
        && content_len > options.max_bytes
    {
        return Err(UpdateError::ResponseTooLarge {
            limit_bytes: limit_usize,
        });
    }

    let dest_dir = destination_dir.to_path_buf();
    let (part_path, file) =
        tokio::task::spawn_blocking(move || create_private_part_file(&dest_dir))
            .await
            .map_err(|err| {
                UpdateError::Io(format!("create temporary file task failed: {err}"))
            })??;
    let mut part_guard = PartFileGuard::new(part_path.clone());

    let (chunk_tx, mut chunk_rx) = mpsc::channel::<Bytes>(WRITER_CHANNEL_CAPACITY);
    let writer_handle =
        tokio::task::spawn_blocking(move || write_chunks_to_file(file, &mut chunk_rx));

    on_progress(UpdateDownloadPhase::Downloading {
        downloaded_bytes: 0,
        total_bytes,
    });

    let mut downloaded_bytes: u64 = 0;
    let stream_res: Result<(), UpdateError> = loop {
        let next_chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => break Err(UpdateError::Cancelled),
            res = tokio::time::timeout(options.idle_timeout, resp.chunk()) => match res {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(err)) => break Err(UpdateError::Network(format_reqwest_error(err))),
                Err(_) => break Err(UpdateError::Network("update download timed out".to_owned())),
            },
        };

        let Some(chunk) = next_chunk else {
            break Ok(());
        };
        if chunk.is_empty() {
            continue;
        }
        let next_total = downloaded_bytes.saturating_add(chunk.len() as u64);
        if next_total > options.max_bytes {
            break Err(UpdateError::ResponseTooLarge {
                limit_bytes: limit_usize,
            });
        }
        downloaded_bytes = next_total;

        if chunk_tx.send(chunk).await.is_err() {
            // The blocking writer exited early due to an I/O error; report it below.
            break Ok(());
        }

        on_progress(UpdateDownloadPhase::Downloading {
            downloaded_bytes,
            total_bytes,
        });
    };

    // Always close the channel and wait for the writer to flush & close its file handle
    // before verifying, renaming, or deleting the `.part` file.
    drop(chunk_tx);
    let writer_res = writer_handle
        .await
        .map_err(|err| UpdateError::Io(format!("update writer task failed: {err}")))?;

    if let Err(err) = stream_res {
        part_guard.remove_now();
        return Err(err);
    }
    if let Err(err) = writer_res {
        part_guard.remove_now();
        return Err(err);
    }

    if cancel.is_cancelled() {
        part_guard.remove_now();
        return Err(UpdateError::Cancelled);
    }

    on_progress(UpdateDownloadPhase::Verifying);

    let verify_path = part_path.clone();
    let verify_expected = expected_lower.clone();
    let verify_res =
        tokio::task::spawn_blocking(move || verify_file_sha256(&verify_path, &verify_expected))
            .await
            .map_err(|err| UpdateError::Io(format!("SHA-256 verification task failed: {err}")))?;

    if let Err(err) = verify_res {
        part_guard.remove_now();
        return Err(err);
    }

    if cancel.is_cancelled() {
        part_guard.remove_now();
        return Err(UpdateError::Cancelled);
    }

    let dest_dir = destination_dir.to_path_buf();
    let final_path = tokio::task::spawn_blocking(move || {
        persist_unique_no_clobber(&part_path, &dest_dir, &valid_name)
    })
    .await
    .map_err(|err| UpdateError::Io(format!("persist verified update task failed: {err}")))??;

    part_guard.disarm();

    Ok(VerifiedUpdateFile {
        path: final_path,
        sha256: expected_lower,
        bytes: downloaded_bytes,
    })
}

async fn build_download_client(
    is_loopback: bool,
    options: &UpdateDownloadOptions,
) -> Result<HardenedClient, UpdateError> {
    let connect_timeout = options.connect_timeout;
    let resolver = options.resolver.clone();
    let explicit_proxy = options.explicit_proxy.clone();
    let allow_loopback = options.allow_loopback;

    tokio::task::spawn_blocking(move || {
        let dns_policy = if is_loopback && allow_loopback {
            DnsPolicy::LoopbackOnly
        } else {
            DnsPolicy::PublicSite
        };
        let mode = if let Some(raw_proxy) = explicit_proxy.as_deref() {
            ProxyMode::explicit(raw_proxy)
                .map_err(|_| UpdateError::InvalidUrl("proxy URL is not valid".to_owned()))?
        } else if (is_loopback && allow_loopback) || resolver.is_some() {
            ProxyMode::direct()
        } else {
            ProxyMode::system()
        };
        build_hardened_client(mode, None, connect_timeout, dns_policy, resolver).map_err(|err| {
            let message = match err {
                crate::error::ProviderError::InvalidConfig(message) => message,
                other => other.to_string(),
            };
            UpdateError::Network(message)
        })
    })
    .await
    .map_err(|err| UpdateError::Network(format!("HTTP client init failed: {err}")))?
}

async fn open_asset_response(
    client: &HardenedClient,
    initial_url: &str,
    options: &UpdateDownloadOptions,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, UpdateError> {
    let mut current = initial_url.to_owned();
    let mut visited = Vec::with_capacity(MAX_ASSET_REDIRECTS.saturating_add(1));

    for hop in 0..=MAX_ASSET_REDIRECTS {
        visited.push(current.clone());
        Url::parse(&current)
            .map_err(|err| UpdateError::InvalidUrl(format!("invalid request URL: {err}")))?;

        let req = client.get(&current);
        let resp = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(UpdateError::Cancelled),
            res = tokio::time::timeout(options.idle_timeout, req.send()) => match res {
                Ok(Ok(resp)) => resp,
                Ok(Err(HttpSendError::Preflight(preflight))) => {
                    return Err(UpdateError::Network(preflight.to_string()));
                }
                Ok(Err(HttpSendError::Transport(transport))) => {
                    return Err(UpdateError::Network(format_reqwest_error(transport)));
                }
                Err(_) => {
                    return Err(UpdateError::Network("update download timed out".to_owned()));
                }
            },
        };

        let status = resp.status();
        if is_redirect_status(status) {
            if hop >= MAX_ASSET_REDIRECTS {
                return Err(UpdateError::Http {
                    status: status.as_u16(),
                    message: format!("too many redirects (maximum {MAX_ASSET_REDIRECTS} allowed)"),
                });
            }
            let location = resolve_redirect_location(&current, &resp)?;
            let validated_next = validate_asset_redirect_url(&location, options.allow_loopback)?;
            if visited.iter().any(|seen| seen == &validated_next) {
                return Err(UpdateError::Http {
                    status: status.as_u16(),
                    message: "redirect loop detected".to_owned(),
                });
            }
            current = validated_next;
            continue;
        }

        if !status.is_success() {
            let summary = read_error_summary(resp).await;
            return Err(UpdateError::Http {
                status: status.as_u16(),
                message: summary,
            });
        }

        return Ok(resp);
    }

    Err(UpdateError::Http {
        status: reqwest::StatusCode::FOUND.as_u16(),
        message: format!("too many redirects (maximum {MAX_ASSET_REDIRECTS} allowed)"),
    })
}

fn validate_asset_filename(asset_name: &str) -> Result<&str, UpdateError> {
    let trimmed = asset_name.trim();
    if trimmed != asset_name || !is_safe_artifact_filename(trimmed) {
        return Err(UpdateError::InvalidPayload(
            "release asset filename is invalid".to_owned(),
        ));
    }
    if trimmed.starts_with('.') || trimmed.ends_with('.') || trimmed.ends_with(' ') {
        return Err(UpdateError::InvalidPayload(
            "release asset filename must not start or end with a dot or space".to_owned(),
        ));
    }
    if trimmed.len() > MAX_ASSET_NAME_BYTES {
        return Err(UpdateError::InvalidPayload(
            "release asset filename is too long".to_owned(),
        ));
    }
    let mut components = Path::new(trimmed).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return Err(UpdateError::InvalidPayload(
            "release asset filename must be a single path component".to_owned(),
        ));
    }
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    if is_windows_reserved_device_name(stem) {
        return Err(UpdateError::InvalidPayload(
            "release asset filename uses a reserved system name".to_owned(),
        ));
    }
    Ok(trimmed)
}

fn is_windows_reserved_device_name(stem: &str) -> bool {
    let upper = stem.trim_end_matches([' ', '.']).to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn create_private_part_file(destination_dir: &Path) -> Result<(PathBuf, File), UpdateError> {
    ensure_destination_dir(destination_dir)?;
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());

    for _ in 0..32 {
        let seq = PART_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = destination_dir.join(format!(".shale-update-{pid}-{seq}-{nanos}.part"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
                }
                return Ok((candidate, file));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(UpdateError::Io(err.to_string())),
        }
    }

    Err(UpdateError::Io(
        "could not allocate a unique temporary download file".to_owned(),
    ))
}

fn ensure_destination_dir(dir: &Path) -> Result<(), UpdateError> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.is_dir() {
                return Ok(());
            }
            if meta.file_type().is_symlink() {
                let target_meta = std::fs::metadata(dir).map_err(|err| {
                    UpdateError::Io(format!("cannot access download folder: {err}"))
                })?;
                if target_meta.is_dir() {
                    return Ok(());
                }
            }
            Err(UpdateError::Io(format!(
                "download destination is not a directory: {}",
                dir.display()
            )))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .map_err(|e| UpdateError::Io(e.to_string()))
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir_all(dir).map_err(|e| UpdateError::Io(e.to_string()))
            }
        }
        Err(err) => Err(UpdateError::Io(err.to_string())),
    }
}

fn write_chunks_to_file(mut file: File, rx: &mut mpsc::Receiver<Bytes>) -> Result<(), UpdateError> {
    while let Some(chunk) = rx.blocking_recv() {
        file.write_all(&chunk)
            .map_err(|err| UpdateError::Io(err.to_string()))?;
    }
    file.flush()
        .map_err(|err| UpdateError::Io(err.to_string()))?;
    file.sync_all()
        .map_err(|err| UpdateError::Io(err.to_string()))?;
    Ok(())
}

/// Atomically moves `part_path` to `destination_dir/<asset_name>` or a unique
/// numbered sibling (`name (2).ext`, `name (3).ext`, ...), never overwriting an
/// existing file, directory, or symlink.
fn persist_unique_no_clobber(
    part_path: &Path,
    destination_dir: &Path,
    asset_name: &str,
) -> Result<PathBuf, UpdateError> {
    for number in 1..=MAX_NUMBERED_FILE_ATTEMPTS {
        let candidate = destination_dir.join(numbered_asset_name(asset_name, number));
        match std::fs::hard_link(part_path, &candidate) {
            Ok(()) => {
                // Hard link succeeded atomically; remove the temporary `.part` name.
                let _ = std::fs::remove_file(part_path);
                return Ok(candidate);
            }
            Err(err) if is_name_taken(&err, &candidate) => continue,
            Err(_) => {
                // Fallback for filesystems without hard links (e.g. exFAT / FAT32):
                // claim the filename exclusively with `create_new(true)` before renaming.
                let mut reserve = OpenOptions::new();
                reserve.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt as _;
                    reserve.mode(0o600);
                }
                match reserve.open(&candidate) {
                    Ok(placeholder) => drop(placeholder),
                    Err(err) if is_name_taken(&err, &candidate) => continue,
                    Err(err) => return Err(UpdateError::Io(err.to_string())),
                }
                let mut placeholder_guard = PartFileGuard::new(candidate.clone());
                std::fs::rename(part_path, &candidate)
                    .map_err(|err| UpdateError::Io(err.to_string()))?;
                placeholder_guard.disarm();
                return Ok(candidate);
            }
        }
    }

    Err(UpdateError::Io(format!(
        "no free filename available for `{asset_name}` in {}",
        destination_dir.display()
    )))
}

fn is_name_taken(err: &std::io::Error, path: &Path) -> bool {
    match err.kind() {
        std::io::ErrorKind::AlreadyExists => true,
        std::io::ErrorKind::PermissionDenied => std::fs::symlink_metadata(path).is_ok(),
        _ => false,
    }
}

fn numbered_asset_name(asset_name: &str, number: u32) -> String {
    if number <= 1 {
        return asset_name.to_owned();
    }
    let lower = asset_name.to_ascii_lowercase();
    for suffix in COMPOUND_ARCHIVE_SUFFIXES {
        if lower.ends_with(suffix) && asset_name.len() > suffix.len() {
            let split_at = asset_name.len() - suffix.len();
            let (stem, ext) = asset_name.split_at(split_at);
            return format!("{stem} ({number}){ext}");
        }
    }
    if let Some((stem, ext)) = asset_name.rsplit_once('.')
        && !stem.is_empty()
    {
        return format!("{stem} ({number}).{ext}");
    }
    format!("{asset_name} ({number})")
}

/// RAII guard that unconditionally removes an unverified or incomplete `.part`
/// file on error, cancellation, or panic unless explicitly disarmed.
struct PartFileGuard {
    path: PathBuf,
    armed: bool,
}

impl PartFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn remove_now(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
            self.armed = false;
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::updater::sha256_hex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_asset_server(
        body: Vec<u8>,
        redirect_first: bool,
        omit_content_length: bool,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let base = format!("http://{addr}");
        let base_clone = base.clone();

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let body = body.clone();
                let base = base_clone.clone();
                tokio::spawn(async move {
                    let mut req_buf = vec![0u8; 4096];
                    let n = socket.read(&mut req_buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let first_line = req.lines().next().unwrap_or_default();

                    if redirect_first && first_line.contains("/start") {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: {base}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else if first_line.contains("/bad-redirect") {
                        let resp = "HTTP/1.1 302 Found\r\nLocation: https://evil.example/installer.dmg\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else if omit_content_length {
                        let header = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n";
                        let _ = socket.write_all(header.as_bytes()).await;
                        let _ = socket.write_all(&body).await;
                    } else {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(header.as_bytes()).await;
                        let _ = socket.write_all(&body).await;
                    }
                    let _ = socket.shutdown().await;
                });
            }
        });
        (base, task)
    }

    fn list_part_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".part"))
            .collect()
    }

    #[test]
    fn numbered_asset_name_preserves_single_and_compound_extensions() {
        assert_eq!(numbered_asset_name("shale-0.2.0.dmg", 1), "shale-0.2.0.dmg");
        assert_eq!(
            numbered_asset_name("shale-0.2.0.dmg", 2),
            "shale-0.2.0 (2).dmg"
        );
        assert_eq!(
            numbered_asset_name("shale-0.2.0-x86_64.tar.gz", 3),
            "shale-0.2.0-x86_64 (3).tar.gz"
        );
        assert_eq!(numbered_asset_name("shale-bin", 2), "shale-bin (2)");
    }

    #[test]
    fn validate_asset_filename_rejects_traversal_hidden_and_reserved_names() {
        assert!(validate_asset_filename("shale-0.2.0-x86_64.AppImage").is_ok());
        for bad in [
            "",
            ".",
            "..",
            "../evil.dmg",
            "sub/file.dmg",
            r"sub\file.dmg",
            ".hidden",
            "C:evil.exe",
            "D:shale.msi",
            "shale.msi:stream",
            "CON.dmg",
            "CON .dmg",
            "NUL .tar.gz",
            "nul.tar.gz",
            "COM1 .exe",
            "AUX..txt",
            "bad*name.dmg",
            "bad?name.dmg",
            "bad\"name.dmg",
            "bad<name.dmg",
            "bad>name.dmg",
            "bad|name.dmg",
            "trailing ",
            "file.dmg ",
            "file.dmg.",
            "evil\0.dmg",
        ] {
            assert!(validate_asset_filename(bad).is_err(), "must reject `{bad}`");
        }

        // `parse_sha256_sums` shares `is_safe_artifact_filename` and must also drop
        // Windows drive-relative, NTFS ADS, and illegal-character filenames.
        let digest = sha256_hex(b"installer");
        let manifest = format!(
            "{digest}  shale-0.2.0.msi\n\
             {digest}  C:evil.exe\n\
             {digest}  shale.msi:stream\n\
             {digest}  bad*name.dmg\n\
             {digest}  bad|name.dmg\n"
        );
        let parsed = crate::updater::parse_sha256_sums(&manifest);
        assert_eq!(parsed.len(), 1);
        assert!(parsed.contains_key("shale-0.2.0.msi"));
    }

    #[tokio::test]
    async fn download_verified_asset_succeeds_across_redirect_and_never_overwrites() {
        let payload = b"verified-shale-installer-binary-bytes".to_vec();
        let digest = sha256_hex(&payload);
        let (base, server) = spawn_asset_server(payload.clone(), true, false).await;
        let dir = tempfile::tempdir().expect("tempdir");

        let opts = UpdateDownloadOptions {
            allow_loopback: true,
            ..UpdateDownloadOptions::default()
        };
        let mut saw_verifying = false;
        let first = download_verified_asset_with_options(
            &format!("{base}/start"),
            "shale-0.2.0-x86_64.tar.gz",
            &digest,
            dir.path(),
            &opts,
            CancellationToken::new(),
            |phase| {
                if matches!(phase, UpdateDownloadPhase::Verifying) {
                    saw_verifying = true;
                }
            },
        )
        .await
        .expect("verified download");

        assert!(saw_verifying);
        assert_eq!(first.path, dir.path().join("shale-0.2.0-x86_64.tar.gz"));
        assert_eq!(first.sha256, digest);
        assert_eq!(first.bytes, payload.len() as u64);
        assert_eq!(std::fs::read(&first.path).expect("read"), payload);
        assert!(list_part_files(dir.path()).is_empty());

        // Second download with the same asset name must not overwrite the existing file.
        std::fs::write(&first.path, b"existing-user-file").expect("replace with sentinel");
        let second = download_verified_asset_with_options(
            &format!("{base}/final"),
            "shale-0.2.0-x86_64.tar.gz",
            &digest,
            dir.path(),
            &opts,
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect("second verified download");

        assert_eq!(
            second.path,
            dir.path().join("shale-0.2.0-x86_64 (2).tar.gz")
        );
        assert_eq!(
            std::fs::read(&first.path).expect("sentinel intact"),
            b"existing-user-file"
        );
        assert_eq!(std::fs::read(&second.path).expect("read second"), payload);
        assert!(list_part_files(dir.path()).is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn download_verified_asset_deletes_part_file_on_sha256_mismatch() {
        let payload = b"tampered-installer-payload".to_vec();
        let wrong_digest = sha256_hex(b"expected-genuine-payload");
        let (base, server) = spawn_asset_server(payload, false, false).await;
        let dir = tempfile::tempdir().expect("tempdir");

        let opts = UpdateDownloadOptions {
            allow_loopback: true,
            ..UpdateDownloadOptions::default()
        };
        let err = download_verified_asset_with_options(
            &format!("{base}/final"),
            "shale-0.2.0.dmg",
            &wrong_digest,
            dir.path(),
            &opts,
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect_err("mismatch must fail");

        assert!(matches!(err, UpdateError::ChecksumMismatch { .. }));
        assert!(!dir.path().join("shale-0.2.0.dmg").exists());
        assert!(
            list_part_files(dir.path()).is_empty(),
            "partial file must be deleted immediately on SHA-256 mismatch"
        );

        server.abort();
    }

    #[tokio::test]
    async fn download_verified_asset_enforces_size_cap_and_cleans_up_part_file() {
        let payload = vec![0xABu8; 4096];
        let digest = sha256_hex(&payload);
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Rejected up-front via Content-Length.
        let (base_len, srv_len) = spawn_asset_server(payload.clone(), false, false).await;
        let opts = UpdateDownloadOptions {
            allow_loopback: true,
            max_bytes: 1024,
            ..UpdateDownloadOptions::default()
        };
        let err = download_verified_asset_with_options(
            &format!("{base_len}/final"),
            "shale-0.2.0.dmg",
            &digest,
            dir.path(),
            &opts,
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect_err("content-length over limit must fail");
        assert!(matches!(
            err,
            UpdateError::ResponseTooLarge { limit_bytes: 1024 }
        ));
        assert!(list_part_files(dir.path()).is_empty());
        srv_len.abort();

        // 2. Rejected while streaming when Content-Length is omitted.
        let (base_stream, srv_stream) = spawn_asset_server(payload, false, true).await;
        let err = download_verified_asset_with_options(
            &format!("{base_stream}/final"),
            "shale-0.2.0.dmg",
            &digest,
            dir.path(),
            &opts,
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect_err("streamed body over limit must fail");
        assert!(matches!(
            err,
            UpdateError::ResponseTooLarge { limit_bytes: 1024 }
        ));
        assert!(list_part_files(dir.path()).is_empty());
        assert!(!dir.path().join("shale-0.2.0.dmg").exists());
        srv_stream.abort();
    }

    #[tokio::test]
    async fn download_verified_asset_rejects_non_allowlisted_hosts_and_redirects() {
        let digest = sha256_hex(b"ok");
        let dir = tempfile::tempdir().expect("tempdir");

        // Production defaults reject plain http, loopback, and non-GitHub hosts.
        for bad_url in [
            "http://github.com/nkmohit/shale/releases/download/v0.2.0/shale.dmg",
            "https://evil.example/shale.dmg",
            "http://127.0.0.1:8080/shale.dmg",
            "https://169.254.169.254/latest/meta-data",
        ] {
            let err = download_verified_asset(
                bad_url,
                "shale.dmg",
                &digest,
                dir.path(),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .expect_err("must reject unsafe asset URL");
            assert!(
                matches!(err, UpdateError::InvalidUrl(_)),
                "{bad_url}: {err}"
            );
        }

        // Redirect to a non-allowlisted host is rejected even in loopback mode.
        let (base, server) = spawn_asset_server(b"ok".to_vec(), false, false).await;
        let opts = UpdateDownloadOptions {
            allow_loopback: true,
            ..UpdateDownloadOptions::default()
        };
        let err = download_verified_asset_with_options(
            &format!("{base}/bad-redirect"),
            "shale.dmg",
            &digest,
            dir.path(),
            &opts,
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect_err("redirect to untrusted host must fail");
        assert!(matches!(err, UpdateError::InvalidUrl(_)));
        assert!(list_part_files(dir.path()).is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn download_verified_asset_cleans_up_part_file_on_cancellation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let header = "HTTP/1.1 200 OK\r\nContent-Length: 10000\r\n\r\n";
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(b"partial-bytes").await;
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let cancel = CancellationToken::new();
        let cancel_on_progress = cancel.clone();
        let opts = UpdateDownloadOptions {
            allow_loopback: true,
            ..UpdateDownloadOptions::default()
        };
        let err = download_verified_asset_with_options(
            &format!("http://{addr}/slow"),
            "shale-0.2.0.dmg",
            &sha256_hex(b"never"),
            dir.path(),
            &opts,
            cancel,
            move |phase| {
                if let UpdateDownloadPhase::Downloading {
                    downloaded_bytes, ..
                } = phase
                    && downloaded_bytes > 0
                {
                    cancel_on_progress.cancel();
                }
            },
        )
        .await
        .expect_err("cancelled download must return Cancelled");

        assert!(matches!(err, UpdateError::Cancelled));
        assert!(list_part_files(dir.path()).is_empty());
        assert!(!dir.path().join("shale-0.2.0.dmg").exists());
        server.abort();
    }
}
