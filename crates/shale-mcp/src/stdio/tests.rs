use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Mutex;

use tokio::sync::oneshot;

use crate::error::McpError;
use crate::transport::MAX_MESSAGE_BYTES;

use super::framing::extract_oversized_response_id;
use super::process::{resolve_command, unix_pg, windows_job_abi};
use super::*;

fn host(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    pairs
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect()
}

#[test]
fn child_env_drops_secrets_and_keeps_safe_vars() {
    let env = build_child_env(
        host(&[
            ("PATH", "/usr/bin"),
            ("HOME", "/tmp/shale-test-user"),
            ("LANG", "en_US.UTF-8"),
            ("LC_ALL", "C"),
            ("XDG_CONFIG_HOME", "/tmp/shale-test-user/.config"),
            ("OPENAI_API_KEY", "sk-secret"),
            ("ANTHROPIC_API_KEY", "sk-ant"),
            ("GEMINI_API_KEY", "g"),
            ("AWS_SECRET_ACCESS_KEY", "x"),
        ]),
        &BTreeMap::from([("MY_TOKEN".to_owned(), "t".to_owned())]),
    )
    .unwrap();
    let keys: Vec<String> = env
        .keys()
        .map(|k| k.to_string_lossy().into_owned())
        .collect();
    for forbidden in [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "AWS_SECRET_ACCESS_KEY",
    ] {
        assert!(!keys.iter().any(|k| k == forbidden), "{forbidden} leaked");
    }
    for wanted in [
        "PATH",
        "HOME",
        "LANG",
        "LC_ALL",
        "XDG_CONFIG_HOME",
        "MY_TOKEN",
    ] {
        assert!(keys.iter().any(|k| k == wanted), "{wanted} missing");
    }
    let path = env[OsStr::new("PATH")].to_string_lossy().replace('\\', "/");
    assert!(path.starts_with("/usr/bin"));
    assert!(path.contains("/tmp/shale-test-user/.cargo/bin"));
}

#[test]
fn config_env_overrides_and_validates() {
    let cfg = BTreeMap::from([("PATH".to_owned(), "/custom".to_owned())]);
    let env = build_child_env(host(&[("PATH", "/usr/bin")]), &cfg).unwrap();
    assert_eq!(env[OsStr::new("PATH")], OsString::from("/custom"));
    let bad = BTreeMap::from([("A=B".to_owned(), "x".to_owned())]);
    assert!(build_child_env(host(&[]), &bad).is_err());
}

#[test]
fn stderr_ring_is_bounded() {
    let mut ring = StderrRing::default();
    for i in 0..1000 {
        ring.push(&format!("line {i}"));
    }
    let snap = ring.snapshot();
    assert_eq!(snap.len(), STDERR_MAX_LINES);
    assert_eq!(snap.last().unwrap(), "line 999");

    let mut ring = StderrRing::default();
    for _ in 0..100 {
        ring.push(&"é".repeat(2000));
    }
    let total: usize = ring.snapshot().iter().map(String::len).sum();
    assert!(total <= STDERR_MAX_BYTES);
}

