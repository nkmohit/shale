use super::*;

// ---------------------------------------------------------------------------
// 6. Detached minisign signature over SHA256SUMS.txt (issue 418)
// ---------------------------------------------------------------------------

const TAG: &str = "v0.4.0";

fn linux_asset() -> String {
    format!("shale-0.4.0-{TARGET_LINUX_X86_64}.tar.gz")
}

fn manifest(contents: &[u8]) -> String {
    format!("{}  {}\n", sha256_hex(contents), linux_asset())
}

/// Serves release `tag` with a platform archive, and with `sums` and
/// `signature` as release assets when they are present.
async fn spawn_release(tag: &str, sums: Option<String>, signature: Option<String>) -> String {
    spawn_release_with_asset(tag, &linux_asset(), sums, signature).await
}

async fn spawn_release_with_asset(
    tag: &str,
    asset: &str,
    sums: Option<String>,
    signature: Option<String>,
) -> String {
    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_srv = Arc::clone(&base_holder);
    let tag = tag.to_owned();
    let mut names = vec![asset.to_owned()];
    let mut app = Router::new();
    for (name, body) in [
        ("SHA256SUMS.txt", sums),
        ("SHA256SUMS.txt.minisig", signature),
    ] {
        if let Some(body) = body {
            names.push(name.to_owned());
            app = app.route(&format!("/dl/{name}"), get(move || async move { body }));
        }
    }
    let app = app.route(
        "/releases/latest",
        get(move || async move {
            let base = base_srv.lock().await.clone();
            let assets: Vec<_> = names
                .iter()
                .map(|name| json!({ "name": name, "browser_download_url": format!("{base}/dl/{name}") }))
                .collect();
            axum::Json(json!({
                "tag_name": tag,
                "html_url": format!("{base}/releases/tag/{tag}"),
                "assets": assets
            }))
        }),
    );
    let base = spawn_mock(app).await;
    *base_holder.lock().await = base.clone();
    format!("{base}/releases/latest")
}

async fn check(endpoint: String, public_key: &str) -> Result<UpdateStatus, UpdateError> {
    UpdateChecker::with_endpoint(endpoint)
        .expect("checker")
        .with_release_public_key(public_key)
        .expect("release key")
        .with_target(TARGET_LINUX_X86_64)
        .check_latest_release("0.1.0")
        .await
}

/// The newer version must be named, but nothing downloadable may be reported.
fn assert_unverified(
    result: Result<UpdateStatus, UpdateError>,
    expected_tag: &str,
    expected_reason: &str,
) {
    let err = result.expect_err("an unauthenticated release must not be offered");
    let message = err.to_string();
    assert!(
        message.contains(&format!("Shale {expected_tag} is newer"))
            && message.contains("could not be verified"),
        "the user must learn that {expected_tag} exists, got `{message}`"
    );
    assert!(
        !message.contains("://"),
        "an unverified release must not be linked, got `{message}`"
    );
    match err {
        UpdateError::UnverifiedRelease { reason, .. } => assert!(
            reason.contains(expected_reason),
            "expected reason containing `{expected_reason}`, got `{reason}`"
        ),
        other => panic!("expected UnverifiedRelease, got {other:?}"),
    }
}

#[tokio::test]
async fn updater_accepts_a_manifest_signed_by_the_release_key() {
    let signer = ReleaseSigner::new();
    let sums = manifest(b"genuine");
    let signature = signer.sign(&sums, TAG);
    let endpoint = spawn_release(TAG, Some(sums), Some(signature)).await;

    let status = check(endpoint, &signer.public_key()).await.expect("signed");
    let UpdateStatus::UpdateAvailable(info) = status else {
        panic!("expected UpdateAvailable");
    };
    assert_eq!(info.expected_sha256, Some(sha256_hex(b"genuine")));
}

