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
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::process::Output;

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

    const ICON: &str = "icons/hicolor/scalable/apps/shale.svg";
    const ENTRY: &str = "dev.shale.app.desktop";
    const METAINFO: &str = "dev.shale.app.metainfo.xml";

    /// Lays out the files of an extracted release archive in `stage`.
    fn stage_archive(stage: &Path) {
        fs::create_dir_all(stage.join(ICON).parent().unwrap()).expect("create stage");
        write_executable(&stage.join("shale"), "#!/bin/sh\necho shale\n");
        for (source, staged) in [
            ("packaging/linux/install.sh", "install.sh"),
            ("packaging/linux/dev.shale.app.desktop", ENTRY),
            ("packaging/linux/dev.shale.app.metainfo.xml", METAINFO),
            ("packaging/assets/shale.svg", ICON),
        ] {
            fs::copy(repo_root().join(source), stage.join(staged)).expect("stage file");
        }
    }

    /// A command that runs `program` with only `PATH` and a temporary `HOME` set.
    fn isolated_command(program: &str, home: &Path) -> Command {
        let mut command = Command::new(program);
        command.env_clear().env("PATH", HOST_PATH).env("HOME", home);
        command
    }

    fn run_installer(stage: &Path, home: &Path) -> Output {
        isolated_command("bash", home)
            .arg(stage.join("install.sh"))
            .output()
            .expect("run install.sh")
    }

    fn assert_installer_failed(output: &Output, message: &str) {
        assert!(!output.status.success(), "{}", stdout(output));
        assert!(!stdout(output).contains("Installed Shale"));
        assert!(stderr(output).contains(message), "{}", stderr(output));
    }

    /// The paths that the installer writes under a default home.
    fn installed_paths(home: &Path) -> [PathBuf; 4] {
        let data = home.join(".local/share");
        [
            home.join(".local/bin/shale"),
            data.join("applications").join(ENTRY),
            data.join(ICON),
            data.join("metainfo").join(METAINFO),
        ]
    }

    /// Checks that each target folder holds the installed file and no temporary file.
    fn assert_no_temporary_files(home: &Path) {
        for path in installed_paths(home) {
            let names: Vec<_> = fs::read_dir(path.parent().unwrap())
                .expect("read target folder")
                .map(|entry| entry.expect("folder entry").path())
                .collect();
            assert_eq!(names, [path]);
        }
    }

    /// Runs `install.sh` from a staged archive and returns the `Exec` value.
    fn install(root: &Path, home: &Path, xdg_data_home: Option<&str>, data_dir: &Path) -> String {
        let stage = root.join("stage");
        fs::create_dir_all(home).expect("create home");
        stage_archive(&stage);

        // Twice, because running the installer again is how a user updates.
        for _ in 0..2 {
            let mut command = isolated_command("bash", home);
            command.arg(stage.join("install.sh")).current_dir(root);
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
        assert!(data_dir.join(ICON).is_file());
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

    #[test]
    fn installer_replaces_symbolic_links_without_writing_through_them() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let home = dir.path().join("home");
        // Links into the archive being installed, and into an older one.
        let stage = dir.path().join("stage");
        let older = dir.path().join("older");
        stage_archive(&stage);
        stage_archive(&older);
        write_executable(&stage.join("shale"), "#!/bin/sh\necho newer\n");

        for linked in [&stage, &older] {
            let sources = [
                linked.join("shale"),
                linked.join(ENTRY),
                linked.join(ICON),
                linked.join(METAINFO),
            ];
            let targets = installed_paths(&home);
            for (source, target) in sources.iter().zip(&targets) {
                fs::create_dir_all(target.parent().unwrap()).expect("create target folder");
                let _ = fs::remove_file(target);
                symlink(source, target).expect("link target");
            }
            let before = sources.each_ref().map(|path| fs::read(path).unwrap());

            // The second run updates the files that the first one put in place.
            for _ in 0..2 {
                assert_ok(&run_installer(&stage, &home));
                let after = sources.each_ref().map(|path| fs::read(path).unwrap());
                assert_eq!(after, before, "a linked file was changed");
                for target in &targets {
                    let metadata = fs::symlink_metadata(target).expect("installed file");
                    assert!(metadata.is_file(), "{} is a link", target.display());
                }
                assert_eq!(
                    fs::read(&targets[0]).unwrap(),
                    fs::read(stage.join("shale")).unwrap()
                );
                let entry = fs::read_to_string(&targets[1]).unwrap();
                assert!(entry.contains(&format!("Exec=\"{}\"", targets[0].display())));
                assert_no_temporary_files(&home);
            }
        }
    }

    #[test]
    fn installer_reports_a_failed_write_and_keeps_the_installed_files() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let home = dir.path().join("home");
        let stage = dir.path().join("stage");
        fs::create_dir_all(&home).expect("create home");
        stage_archive(&stage);
        assert_ok(&run_installer(&stage, &home));
        let targets = installed_paths(&home);
        let before = targets.each_ref().map(|path| fs::read(path).unwrap());

        // Each file in turn grows past a file size limit, which makes its write
        // fail part way as a full disk would.
        write_executable(&stage.join("shale"), "#!/bin/sh\necho newer\n");
        let padding = "# padding\n".repeat(20_000);
        for grown in ["shale", ENTRY, ICON, METAINFO] {
            let path = stage.join(grown);
            let original = fs::read_to_string(&path).unwrap();
            fs::write(&path, format!("{original}{padding}")).expect("grow staged file");
            let output = isolated_command("bash", &home)
                .args(["-c", "trap '' XFSZ; ulimit -f 64; exec bash \"$0\""])
                .arg(stage.join("install.sh"))
                .output()
                .expect("run install.sh with a file size limit");
            fs::write(&path, original).expect("restore staged file");

            assert_installer_failed(&output, "did not finish");
            let after = targets.each_ref().map(|path| fs::read(path).unwrap());
            assert_eq!(after, before, "a failed write of {grown} changed a file");
            assert_no_temporary_files(&home);
        }
    }

    #[test]
    fn installer_rejects_an_empty_source_and_a_directory_in_the_way() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let home = dir.path().join("home");
        let stage = dir.path().join("stage");
        fs::create_dir_all(&home).expect("create home");
        stage_archive(&stage);
        let targets = installed_paths(&home);

        for emptied in ["shale", ENTRY, ICON, METAINFO] {
            let path = stage.join(emptied);
            let original = fs::read(&path).unwrap();
            fs::write(&path, "").expect("empty staged file");
            assert_installer_failed(&run_installer(&stage, &home), emptied);
            fs::write(&path, original).expect("restore staged file");
            assert!(targets.iter().all(|target| !target.exists()));
        }

        // Without a check, `mv` would put the binary inside the folder.
        fs::create_dir(&targets[0]).expect("create folder in the way");
        assert_installer_failed(&run_installer(&stage, &home), "is a directory");
        assert_eq!(fs::read_dir(&targets[0]).unwrap().count(), 0);
        assert!(targets[1..].iter().all(|target| !target.exists()));
    }

    #[test]
    fn installer_refuses_to_run_as_root() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let home = dir.path().join("home");
        let stage = dir.path().join("stage");
        let fake_bin = dir.path().join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&fake_bin).expect("create fake bin");
        stage_archive(&stage);
        write_executable(&fake_bin.join("id"), "#!/bin/sh\necho 0\n");

        let output = isolated_command("bash", &home)
            .env("PATH", format!("{}:{HOST_PATH}", fake_bin.display()))
            .arg(stage.join("install.sh"))
            .output()
            .expect("run install.sh as root");
        assert_installer_failed(&output, "must not run as root");
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
    }
}
