use super::*;

// ---------------------------------------------------------------------------
// 4. UTF-8 BOM, CRLF, leading whitespace, and missing checksum integrity error
// ---------------------------------------------------------------------------

#[test]
fn parse_sha256_sums_handles_utf8_bom_crlf_and_leading_whitespace() {
    let h1 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let h2 = "E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855";
    let h3 = "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1";

    let manifest = format!(
        "\u{feff}{h1}  shale-v0.4.0-{TARGET_WINDOWS_X86_64}.zip\r\n\
         \x20\x20{h2} *shale-v0.4.0-{TARGET_MACOS_X86_64}.tar.gz\r\n\
         \t{h3}  ./shale-v0.4.0-{TARGET_LINUX_ARM64}.tar.gz\r\n"
    );

    let parsed = parse_sha256_sums(&manifest);
    assert_eq!(parsed.len(), 3, "entry #1 must not be dropped by UTF-8 BOM");
    assert_eq!(
        parsed
            .get(&format!("shale-v0.4.0-{TARGET_WINDOWS_X86_64}.zip"))
            .map(String::as_str),
        Some(h1)
    );
    assert_eq!(
        parsed
            .get(&format!("shale-v0.4.0-{TARGET_MACOS_X86_64}.tar.gz"))
            .map(String::as_str),
        Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
    );
    assert_eq!(
        parsed
            .get(&format!("shale-v0.4.0-{TARGET_LINUX_ARM64}.tar.gz"))
            .map(String::as_str),
        Some(h3)
    );

    // BOM before a leading comment line also parses cleanly.
    let comment_bom = format!("\u{feff}# generated on Windows\r\n  {h1}  first.zip\r\n");
    let parsed_comment = parse_sha256_sums(&comment_bom);
    assert_eq!(parsed_comment.len(), 1);
    assert_eq!(
        parsed_comment.get("first.zip").map(String::as_str),
        Some(h1)
    );
}

