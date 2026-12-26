//! Signed checksum manifest, SBOM, build provenance, and the WiX pin
//! (issues 418 and 539).

use super::*;

/// Runs `checksums-plan` against a key file with the given contents.
fn checksums_plan(key_file: &str, secrets_exposed: &str, event: &str) -> Output {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("release-signing.pub");
    fs::write(&path, key_file).expect("write key file");
    let path = path.to_string_lossy().replace('\\', "/");
    run(
        &["checksums-plan"],
        &[
            ("GITHUB_EVENT_NAME", event),
            ("MINISIGN_SECRETS_EXPOSED", secrets_exposed),
            ("RELEASE_PUBLIC_KEY_FILE", &path),
        ],
    )
}

const PINNED: &str = "untrusted comment: minisign public key\r\nRWQexample\r\n";
const UNPINNED: &str = "untrusted comment: none pinned yet\r\n\r\n";

#[test]
fn tag_push_requires_a_pinned_public_key() {
    let ready = checksums_plan(PINNED, "false", "push");
    assert_ok(&ready);
    assert_eq!(stdout(&ready), "signing=yes\n");

    let no_public_key = checksums_plan(UNPINNED, "false", "push");
    assert_failed(&no_public_key);
    assert!(stderr(&no_public_key).contains("release-signing.pub"));
}

#[test]
fn tag_push_fails_when_the_signing_secrets_are_readable_outside_the_environment() {
    let exposed = checksums_plan(PINNED, "true", "push");
    assert_failed(&exposed);
    assert!(stderr(&exposed).contains("only in the release environment"));
}

#[test]
fn workflow_dispatch_does_not_require_the_checksum_signing_key() {
    let output = checksums_plan(UNPINNED, "false", "workflow_dispatch");
    assert_ok(&output);
    assert_eq!(stdout(&output), "signing=no\n");
}

#[test]
fn only_the_publish_job_can_read_the_signing_secrets() {
    let workflow = jobs_section(RELEASE_WORKFLOW);
    let publish = job_block(RELEASE_WORKFLOW, "publish");
    // Matching the whole line also proves that no other job enters the environment.
    for line in [
        "    environment: release",
        "          MINISIGN_SECRET_KEY: ${{ secrets.MINISIGN_SECRET_KEY }}",
        "          MINISIGN_PASSWORD: ${{ secrets.MINISIGN_PASSWORD }}",
    ] {
        let count = |text: &str| text.lines().filter(|found| *found == line).count();
        assert_eq!(count(&publish), 1, "publish job must contain `{line}` once");
        assert_eq!(count(&workflow), 1, "only publish may contain `{line}`");
    }
    assert_eq!(workflow.matches("environment:").count(), 1);
    // The early guard learns whether the secrets leak out of the environment,
    // and nothing else.
    let exposed = "${{ secrets.MINISIGN_SECRET_KEY != '' || secrets.MINISIGN_PASSWORD != '' }}";
    assert!(job_block(RELEASE_WORKFLOW, "verify-tag-version").contains(exposed));
    assert_eq!(workflow.matches("secrets.MINISIGN_").count(), 4);
}

#[test]
fn signing_script_fails_without_the_environment_secrets() {
    let mut command = Command::new(resolve_bash_program());
    command
        .arg(repo_root().join("packaging/scripts/sign_checksums.sh"))
        .args(["SHA256SUMS.txt", "v0.0.0"]);
    for name in SECRET_NAMES {
        command.env_remove(name);
    }
    let output = command.output().expect("run sign_checksums.sh");
    assert_failed(&output);
    assert!(stderr(&output).contains("add it to the release environment"));
}

#[test]
fn checksum_signing_plan_runs_before_any_build() {
    let version = job_block(RELEASE_WORKFLOW, "verify-tag-version");
    assert!(version.contains("release_guards.sh checksums-plan"));
}

#[test]
fn publish_signs_the_manifest_then_attests_every_asset_before_releasing() {
    let publish = job_block(RELEASE_WORKFLOW, "publish");
    let position = |needle: &str| {
        publish
            .find(needle)
            .unwrap_or_else(|| panic!("publish job is missing `{needle}`"))
    };
    let checksums = position("mv \"${RUNNER_TEMP}/SHA256SUMS.txt\" release-assets/SHA256SUMS.txt");
    let sign = position("sign_checksums.sh release-assets/SHA256SUMS.txt");
    let render = position("render_manifests.py");
    let attest = position("actions/attest-build-provenance@");
    let release = position("softprops/action-gh-release@");
    // The rendered manifests are published too, so they must be in the signed list.
    assert!(render < checksums && checksums < sign && sign < attest && attest < release);

    assert!(publish.contains("id-token: write"));
    assert!(publish.contains("attestations: write"));
    assert!(publish.contains("subject-path: release-assets/*"));
}

