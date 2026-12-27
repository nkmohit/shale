use super::knowledge::{KnowledgeCitation, KnowledgeSkipReason, KnowledgeSkippedFile};

#[test]
fn skipped_file_text_says_when_earlier_passages_are_still_used() {
    let mut file = KnowledgeSkippedFile {
        relative_path: "notes.md".into(),
        reason: KnowledgeSkipReason::OnlineOnly,
        earlier_passages_kept: false,
    };
    assert_eq!(file.status_text(), "Online-only, not downloaded");
    file.earlier_passages_kept = true;
    assert_eq!(
        file.status_text(),
        "Online-only, not downloaded · last indexed version still used"
    );
}

fn portable(citation: KnowledgeCitation) -> Option<KnowledgeCitation> {
    let once = citation.into_portable()?;
    assert_eq!(once.clone().into_portable().as_ref(), Some(&once));
    Some(once)
}

fn portable_path(path: &str) -> String {
    portable(KnowledgeCitation {
        relative_path: path.into(),
        ..KnowledgeCitation::default()
    })
    .unwrap()
    .relative_path
}

fn web(title: &str, url: &str) -> Option<(String, String)> {
    let page = portable(KnowledgeCitation {
        relative_path: title.into(),
        url: Some(url.into()),
        ..KnowledgeCitation::default()
    })?;
    Some((page.relative_path, page.url.unwrap()))
}

#[test]
fn portable_paths_stay_below_their_folder() {
    assert_eq!(portable_path("docs/a b.md"), "docs/a b.md");
    for (path, expected) in [
        ("/etc/passwd", "passwd"),
        ("a/../../b.md", "b.md"),
        ("a/.\u{200E}./b.md", "b.md"),
        (r"C:\Users\sam\b.md", "b.md"),
        ("a/C:/b.md", "b.md"),
        ("a/C:b.md", "b.md"),
        ("a/C:D:", "a"),
        ("..", ""),
    ] {
        assert_eq!(portable_path(path), expected, "{path}");
    }
}

#[test]
fn portable_text_is_short_and_has_no_invisible_direction_changes() {
    let long = "x".repeat(5_000);
    let cleaned = portable(KnowledgeCitation {
        folder_id: long.clone(),
        folder_name: format!("do\u{202E}cs\n{long}"),
        relative_path: format!("a\u{2066}\r\n.md{long}"),
        excerpt: "one\n\ttwo\u{202E}\u{0}".into(),
        file_hash: Some(long.replace('x', "0")),
        ..KnowledgeCitation::default()
    })
    .unwrap();
    assert!(cleaned.folder_name.starts_with("docsx"));
    assert!(cleaned.relative_path.starts_with("a.mdx"));
    assert_eq!(cleaned.excerpt, "one\n\ttwo");
    assert_eq!(cleaned.folder_id.chars().count(), 128);
    assert_eq!(cleaned.folder_name.chars().count(), 1024);
    assert_eq!(cleaned.relative_path.chars().count(), 1024);
    assert_eq!(cleaned.file_hash, None);
}

#[test]
fn portable_web_pages_keep_their_title_and_only_the_host() {
    let origin = "https://example.com";
    for (title, expected) in [
        ("AC/DC: a history", "AC/DC: a history"),
        (" ", origin),
        ("https://example.com/s/token", origin),
        ("example.com/s/token", "example.com/…"),
    ] {
        assert_eq!(
            web(title, "https://me:pw@example.com/s/token?key=1#x"),
            Some((expected.into(), origin.into()))
        );
    }
    assert_eq!(
        web("localhost/a", "http://localhost:8080/a").unwrap(),
        ("localhost/…".into(), "http://localhost:8080".into())
    );
    for url in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "https://a>b/",
        "",
    ] {
        assert_eq!(web("Title", url), None, "{url}");
    }
}

#[test]
fn portable_lists_allow_high_numbers_but_no_repeated_or_impossible_ones() {
    let numbers = |numbers: &[usize]| -> Vec<usize> {
        let citations: Vec<_> = numbers
            .iter()
            .map(|&citation_index| KnowledgeCitation {
                citation_index,
                relative_path: "a.md".into(),
                ..KnowledgeCitation::default()
            })
            .collect();
        KnowledgeCitation::portable_list(&citations)
            .iter()
            .map(|cite| cite.citation_index)
            .collect()
    };
    assert_eq!(numbers(&[27, 32, 27, 0, 1023, 1024]), [27, 32, 1023]);
    let many: Vec<usize> = (1..=100).collect();
    assert_eq!(numbers(&many), many);
}

