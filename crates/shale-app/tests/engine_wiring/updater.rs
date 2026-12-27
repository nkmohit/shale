use std::path::{Path, PathBuf};

use shale_app::{KnowledgeSourceAction, KnowledgeSourceOpener};
use shale_core::UpdateDownloadStatus;

use super::*;

struct MockReleaseServer {
    endpoint: String,
    public_key: String,
    hits: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

async fn spawn_mock_signed_release_server(
    asset_payload: Vec<u8>,
    manifest_digest: String,
) -> MockReleaseServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    let target = current_platform_target();
    let asset_name = format!("shale-v9.9.9-{target}.tar.gz");
    let release_endpoint = format!("http://{addr}/releases/latest");
    let asset_url = format!("http://{addr}/assets/{asset_name}");
    let sums_url = format!("http://{addr}/assets/SHA256SUMS.txt");
    let signature_url = format!("{sums_url}.minisig");
    let html_url = format!("http://{addr}/releases/tag/v9.9.9");

    let release_json = serde_json::json!({
        "tag_name": "v9.9.9",
        "html_url": html_url,
        "body": "Signed release notes.",
        "draft": false,
        "prerelease": false,
        "assets": [
            { "name": asset_name, "browser_download_url": asset_url },
            { "name": "SHA256SUMS.txt", "browser_download_url": sums_url },
            { "name": "SHA256SUMS.txt.minisig", "browser_download_url": signature_url }
        ]
    })
    .to_string();
    let sums_body = format!("{manifest_digest}  {asset_name}\n");
    let release_key =
        minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
            .expect("throwaway key pair");
    let signature_body = minisign::sign(
        Some(&release_key.pk),
        &release_key.sk,
        sums_body.as_bytes(),
        Some(&shale_providers::release_trusted_comment("v9.9.9")),
        None,
    )
    .expect("sign manifest")
    .into_string();

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits_c = Arc::clone(&hits_srv);
            let rel_json = release_json.clone();
            let sums = sums_body.clone();
            let signature = signature_body.clone();
            let asset_bytes = asset_payload.clone();
            tokio::spawn(async move {
                let (req_line, _, _) = read_http_request(&mut socket).await;
                hits_c.fetch_add(1, Ordering::SeqCst);
                let (ctype, body): (&str, Vec<u8>) = if req_line.contains("SHA256SUMS.txt.minisig")
                {
                    ("text/plain", signature.into_bytes())
                } else if req_line.contains("SHA256SUMS.txt") {
                    ("text/plain", sums.into_bytes())
                } else if req_line.contains("/assets/") {
                    ("application/octet-stream", asset_bytes)
                } else {
                    ("application/json", rel_json.into_bytes())
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    MockReleaseServer {
        endpoint: release_endpoint,
        public_key: release_key.pk.to_base64(),
        hits,
        task,
    }
}

fn dir_entries(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

#[tokio::test]
async fn verified_update_download_saves_and_reveals_and_never_overwrites() {
    let payload = b"genuine-signed-shale-installer-binary".to_vec();
    let digest = sha256_hex(&payload);
    let srv = spawn_mock_signed_release_server(payload.clone(), digest.clone()).await;

    let download_dir = tempdir().unwrap();
    let (revealed_tx, mut revealed_rx) = mpsc::unbounded_channel::<PathBuf>();

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let mut cfg = base_test_config()
        .with_update_endpoint(srv.endpoint.clone())
        .with_update_public_key(srv.public_key.clone())
        .with_export_dir(download_dir.path());
    cfg.knowledge_source_opener = KnowledgeSourceOpener::new(move |action| {
        if let KnowledgeSourceAction::Reveal { path } = action {
            let _ = revealed_tx.send(path.to_path_buf());
        }
        Ok(())
    });

    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    handle.send(AppCommand::CheckForUpdates).unwrap();
    let (version, asset_name, asset_url, expected_sha256) =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::UpdateCheckCompleted {
                status:
                    UpdateCheckStatus::UpdateAvailable {
                        latest_version,
                        asset_name: Some(name),
                        asset_url: Some(url),
                        expected_sha256: Some(sha),
                        ..
                    },
            } => Some((latest_version, name, url, sha)),
            _ => None,
        })
        .await;
    assert_eq!(expected_sha256, digest);

    handle
        .send(AppCommand::DownloadVerifiedUpdate {
            version: version.clone(),
            asset_name: asset_name.clone(),
            asset_url: asset_url.clone(),
            expected_sha256: expected_sha256.clone(),
        })
        .unwrap();

    let (saved_path, saved_sha) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::UpdateDownloadUpdated {
            status:
                UpdateDownloadStatus::Verified {
                    file_path, sha256, ..
                },
        } => Some((file_path, sha256)),
        _ => None,
    })
    .await;

