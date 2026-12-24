//! Regression for the Linux keychain contract: the compiled Linux backend
//! uses the D-Bus Secret Service (via `oo7`, shared with GPUI), and
//! user-facing docs must say so. When that daemon is unreachable, secrets fall
//! back to a volatile in-memory store that does not survive a new process.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::time::Duration;

use shale_core::{SecretKey, SecretStore};
use shale_store::secrets::{DeferredSecretStore, SecretBackendStatus};
use shale_store::{MemorySecretStore, StoreError};

const DOC_PATHS: &[&str] = &[
    "SECURITY.md",
    "README.md",
    "docs/ARCHITECTURE.md",
    "docs/PROVIDERS.md",
    "crates/shale-store/src/secrets.rs",
];

fn workspace_file(relative: &str) -> &'static str {
    match relative {
        "SECURITY.md" => include_str!("../../../SECURITY.md"),
        "README.md" => include_str!("../../../README.md"),
        "docs/ARCHITECTURE.md" => include_str!("../../../docs/ARCHITECTURE.md"),
        "docs/PROVIDERS.md" => include_str!("../../../docs/PROVIDERS.md"),
        "crates/shale-store/src/secrets.rs" => include_str!("../src/secrets.rs"),
        "crates/shale-store/Cargo.toml" => include_str!("../Cargo.toml"),
        "Cargo.toml" => include_str!("../../../Cargo.toml"),
        other => panic!("unmapped workspace file {other}"),
    }
}

fn dep_features(cargo_toml: &str, dep_name: &str) -> Vec<String> {
    let prefix = format!("{dep_name} ");
    let line = cargo_toml
        .lines()
        .find(|line| line.trim_start().starts_with(&prefix))
        .unwrap_or_else(|| panic!("workspace Cargo.toml must declare {dep_name}"));
    let start = line
        .find('[')
        .unwrap_or_else(|| panic!("{dep_name} dependency must list features"));
    let end = line
        .find(']')
        .unwrap_or_else(|| panic!("{dep_name} feature list must be closed"));
    line[start + 1..end]
        .split(',')
        .map(|feature| feature.trim().trim_matches('"').to_owned())
        .filter(|feature| !feature.is_empty())
        .collect()
}

#[test]
fn keyring_features_select_secret_service_not_kernel_keyutils() {
    let workspace_toml = workspace_file("Cargo.toml");
    let keyring_feats = dep_features(workspace_toml, "keyring");
    for required in ["apple-native", "windows-native"] {
        assert!(
            keyring_feats.iter().any(|feature| feature == required),
            "keyring is missing `{required}`; features were {keyring_feats:?}"
        );
    }
    for absent in [
        "linux-native",
        "linux-native-sync-persistent",
        "linux-native-async-persistent",
        "async-secret-service",
        "sync-secret-service",
    ] {
        assert!(
            !keyring_feats.iter().any(|feature| feature == absent),
            "keyring must not enable `{absent}` (Linux uses shared `oo7` Secret Service, never kernel keyutils or duplicate secret-service); features were {keyring_feats:?}"
        );
    }

    let oo7_feats = dep_features(workspace_toml, "oo7");
    for required in ["async-std", "native_crypto"] {
        assert!(
            oo7_feats.iter().any(|feature| feature == required),
            "oo7 is missing `{required}` (must align with gpui_platform_linux); features were {oo7_feats:?}"
        );
    }
    assert!(
        !oo7_feats.iter().any(|feature| feature == "tokio"),
        "oo7 must not enable `tokio` alongside `async-std`; features were {oo7_feats:?}"
    );

    let store_toml = workspace_file("crates/shale-store/Cargo.toml");
    assert!(
        store_toml.contains("oo7 = { workspace = true, optional = true }"),
        "shale-store must use workspace oo7 on Linux"
    );
}

