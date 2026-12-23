//! Linux tarball installer (issue 676) and AppImage child environment (issue 674).

use super::*;

#[test]
fn release_and_ci_check_the_linux_archive_and_appimage() {
    let release = job_block(RELEASE_WORKFLOW, "build-linux");
    let ci = read_repo_normalized(".github/workflows/ci.yml");
    for workflow in [release.as_str(), ci.as_str()] {
        assert!(workflow.contains("packaging/linux/stage-tarball.sh \"${STAGE}\" \"${VERSION}\""));
        assert!(workflow.contains("packaging/linux/smoke-appimage.sh \"${APPIMAGE_OUT}\""));
    }

    // Files staged after `tar` runs would be missing from the published archive.
    let staged = release.find("stage-tarball.sh").expect("staging step");
    let archived = release.find("tar -C dist").expect("archive step");
    assert!(staged < archived);
}

#[test]
fn appimage_uses_an_rpath_instead_of_the_environment() {
    let script = read_repo_normalized("packaging/linux/build-appimage.sh");
    assert!(script.contains("patchelf --set-rpath '$ORIGIN/../lib' \"${APPDIR}/usr/bin/shale\""));
    assert!(script.contains("patchelf --set-rpath '$ORIGIN' \"${APPDIR}/usr/lib/${soname}\""));
    assert!(!script.contains("export LD_LIBRARY_PATH"));
    for host_library in ["\"libbsd.so", "\"libmd.so"] {
        assert!(
            !script.contains(host_library),
            "must not bundle {host_library}"
        );
    }
}

#[cfg(unix)]
mod unix {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::*;

    const HOST_PATH: &str = "/usr/bin:/bin";

    fn write_executable(path: &Path, content: &str) {
        fs::write(path, content).expect("write executable");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod executable");
    }

    #[test]
    fn apprun_leaves_the_child_environment_alone() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let app_run = dir.path().join("AppRun");
        fs::copy(repo_root().join("packaging/linux/AppRun"), &app_run).expect("copy AppRun");
        let bin_dir = dir.path().join("usr/bin");
        fs::create_dir_all(&bin_dir).expect("create usr/bin");
        write_executable(
            &bin_dir.join("shale"),
            "#!/bin/sh\nprintf 'args=%s|%s\\n' \"$1\" \"$2\"\nexec /usr/bin/env\n",
        );

        let output = Command::new("bash")
            .arg(&app_run)
            .args(["--db-path", "a b"])
            .env_clear()
            .env("PATH", HOST_PATH)
            .output()
            .expect("run AppRun");
        assert_ok(&output);
        let printed = stdout(&output);
        assert!(printed.contains("args=--db-path|a b\n"), "{printed}");
        assert!(!printed.contains("LD_LIBRARY_PATH="), "{printed}");
        assert!(
            printed
                .lines()
                .any(|line| line == format!("PATH={HOST_PATH}")),
            "{printed}"
        );
    }

    /// Runs `install.sh` from a staged archive and returns the `Exec` value.
    fn install(root: &Path, home: &Path, xdg_data_home: Option<&str>, data_dir: &Path) -> String {
        let stage = root.join("stage");
        let icon = "icons/hicolor/scalable/apps/shale.svg";
        fs::create_dir_all(stage.join(icon).parent().unwrap()).expect("create stage");
        fs::create_dir_all(home).expect("create home");
        write_executable(&stage.join("shale"), "#!/bin/sh\necho shale\n");
        for (source, staged) in [
            ("packaging/linux/install.sh", "install.sh"),
            (
                "packaging/linux/dev.shale.app.desktop",
                "dev.shale.app.desktop",
            ),
            (
                "packaging/linux/dev.shale.app.metainfo.xml",
                "dev.shale.app.metainfo.xml",
            ),
            ("packaging/assets/shale.svg", icon),
        ] {
            fs::copy(repo_root().join(source), stage.join(staged)).expect("stage file");
        }

        // Twice, because running the installer again is how a user updates.
        for _ in 0..2 {
            let mut command = Command::new("bash");
            command
                .arg(stage.join("install.sh"))
                .current_dir(root)
                .env_clear()
                .env("PATH", HOST_PATH)
                .env("HOME", home);
            if let Some(value) = xdg_data_home {
                command.env("XDG_DATA_HOME", value);
            }
            assert_ok(&command.output().expect("run install.sh"));
        }

        let binary = home.join(".local/bin/shale");
        let mode = fs::metadata(&binary)
            .expect("installed binary")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(data_dir.join(icon).is_file());
        assert!(
            data_dir
                .join("metainfo/dev.shale.app.metainfo.xml")
                .is_file()
        );

        let entry = fs::read_to_string(data_dir.join("applications/dev.shale.app.desktop"))
            .expect("installed desktop entry");
        let source = read_repo_normalized("packaging/linux/dev.shale.app.desktop");
        let without_exec = |text: &str| -> Vec<String> {
            text.lines()
                .filter(|line| !line.starts_with("Exec="))
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(without_exec(&entry), without_exec(&source));
        entry
            .lines()
            .find_map(|line| line.strip_prefix("Exec="))
            .expect("Exec key")
            .to_owned()
    }

    #[test]
    fn installer_uses_an_absolute_exec_path_in_the_default_data_directory() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let home = dir.path().join("home");
        // A relative XDG_DATA_HOME is invalid and must be ignored.
        let exec = install(
            dir.path(),
            &home,
            Some("relative"),
            &home.join(".local/share"),
        );
        assert_eq!(exec, format!("\"{}/.local/bin/shale\"", home.display()));
        assert!(!dir.path().join("relative").exists());
    }

    #[test]
    fn installer_honors_xdg_data_home_and_escapes_the_exec_path() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let home = dir.path().join(r#"a b$c%d\e"f`g&h"#);
        let data = dir.path().join("data home");
        let exec = install(dir.path(), &home, data.to_str(), &data);
        assert_eq!(
            exec,
            format!(
                r#""{}/a b\\$c%%d\\\\e\\"f\\`g&h/.local/bin/shale""#,
                dir.path().display()
            )
        );
    }
}
