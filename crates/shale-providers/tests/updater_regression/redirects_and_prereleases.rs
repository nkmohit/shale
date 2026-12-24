use super::*;

// ---------------------------------------------------------------------------
// 1. Allowlisted GitHub Releases 302 redirects for SHA256SUMS.txt
// ---------------------------------------------------------------------------

#[tokio::test]
async fn updater_follows_validated_302_redirect_for_sha256sums_across_servers_and_multi_hop() {
    let linux_bytes = b"shale-linux-arm64-release-v0.4.0".to_vec();
    let linux_hex = sha256_hex(&linux_bytes);
    let asset_name = format!("shale-v0.4.0-{TARGET_LINUX_ARM64}.tar.gz");

    // Serve SHA256SUMS.txt from a second loopback server (simulating GitHub -> CDN redirect)
    // with UTF-8 BOM + CRLF on entry #1.
    let sums_body = format!("\u{feff}{linux_hex}  {asset_name}\r\n");
    let signer = ReleaseSigner::new();
    let signature = signer.sign(&sums_body, "v0.4.0");
    let cdn_hits = Arc::new(AtomicUsize::new(0));
    let cdn_hits_srv = Arc::clone(&cdn_hits);
    let sums_cdn = sums_body.clone();
    let cdn_app = Router::new().route(
        "/github-production-release-asset/SHA256SUMS.txt",
        get(move || {
            let hits = Arc::clone(&cdn_hits_srv);
            let body = sums_cdn.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                body
            }
        }),
    );
    let cdn_base = spawn_mock(cdn_app).await;

    let api_base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let api_base_single = Arc::clone(&api_base_holder);
    let api_base_multi = Arc::clone(&api_base_holder);
    let asset_name_single = asset_name.clone();
    let asset_name_multi = asset_name.clone();
    let cdn_target =
        format!("{cdn_base}/github-production-release-asset/SHA256SUMS.txt?X-Amz-Signature=test");
    let cdn_target_hop3 = cdn_target.clone();

    let api_app = Router::new()
        .route(
            "/single-redirect/latest",
            get(move || {
                let base_holder = Arc::clone(&api_base_single);
                let asset = asset_name_single.clone();
                async move {
                    let base = base_holder.lock().await.clone();
                    axum::Json(json!({
                        "tag_name": "v0.4.0",
                        "html_url": format!("{base}/releases/tag/v0.4.0"),
                        "body": "Release with 302 redirected checksums",
                        "draft": false,
                        "prerelease": false,
                        "assets": [
                            {
                                "name": asset,
                                "browser_download_url": format!("{base}/dl/{asset}")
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
                let loc = cdn_target.clone();
                async move { redirect_response(StatusCode::FOUND, &loc) }
            }),
        )
        .route(
            "/multi-hop/latest",
            get(move || {
                let base_holder = Arc::clone(&api_base_multi);
                let asset = asset_name_multi.clone();
                async move {
                    let base = base_holder.lock().await.clone();
                    axum::Json(json!({
                        "tag_name": "v0.4.0",
                        "html_url": format!("{base}/releases/tag/v0.4.0"),
                        "body": "Three-hop redirect chain",
                        "draft": false,
                        "prerelease": false,
                        "assets": [
                            {
                                "name": asset,
                                "browser_download_url": format!("{base}/dl/{asset}")
                            },
                            {
                                "name": "SHA256SUMS.txt",
                                "browser_download_url": format!("{base}/hop1")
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
        // Exactly MAX_ASSET_REDIRECTS (3) hops: 301 -> 302 -> 307 -> 200 OK.
        .route(
            "/hop1",
            get(|| async { redirect_response(StatusCode::MOVED_PERMANENTLY, "/hop2") }),
        )
        .route(
            "/hop2",
            get(|| async { redirect_response(StatusCode::FOUND, "/hop3") }),
        )
        .route(
            "/hop3",
            get(move || {
                let loc = cdn_target_hop3.clone();
                async move { redirect_response(StatusCode::TEMPORARY_REDIRECT, &loc) }
            }),
        );

    let api_base = spawn_mock(api_app).await;
    *api_base_holder.lock().await = api_base.clone();

    // Single 302 redirect across servers succeeds and verifies the BOM/CRLF checksum.
    let status = UpdateChecker::with_endpoint(format!("{api_base}/single-redirect/latest"))
        .expect("checker")
        .with_release_public_key(&signer.public_key())
        .expect("release key")
        .with_target(TARGET_LINUX_ARM64)
        .check_latest_release("0.3.0")
        .await
        .expect("single 302 redirect should succeed");

    let UpdateStatus::UpdateAvailable(info) = status else {
        panic!("expected UpdateAvailable");
    };
    assert_eq!(info.asset_name.as_deref(), Some(asset_name.as_str()));
    assert_eq!(info.expected_sha256.as_deref(), Some(linux_hex.as_str()));
    assert!(verify_bytes_sha256(&linux_bytes, &linux_hex).is_ok());

    // Multi-hop chain within MAX_ASSET_REDIRECTS (3 hops) also succeeds.
    let status_multi = UpdateChecker::with_endpoint(format!("{api_base}/multi-hop/latest"))
        .expect("checker")
        .with_release_public_key(&signer.public_key())
        .expect("release key")
        .with_target(TARGET_LINUX_ARM64)
        .check_latest_release("0.3.0")
        .await
        .expect("3-hop redirect chain should succeed");

    let UpdateStatus::UpdateAvailable(info_multi) = status_multi else {
        panic!("expected UpdateAvailable");
    };
    assert_eq!(
        info_multi.expected_sha256.as_deref(),
        Some(linux_hex.as_str())
    );
    assert_eq!(cdn_hits.load(Ordering::SeqCst), 2);
}

#[test]
fn asset_redirect_allowlist_accepts_only_github_release_cdn_https_hosts() {
    assert_eq!(MAX_ASSET_REDIRECTS, 3);
    assert_eq!(
        ALLOWED_ASSET_REDIRECT_HOSTS,
        &[
            "objects.githubusercontent.com",
            "release-assets.githubusercontent.com",
            "github-releases.githubusercontent.com",
            "github.com",
        ]
    );

    let allowed = [
        "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123?X-Amz-Algorithm=AWS4-HMAC-SHA256",
        "https://release-assets.githubusercontent.com/github-production-release-asset/456/SHA256SUMS.txt",
        "https://github-releases.githubusercontent.com/789/SHA256SUMS.txt?sig=abc",
        "https://github.com/nkmohit/shale/releases/download/v0.2.0/SHA256SUMS.txt",
        "https://OBJECTS.GITHUBUSERCONTENT.COM./asset/SHA256SUMS.txt",
        "https://objects.githubusercontent.com:443/asset/SHA256SUMS.txt",
    ];
    for url in allowed {
        assert!(
            validate_asset_redirect_url(url, false).is_ok(),
            "expected allowlisted GitHub CDN URL to be accepted: {url}"
        );
    }

    assert!(is_allowed_asset_redirect_host(
        "objects.githubusercontent.com"
    ));
    assert!(is_allowed_asset_redirect_host(
        "Release-Assets.GitHubUserContent.com."
    ));
    assert!(!is_allowed_asset_redirect_host("raw.githubusercontent.com"));
    assert!(!is_allowed_asset_redirect_host("gist.github.com"));
    assert!(!is_allowed_asset_redirect_host(
        "evil.objects.githubusercontent.com"
    ));
    assert!(!is_allowed_asset_redirect_host(
        "objects.githubusercontent.com.evil.com"
    ));

    let blocked = [
        // Plain HTTP to allowlisted host
        "http://objects.githubusercontent.com/asset/SHA256SUMS.txt",
        "http://github.com/nkmohit/shale/releases/download/v0.2.0/SHA256SUMS.txt",
        // Non-allowlisted HTTPS hosts / subdomain spoofing
        "https://evil.example.com/SHA256SUMS.txt",
        "https://raw.githubusercontent.com/nkmohit/shale/main/SHA256SUMS.txt",
        "https://gist.github.com/nkmohit/SHA256SUMS.txt",
        "https://objects.githubusercontent.com.evil.com/SHA256SUMS.txt",
        "https://evilgithub.com/SHA256SUMS.txt",
        // Non-default port on allowlisted host
        "https://objects.githubusercontent.com:8443/SHA256SUMS.txt",
        // Embedded credentials
        "https://user:pass@objects.githubusercontent.com/SHA256SUMS.txt",
        "https://@objects.githubusercontent.com/SHA256SUMS.txt",
        // SSRF / metadata / private / CGNAT / loopback (when allow_loopback=false)
        "http://169.254.169.254/latest/meta-data",
        "https://169.254.169.254/latest/meta-data",
        "http://192.168.1.1/SHA256SUMS.txt",
        "https://10.0.0.1/SHA256SUMS.txt",
        "https://100.64.0.1/SHA256SUMS.txt",
        "https://metadata.google.internal/computeMetadata/v1/",
        "https://1.1.1.1/SHA256SUMS.txt",
        "http://127.0.0.1:8080/SHA256SUMS.txt",
        "https://127.0.0.1/SHA256SUMS.txt",
        "https://localhost/SHA256SUMS.txt",
        "https://[::1]/SHA256SUMS.txt",
        "https://[::ffff:127.0.0.1]/SHA256SUMS.txt",
        "https://[::ffff:169.254.169.254]/latest/meta-data",
        // Control characters / bad schemes
        "https://objects.githubusercontent.com/SHA256SUMS.txt\r\nX-Injected: 1",
        "file:///etc/passwd",
        "ftp://objects.githubusercontent.com/SHA256SUMS.txt",
    ];
    for url in blocked {
        assert!(
            matches!(
                validate_asset_redirect_url(url, false),
                Err(UpdateError::InvalidUrl(_))
            ),
            "expected InvalidUrl for blocked redirect target: {url}"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Blocked SSRF / non-GitHub / loop / excessive / oversized redirects
// ---------------------------------------------------------------------------

#[tokio::test]
async fn updater_blocks_ssrf_non_github_loops_excess_hops_and_api_redirects() {
    let unreachable_hits = Arc::new(AtomicUsize::new(0));
    let unreachable_hits_srv = Arc::clone(&unreachable_hits);
    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));

    let release_for = |sums_path: &'static str| {
        let holder = Arc::clone(&base_holder);
        move || {
            let holder = Arc::clone(&holder);
            async move {
                let base = holder.lock().await.clone();
                let asset = format!("shale-v0.4.0-{TARGET_LINUX_X86_64}.tar.gz");
                axum::Json(json!({
                    "tag_name": "v0.4.0",
                    "html_url": format!("{base}/releases/tag/v0.4.0"),
                    "body": "Security test release",
                    "draft": false,
                    "assets": [
                        {
                            "name": asset,
                            "browser_download_url": format!("{base}/dl/{asset}")
                        },
                        {
                            "name": "SHA256SUMS.txt",
                            "browser_download_url": format!("{base}{sums_path}")
                        }
                    ]
                }))
            }
        }
    };

    let app = Router::new()
        .route("/case/metadata", get(release_for("/redir/metadata")))
        .route("/case/private", get(release_for("/redir/private")))
        .route("/case/non-github", get(release_for("/redir/non-github")))
        .route("/case/http-github", get(release_for("/redir/http-github")))
        .route("/case/missing-loc", get(release_for("/redir/missing-loc")))
        .route("/case/loop", get(release_for("/redir/loop-a")))
        .route("/case/too-many", get(release_for("/redir/hop1")))
        .route("/case/oversized", get(release_for("/redir/to-oversized")))
        .route(
            "/api-redirect",
            get(|| async { redirect_response(StatusCode::FOUND, "/unreachable") }),
        )
        .route(
            "/redir/metadata",
            get(|| async {
                redirect_response(StatusCode::FOUND, "http://169.254.169.254/latest/meta-data")
            }),
        )
        .route(
            "/redir/private",
            get(|| async {
                redirect_response(StatusCode::FOUND, "http://192.168.1.1/SHA256SUMS.txt")
            }),
        )
        .route(
            "/redir/non-github",
            get(|| async {
                redirect_response(StatusCode::FOUND, "https://evil.example.com/SHA256SUMS.txt")
            }),
        )
        .route(
            "/redir/http-github",
            get(|| async {
                redirect_response(
                    StatusCode::FOUND,
                    "http://objects.githubusercontent.com/SHA256SUMS.txt",
                )
            }),
        )
        .route(
            "/redir/missing-loc",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .body(Body::empty())
                    .expect("302 without location")
            }),
        )
        .route(
            "/redir/loop-a",
            get(|| async { redirect_response(StatusCode::FOUND, "/redir/loop-b") }),
        )
        .route(
            "/redir/loop-b",
            get(|| async { redirect_response(StatusCode::FOUND, "/redir/loop-a") }),
        )
        .route(
            "/redir/hop1",
            get(|| async { redirect_response(StatusCode::FOUND, "/redir/hop2") }),
        )
        .route(
            "/redir/hop2",
            get(|| async { redirect_response(StatusCode::FOUND, "/redir/hop3") }),
        )
        .route(
            "/redir/hop3",
            get(|| async { redirect_response(StatusCode::FOUND, "/redir/hop4") }),
        )
        .route(
            "/redir/hop4",
            get(|| async { redirect_response(StatusCode::FOUND, "/unreachable") }),
        )
        .route(
            "/redir/to-oversized",
            get(|| async { redirect_response(StatusCode::FOUND, "/oversized-sums") }),
        )
        .route(
            "/oversized-sums",
            get(|| async {
                let big = vec![b'a'; MAX_UPDATE_RESPONSE_BYTES + 2048];
                (StatusCode::OK, big).into_response()
            }),
        )
        .route(
            "/unreachable",
            get(move || {
                let hits = Arc::clone(&unreachable_hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "must never be reached"
                }
            }),
        );

    let base = spawn_mock(app).await;
    *base_holder.lock().await = base.clone();

    for path in [
        "/case/metadata",
        "/case/private",
        "/case/non-github",
        "/case/http-github",
        "/case/missing-loc",
    ] {
        let res = UpdateChecker::with_endpoint(format!("{base}{path}"))
            .expect("checker")
            .with_target(TARGET_LINUX_X86_64)
            .check_latest_release("0.1.0")
            .await;
        assert!(
            matches!(res, Err(UpdateError::InvalidUrl(_))),
            "expected InvalidUrl for {path}, got {res:?}"
        );
    }

    // Redirect loop must fail cleanly without looping.
    let loop_res = UpdateChecker::with_endpoint(format!("{base}/case/loop"))
        .expect("checker")
        .with_target(TARGET_LINUX_X86_64)
        .check_latest_release("0.1.0")
        .await;
    assert!(
        matches!(loop_res, Err(UpdateError::Http { status: 302, .. })),
        "expected Http 302 on redirect loop, got {loop_res:?}"
    );

    // >3 redirect hops must be rejected before reaching /unreachable.
    let excess_res = UpdateChecker::with_endpoint(format!("{base}/case/too-many"))
        .expect("checker")
        .with_target(TARGET_LINUX_X86_64)
        .check_latest_release("0.1.0")
        .await;
    assert!(
        matches!(excess_res, Err(UpdateError::Http { status: 302, .. })),
        "expected Http 302 on >3 redirects, got {excess_res:?}"
    );

    // Primary API endpoint redirects remain strictly blocked.
    let api_redir_res = UpdateChecker::with_endpoint(format!("{base}/api-redirect"))
        .expect("checker")
        .check_latest_release("0.1.0")
        .await;
    assert!(
        matches!(api_redir_res, Err(UpdateError::Http { status: 302, .. })),
        "expected primary API redirect to fail with Http 302, got {api_redir_res:?}"
    );

    // Oversized body after a valid redirect still triggers ResponseTooLarge.
    let oversized_res = UpdateChecker::with_endpoint(format!("{base}/case/oversized"))
        .expect("checker")
        .with_target(TARGET_LINUX_X86_64)
        .check_latest_release("0.1.0")
        .await;
    assert!(matches!(
        oversized_res,
        Err(UpdateError::ResponseTooLarge { limit_bytes }) if limit_bytes == MAX_UPDATE_RESPONSE_BYTES
    ));

    assert_eq!(
        unreachable_hits.load(Ordering::SeqCst),
        0,
        "blocked redirect target must never be contacted"
    );
}

// ---------------------------------------------------------------------------
// 3. SemVer prerelease ordering & UpdateChecker prerelease gating
// ---------------------------------------------------------------------------

#[test]
fn semver_prerelease_precedence_matches_spec() {
    let ordered = [
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-rc.1",
        "1.0.0-rc.2",
        "1.0.0",
    ]
    .map(|v| SemVer::parse_tag(v).expect("valid semver"));

    for pair in ordered.windows(2) {
        assert!(pair[0] < pair[1], "expected {} < {}", pair[0], pair[1]);
    }
    assert!(
        SemVer::parse_tag("1.0.0-rc.1").expect("rc") < SemVer::parse_tag("1.0.0").expect("stable")
    );
}

#[tokio::test]
async fn updater_gates_prereleases_by_default_and_supports_opt_in_and_rc_upgrades() {
    let signer = ReleaseSigner::new();
    let base_holder = Arc::new(Mutex::new(String::new()));
    let sums_body = format!("{}  shale-source.tar.gz\n", "a".repeat(64));

    let mut app = Router::new();
    for (route, tag, notes, prerelease) in [
        ("prerelease-flag", "v0.2.0", "Flagged prerelease", true),
        (
            "prerelease-tag",
            "v0.2.0-rc.1",
            "RC tag without explicit prerelease flag",
            false,
        ),
        ("rc2", "v1.0.0-rc.2", "RC 2", true),
        ("stable-1-0-0", "v1.0.0", "Stable 1.0.0", false),
    ] {
        // Only a release with a signed manifest is ever offered.
        let sums = sums_body.clone();
        let signature = signer.sign(&sums_body, tag);
        let base_for_release = Arc::clone(&base_holder);
        app = app
            .route(
                &format!("/dl/{tag}/SHA256SUMS.txt"),
                get(move || async move { sums }),
            )
            .route(
                &format!("/dl/{tag}/SHA256SUMS.txt.minisig"),
                get(move || async move { signature }),
            )
            .route(
                &format!("/{route}"),
                get(move || async move {
                    let base = base_for_release.lock().await.clone();
                    axum::Json(json!({
                        "tag_name": tag,
                        "html_url": format!("https://github.com/nkmohit/shale/releases/tag/{tag}"),
                        "body": notes,
                        "draft": false,
                        "prerelease": prerelease,
                        "assets": [
                            {
                                "name": "SHA256SUMS.txt",
                                "browser_download_url": format!("{base}/dl/{tag}/SHA256SUMS.txt")
                            },
                            {
                                "name": "SHA256SUMS.txt.minisig",
                                "browser_download_url": format!("{base}/dl/{tag}/SHA256SUMS.txt.minisig")
                            }
                        ]
                    }))
                }),
            );
    }

    let base = spawn_mock(app).await;
    *base_holder.lock().await = base.clone();
    let checker = |route: &str| {
        UpdateChecker::with_endpoint(format!("{base}/{route}"))
            .expect("checker")
            .with_release_public_key(&signer.public_key())
            .expect("release key")
    };

    // Stable user ignores `"prerelease": true` by default.
    let flag_checker = checker("prerelease-flag");
    assert_eq!(
        flag_checker
            .check_latest_release("0.1.0")
            .await
            .expect("check"),
        UpdateStatus::UpToDate
    );
    // Opting into prereleases offers the update.
    assert!(matches!(
        flag_checker
            .clone()
            .with_prereleases(true)
            .check_latest_release("0.1.0")
            .await
            .expect("opt-in check"),
        UpdateStatus::UpdateAvailable(info) if info.tag == "v0.2.0"
    ));

    // Stable user ignores `-rc.1` tag even when `"prerelease": false`.
    let tag_checker = checker("prerelease-tag");
    assert_eq!(
        tag_checker
            .check_latest_release("0.1.0")
            .await
            .expect("check"),
        UpdateStatus::UpToDate
    );
    assert!(matches!(
        tag_checker
            .clone()
            .with_prereleases(true)
            .check_latest_release("0.1.0")
            .await
            .expect("opt-in check"),
        UpdateStatus::UpdateAvailable(info) if info.tag == "v0.2.0-rc.1"
    ));

    // User already on `1.0.0-rc.1` sees `1.0.0-rc.2` and `1.0.0` without extra opt-in.
    let rc2_checker = checker("rc2");
    assert!(matches!(
        rc2_checker
            .check_latest_release("1.0.0-rc.1")
            .await
            .expect("rc1 -> rc2"),
        UpdateStatus::UpdateAvailable(info) if info.tag == "v1.0.0-rc.2"
    ));
    // Stable `1.0.0` must never downgrade to `1.0.0-rc.2` even when opted into prereleases.
    assert_eq!(
        rc2_checker
            .with_prereleases(true)
            .check_latest_release("1.0.0")
            .await
            .expect("no downgrade"),
        UpdateStatus::UpToDate
    );

    // `1.0.0-rc.1` upgrades to stable `1.0.0`.
    let stable_checker = checker("stable-1-0-0");
    assert!(matches!(
        stable_checker
            .check_latest_release("1.0.0-rc.1")
            .await
            .expect("rc1 -> stable"),
        UpdateStatus::UpdateAvailable(info) if info.tag == "v1.0.0"
    ));
}