    assert_eq!(saved_sha, digest);
    let first_path = PathBuf::from(&saved_path);
    assert_eq!(std::fs::read(&first_path).unwrap(), payload);
    assert!(
        !dir_entries(download_dir.path())
            .iter()
            .any(|name| name.ends_with(".part")),
        "no .part files may remain after verified save"
    );

    // Reveal the verified file through the engine launcher.
    handle
        .send(AppCommand::RevealVerifiedUpdate {
            file_path: saved_path.clone(),
        })
        .unwrap();
    let revealed_path = tokio::time::timeout(Duration::from_secs(5), revealed_rx.recv())
        .await
        .expect("reveal launcher should be invoked")
        .expect("channel open");
    assert_eq!(revealed_path, first_path);

    // Arbitrary unverified path must be refused and emit a warning notification.
    handle
        .send(AppCommand::RevealVerifiedUpdate {
            file_path: "/etc/passwd".into(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            ..
        } if title == "Could Not Reveal Update" => Some(()),
        _ => None,
    })
    .await;
    assert!(
        revealed_rx.try_recv().is_err(),
        "unverified path must not invoke reveal launcher"
    );

    // Existing file at destination must never be overwritten.
    std::fs::write(&first_path, b"user-existing-file").unwrap();
    handle
        .send(AppCommand::DownloadVerifiedUpdate {
            version,
            asset_name,
            asset_url,
            expected_sha256,
        })
        .unwrap();
    let second_path = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::UpdateDownloadUpdated {
            status: UpdateDownloadStatus::Verified { file_path, .. },
        } => Some(PathBuf::from(file_path)),
        _ => None,
    })
    .await;
    assert_ne!(second_path, first_path);
    assert_eq!(std::fs::read(&first_path).unwrap(), b"user-existing-file");
    assert_eq!(std::fs::read(&second_path).unwrap(), payload);

    handle.shutdown();
    srv.task.abort();
}

#[tokio::test]
async fn verified_update_download_deletes_partial_file_on_sha256_mismatch() {
    let tampered_payload = b"corrupted-or-tampered-bytes".to_vec();
    let expected_digest = sha256_hex(b"expected-genuine-bytes");
    let srv = spawn_mock_signed_release_server(tampered_payload, expected_digest.clone()).await;

    let download_dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let cfg = base_test_config()
        .with_update_endpoint(srv.endpoint.clone())
        .with_update_public_key(srv.public_key.clone())
        .with_export_dir(download_dir.path());

    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    handle.send(AppCommand::CheckForUpdates).unwrap();
    let (version, asset_name, asset_url, sha) =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::UpdateCheckCompleted {
                status:
                    UpdateCheckStatus::UpdateAvailable {
                        latest_version,
                        asset_name: Some(name),
                        asset_url: Some(url),
                        expected_sha256: Some(sha),
                        ..
                    },
            } => Some((latest_version, name, url, sha)),
            _ => None,
        })
        .await;
    assert_eq!(sha, expected_digest);

    handle
        .send(AppCommand::DownloadVerifiedUpdate {
            version,
            asset_name,
            asset_url,
            expected_sha256: sha,
        })
        .unwrap();

    let failure_msg = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::UpdateDownloadUpdated {
            status: UpdateDownloadStatus::Failed { message, .. },
        } => Some(message),
        _ => None,
    })
    .await;

    assert!(
        failure_msg.contains("SHA-256 checksum mismatch") && failure_msg.contains("deleted"),
        "expected mismatch + deletion diagnostic, got `{failure_msg}`"
    );
    assert!(
        dir_entries(download_dir.path()).is_empty(),
        "download directory must have zero files or .part leftovers after SHA-256 mismatch: {:?}",
        dir_entries(download_dir.path())
    );

    handle.shutdown();
    srv.task.abort();
}

