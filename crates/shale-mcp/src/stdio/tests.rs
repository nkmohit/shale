use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use tokio::sync::oneshot;

use crate::error::McpError;
use crate::redact::SecretScrubber;
use crate::transport::MAX_MESSAGE_BYTES;

use super::environment::{
    WINDOWS_EXECUTABLE_EXTENSIONS, build_child_env, build_child_env_for, executable_suffixes,
    is_allowed_host_var, resolve_command,
};
use super::framing::extract_oversized_response_id;
#[cfg(unix)]
use super::unix_pg;
use super::{
    PendingState, STDERR_MAX_BYTES, STDERR_MAX_LINES, Shared, StderrRing, lock, secret_scrubber,
    windows_job_abi,
};

fn host(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    pairs
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect()
}

fn child_env(pairs: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
    host(pairs).into_iter().collect()
}

/// Creates empty files called `names` in a fresh temporary directory.
fn dir_with_files(names: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for name in names {
        std::fs::write(dir.path().join(name), "").unwrap();
    }
    dir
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
fn child_env_forwards_only_named_desktop_session_vars() {
    let session = [
        ("DISPLAY", ":0"),
        ("WAYLAND_DISPLAY", "wayland-0"),
        ("XAUTHORITY", "/run/user/1000/xauth"),
        ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
        ("SSH_AUTH_SOCK", "/run/user/1000/ssh-agent"),
    ];
    let mut vars = host(&session);
    // Similar names that are not on the list must stay behind.
    vars.extend(host(&[
        ("SSH_AUTH_TOKEN", "secret"),
        ("DBUS_SESSION_SECRET", "secret"),
        ("DISPLAY_PASSWORD", "secret"),
        ("GITHUB_TOKEN", "secret"),
    ]));
    let env = build_child_env(vars, &BTreeMap::new()).unwrap();

    let mut expected = BTreeMap::new();
    if cfg!(all(unix, not(target_os = "macos"))) {
        expected.extend(host(&session));
    }
    let mut forwarded = env;
    forwarded.remove(OsStr::new("PATH"));
    assert_eq!(forwarded, expected);
}

#[test]
fn config_env_overrides_and_validates() {
    let cfg = BTreeMap::from([("PATH".to_owned(), "/custom".to_owned())]);
    let env = build_child_env(host(&[("PATH", "/usr/bin")]), &cfg).unwrap();
    assert_eq!(env[OsStr::new("PATH")], OsString::from("/custom"));
    let bad = BTreeMap::from([("A=B".to_owned(), "x".to_owned())]);
    assert!(build_child_env(host(&[]), &bad).is_err());
}

/// Default variables of the TypeScript and Python MCP SDKs.
const SDK_DEFAULTS_WINDOWS: &[&str] = &[
    "APPDATA",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "PATH",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
];
const SDK_DEFAULTS_UNIX: &[&str] = &["HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER"];

#[test]
fn child_env_forwards_mcp_sdk_defaults() {
    for (names, windows) in [(SDK_DEFAULTS_WINDOWS, true), (SDK_DEFAULTS_UNIX, false)] {
        let pairs: Vec<_> = names.iter().map(|&name| (name, "value")).collect();
        let env = build_child_env_for(host(&pairs), &BTreeMap::new(), windows).unwrap();
        for name in names {
            assert!(env.contains_key(OsStr::new(name)), "{name} missing");
        }
    }
    // Windows spells most of these in mixed case.
    assert!(is_allowed_host_var("ProgramFiles(x86)", true));
    assert!(is_allowed_host_var("SystemDrive", true));
    assert!(!is_allowed_host_var("OpenAI_Api_Key", true));
    assert!(!is_allowed_host_var("USERNAME", false));
}

#[test]
fn windows_child_env_merges_mixed_case_path_into_one_key() {
    let env = build_child_env_for(
        host(&[("Path", r"C:\nodejs"), ("UserProfile", "profile")]),
        &BTreeMap::new(),
        true,
    )
    .unwrap();
    let path_keys: Vec<_> = env
        .keys()
        .filter(|key| key.eq_ignore_ascii_case("PATH"))
        .collect();
    assert_eq!(path_keys, [OsStr::new("PATH")]);

    let path = &env[OsStr::new("PATH")];
    // Compare the text, because `:` in `C:` separates entries on Unix hosts.
    assert!(path.to_string_lossy().starts_with(r"C:\nodejs"), "{path:?}");
    #[cfg(windows)]
    assert_eq!(
        std::env::split_paths(path).next(),
        Some(PathBuf::from(r"C:\nodejs"))
    );
    let entries: Vec<PathBuf> = std::env::split_paths(path).collect();
    assert!(entries.contains(&Path::new("profile").join(".local/bin")));
    for posix in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        assert!(!entries.contains(&PathBuf::from(posix)), "{posix} added");
    }
}

