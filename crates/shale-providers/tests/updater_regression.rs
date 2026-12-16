use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{Response, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use shale_providers::updater::{
    ALLOWED_ASSET_REDIRECT_HOSTS, MAX_ASSET_REDIRECTS, MAX_UPDATE_RESPONSE_BYTES, SemVer,
    TARGET_LINUX_ARM64, TARGET_LINUX_X86_64, TARGET_MACOS_ARM64, TARGET_MACOS_X86_64,
    TARGET_UNKNOWN, TARGET_WINDOWS_ARM64, TARGET_WINDOWS_X86_64, UpdateChecker, UpdateError,
    UpdateStatus, current_platform_target, is_allowed_asset_redirect_host, parse_sha256_sums,
    platform_target_for, sha256_hex, validate_asset_redirect_url, verify_bytes_sha256,
};

async fn spawn_mock(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral loopback port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("mock updater server");
    });
    format!("http://{addr}")
}

fn redirect_response(status: StatusCode, location: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("location", location)
        .body(Body::empty())
        .expect("redirect response")
}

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
                            }
                        ]
                    }))
                }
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
    let app = Router::new()
        .route(
            "/prerelease-flag",
            get(|| async {
                axum::Json(json!({
                    "tag_name": "v0.2.0",
                    "html_url": "https://github.com/nkmohit/shale/releases/tag/v0.2.0",
                    "body": "Flagged prerelease",
                    "draft": false,
                    "prerelease": true,
                    "assets": []
                }))
            }),
        )
        .route(
            "/prerelease-tag",
            get(|| async {
                axum::Json(json!({
                    "tag_name": "v0.2.0-rc.1",
                    "html_url": "https://github.com/nkmohit/shale/releases/tag/v0.2.0-rc.1",
                    "body": "RC tag without explicit prerelease flag",
                    "draft": false,
                    "prerelease": false,
                    "assets": []
                }))
            }),
        )
        .route(
            "/rc2",
            get(|| async {
                axum::Json(json!({
                    "tag_name": "v1.0.0-rc.2",
                    "html_url": "https://github.com/nkmohit/shale/releases/tag/v1.0.0-rc.2",
                    "body": "RC 2",
                    "draft": false,
                    "prerelease": true,
                    "assets": []
                }))
            }),
        )
        .route(
            "/stable-1-0-0",
            get(|| async {
                axum::Json(json!({
                    "tag_name": "v1.0.0",
                    "html_url": "https://github.com/nkmohit/shale/releases/tag/v1.0.0",
                    "body": "Stable 1.0.0",
                    "draft": false,
                    "prerelease": false,
                    "assets": []
                }))
            }),
        );

    let base = spawn_mock(app).await;

    // Stable user ignores `"prerelease": true` by default.
    let flag_checker =
        UpdateChecker::with_endpoint(format!("{base}/prerelease-flag")).expect("checker");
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
    let tag_checker =
        UpdateChecker::with_endpoint(format!("{base}/prerelease-tag")).expect("checker");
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
    let rc2_checker = UpdateChecker::with_endpoint(format!("{base}/rc2")).expect("checker");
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
    let stable_checker =
        UpdateChecker::with_endpoint(format!("{base}/stable-1-0-0")).expect("checker");
    assert!(matches!(
        stable_checker
            .check_latest_release("1.0.0-rc.1")
            .await
            .expect("rc1 -> stable"),
        UpdateStatus::UpdateAvailable(info) if info.tag == "v1.0.0"
    ));
}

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
                            }
                        ]
                    }))
                }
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
                            }
                        ]
                    }))
                }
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
                            }
                        ]
                    }))
                }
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
                            }
                        ]
                    }))
                }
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