#[tokio::test]
async fn opt_in_check_updates_on_startup_persists_and_respects_local_only_preset() {
    let payload = b"startup-release-payload".to_vec();
    let digest = sha256_hex(&payload);
    let srv = spawn_mock_signed_release_server(payload, digest).await;

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("startup_update_pref.db");
    let secrets = Arc::new(MemorySecretStore::new());

    // Session 1: default preference is false -> zero startup checks; opt in and persist.
    let local_preset_id: PresetId;
    {
        let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
        let cfg = base_test_config()
            .with_update_endpoint(srv.endpoint.clone())
            .with_update_public_key(srv.public_key.clone());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store,
            secrets.clone(),
            cfg,
        );
        let initial_prefs = wait_bootstrap(&mut rx).await;
        assert!(!initial_prefs.check_updates_on_startup);

        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            srv.hits.load(Ordering::SeqCst),
            0,
            "default check_updates_on_startup=false must make zero startup requests"
        );

        let mut updated = initial_prefs;
        updated.check_updates_on_startup = true;
        handle
            .send(AppCommand::SavePreferences {
                base: None,
                preferences: updated,
            })
            .unwrap();
        let saved = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::PreferencesLoaded { preferences } => Some(preferences),
            _ => None,
        })
        .await;
        assert!(saved.check_updates_on_startup);

        let presets = shale_core::builtin_presets();
        local_preset_id = presets
            .into_iter()
            .find(AssistantPreset::is_local_only)
            .expect("built-in Local Private preset exists")
            .id;

        handle.shutdown();
    }

    // Session 2: persisted check_updates_on_startup=true triggers one startup check automatically.
    {
        let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
        let cfg = base_test_config()
            .with_update_endpoint(srv.endpoint.clone())
            .with_update_public_key(srv.public_key.clone());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store,
            secrets.clone(),
            cfg,
        );

        let status = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::UpdateCheckCompleted { status } => Some(status),
            _ => None,
        })
        .await;
        assert!(matches!(
            status,
            UpdateCheckStatus::UpdateAvailable {
                ref latest_version,
                ..
            } if latest_version == "9.9.9"
        ));
        assert!(srv.hits.load(Ordering::SeqCst) >= 1);

        // Activate Local Private preset before restarting.
        handle
            .send(AppCommand::SelectPreset {
                preset_id: local_preset_id,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::PresetsUpdated {
                active_preset_id: Some(id),
                ..
            } if id == local_preset_id => Some(()),
            _ => None,
        })
        .await;
        handle.shutdown();
    }

    // Session 3: active local-only preset suppresses automatic startup update checks.
    srv.hits.store(0, Ordering::SeqCst);
    {
        let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
        let cfg = base_test_config()
            .with_update_endpoint(srv.endpoint.clone())
            .with_update_public_key(srv.public_key.clone());
        let (handle, mut rx) =
            ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
        let prefs = wait_bootstrap(&mut rx).await;
        assert!(prefs.check_updates_on_startup);

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            srv.hits.load(Ordering::SeqCst),
            0,
            "local-only preset must suppress automatic startup update check"
        );
        handle.shutdown();
    }

    srv.task.abort();
}