#[test]
fn windows_config_env_overrides_host_vars_case_insensitively() {
    let config = BTreeMap::from([
        ("Path".to_owned(), "custom".to_owned()),
        ("temp".to_owned(), "configured".to_owned()),
    ]);
    let host_vars = [("PATH", "host-bin"), ("TEMP", "host-temp")];
    let env = build_child_env_for(host(&host_vars), &config, true).unwrap();
    assert_eq!(
        env,
        child_env(&[("PATH", "custom"), ("temp", "configured")])
    );

    // Elsewhere names differing in case are different variables.
    let env = build_child_env_for(host(&host_vars), &config, false).unwrap();
    assert_eq!(env[OsStr::new("Path")], OsString::from("custom"));
    assert_eq!(env[OsStr::new("TEMP")], OsString::from("host-temp"));
    assert!(
        env[OsStr::new("PATH")]
            .to_string_lossy()
            .starts_with("host-bin")
    );
}

#[test]
fn configured_username_is_still_redacted_on_windows() {
    let config = BTreeMap::from([
        ("Username".to_owned(), "service-login".to_owned()),
        ("ProgramFiles".to_owned(), "program-dir".to_owned()),
    ]);
    let scrubber = secret_scrubber(&[], &config, true);
    assert_eq!(
        scrubber.scrub("service-login in program-dir"),
        "[REDACTED] in program-dir"
    );
}

#[test]
fn windows_resolution_prefers_launchable_file_over_posix_shim() {
    let dir = dir_with_files(&["npx", "npx.cmd", "npx.js", "tool.exe", "tool.cmd"]);
    // Start from the host spelling `Path` to cover the merged environment.
    let env = build_child_env_for(
        [
            (OsString::from("Path"), dir.path().as_os_str().to_owned()),
            (
                OsString::from("PathExt"),
                OsString::from(".JS;.COM;.EXE;.BAT;.CMD"),
            ),
        ],
        &BTreeMap::new(),
        true,
    )
    .unwrap();
    let resolve = |command: &str| resolve_command(command, &env, true).unwrap();
    assert_eq!(resolve("npx"), dir.path().join("npx.cmd"));
    assert_eq!(resolve("npx.cmd"), dir.path().join("npx.cmd"));
    assert_eq!(resolve("tool"), dir.path().join("tool.exe"));

    // The same applies to an explicit path to the shim.
    let shim = dir.path().join("npx");
    assert_eq!(resolve(shim.to_str().unwrap()), dir.path().join("npx.cmd"));
    // Unix keeps using the exact name.
    assert_eq!(resolve_command("npx", &env, false).unwrap(), shim);
}

#[cfg(windows)]
#[test]
fn resolve_command_picks_npx_cmd_on_windows() {
    let dir = dir_with_files(&["npx", "npx.cmd"]);
    let env = build_child_env(
        [(OsString::from("Path"), dir.path().as_os_str().to_owned())],
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(
        resolve_command("npx", &env, cfg!(windows)).unwrap(),
        dir.path().join("npx.cmd")
    );
}

#[test]
fn windows_suffixes_follow_pathext_and_fall_back() {
    let suffixes = |command, pathext: Option<&str>| {
        executable_suffixes(command, pathext.map(OsStr::new), true)
    };
    assert_eq!(suffixes("npx", Some(".CMD;.EXE")), [".cmd", ".exe"]);
    for unusable in [None, Some(""), Some(".JS;.PY")] {
        assert_eq!(suffixes("npx", unusable), WINDOWS_EXECUTABLE_EXTENSIONS);
    }
    assert_eq!(suffixes("npx.CMD", Some(".EXE")), ["", ".exe"]);
    assert_eq!(suffixes("python3.11", Some(".EXE")), [".exe", ""]);
    assert_eq!(executable_suffixes("npx", None, false), [""]);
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
    let env = child_env(&[("PATH", "/usr/bin")]);
    let err = resolve_command("definitely-not-a-real-binary-xyz", &env, cfg!(windows))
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
        scrubber: SecretScrubber::default(),
        child: tokio::sync::Mutex::new(None),
        modern: AtomicBool::new(false),
        withhold_output: AtomicBool::new(false),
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