#[test]
fn safe_knowledge_relative_path_rejects_escapes_and_control_chars() {
    use super::knowledge::is_safe_knowledge_relative_path;

    for ok in [
        "guide.md",
        "docs/guide.md",
        "docs/sub dir/my guide (v2).md",
        "docs/日本語.md",
        "docs/a;rm -rf /;.md",
    ] {
        assert!(is_safe_knowledge_relative_path(ok), "should accept `{ok}`");
    }
    for bad in [
        "",
        ".",
        "..",
        "/",
        "/etc/passwd",
        "docs/guide.md/",
        "docs//guide.md",
        "docs/./guide.md",
        "../secret.txt",
        "docs/../secret.txt",
        r"docs\guide.md",
        r"..\secret.txt",
        "~/secret.txt",
        "C:foo.md",
        "C:/Windows/win.ini",
        "docs/C:stream.md",
        "docs/a\0b.md",
        "docs/a\nb.md",
        "docs/a\u{202e}b.md",
    ] {
        assert!(
            !is_safe_knowledge_relative_path(bad),
            "should reject `{bad}`"
        );
    }
}

#[test]
fn check_updates_on_startup_defaults_to_false_and_fails_closed() {
    use super::preferences::AppPreferences;

    assert!(!AppPreferences::default().check_updates_on_startup);
    assert!(!AppPreferences::for_new_profile().check_updates_on_startup);

    // Older blobs without the key decode with check_updates_on_startup = false.
    let legacy = AppPreferences::decode_stored(r#"{"is_dark": false}"#);
    assert!(legacy.unreadable_fields.is_empty());
    assert!(!legacy.preferences.check_updates_on_startup);

    // Explicit true persists across JSON round-trip.
    let enabled = AppPreferences {
        check_updates_on_startup: true,
        ..AppPreferences::default()
    };
    let encoded = serde_json::to_string(&enabled).expect("serialize preferences");
    let decoded = AppPreferences::decode_stored(&encoded);
    assert!(decoded.unreadable_fields.is_empty());
    assert!(decoded.preferences.check_updates_on_startup);

    // Malformed value or duplicated keys fail closed to false.
    let bad = AppPreferences::decode_stored(r#"{"check_updates_on_startup": "always"}"#);
    assert!(!bad.preferences.check_updates_on_startup);
    assert_eq!(bad.unreadable_fields, vec!["check_updates_on_startup"]);

    let duplicated = AppPreferences::decode_stored(
        r#"{"check_updates_on_startup": false, "check_updates_on_startup": true}"#,
    );
    assert!(!duplicated.preferences.check_updates_on_startup);
}

#[test]
fn update_download_status_roundtrips_through_json() {
    use super::UpdateDownloadStatus;

    for status in [
        UpdateDownloadStatus::Downloading {
            version: "0.2.0".into(),
            asset_name: "shale-0.2.0-x86_64.AppImage".into(),
            downloaded_bytes: 1024,
            total_bytes: Some(4096),
        },
        UpdateDownloadStatus::Verifying {
            version: "0.2.0".into(),
            asset_name: "shale-0.2.0-x86_64.AppImage".into(),
        },
        UpdateDownloadStatus::Verified {
            version: "0.2.0".into(),
            asset_name: "shale-0.2.0-x86_64.AppImage".into(),
            file_path: "/tmp/shale-0.2.0-x86_64.AppImage".into(),
            sha256: "a".repeat(64),
        },
        UpdateDownloadStatus::Cancelled {
            version: "0.2.0".into(),
            asset_name: "shale-0.2.0-x86_64.AppImage".into(),
        },
        UpdateDownloadStatus::Failed {
            version: "0.2.0".into(),
            asset_name: "shale-0.2.0-x86_64.AppImage".into(),
            message: "SHA-256 mismatch".into(),
        },
    ] {
        let json = serde_json::to_string(&status).expect("serialize status");
        let parsed: UpdateDownloadStatus = serde_json::from_str(&json).expect("deserialize status");
        assert_eq!(parsed, status);
    }
}