#[tokio::test]
async fn updater_errors_when_sha256sums_omits_selected_platform_asset() {
    let other_hex = sha256_hex(b"other-platform-binary");
    let sums_body = format!("{other_hex}  shale-v0.4.0-{TARGET_MACOS_ARM64}.tar.gz\n");
    let signer = ReleaseSigner::new();
    let signature = signer.sign(&sums_body, "v0.4.0");
    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_srv = Arc::clone(&base_holder);

    let app = Router::new()
        .route(
            "/releases/latest",
            get(move || {
                let base_srv = Arc::clone(&base_srv);
                async move {
                    let base = base_srv.lock().await.clone();
                    axum::Json(json!({
                        "tag_name": "v0.4.0",
                        "html_url": format!("{base}/releases/tag/v0.4.0"),
                        "body": "Missing Linux checksum",
                        "draft": false,
                        "assets": [
                            {
                                "name": format!("shale-v0.4.0-{TARGET_LINUX_X86_64}.tar.gz"),
                                "browser_download_url": format!("{base}/dl/linux.tar.gz")
                            },
                            {
                                "name": "SHA256SUMS.txt",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt")
                            },
                            {
                                "name": "SHA256SUMS.txt.minisig",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt.minisig")
                            }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/dl/SHA256SUMS.txt.minisig",
            get(move || {
                let body = signature.clone();
                async move { body }
            }),
        )
        .route(
            "/dl/SHA256SUMS.txt",
            get(move || {
                let body = sums_body.clone();
                async move { body }
            }),
        );

    let base = spawn_mock(app).await;
    *base_holder.lock().await = base.clone();

    let err = UpdateChecker::with_endpoint(format!("{base}/releases/latest"))
        .expect("checker")
        .with_release_public_key(&signer.public_key())
        .expect("release key")
        .with_target(TARGET_LINUX_X86_64)
        .check_latest_release("0.1.0")
        .await;
    assert!(
        matches!(err, Err(UpdateError::InvalidPayload(_))),
        "expected InvalidPayload when SHA256SUMS.txt omits selected platform asset, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// 5. Platform target detection & matching (no Linux x86_64 spoofing)
// ---------------------------------------------------------------------------

#[test]
fn platform_target_mapping_covers_real_triples_without_spoofing_linux_x86_64() {
    assert_eq!(platform_target_for("macos", "aarch64"), TARGET_MACOS_ARM64);
    assert_eq!(platform_target_for("macos", "x86_64"), TARGET_MACOS_X86_64);
    assert_eq!(platform_target_for("linux", "x86_64"), TARGET_LINUX_X86_64);
    assert_eq!(platform_target_for("linux", "aarch64"), TARGET_LINUX_ARM64);
    assert_eq!(
        platform_target_for("windows", "x86_64"),
        TARGET_WINDOWS_X86_64
    );
    assert_eq!(
        platform_target_for("windows", "aarch64"),
        TARGET_WINDOWS_ARM64
    );

    // Unsupported OS/arch combinations must NEVER spoof Linux x86_64.
    for (os, arch) in [
        ("freebsd", "x86_64"),
        ("openbsd", "aarch64"),
        ("linux", "riscv64"),
        ("macos", "powerpc"),
        ("windows", "x86"),
    ] {
        let target = platform_target_for(os, arch);
        assert_eq!(target, TARGET_UNKNOWN);
        assert_ne!(target, TARGET_LINUX_X86_64);
    }

    assert_eq!(
        current_platform_target(),
        platform_target_for(std::env::consts::OS, std::env::consts::ARCH)
    );
}

#[tokio::test]
async fn updater_matches_macos_intel_linux_arm64_windows_arm64_and_never_spoofs_unknown() {
    let mac_intel_hex = sha256_hex(b"macos-x86_64");
    let linux_arm_hex = sha256_hex(b"linux-aarch64");
    let win_arm_hex = sha256_hex(b"windows-aarch64");
    let linux_x64_hex = sha256_hex(b"linux-x86_64");

    let sums_body = format!(
        "{mac_intel_hex}  shale-v0.4.0-{TARGET_MACOS_X86_64}.tar.gz\r\n\
         {linux_arm_hex}  shale-v0.4.0-{TARGET_LINUX_ARM64}.tar.gz\r\n\
         {win_arm_hex} *shale-v0.4.0-{TARGET_WINDOWS_ARM64}.zip\r\n\
         {linux_x64_hex}  shale-v0.4.0-{TARGET_LINUX_X86_64}.tar.gz\r\n"
    );
    let signer = ReleaseSigner::new();
    let signature = signer.sign(&sums_body, "v0.4.0");

    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_srv = Arc::clone(&base_holder);

    let app = Router::new()
        .route(
            "/releases/latest",
            get(move || {
                let base_srv = Arc::clone(&base_srv);
                async move {
                    let base = base_srv.lock().await.clone();
                    axum::Json(json!({
                        "tag_name": "v0.4.0",
                        "html_url": format!("{base}/releases/tag/v0.4.0"),
                        "body": "Multi-arch release",
                        "draft": false,
                        "assets": [
                            {
                                "name": format!("shale-v0.4.0-{TARGET_LINUX_X86_64}.tar.gz"),
                                "browser_download_url": format!("{base}/dl/shale-v0.4.0-{TARGET_LINUX_X86_64}.tar.gz")
                            },
                            {
                                "name": format!("shale-v0.4.0-{TARGET_MACOS_X86_64}.tar.gz"),
                                "browser_download_url": format!("{base}/dl/shale-v0.4.0-{TARGET_MACOS_X86_64}.tar.gz")
                            },
                            {
                                "name": format!("shale-v0.4.0-{TARGET_LINUX_ARM64}.tar.gz"),
                                "browser_download_url": format!("{base}/dl/shale-v0.4.0-{TARGET_LINUX_ARM64}.tar.gz")
                            },
                            {
                                "name": format!("shale-v0.4.0-{TARGET_WINDOWS_ARM64}.zip"),
                                "browser_download_url": format!("{base}/dl/shale-v0.4.0-{TARGET_WINDOWS_ARM64}.zip")
                            },
                            {
                                "name": "SHA256SUMS.txt",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt")
                            },
                            {
                                "name": "SHA256SUMS.txt.minisig",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt.minisig")
                            }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/dl/SHA256SUMS.txt.minisig",
            get(move || {
                let body = signature.clone();
                async move { body }
            }),
        )
        .route(
            "/dl/SHA256SUMS.txt",
            get(move || {
                let body = sums_body.clone();
                async move { body }
            }),
        );

    let base = spawn_mock(app).await;
    *base_holder.lock().await = base.clone();

    for (target, expected_asset, expected_hex) in [
        (
            TARGET_MACOS_X86_64,
            format!("shale-v0.4.0-{TARGET_MACOS_X86_64}.tar.gz"),
            mac_intel_hex,
        ),
        (
            TARGET_LINUX_ARM64,
            format!("shale-v0.4.0-{TARGET_LINUX_ARM64}.tar.gz"),
            linux_arm_hex,
        ),
        (
            TARGET_WINDOWS_ARM64,
            format!("shale-v0.4.0-{TARGET_WINDOWS_ARM64}.zip"),
            win_arm_hex,
        ),
    ] {
        let status = UpdateChecker::with_endpoint(format!("{base}/releases/latest"))
            .expect("checker")
            .with_release_public_key(&signer.public_key())
            .expect("release key")
            .with_target(target)
            .check_latest_release("0.1.0")
            .await
            .expect("target check");
        let UpdateStatus::UpdateAvailable(info) = status else {
            panic!("expected UpdateAvailable for {target}");
        };
        assert_eq!(info.asset_name.as_deref(), Some(expected_asset.as_str()));
        assert_eq!(info.expected_sha256.as_deref(), Some(expected_hex.as_str()));
    }

    // TARGET_UNKNOWN ("unknown") and empty target must NOT match `x86_64-unknown-linux-gnu`.
    for unsupported in [TARGET_UNKNOWN, ""] {
        let status = UpdateChecker::with_endpoint(format!("{base}/releases/latest"))
            .expect("checker")
            .with_release_public_key(&signer.public_key())
            .expect("release key")
            .with_target(unsupported)
            .check_latest_release("0.1.0")
            .await
            .expect("unknown target check");
        let UpdateStatus::UpdateAvailable(info) = status else {
            panic!("expected UpdateAvailable");
        };
        assert_eq!(
            info.asset_name, None,
            "target `{unsupported}` must not match Linux x86_64 asset"
        );
        assert_eq!(info.asset_url, None);
        assert_eq!(info.expected_sha256, None);
    }
}

#[tokio::test]
async fn linux_updater_prefers_appimage_over_tarball_and_ignores_zsync_sidecars() {
    let appimage_hex = "a".repeat(64);
    let tarball_hex = "b".repeat(64);
    let zsync_hex = "c".repeat(64);
    let arm_tarball_hex = "d".repeat(64);

    let appimage_name = format!("shale-0.4.0-{TARGET_LINUX_X86_64}.AppImage");
    let zsync_name = format!("{appimage_name}.zsync");
    let tarball_name = format!("shale-0.4.0-{TARGET_LINUX_X86_64}.tar.gz");
    let arm_tarball_name = format!("shale-0.4.0-{TARGET_LINUX_ARM64}.tar.gz");

    let sums_body = format!(
        "{zsync_hex}  {zsync_name}\n\
         {tarball_hex}  {tarball_name}\n\
         {appimage_hex}  {appimage_name}\n\
         {arm_tarball_hex}  {arm_tarball_name}\n"
    );
    let signer = ReleaseSigner::new();
    let signature = signer.sign(&sums_body, "v0.4.0");

    let base_holder = Arc::new(tokio::sync::Mutex::new(String::new()));
    let base_for_rel = Arc::clone(&base_holder);
    let appimage_name_for_rel = appimage_name.clone();
    let zsync_name_for_rel = zsync_name.clone();
    let tarball_name_for_rel = tarball_name.clone();
    let arm_tarball_name_for_rel = arm_tarball_name.clone();

    let app = Router::new()
        .route(
            "/releases/latest",
            get(move || {
                let base_holder = Arc::clone(&base_for_rel);
                let zsync_name = zsync_name_for_rel.clone();
                let tarball_name = tarball_name_for_rel.clone();
                let appimage_name = appimage_name_for_rel.clone();
                let arm_tarball_name = arm_tarball_name_for_rel.clone();
                async move {
                    let base = base_holder.lock().await.clone();
                    // Put .zsync and .tar.gz BEFORE .AppImage to ensure order does not cause
                    // the updater to pick a sidecar or fall back to the tarball.
                    axum::Json(json!({
                        "tag_name": "v0.4.0",
                        "html_url": format!("{base}/releases/tag/v0.4.0"),
                        "body": "Linux AppImage release",
                        "assets": [
                            {
                                "name": zsync_name,
                                "browser_download_url": format!("{base}/dl/{zsync_name}")
                            },
                            {
                                "name": tarball_name,
                                "browser_download_url": format!("{base}/dl/{tarball_name}")
                            },
                            {
                                "name": appimage_name,
                                "browser_download_url": format!("{base}/dl/{appimage_name}")
                            },
                            {
                                "name": arm_tarball_name,
                                "browser_download_url": format!("{base}/dl/{arm_tarball_name}")
                            },
                            {
                                "name": "SHA256SUMS.txt",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt")
                            },
                            {
                                "name": "SHA256SUMS.txt.minisig",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt.minisig")
                            }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/dl/SHA256SUMS.txt.minisig",
            get(move || {
                let body = signature.clone();
                async move { body }
            }),
        )
        .route(
            "/dl/SHA256SUMS.txt",
            get(move || {
                let body = sums_body.clone();
                async move { body }
            }),
        );

    let base = spawn_mock(app).await;
    *base_holder.lock().await = base.clone();

    let status = UpdateChecker::with_endpoint(format!("{base}/releases/latest"))
        .expect("checker")
        .with_release_public_key(&signer.public_key())
        .expect("release key")
        .with_target(TARGET_LINUX_X86_64)
        .check_latest_release("0.1.0")
        .await
        .expect("linux x86_64 check");
    let UpdateStatus::UpdateAvailable(info) = status else {
        panic!("expected UpdateAvailable");
    };
    assert_eq!(info.asset_name.as_deref(), Some(appimage_name.as_str()));
    assert_eq!(info.expected_sha256.as_deref(), Some(appimage_hex.as_str()));

    // Linux ARM64 must not select the x86_64 AppImage; it should fall back to its ARM64 tarball.
    let arm_status = UpdateChecker::with_endpoint(format!("{base}/releases/latest"))
        .expect("checker")
        .with_release_public_key(&signer.public_key())
        .expect("release key")
        .with_target(TARGET_LINUX_ARM64)
        .check_latest_release("0.1.0")
        .await
        .expect("linux arm64 check");
    let UpdateStatus::UpdateAvailable(arm_info) = arm_status else {
        panic!("expected UpdateAvailable for arm64");
    };
    assert_eq!(
        arm_info.asset_name.as_deref(),
        Some(arm_tarball_name.as_str())
    );
    assert_eq!(
        arm_info.expected_sha256.as_deref(),
        Some(arm_tarball_hex.as_str())
    );
}

#[tokio::test]
async fn linux_updater_matches_short_arch_appimage_and_never_selects_zsync_only() {
    let appimage_hex = "e".repeat(64);
    let sums_body = format!("{appimage_hex}  shale-0.4.0-x86_64.AppImage\n");
    let signer = ReleaseSigner::new();
    let signature = signer.sign(&sums_body, "v0.4.0");

    let base_holder = Arc::new(tokio::sync::Mutex::new(String::new()));
    let base_for_short = Arc::clone(&base_holder);
    let base_for_zsync_only = Arc::clone(&base_holder);

    let app = Router::new()
        .route(
            "/releases/short-arch",
            get(move || {
                let base_holder = Arc::clone(&base_for_short);
                async move {
                    let base = base_holder.lock().await.clone();
                    axum::Json(json!({
                        "tag_name": "v0.4.0",
                        "html_url": format!("{base}/releases/tag/v0.4.0"),
                        "assets": [
                            {
                                "name": "shale-0.4.0-x86_64.AppImage.zsync",
                                "browser_download_url": format!("{base}/dl/shale-0.4.0-x86_64.AppImage.zsync")
                            },
                            {
                                "name": "shale-0.4.0-x86_64.AppImage",
                                "browser_download_url": format!("{base}/dl/shale-0.4.0-x86_64.AppImage")
                            },
                            {
                                "name": "SHA256SUMS.txt",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt")
                            },
                            {
                                "name": "SHA256SUMS.txt.minisig",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt.minisig")
                            }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/releases/zsync-only",
            get(move || {
                let base_holder = Arc::clone(&base_for_zsync_only);
                async move {
                    let base = base_holder.lock().await.clone();
                    axum::Json(json!({
                        "tag_name": "v0.4.0",
                        "html_url": format!("{base}/releases/tag/v0.4.0"),
                        "assets": [
                            {
                                "name": format!("shale-0.4.0-{TARGET_LINUX_X86_64}.AppImage.zsync"),
                                "browser_download_url": format!("{base}/dl/shale.AppImage.zsync")
                            },
                            {
                                "name": "SHA256SUMS.txt",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt")
                            },
                            {
                                "name": "SHA256SUMS.txt.minisig",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt.minisig")
                            }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/dl/SHA256SUMS.txt.minisig",
            get(move || {
                let body = signature.clone();
                async move { body }
            }),
        )
        .route(
            "/dl/SHA256SUMS.txt",
            get(move || {
                let body = sums_body.clone();
                async move { body }
            }),
        );

    let base = spawn_mock(app).await;
    *base_holder.lock().await = base.clone();

    let status = UpdateChecker::with_endpoint(format!("{base}/releases/short-arch"))
        .expect("checker")
        .with_release_public_key(&signer.public_key())
        .expect("release key")
        .with_target(TARGET_LINUX_X86_64)
        .check_latest_release("0.1.0")
        .await
        .expect("short-arch check");
    let UpdateStatus::UpdateAvailable(info) = status else {
        panic!("expected UpdateAvailable");
    };
    assert_eq!(
        info.asset_name.as_deref(),
        Some("shale-0.4.0-x86_64.AppImage")
    );
    assert_eq!(info.expected_sha256.as_deref(), Some(appimage_hex.as_str()));

    let zsync_only = UpdateChecker::with_endpoint(format!("{base}/releases/zsync-only"))
        .expect("checker")
        .with_release_public_key(&signer.public_key())
        .expect("release key")
        .with_target(TARGET_LINUX_X86_64)
        .check_latest_release("0.1.0")
        .await
        .expect("zsync-only check");
    let UpdateStatus::UpdateAvailable(zsync_info) = zsync_only else {
        panic!("expected UpdateAvailable");
    };
    assert_eq!(
        zsync_info.asset_name, None,
        ".zsync sidecar must never be selected as a downloadable release asset"
    );
}

#[tokio::test]
async fn updater_offers_the_installed_package_format_for_the_matching_arch() {
    // GitHub lists assets alphabetically, so the packages come before the tarball.
    let suffixes = ["deb", "flatpak", "rpm", "tar.gz"];
    let names: Vec<String> = [TARGET_LINUX_ARM64, TARGET_LINUX_X86_64]
        .iter()
        .flat_map(|target| suffixes.map(|suffix| format!("shale-0.4.0-{target}.{suffix}")))
        .collect();
    let signer = ReleaseSigner::new();
    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let mut app = Router::new();
    // Each release carries its own signed manifest, because the checker refuses to
    // report any release without one.
    for (path, names) in [
        ("all", names),
        (
            "tarball",
            vec![format!("shale-0.4.0-{TARGET_LINUX_X86_64}.tar.gz")],
        ),
    ] {
        let sums: String = names
            .iter()
            .map(|name| format!("{}  {name}\n", sha256_hex(name.as_bytes())))
            .collect();
        let signature = signer.sign(&sums, "v0.4.0");
        let base_srv = Arc::clone(&base_holder);
        app = app
            .route(
                &format!("/{path}/SHA256SUMS.txt"),
                get(move || async move { sums }),
            )
            .route(
                &format!("/{path}/SHA256SUMS.txt.minisig"),
                get(move || async move { signature }),
            )
            .route(
                &format!("/{path}"),
                get(move || async move {
                    let base = base_srv.lock().await.clone();
                    let assets: Vec<_> = names
                        .iter()
                        .map(String::as_str)
                        .chain(["SHA256SUMS.txt", "SHA256SUMS.txt.minisig"])
                        .map(|name| {
                            json!({
                                "name": name,
                                "browser_download_url": format!("{base}/{path}/{name}")
                            })
                        })
                        .collect();
                    axum::Json(json!({
                        "tag_name": "v0.4.0",
                        "html_url": format!("{base}/releases/tag/v0.4.0"),
                        "assets": assets
                    }))
                }),
            );
    }
    let base = spawn_mock(app).await;
    *base_holder.lock().await = base.clone();

    let selected = async |path: &str, target: &str, format: Option<LinuxPackageFormat>| {
        let status = UpdateChecker::with_endpoint(format!("{base}/{path}"))
            .expect("checker")
            .with_release_public_key(&signer.public_key())
            .expect("release key")
            .with_target(target)
            .with_package_format(format)
            .check_latest_release("0.1.0")
            .await
            .expect("update check");
        let UpdateStatus::UpdateAvailable(info) = status else {
            panic!("expected UpdateAvailable");
        };
        info.asset_name
    };

    for target in [TARGET_LINUX_ARM64, TARGET_LINUX_X86_64] {
        for (format, suffix) in [
            (Some(LinuxPackageFormat::Deb), "deb"),
            (Some(LinuxPackageFormat::Rpm), "rpm"),
            (Some(LinuxPackageFormat::Flatpak), "flatpak"),
            // An unpackaged installation must not be offered a package.
            (None, "tar.gz"),
        ] {
            assert_eq!(
                selected("all", target, format).await,
                Some(format!("shale-0.4.0-{target}.{suffix}"))
            );
        }
    }

    // A release without the installed format offers no asset rather than another format.
    assert_eq!(
        selected(
            "tarball",
            TARGET_LINUX_X86_64,
            Some(LinuxPackageFormat::Deb)
        )
        .await,
        None
    );
}