#[test]
fn linux_keychain_docs_name_secret_service_and_memory_fallback() {
    for relative in DOC_PATHS {
        let body = workspace_file(relative);
        let lower = body.to_ascii_lowercase();
        assert!(
            lower.contains("secret service"),
            "{relative} must name the Linux D-Bus Secret Service backend"
        );
        assert!(
            !lower.contains("keyutils") && !lower.contains("linux-native"),
            "{relative} must not document kernel keyutils or the linux-native feature as Shale's Linux keychain"
        );
        assert!(
            lower.contains("in-memory") || lower.contains("memorysecretstore"),
            "{relative} must describe the volatile in-memory fallback"
        );
        assert!(
            lower.contains("discarded")
                || lower.contains("lost when")
                || lower.contains("lost on")
                || lower.contains("on exit"),
            "{relative} must state that the in-memory fallback does not survive process exit"
        );
    }

    let readme = workspace_file("README.md").to_ascii_lowercase();
    let linux_prereq = readme
        .split("### prerequisites")
        .nth(1)
        .expect("README must have a Prerequisites section");
    assert!(
        linux_prereq.contains("secret service"),
        "README Linux prerequisites must require a Secret Service daemon"
    );
    assert!(
        linux_prereq.contains("in-memory"),
        "README Linux prerequisites must describe the in-memory fallback"
    );
    assert!(
        linux_prereq.contains("discarded") || linux_prereq.contains("on exit"),
        "README Linux prerequisites must state that fallback keys are discarded on exit"
    );
}

/// The compiled Linux credential store must connect directly to the persistent
/// D-Bus Secret Service (`oo7::dbus::Service`), never ephemeral kernel keyutils
/// and never `oo7::Keyring::new()` / portal-backed file auto-switching that
/// would hide existing Secret Service accounts in sandboxed installations.
#[cfg(all(feature = "system-keyring", target_os = "linux"))]
#[test]
fn compiled_linux_keyring_store_uses_persistent_secret_service() {
    let store = shale_store::KeyringSecretStore::new();
    // Constructing the store succeeds without touching a daemon; the actual
    // D-Bus Secret Service connection is performed lazily on `get`/`set`/`delete`.
    assert!(format!("{store:?}").contains("shale"));

    let secrets_src = workspace_file("crates/shale-store/src/secrets.rs");
    let prod_src = secrets_src
        .split("mod oo7_tests")
        .next()
        .expect("secrets.rs must contain oo7_tests");
    let prod_code: String = prod_src
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        prod_code.contains("oo7::zbus::connection::Builder::session()")
            && prod_code.contains("oo7::dbus::Service::new_with_connection("),
        "Linux KeyringSecretStore must open the Secret Service directly on the session D-Bus connection"
    );
    for forbidden in [
        "oo7::Keyring::new(",
        "oo7::Keyring::new_unchecked(",
        "oo7::Keyring::sandboxed(",
        "oo7::Keyring::sandboxed_with_path(",
    ] {
        assert!(
            !prod_code.contains(forbidden),
            "Linux KeyringSecretStore production code must not call `{forbidden}` (must preserve D-Bus Secret Service backend across native and sandboxed installs)"
        );
    }
}

#[test]
fn secret_service_probe_failure_falls_back_to_volatile_memory() {
    let open_fallback = || {
        DeferredSecretStore::from_probe_fn(Duration::from_secs(2), || {
            Err(StoreError::SecretStore(
                "no Secret Service daemon on the session bus".to_owned(),
            ))
        })
    };

    let deferred = open_fallback();
    let status = deferred.wait_status();
    match &status {
        SecretBackendStatus::VolatileMemory { reason } if reason.contains("Secret Service") => {}
        other => {
            panic!("an unreachable Secret Service must resolve to volatile memory, got {other:?}")
        }
    }
    assert!(status.is_volatile());
    assert!(!status.is_persistent());
    let warning = status
        .warning_message()
        .expect("volatile backend must warn the user");
    assert!(warning.contains("volatile memory"));
    assert!(warning.contains("lost on restart"));

    let secret = SecretKey::new("session-only-key");
    deferred.set("provider:openai", &secret).unwrap();
    assert_eq!(
        deferred
            .get("provider:openai")
            .unwrap()
            .expect("session store keeps the key")
            .expose(),
        "session-only-key"
    );

    let restarted = open_fallback();
    assert!(
        restarted.get("provider:openai").unwrap().is_none(),
        "volatile fallback keys must be gone after a new process"
    );

    let fresh = MemorySecretStore::new();
    assert!(fresh.get("provider:openai").unwrap().is_none());
}
