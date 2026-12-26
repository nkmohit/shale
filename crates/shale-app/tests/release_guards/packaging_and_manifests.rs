use super::*;

#[test]
fn shale_wxs_allows_same_version_upgrades_and_matches_winget_upgrade_code() {
    let wxs = read_repo_normalized("packaging/windows/shale.wxs");
    let major_upgrade_start = wxs
        .find("<MajorUpgrade")
        .expect("shale.wxs missing <MajorUpgrade");
    let major_upgrade_end = wxs[major_upgrade_start..]
        .find("/>")
        .expect("shale.wxs <MajorUpgrade not closed");
    let major_upgrade = &wxs[major_upgrade_start..major_upgrade_start + major_upgrade_end];
    assert!(
        major_upgrade.contains(r#"AllowSameVersionUpgrades="yes""#),
        "shale.wxs <MajorUpgrade> must set AllowSameVersionUpgrades=\"yes\":\n{major_upgrade}"
    );
    assert!(
        major_upgrade.contains("DowngradeErrorMessage="),
        "shale.wxs <MajorUpgrade> must keep DowngradeErrorMessage:\n{major_upgrade}"
    );

    let upgrade_code_marker = r#"UpgradeCode=""#;
    let code_start = wxs
        .find(upgrade_code_marker)
        .expect("shale.wxs missing UpgradeCode")
        + upgrade_code_marker.len();
    let code_end = wxs[code_start..]
        .find('"')
        .expect("shale.wxs UpgradeCode missing closing quote");
    let upgrade_code = &wxs[code_start..code_start + code_end];

    let installer_yaml =
        read_repo_normalized("packaging/windows/winget/Shale.Shale.installer.yaml");
    assert_eq!(
        extract_yaml_scalar(&installer_yaml, "UpgradeCode"),
        format!("{{{upgrade_code}}}"),
        "WinGet installer manifest UpgradeCode must match shale.wxs"
    );
    assert_eq!(extract_yaml_scalar(&installer_yaml, "DisplayName"), "Shale");
    assert_eq!(
        extract_yaml_scalar(&installer_yaml, "Publisher"),
        "Shale Contributors"
    );
}

#[test]
fn windows_release_workflow_maps_msi_version_via_release_guard() {
    let windows = job_block(RELEASE_WORKFLOW, "build-windows");
    assert!(
        windows.contains("release_guards.sh msi-version"),
        "build-windows must derive MSI_VERSION via release_guards.sh msi-version"
    );
    assert!(
        !windows.contains(r#"MSI_VERSION="${VERSION%%-*}""#),
        "build-windows must not drop prerelease suffix when computing MSI_VERSION"
    );
}

#[test]
fn msi_version_mapping_preserves_distinct_ordered_prerelease_and_final_versions() {
    let ordered_semvers = [
        "0.2.0-dev",
        "0.2.0-dev.1",
        "0.2.0-nightly.1",
        "0.2.0-alpha.1",
        "0.2.0-alpha.2",
        "0.2.0-beta.1",
        "0.2.0-rc.1",
        "0.2.0-rc.2",
        "0.2.0",
        "0.2.1-dev",
        "0.2.1-rc.1",
        "0.2.1",
    ];

    let mapped: Vec<(String, (u16, u16, u16, u16))> = ordered_semvers
        .iter()
        .map(|semver| {
            let msi = msi_version_via_guard(semver);
            let quad = parse_msi_quad(&msi);
            (msi, quad)
        })
        .collect();

    for pair in mapped.windows(2) {
        assert!(
            pair[0].1 < pair[1].1,
            "expected strict MSI ordering: {} ({:?}) < {} ({:?})",
            pair[0].0,
            pair[0].1,
            pair[1].0,
            pair[1].1
        );
    }

    let rc1 = msi_version_via_guard("0.2.0-rc.1");
    let final_v = msi_version_via_guard("0.2.0");
    assert_ne!(rc1, final_v, "RC and final MSI versions must never collide");
    assert_eq!(parse_msi_quad(&final_v), (0, 2, 0, 65535));

    let custom = msi_version_via_guard("0.2.0-preview.7");
    let custom_quad = parse_msi_quad(&custom);
    assert_eq!((custom_quad.0, custom_quad.1, custom_quad.2), (0, 2, 0));
    assert!(
        custom_quad.3 < 65535,
        "custom prerelease revision must be strictly less than final: {custom}"
    );
    assert_eq!(
        custom,
        msi_version_via_guard("0.2.0-preview.7"),
        "custom prerelease mapping must be deterministic"
    );

    for invalid in [
        "0.2",
        "256.0.0",
        "0.256.0",
        "0.0.65536",
        "0.2.0-",
        "0.2.0-rc..1",
        "not-a-version",
    ] {
        let output = run(&["msi-version", invalid], &[]);
        assert_failed(&output);
    }
}

#[test]
fn winget_templates_are_multifile_and_synced_with_workspace_version() {
    assert!(
        !repo_root().join("packaging/windows/winget.yaml").exists(),
        "legacy singleton packaging/windows/winget.yaml must be removed"
    );

    let ws_version = manifest_workspace_version();
    let expected_msi_version = msi_version_via_guard(&ws_version);

    let version_yaml = read_repo_normalized("packaging/windows/winget/Shale.Shale.yaml");
    let locale_yaml =
        read_repo_normalized("packaging/windows/winget/Shale.Shale.locale.en-US.yaml");
    let installer_yaml =
        read_repo_normalized("packaging/windows/winget/Shale.Shale.installer.yaml");

    for (label, content, expected_type, expected_schema) in [
        (
            "Shale.Shale.yaml",
            &version_yaml,
            "version",
            "https://aka.ms/winget-manifest.version.1.6.0.schema.json",
        ),
        (
            "Shale.Shale.locale.en-US.yaml",
            &locale_yaml,
            "defaultLocale",
            "https://aka.ms/winget-manifest.defaultLocale.1.6.0.schema.json",
        ),
        (
            "Shale.Shale.installer.yaml",
            &installer_yaml,
            "installer",
            "https://aka.ms/winget-manifest.installer.1.6.0.schema.json",
        ),
    ] {
        assert!(
            !content.contains("ManifestType: singleton"),
            "{label} must not be a singleton manifest"
        );
        assert!(
            content.contains(expected_schema),
            "{label} missing expected schema {expected_schema}"
        );
        assert_eq!(
            extract_yaml_scalar(content, "PackageIdentifier"),
            "Shale.Shale",
            "{label} PackageIdentifier mismatch"
        );
        assert_eq!(
            extract_yaml_scalar(content, "PackageVersion"),
            ws_version,
            "{label} PackageVersion must match workspace Cargo.toml version"
        );
        assert_eq!(
            extract_yaml_scalar(content, "ManifestType"),
            expected_type,
            "{label} ManifestType mismatch"
        );
        assert_eq!(
            extract_yaml_scalar(content, "ManifestVersion"),
            "1.6.0",
            "{label} ManifestVersion mismatch"
        );
    }

    assert_eq!(extract_yaml_scalar(&version_yaml, "DefaultLocale"), "en-US");
    assert_eq!(extract_yaml_scalar(&locale_yaml, "PackageLocale"), "en-US");
    assert_eq!(
        extract_yaml_scalar(&locale_yaml, "ReleaseNotesUrl"),
        format!("https://github.com/nkmohit/shale/releases/tag/v{ws_version}")
    );
    assert!(
        installer_yaml.contains(&format!(
            "https://github.com/nkmohit/shale/releases/download/v{ws_version}/shale-{ws_version}-x86_64-pc-windows-msvc.zip"
        )),
        "installer template zip URL out of sync with workspace version"
    );
    assert!(
        installer_yaml.contains(&format!(
            "https://github.com/nkmohit/shale/releases/download/v{ws_version}/shale-{ws_version}-x86_64.msi"
        )),
        "installer template MSI URL out of sync with workspace version"
    );
    assert_eq!(
        extract_yaml_scalar(&installer_yaml, "DisplayVersion"),
        expected_msi_version,
        "installer template DisplayVersion must match mapped MSI version for workspace version"
    );
}

#[test]
fn render_manifests_generates_multifile_winget_synced_for_prerelease_and_final() {
    let python = resolve_python_program();
    let arm_sha = "1111111111111111111111111111111111111111111111111111111111111111";
    let intel_sha = "2222222222222222222222222222222222222222222222222222222222222222";
    let zip_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let msi_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let mut rendered_display_versions = Vec::new();
    for version in ["0.2.0-rc.1", "0.2.0"] {
        let dir = tempfile::tempdir().expect("create tempdir");
        let checksums_path = dir.path().join("SHA256SUMS.txt");
        let output_dir = dir.path().join("out");
        let sums = format!(
            "{arm_sha}  shale-{version}-aarch64-apple-darwin.dmg\n\
             {intel_sha}  shale-{version}-x86_64-apple-darwin.dmg\n\
             {zip_sha}  shale-{version}-x86_64-pc-windows-msvc.zip\n\
             {msi_sha}  shale-{version}-x86_64.msi\n"
        );
        fs::write(&checksums_path, sums).expect("write SHA256SUMS.txt");

        let output = Command::new(&python)
            .current_dir(repo_root())
            .arg("packaging/scripts/render_manifests.py")
            .args(["--version", version])
            .arg("--checksums")
            .arg(&checksums_path)
            .arg("--output-dir")
            .arg(&output_dir)
            .output()
            .expect("execute render_manifests.py");
        assert_ok(&output);

        assert!(
            !output_dir.join("winget.yaml").exists(),
            "render_manifests.py must not emit legacy singleton winget.yaml"
        );

        let homebrew = fs::read_to_string(output_dir.join("shale.rb"))
            .expect("read rendered shale.rb")
            .replace("\r\n", "\n");
        assert!(homebrew.contains(&format!(r#"version "{version}""#)));
        assert!(homebrew.contains(arm_sha));
        assert!(homebrew.contains(intel_sha));
        assert!(!homebrew.contains("REPLACE_WITH_"));

        let version_yaml = fs::read_to_string(output_dir.join("Shale.Shale.yaml"))
            .expect("read rendered Shale.Shale.yaml")
            .replace("\r\n", "\n");
        let locale_yaml = fs::read_to_string(output_dir.join("Shale.Shale.locale.en-US.yaml"))
            .expect("read rendered Shale.Shale.locale.en-US.yaml")
            .replace("\r\n", "\n");
        let installer_yaml = fs::read_to_string(output_dir.join("Shale.Shale.installer.yaml"))
            .expect("read rendered Shale.Shale.installer.yaml")
            .replace("\r\n", "\n");

        for content in [&version_yaml, &locale_yaml, &installer_yaml] {
            assert_eq!(extract_yaml_scalar(content, "PackageVersion"), version);
            assert!(!content.contains("REPLACE_WITH_"));
            assert!(!content.contains("ManifestType: singleton"));
        }

        assert_eq!(
            extract_yaml_scalar(&version_yaml, "ManifestType"),
            "version"
        );
        assert_eq!(
            extract_yaml_scalar(&locale_yaml, "ManifestType"),
            "defaultLocale"
        );
        assert_eq!(
            extract_yaml_scalar(&locale_yaml, "ReleaseNotesUrl"),
            format!("https://github.com/nkmohit/shale/releases/tag/v{version}")
        );
        assert_eq!(
            extract_yaml_scalar(&installer_yaml, "ManifestType"),
            "installer"
        );
        assert!(installer_yaml.contains(&format!(
            "https://github.com/nkmohit/shale/releases/download/v{version}/shale-{version}-x86_64-pc-windows-msvc.zip"
        )));
        assert!(installer_yaml.contains(&format!(
            "https://github.com/nkmohit/shale/releases/download/v{version}/shale-{version}-x86_64.msi"
        )));
        assert!(installer_yaml.contains(&zip_sha.to_ascii_uppercase()));
        assert!(installer_yaml.contains(&msi_sha.to_ascii_uppercase()));

        let expected_msi_version = msi_version_via_guard(version);
        let display_version = extract_yaml_scalar(&installer_yaml, "DisplayVersion");
        assert_eq!(
            display_version, expected_msi_version,
            "WinGet AppsAndFeaturesEntries.DisplayVersion must match MSI ProductVersion for {version}"
        );
        rendered_display_versions.push(display_version);
    }

    assert_ne!(
        rendered_display_versions[0], rendered_display_versions[1],
        "RC and final WinGet installer manifests must have distinct MSI DisplayVersions"
    );
}

#[test]
fn linux_release_builds_on_older_glibc_with_appstream_and_zsync() {
    let linux = job_block(RELEASE_WORKFLOW, "build-linux");

    // Both architectures must target Ubuntu 22.04 (glibc 2.35) rather than
    // ubuntu-latest (24.04 / glibc 2.39).
    assert!(
        linux
            .lines()
            .any(|line| line.trim() == "runs-on: ${{ matrix.runner }}"),
        "build-linux must run on the matrix runner:\n{linux}"
    );
    assert_eq!(
        matrix_values(&linux, "target"),
        ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]
    );
    assert_eq!(
        matrix_values(&linux, "runner"),
        ["ubuntu-22.04", "ubuntu-22.04-arm"],
        "build-linux must run on ubuntu-22.04 for older glibc compatibility"
    );
    assert!(
        !linux
            .lines()
            .any(|line| line.trim() == "runs-on: ubuntu-latest"),
        "build-linux must not run on ubuntu-latest:\n{linux}"
    );

    // Must install appstream, desktop-file-utils, and zsync so AppStream validation
    // and .zsync generation run in release builds.
    for pkg in ["appstream", "desktop-file-utils", "zsync"] {
        assert!(
            linux.lines().any(|line| {
                let token = line.trim().trim_end_matches('\\').trim();
                token == pkg
            }),
            "build-linux must install `{pkg}`:\n{linux}"
        );
    }

    // Must ship the reverse-DNS desktop entry and target-triple AppImage + .zsync.
    assert!(
        linux.contains("packaging/linux/dev.shale.app.desktop"),
        "build-linux must package dev.shale.app.desktop:\n{linux}"
    );
    assert!(
        !linux.contains("shale.desktop"),
        "build-linux must not reference legacy shale.desktop:\n{linux}"
    );
    assert!(
        linux.contains("shale-${VERSION}-${RUST_TARGET}.AppImage"),
        "build-linux must include the target triple in the AppImage filename:\n{linux}"
    );
    assert!(
        linux.contains(".zsync"),
        "build-linux must verify the generated .zsync file:\n{linux}"
    );
}

#[test]
fn appimage_script_embeds_update_info_and_enforces_appstream_validation() {
    let script = read_repo_normalized("packaging/linux/build-appimage.sh");

    assert!(
        !script.contains("--no-appstream"),
        "build-appimage.sh must not bypass AppStream validation with --no-appstream"
    );
    assert!(
        script.contains(
            "gh-releases-zsync|nkmohit|shale|latest|shale-*-${TARGET_TRIPLE}.AppImage.zsync"
        ),
        "build-appimage.sh must default to GitHub Releases zsync update information"
    );
    assert!(
        script.contains("-u \"${UPDATE_INFO}\""),
        "build-appimage.sh must pass -u update information to appimagetool"
    );
    assert!(
        script.contains("ZSYNC_PATH=\"${OUTPUT_ABS}.zsync\""),
        "build-appimage.sh must verify the generated .zsync file"
    );
    assert!(
        script.contains("appstreamcli validate --no-net"),
        "build-appimage.sh must run appstreamcli validate --no-net"
    );
    assert!(
        script.contains("appstreamcli validate-tree --no-net"),
        "build-appimage.sh must run appstreamcli validate-tree --no-net"
    );
    assert!(
        script.contains("dev.shale.app.desktop"),
        "build-appimage.sh must install dev.shale.app.desktop"
    );
    assert!(
        !script.contains("shale.desktop"),
        "build-appimage.sh must not reference legacy shale.desktop"
    );
}

#[test]
fn linux_desktop_and_appstream_metadata_ids_match_and_ci_validates_them() {
    let desktop_path = repo_root().join("packaging/linux/dev.shale.app.desktop");
    let legacy_desktop_path = repo_root().join("packaging/linux/shale.desktop");
    assert!(
        desktop_path.is_file(),
        "expected reverse-DNS desktop file at {}",
        desktop_path.display()
    );
    assert!(
        !legacy_desktop_path.exists(),
        "legacy desktop file {} should be removed in favor of dev.shale.app.desktop",
        legacy_desktop_path.display()
    );

    let metainfo = read_repo_normalized("packaging/linux/dev.shale.app.metainfo.xml");
    assert!(
        metainfo.contains("<id>dev.shale.app</id>"),
        "metainfo must declare <id>dev.shale.app</id>"
    );
    assert!(
        metainfo.contains("<launchable type=\"desktop-id\">dev.shale.app.desktop</launchable>"),
        "metainfo launchable desktop-id must match dev.shale.app.desktop"
    );
    assert!(
        !metainfo.contains(">shale.desktop<"),
        "metainfo must not launch legacy shale.desktop"
    );

    let ci = read_repo_normalized(".github/workflows/ci.yml");
    assert!(
        ci.contains("appstreamcli validate --no-net"),
        "CI must run appstreamcli validate --no-net on AppStream metadata"
    );
    assert!(
        ci.contains("desktop-file-validate packaging/linux/dev.shale.app.desktop"),
        "CI must validate packaging/linux/dev.shale.app.desktop"
    );
}

/// Values of `key` in the `matrix.include` entries of a job, in order.
fn matrix_values(job: &str, key: &str) -> Vec<String> {
    let steps = job.find("    steps:").expect("job has no steps");
    let prefix = format!("{key}: ");
    job[..steps]
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            let entry = trimmed.strip_prefix("- ").unwrap_or(trimmed);
            entry.strip_prefix(&prefix).map(str::to_owned)
        })
        .collect()
}

#[test]
fn windows_release_builds_x86_64_and_arm64_natively() {
    let windows = job_block(RELEASE_WORKFLOW, "build-windows");
    assert_eq!(
        matrix_values(&windows, "target"),
        ["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"]
    );
    assert_eq!(
        matrix_values(&windows, "runner"),
        ["windows-latest", "windows-11-arm"]
    );
    assert_eq!(matrix_values(&windows, "wix_arch"), ["x64", "arm64"]);
}

#[test]
fn linux_packages_are_built_and_smoke_tested_before_upload() {
    let linux = job_block(RELEASE_WORKFLOW, "build-linux");
    let position = |needle: &str| {
        linux
            .find(needle)
            .unwrap_or_else(|| panic!("build-linux must contain `{needle}`"))
    };
    let build = position("packaging/linux/build-packages.sh");
    let smoke = position("packaging/linux/smoke-packages.sh");
    let upload = position("actions/upload-artifact@");
    assert!(build < smoke && smoke < upload);
    for tool in ["cargo-deb", "cargo-generate-rpm"] {
        assert!(
            linux.lines().any(|line| line
                .trim()
                .starts_with(&format!("cargo install --locked {tool} --version "))),
            "build-linux must install a pinned {tool}"
        );
    }

    let smoke_script = read_repo_normalized("packaging/linux/smoke-packages.sh");
    for format in ["deb", "rpm", "flatpak"] {
        assert!(
            smoke_script
                .lines()
                .any(|line| line.starts_with("smoke ") && line.contains(&format!(" {format} "))),
            "smoke-packages.sh must install the {format} package"
        );
    }
}

#[test]
fn flatpak_manifest_reuses_metainfo_and_requests_the_secret_service() {
    let manifest = read_repo_normalized("packaging/linux/flatpak/dev.shale.app.yml");
    assert_eq!(extract_yaml_scalar(&manifest, "id"), "dev.shale.app");
    assert!(manifest.contains("- --talk-name=org.freedesktop.secrets\n"));
    assert!(manifest.contains("usr/share/metainfo/dev.shale.app.metainfo.xml"));

    // The workflow must install the runtime that the manifest names.
    let runtime_version = extract_yaml_scalar(&manifest, "runtime-version");
    let linux = job_block(RELEASE_WORKFLOW, "build-linux");
    for runtime in ["org.freedesktop.Platform", "org.freedesktop.Sdk"] {
        assert!(linux.contains(&format!("{runtime}//{runtime_version}")));
    }
}

#[test]
fn deb_and_rpm_install_the_same_files() {
    let manifest = read_repo_normalized("crates/shale-app/Cargo.toml");
    let installed = |table: &str| -> Vec<String> {
        let start = manifest
            .find(&format!("[{table}]"))
            .unwrap_or_else(|| panic!("missing [{table}]"));
        let assets = &manifest[start..];
        let assets = &assets[assets.find("assets = [").expect("missing assets")..];
        assets
            .lines()
            .skip(1)
            .take_while(|line| *line != "]")
            .map(|line| {
                let source = line.split('"').nth(1).expect("quoted source path");
                let (_, staged) = source
                    .split_once("target/linux-package/")
                    .expect("source must come from the staged tree");
                staged.to_owned()
            })
            .collect()
    };
    let deb = installed("package.metadata.deb");
    assert_eq!(deb, installed("package.metadata.generate-rpm"));
    assert!(
        deb.iter()
            .any(|path| path == "usr/share/shale/package-format")
    );
}

/// Shale starts these programs for voice on Linux. A package must bring in each of them, and the
/// Flatpak, which cannot, must say so.
#[test]
fn linux_packages_recommend_the_programs_that_voice_starts() {
    let backend = read_repo_normalized("crates/shale-app/src/voice/linux.rs");
    let manifest = read_repo_normalized("crates/shale-app/Cargo.toml");
    let deb = manifest
        .lines()
        .find(|line| line.starts_with("recommends = "))
        .expect("deb recommendations");
    let (_, rpm) = manifest
        .split_once("[package.metadata.generate-rpm.recommends]")
        .expect("rpm recommendations");
    for (program, deb_package) in [
        ("parecord", "pulseaudio-utils"),
        ("paplay", "pulseaudio-utils"),
        ("spd-say", "speech-dispatcher"),
    ] {
        assert!(backend.contains(&format!("\"{program}\"")), "{program}");
        assert!(deb.contains(deb_package), "{deb_package}");
        assert!(
            rpm.contains(&format!("\"/usr/bin/{program}\" = \"*\"")),
            "{program}"
        );
    }
    // The fallbacks, for a system with ALSA only.
    assert!(backend.contains("\"arecord\"") && backend.contains("\"aplay\""));
    assert!(deb.contains("pulseaudio-utils | alsa-utils"));

    let flatpak = read_repo_normalized("packaging/linux/flatpak/dev.shale.app.yml");
    assert!(!flatpak.contains("- --socket=pulseaudio"));
    assert!(read_repo_normalized("docs/VOICE.md").contains("not available in the Flatpak"));
}

/// The MSI and the ZIP hold only `shale.exe`, so it must not need the Visual C++ Redistributable.
#[test]
fn windows_release_links_the_c_runtime_statically() {
    let windows = job_block(RELEASE_WORKFLOW, "build-windows");
    assert!(windows.contains("RUSTFLAGS: \"-C target-feature=+crt-static\""));
    assert!(windows.contains("(vcruntime|msvcp)140"));
}

#[test]
fn publish_requires_every_artifact_before_writing_checksums() {
    let publish = job_block(RELEASE_WORKFLOW, "publish");
    let verify = publish
        .find("release_guards.sh verify-artifacts")
        .expect("publish must verify the artifact set");
    let checksums = publish
        .find("sha256sum -- *")
        .expect("publish must write SHA256SUMS.txt");
    assert!(verify < checksums);

    let version = "0.2.0-rc.1";
    let mut names = Vec::new();
    for arch in ["aarch64", "x86_64"] {
        for suffix in [
            "-apple-darwin.app.tar.gz",
            "-apple-darwin.dmg",
            "-unknown-linux-gnu.tar.gz",
            "-unknown-linux-gnu.AppImage",
            "-unknown-linux-gnu.AppImage.zsync",
            "-unknown-linux-gnu.deb",
            "-unknown-linux-gnu.rpm",
            "-unknown-linux-gnu.flatpak",
            "-pc-windows-msvc.zip",
            ".msi",
        ] {
            names.push(format!("shale-{version}-{arch}{suffix}"));
        }
    }
    names.push(format!("shale-{version}-sbom.cdx.json"));
    let dir = tempfile::tempdir().expect("create tempdir");
    for name in &names {
        fs::write(dir.path().join(name), "x").expect("write artifact");
    }
    let directory = dir.path().to_str().expect("UTF-8 tempdir");
    assert_ok(&run(&["verify-artifacts", version, directory], &[]));

    for name in &names {
        let path = dir.path().join(name);
        fs::write(&path, "").expect("truncate artifact");
        let output = run(&["verify-artifacts", version, directory], &[]);
        assert_failed(&output);
        assert!(stderr(&output).contains(name.as_str()), "{name}");
        fs::write(&path, "x").expect("restore artifact");
    }
}

#[test]
fn linux_desktop_entry_matches_window_app_id() {
    // Shells look up `<app id>.desktop` on Wayland and compare `StartupWMClass` with
    // `WM_CLASS` on X11, so both must equal the id Shale puts on its windows.
    let desktop_path = format!("packaging/linux/{}.desktop", shale_app::APP_ID);
    assert!(
        repo_root().join(&desktop_path).is_file(),
        "expected a desktop entry named after the application id at {desktop_path}"
    );

    let desktop = read_repo_normalized(&desktop_path);
    let startup_wm_class = desktop
        .lines()
        .find_map(|line| line.strip_prefix("StartupWMClass="));
    assert_eq!(startup_wm_class, Some(shale_app::APP_ID));
}

#[test]
fn windows_start_menu_shortcut_matches_process_app_id() {
    // `set_app_identity` gives the Windows process an explicit AppUserModelID. The
    // shortcut must declare the same one or the taskbar treats them as two apps.
    let wxs = read_repo_normalized("packaging/windows/shale.wxs");
    let shortcut_property = format!(
        r#"<ShortcutProperty Key="System.AppUserModel.ID" Value="{}" />"#,
        shale_app::APP_ID
    );
    assert!(
        wxs.contains(&shortcut_property),
        "shale.wxs Start menu shortcut must declare {shortcut_property}"
    );
}

#[test]
fn homebrew_cask_quits_running_app_on_upgrade_and_uninstall() {
    let cask = read_repo_normalized("packaging/homebrew/shale.rb");
    let expected = format!(r#"uninstall quit: "{}""#, shale_app::APP_ID);
    assert!(
        cask.contains(&expected),
        "packaging/homebrew/shale.rb must contain {expected}:\n{cask}"
    );
}

#[test]
fn windows_msi_closes_running_app_and_configures_restart_manager() {
    let wxs = read_repo_normalized("packaging/windows/shale.wxs");
    assert!(
        wxs.contains(r#"xmlns:util="http://wixtoolset.org/schemas/v4/wxs/util""#),
        "shale.wxs must declare the WiX Util XML namespace:\n{wxs}"
    );
    let close_start = wxs
        .find("<util:CloseApplication")
        .expect("shale.wxs missing <util:CloseApplication");
    let close_end = wxs[close_start..]
        .find("/>")
        .expect("shale.wxs <util:CloseApplication not closed");
    let close = &wxs[close_start..close_start + close_end];
    for required in [
        r#"Target="shale.exe""#,
        r#"CloseMessage="yes""#,
        r#"EndSessionMessage="yes""#,
        r#"RebootPrompt="no""#,
    ] {
        assert!(
            close.contains(required),
            "shale.wxs <util:CloseApplication> must set {required}:\n{close}"
        );
    }
    assert!(
        wxs.contains(r#"<Property Id="MSIRMSHUTDOWN" Value="0" />"#),
        "shale.wxs must configure graceful Restart Manager shutdown"
    );
    assert!(
        wxs.contains(r#"<Property Id="MSIDISABLERMRESTART" Value="0" />"#),
        "shale.wxs must configure MSIDISABLERMRESTART=0"
    );
}

#[test]
fn macos_info_plist_registers_shale_url_scheme_and_alternate_document_types() {
    let python = resolve_python_program();
    let script = r#"
import plistlib, sys
with open(sys.argv[1], "rb") as f:
    data = plistlib.load(f)
url_types = data.get("CFBundleURLTypes", [])
assert any(
    "shale" in entry.get("CFBundleURLSchemes", [])
    and entry.get("CFBundleURLName") == "dev.shale.app"
    for entry in url_types
), f"missing shale URL scheme: {url_types}"
doc_types = data.get("CFBundleDocumentTypes", [])
for uti, exts in [
    ("public.json", {"json", "jsonl"}),
    ("net.daringfireball.markdown", {"md", "markdown"}),
]:
    matches = [
        d for d in doc_types
        if uti in d.get("LSItemContentTypes", [])
    ]
    assert len(matches) == 1, f"expected one doc type for {uti}: {doc_types}"
    doc = matches[0]
    assert doc.get("LSHandlerRank") == "Alternate", f"{uti} must be Alternate: {doc}"
    assert doc.get("CFBundleTypeRole") == "Viewer", f"{uti} must be Viewer: {doc}"
    assert exts.issubset(set(doc.get("CFBundleTypeExtensions", []))), f"{uti} missing exts: {doc}"
"#;
    let output = Command::new(&python)
        .args(["-c", script])
        .arg(repo_root().join("packaging/macos/Info.plist"))
        .output()
        .expect("validate Info.plist with plistlib");
    assert_ok(&output);
}

#[test]
fn linux_desktop_entry_registers_url_scheme_and_document_mime_types() {
    let desktop = read_repo_normalized("packaging/linux/dev.shale.app.desktop");
    assert!(
        desktop.lines().any(|line| line == "Exec=shale %U"),
        "desktop entry must pass %U to shale:\n{desktop}"
    );
    let mime = desktop
        .lines()
        .find_map(|line| line.strip_prefix("MimeType="))
        .expect("desktop entry missing MimeType=");
    assert!(
        mime.ends_with(';'),
        "desktop entry MimeType= must end with `;`: {mime}"
    );
    let types: Vec<&str> = mime.split(';').filter(|s| !s.is_empty()).collect();
    for expected in [
        "x-scheme-handler/shale",
        "application/json",
        "text/markdown",
    ] {
        assert!(
            types.contains(&expected),
            "desktop entry MimeType= missing `{expected}`: {mime}"
        );
    }
}

#[test]
fn windows_wix_registers_per_user_shale_protocol_and_open_with_progids() {
    let wxs = read_repo_normalized("packaging/windows/shale.wxs");
    let python = resolve_python_program();
    let xml_check = Command::new(&python)
        .args([
            "-c",
            "import sys, xml.etree.ElementTree as ET; ET.parse(sys.argv[1])",
        ])
        .arg(repo_root().join("packaging/windows/shale.wxs"))
        .output()
        .expect("parse shale.wxs XML");
    assert_ok(&xml_check);

    assert!(wxs.contains(r#"<ComponentRef Id="ShaleProtocolAndFileTypes" />"#));
    for needle in [
        r#"Key="Software\Classes\shale""#,
        r#"Name="URL Protocol""#,
        r#"Key="Software\Classes\shale\shell\open\command""#,
        r#"Key="Software\Classes\Shale.Document.json""#,
        r#"Key="Software\Classes\Shale.Document.json\shell\open\command""#,
        r#"Key="Software\Classes\.json\OpenWithProgids""#,
        r#"Name="Shale.Document.json""#,
        r#"Key="Software\Classes\Shale.Document.md""#,
        r#"Key="Software\Classes\Shale.Document.md\shell\open\command""#,
        r#"Key="Software\Classes\.md\OpenWithProgids""#,
        r#"Name="Shale.Document.md""#,
        r#"Value="&quot;[#ShaleExe]&quot; &quot;%1&quot;""#,
    ] {
        assert!(wxs.contains(needle), "shale.wxs missing `{needle}`");
    }
    // Never overwrite the user's default association for .json or .md.
    for ext in [".json", ".md"] {
        assert!(
            !wxs.contains(&format!(r#"Key="Software\Classes\{ext}""#)),
            "shale.wxs must only use OpenWithProgids for {ext}, not override its default ProgID"
        );
    }
}
