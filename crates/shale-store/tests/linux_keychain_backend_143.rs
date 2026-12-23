//! Regression for the Linux keychain contract: the compiled `keyring` backend
//! is the D-Bus Secret Service, and user-facing docs must say so. When that
//! daemon is unreachable, secrets fall back to a volatile in-memory store that
//! does not survive a new process.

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
        "Cargo.toml" => include_str!("../../../Cargo.toml"),
        other => panic!("unmapped workspace file {other}"),
    }
}

fn keyring_features(cargo_toml: &str) -> Vec<String> {
    let line = cargo_toml
        .lines()
        .find(|line| line.trim_start().starts_with("keyring "))
        .expect("workspace Cargo.toml must declare keyring");
    let start = line
        .find('[')
        .expect("keyring dependency must list features");
    let end = line.find(']').expect("keyring feature list must be closed");
    line[start + 1..end]
        .split(',')
        .map(|feature| feature.trim().trim_matches('"').to_owned())
        .filter(|feature| !feature.is_empty())
        .collect()
}

#[test]
fn keyring_features_select_secret_service_not_kernel_keyutils() {
    let features = keyring_features(workspace_file("Cargo.toml"));
    for required in [
        "apple-native",
        "windows-native",
        "async-secret-service",
        "async-io",
        "crypto-rust",
    ] {
        assert!(
            features.iter().any(|feature| feature == required),
            "keyring is missing `{required}`; features were {features:?}"
        );
    }
    for absent in [
        "linux-native",
        "linux-native-sync-persistent",
        "linux-native-async-persistent",
    ] {
        assert!(
            !features.iter().any(|feature| feature == absent),
            "keyring must not enable `{absent}` (that selects kernel keyutils); features were {features:?}"
        );
    }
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

/// The compiled Linux credential store must be Secret Service (persists until
/// the user deletes the item). Kernel keyutils persists only until reboot.
#[cfg(all(feature = "system-keyring", target_os = "linux"))]
#[test]
fn compiled_linux_keyring_store_persists_until_delete() {
    use keyring::credential::CredentialPersistence;

    let persistence = keyring::default::default_credential_builder().persistence();
    assert!(
        matches!(persistence, CredentialPersistence::UntilDelete),
        "Linux keyring default store must be D-Bus Secret Service"
    );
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