#[test]
fn signing_script_uses_the_trusted_comment_and_key_that_the_updater_checks() {
    let script = read_repo_normalized("packaging/scripts/sign_checksums.sh");
    let comment = shale_providers::release_trusted_comment("${TAG}");
    assert!(script.contains(&format!("TRUSTED_COMMENT=\"{comment}\"")));
    assert!(script.contains("crates/shale-providers/release-signing.pub"));
}

#[test]
fn msi_is_built_with_an_exact_hash_checked_wix_version() {
    let windows = job_block(RELEASE_WORKFLOW, "build-windows");
    assert!(windows.contains("install-pinned-wix.ps1"));
    assert!(windows.contains("& $wix build packaging/windows/shale.wxs"));
    assert!(
        !windows.contains("dotnet tool"),
        "WiX must only be installed by the pinned installer script"
    );

    let installer = read_repo_normalized("packaging/scripts/install-pinned-wix.ps1");
    let pin = |name: &str| {
        installer
            .lines()
            .find_map(|line| line.strip_prefix(&format!("${name} = \"")))
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or_else(|| panic!("missing ${name} pin"))
            .to_owned()
    };
    let version = pin("version");
    assert!(
        version.split('.').count() == 3
            && version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())),
        "WiX must be pinned to an exact version, got {version}"
    );
    let digest = pin("sha512");
    assert!(digest.len() == 128 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
    let util_digest = pin("utilExtSha512");
    assert!(util_digest.len() == 128 && util_digest.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(
        windows.contains(r#"-ext "$utilExt""#),
        "build-windows must pass the pinned WixToolset.Util.wixext.dll via -ext"
    );
    let verify = installer.find("Get-FileHash").expect("hash check");
    let util_start = installer.find("$utilPackage = ").expect("util package");
    let verify_util = installer[util_start..]
        .find("Get-FileHash -LiteralPath $utilPackage -Algorithm SHA512")
        .map(|offset| util_start + offset)
        .expect("util hash check");
    let verify_util_digest = installer[verify_util..]
        .find("$utilExtSha512")
        .map(|offset| verify_util + offset)
        .expect("util digest comparison");
    let extract = installer.find("ExtractToDirectory").expect("extract util");
    let install = installer.find("dotnet tool install").expect("install");
    assert!(
        verify_util < verify_util_digest && verify_util_digest < extract,
        "util extension must be verified before extraction"
    );
    assert!(verify < install, "the package must be verified before use");
}

#[test]
fn sbom_records_the_wix_version_and_hides_the_checkout_path() {
    let sbom_job = job_block(RELEASE_WORKFLOW, "sbom");
    assert!(sbom_job.contains("cargo cyclonedx"));
    assert!(sbom_job.contains("needs.build-windows.outputs.wix_version"));
    // The publish job only collects artifacts named `release-*`.
    assert!(sbom_job.contains("name: release-sbom"));

    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("raw.json");
    let output = dir.path().join("sbom.json");
    fs::write(
        &input,
        r#"{"bomFormat":"CycloneDX","metadata":{},"components":[{"bom-ref":"path+file:///ci/work/crates/shale-core#0.1.0"}]}"#,
    )
    .expect("write raw SBOM");
    let result = Command::new(resolve_python_program())
        .arg(repo_root().join("packaging/scripts/finalize_sbom.py"))
        .arg("--input")
        .arg(&input)
        .arg("--output")
        .arg(&output)
        .args(["--source-root", "/ci/work", "--wix-version", "5.0.2+abc"])
        .output()
        .expect("run finalize_sbom.py");
    assert_ok(&result);
    let bom: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&output).expect("read SBOM")).expect("JSON");
    assert_eq!(
        bom["components"][0]["bom-ref"],
        "path+file:///shale/crates/shale-core#0.1.0"
    );
    assert_eq!(
        bom["metadata"]["properties"][0],
        serde_json::json!({ "name": "shale:build:wix:version", "value": "5.0.2+abc" })
    );
}
