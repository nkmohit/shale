//! Lightweight process resident memory (RSS) sampler for the titlebar perf chip.
//!
//! Reads `/proc/self/status` (`VmRSS`) with `/proc/self/statm` fallback on Linux.
//! Always intended to run off the GPUI UI thread and publish into an atomic.

/// Samples the current process's resident set size (RSS) in bytes.
#[must_use]
pub fn sample_process_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        sample_linux_rss_bytes()
    }
    #[cfg(target_os = "macos")]
    {
        sample_macos_rss_bytes()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Samples the current process's resident set size in MiB.
#[must_use]
pub fn sample_process_rss_mb() -> Option<f64> {
    sample_process_rss_bytes().map(|bytes| bytes as f64 / (1024.0 * 1024.0))
}

/// Formats an RSS byte reading for display (e.g. `"38 MB"`).
#[must_use]
pub fn format_rss_mb(bytes: u64) -> String {
    if bytes == 0 {
        return "-- MB".to_owned();
    }
    let mb = (bytes as f64 / (1024.0 * 1024.0)).round() as u64;
    format!("{mb} MB")
}

#[cfg(target_os = "linux")]
fn sample_linux_rss_bytes() -> Option<u64> {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status")
        && let Some(bytes) = parse_proc_status_vm_rss(&status)
    {
        return Some(bytes);
    }
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    parse_proc_statm_rss(&statm, 4096)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_vm_rss(contents: &str) -> Option<u64> {
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kb.saturating_mul(1024));
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_statm_rss(contents: &str, page_size: u64) -> Option<u64> {
    let mut fields = contents.split_whitespace();
    let _size = fields.next()?;
    let resident_pages = fields.next()?.parse::<u64>().ok()?;
    Some(resident_pages.saturating_mul(page_size))
}

#[cfg(target_os = "macos")]
fn sample_macos_rss_bytes() -> Option<u64> {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let kb = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(kb.saturating_mul(1024))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_proc_formats() {
        let status = "Name:\tshale\nVmSize:\t  500000 kB\nVmRSS:\t   38912 kB\n";
        assert_eq!(parse_proc_status_vm_rss(status), Some(38_912 * 1024));
        assert_eq!(
            parse_proc_statm_rss("12000 9728 4000 100 0 8000 0", 4096),
            Some(9728 * 4096)
        );
        assert_eq!(format_rss_mb(38 * 1024 * 1024), "38 MB");
        assert_eq!(format_rss_mb(0), "-- MB");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn samples_live_process_rss_on_linux() {
        let bytes = sample_process_rss_bytes().expect("linux /proc/self/status readable");
        assert!(bytes > 1024 * 1024, "expected > 1 MiB RSS, got {bytes}");
    }
}