#[tokio::test]
async fn updater_rejects_missing_manifests_and_missing_signatures() {
    let signer = ReleaseSigner::new();
    let public_key = signer.public_key();

    let unsigned = spawn_release(TAG, Some(manifest(b"genuine")), None).await;
    assert_unverified(
        check(unsigned, &public_key).await,
        TAG,
        "release has no `SHA256SUMS.txt.minisig`",
    );

    // Removing both files must not downgrade to an unverified release either.
    let bare = spawn_release(TAG, None, None).await;
    assert_unverified(check(bare, &public_key).await, TAG, "no SHA256SUMS.txt");
}

/// A file name that matches no platform must not turn a release without a
/// signed manifest into a normal update.
#[tokio::test]
async fn updater_rejects_unsigned_releases_whose_files_match_no_platform() {
    let public_key = ReleaseSigner::new().public_key();
    for asset in [
        "Shale-9.9.9-linux.AppImage".to_owned(),
        format!("shale-9.9.9-{TARGET_LINUX_X86_64}.AppImage.zsync"),
    ] {
        let no_manifest = spawn_release_with_asset("v9.9.9", &asset, None, None).await;
        assert_unverified(
            check(no_manifest, &public_key).await,
            "v9.9.9",
            "no SHA256SUMS.txt",
        );

        let sums = format!("{}  {asset}\n", sha256_hex(b"malicious"));
        let no_signature = spawn_release_with_asset("v9.9.9", &asset, Some(sums), None).await;
        assert_unverified(
            check(no_signature, &public_key).await,
            "v9.9.9",
            "release has no `SHA256SUMS.txt.minisig`",
        );
    }
}

#[tokio::test]
async fn updater_rejects_tampered_manifests_and_signatures() {
    let signer = ReleaseSigner::new();
    let public_key = signer.public_key();
    let genuine = manifest(b"genuine");
    let signature = signer.sign(&genuine, TAG);

    let swapped_digest =
        spawn_release(TAG, Some(manifest(b"malicious")), Some(signature.clone())).await;
    assert_unverified(
        check(swapped_digest, &public_key).await,
        TAG,
        "bad signature",
    );

    // An attacker can sign with their own key, but not with the pinned one.
    let attacker = ReleaseSigner::new();
    let resigned = manifest(b"malicious");
    let attacker_signature = attacker.sign(&resigned, TAG);
    let foreign_key = spawn_release(TAG, Some(resigned), Some(attacker_signature)).await;
    assert_unverified(check(foreign_key, &public_key).await, TAG, "bad signature");

    let garbage = spawn_release(TAG, Some(genuine), Some("not a signature".to_owned())).await;
    assert_unverified(check(garbage, &public_key).await, TAG, "bad signature");
}

#[tokio::test]
async fn updater_rejects_a_manifest_replayed_from_another_release() {
    let signer = ReleaseSigner::new();
    let public_key = signer.public_key();
    let sums = manifest(b"old and vulnerable");
    let old_signature = signer.sign(&sums, TAG);

    let replayed = spawn_release("v9.9.9", Some(sums.clone()), Some(old_signature.clone())).await;
    assert_unverified(
        check(replayed, &public_key).await,
        "v9.9.9",
        "not made for release",
    );

    // The tag lives in the trusted comment, which the signature also covers.
    let forged_comment = old_signature.replace(TAG, "v9.9.9");
    assert_ne!(forged_comment, old_signature);
    let forged = spawn_release("v9.9.9", Some(sums), Some(forged_comment)).await;
    assert_unverified(check(forged, &public_key).await, "v9.9.9", "bad signature");
}

#[tokio::test]
async fn updater_without_a_matching_pinned_key_never_reports_a_digest() {
    // Uses the compiled-in key (or none), which cannot match a throwaway one.
    let signer = ReleaseSigner::new();
    let sums = manifest(b"genuine");
    let signature = signer.sign(&sums, TAG);
    let endpoint = spawn_release(TAG, Some(sums), Some(signature)).await;
    let result = UpdateChecker::with_endpoint(endpoint)
        .expect("checker")
        .with_target(TARGET_LINUX_X86_64)
        .check_latest_release("0.1.0")
        .await;
    assert_unverified(result, TAG, "");

    assert!(matches!(
        UpdateChecker::new()
            .expect("checker")
            .with_release_public_key("not-a-key"),
        Err(UpdateError::UntrustedManifest(_))
    ));
}