#[test]
fn missing_command_is_actionable() {
    let err = resolve_command("definitely-not-a-real-binary-xyz", OsStr::new("/usr/bin"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("command not found"), "{err}");
}

#[cfg(unix)]
#[test]
fn pgid_target_rejects_invalid_and_negates_valid() {
    assert_eq!(unix_pg::pgid_target(0), None);
    assert_eq!(unix_pg::pgid_target(1), None);
    assert_eq!(unix_pg::pgid_target(u32::MAX), None);
    assert_eq!(unix_pg::pgid_target(i32::MAX as u32 + 1), None);
    assert_eq!(unix_pg::pgid_target(2), Some(-2));
    assert_eq!(unix_pg::pgid_target(42_424), Some(-42_424));
}

#[test]
fn windows_job_abi_sizes_match_win32_contract() {
    use windows_job_abi::{
        IoCounters, JobObjectBasicLimitInformation, JobObjectExtendedLimitInformation,
    };
    assert_eq!(std::mem::size_of::<IoCounters>(), 48);
    let expected_basic = if std::mem::size_of::<usize>() == 8 {
        64
    } else {
        48
    };
    let expected_extended = if std::mem::size_of::<usize>() == 8 {
        144
    } else {
        112
    };
    assert_eq!(
        std::mem::size_of::<JobObjectBasicLimitInformation>(),
        expected_basic
    );
    assert_eq!(
        std::mem::size_of::<JobObjectExtendedLimitInformation>(),
        expected_extended
    );
    assert_eq!(
        JobObjectExtendedLimitInformation::default()
            .basic_limit_information
            .limit_flags,
        0
    );
}

#[test]
fn extract_oversized_response_id_handles_valid_and_edge_cases() {
    // Standard numeric id before truncated result.
    assert_eq!(
        extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":42,"result":{"text":"abc"#),
        Some(42)
    );
    // Zero id is valid.
    assert_eq!(
        extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":0,"result":"huge"#),
        Some(0)
    );
    // String-echoed client id.
    assert_eq!(
        extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":"108","result":"huge"#),
        Some(108)
    );
    // Leading whitespace, id before jsonrpc, pretty-printed spacing.
    assert_eq!(
        extract_oversized_response_id(
            b"  \t { \"id\" : 7 , \"jsonrpc\" : \"2.0\" , \"result\" : \"huge"
        ),
        Some(7)
    );
    // Id before huge result when jsonrpc would appear at the end (outside prefix).
    assert_eq!(
        extract_oversized_response_id(br#"{"id":9,"result":"very_long_truncated_payload"#),
        Some(9)
    );
    // Trailing partial UTF-8 sequence inside truncated result string does not break id extraction.
    let mut partial_utf8 = br#"{"jsonrpc":"2.0","id":19,"result":"hello "#.to_vec();
    partial_utf8.extend_from_slice(&[0xF0, 0x9F]); // incomplete 4-byte emoji
    assert_eq!(extract_oversized_response_id(&partial_utf8), Some(19));

    // Server-initiated request (has top-level `method` after `id`) must NOT match a client id.
    assert_eq!(
        extract_oversized_response_id(
            br#"{"jsonrpc":"2.0","id":42,"method":"ping","params":{"pad":"aaa"#
        ),
        None
    );
    // Notification with nested `id` inside `params` must NOT match.
    assert_eq!(
        extract_oversized_response_id(
            br#"{"jsonrpc":"2.0","method":"notifications/log","params":{"id":42,"data":"aaa"#
        ),
        None
    );
    // Nested `id` inside `result` must NOT be confused with top-level `id`.
    assert_eq!(
        extract_oversized_response_id(
            br#"{"jsonrpc":"2.0","result":{"id":99,"blob":"truncated_before_outer_id"#
        ),
        None
    );
    // Stray non-JSON log line must NOT match.
    assert_eq!(
        extract_oversized_response_id(br#"WARN: {"jsonrpc":"2.0","id":42,"result":"x"#),
        None
    );
    // Wrong jsonrpc version must NOT match.
    assert_eq!(
        extract_oversized_response_id(br#"{"jsonrpc":"1.0","id":42,"result":"x"#),
        None
    );
    // Truncated numeric id at the end of the prefix buffer must NOT be misparsed.
    assert_eq!(
        extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":42"#),
        None
    );
    // Truncated string id at the end of the prefix buffer must NOT be misparsed.
    assert_eq!(
        extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":"42"#),
        None
    );
    // Null, negative, floating-point, leading-zero, or non-numeric string ids return None.
    assert_eq!(
        extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700"#),
        None
    );
    assert_eq!(
        extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":-5,"result":"x"#),
        None
    );
    assert_eq!(
        extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":42.5,"result":"x"#),
        None
    );
    assert_eq!(
        extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":01,"result":"x"#),
        None
    );
    assert_eq!(
        extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":"abc","result":"x"#),
        None
    );
}

#[test]
fn fail_pending_oversized_only_fails_matching_request() {
    let shared = Shared {
        pending: Mutex::new(PendingState::default()),
        stderr: Mutex::new(StderrRing::default()),
        redactions: Vec::new(),
        child: tokio::sync::Mutex::new(None),
    };
    let (tx1, mut rx1) = oneshot::channel();
    let (tx2, mut rx2) = oneshot::channel();
    let (tx3, mut rx3) = oneshot::channel();
    {
        let mut state = lock(&shared.pending);
        state.map.insert(1, tx1);
        state.map.insert(2, tx2);
        state.map.insert(3, tx3);
    }

    assert!(shared.fail_pending_oversized(2));
    assert!(!shared.fail_pending_oversized(999));

    assert!(matches!(
        rx2.try_recv(),
        Ok(Err(McpError::ResponseTooLarge(MAX_MESSAGE_BYTES)))
    ));
    assert!(rx1.try_recv().is_err());
    assert!(rx3.try_recv().is_err());
    assert_eq!(lock(&shared.pending).map.len(), 2);
}