#[tokio::test]
async fn opt_in_startup_update_check_respects_model_params_local_only_and_fails_closed() {
    let payload = b"startup-privacy-payload".to_vec();
    let digest = sha256_hex(&payload);
    let srv = spawn_mock_signed_release_server(payload, digest).await;

    // 1. Persisted `model_params.local_only = true` without any `ui.active_preset_id`
    // must suppress the automatic startup update check.
    {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("local_only_pref.db");
        let secrets = Arc::new(MemorySecretStore::new());
        {
            let store = Store::open(&db_path, secrets.clone()).unwrap();
            let prefs = AppPreferences {
                check_updates_on_startup: true,
                model_params: ModelParams {
                    local_only: true,
                    ..ModelParams::default()
                },
                ..AppPreferences::default()
            };
            store
                .set_setting_json("ui.preferences.v1", &prefs)
                .expect("persist preferences");
        }

        let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
        let cfg = base_test_config()
            .with_update_endpoint(srv.endpoint.clone())
            .with_update_public_key(srv.public_key.clone());
        let (handle, mut rx) =
            ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
        let prefs = wait_bootstrap(&mut rx).await;
        assert!(prefs.check_updates_on_startup);
        assert!(prefs.model_params.local_only);

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            srv.hits.load(Ordering::SeqCst),
            0,
            "model_params.local_only=true must suppress automatic startup update check"
        );
        handle.shutdown();
    }

    // 2. Unparseable `ui.active_preset_id` must fail closed and suppress the startup check.
    {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("unparseable_preset.db");
        let secrets = Arc::new(MemorySecretStore::new());
        {
            let store = Store::open(&db_path, secrets.clone()).unwrap();
            let prefs = AppPreferences {
                check_updates_on_startup: true,
                model_params: ModelParams {
                    local_only: false,
                    ..ModelParams::default()
                },
                ..AppPreferences::default()
            };
            store
                .set_setting_json("ui.preferences.v1", &prefs)
                .expect("persist preferences");
            store
                .set_setting("ui.active_preset_id", "corrupt-not-a-uuid")
                .expect("persist invalid preset id");
        }

        let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
        let cfg = base_test_config()
            .with_update_endpoint(srv.endpoint.clone())
            .with_update_public_key(srv.public_key.clone());
        let (handle, mut rx) =
            ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
        let prefs = wait_bootstrap(&mut rx).await;
        assert!(prefs.check_updates_on_startup);

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            srv.hits.load(Ordering::SeqCst),
            0,
            "unparseable active preset id must fail closed and suppress startup update check"
        );
        handle.shutdown();
    }

    // 3. Restored local-only startup conversation suppresses the startup check even when
    // global `model_params.local_only` is false and no preset is active.
    {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("restored_local_conv.db");
        let secrets = Arc::new(MemorySecretStore::new());
        let conv_id;
        {
            let store = Store::open(&db_path, secrets.clone()).unwrap();
            let prefs = AppPreferences {
                check_updates_on_startup: true,
                model_params: ModelParams {
                    local_only: false,
                    ..ModelParams::default()
                },
                ..AppPreferences::default()
            };
            store
                .set_setting_json("ui.preferences.v1", &prefs)
                .expect("persist preferences");
            let mut conv = shale_core::Conversation::new("Private local thread");
            conv.model_params = Some(ModelParams {
                local_only: true,
                ..ModelParams::default()
            });
            conv_id = conv.id;
            store.create_conversation(&conv).expect("create local conv");
        }

        let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
        let mut cfg = base_test_config()
            .with_update_endpoint(srv.endpoint.clone())
            .with_update_public_key(srv.public_key.clone());
        cfg.initial_conversation = shale_app::engine::InitialConversation::Saved(conv_id);
        let (handle, mut rx) =
            ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
        let prefs = wait_bootstrap(&mut rx).await;
        assert!(prefs.check_updates_on_startup);

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            srv.hits.load(Ordering::SeqCst),
            0,
            "restored local-only conversation must suppress automatic startup update check"
        );
        handle.shutdown();
    }

    srv.task.abort();
}
