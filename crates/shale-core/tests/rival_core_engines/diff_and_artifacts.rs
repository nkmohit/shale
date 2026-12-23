use super::*;

// ============================================================================
// 2. Myers/LCS Line-Diff Engine & ArtifactKind Detection (diff.rs)
// ============================================================================

fn reconstruct_old_and_new(lines: &[DiffLine]) -> (Vec<String>, Vec<String>) {
    let mut old = Vec::new();
    let mut new = Vec::new();
    for line in lines {
        match line {
            DiffLine::Equal { content, .. } => {
                old.push(content.clone());
                new.push(content.clone());
            }
            DiffLine::Removed { content, .. } => old.push(content.clone()),
            DiffLine::Added { content, .. } => new.push(content.clone()),
        }
    }
    (old, new)
}

#[test]
fn diff_empty_identical_and_single_sided_inputs() {
    let empty = compute_line_diff("", "");
    assert!(empty.lines.is_empty());
    assert!(empty.stats.is_empty_diff());

    let same = compute_line_diff("alpha\nbeta\ngamma\n", "alpha\nbeta\ngamma\n");
    assert!(same.stats.is_empty_diff());
    assert_eq!(same.stats.equal, 3);
    assert!(collapse_hunks(&same.lines, 3).is_empty());
    assert!(format_unified_diff("a.rs", "b.rs", "alpha\n", "alpha\n", 3).is_empty());

    let all_added = compute_line_diff("", "line1\nline2");
    assert_eq!(all_added.stats.added, 2);
    assert_eq!(all_added.stats.removed, 0);
    assert_eq!(all_added.lines[0].new_line(), Some(1));
    assert_eq!(all_added.lines[1].new_line(), Some(2));

    let all_removed = compute_line_diff("old1\nold2\n", "");
    assert_eq!(all_removed.stats.removed, 2);
    assert_eq!(all_removed.stats.added, 0);
    assert_eq!(all_removed.lines[0].old_line(), Some(1));
    assert_eq!(all_removed.lines[1].old_line(), Some(2));
}

#[test]
fn diff_myers_exhaustive_small_binary_sequences_match_dp_lcs_optimality() {
    // Verify exact shortest edit script AND lossless reconstruction against O(NM) DP LCS
    // across every pair of binary sequences up to length 5.
    fn dp_lcs_len(a: &[&str], b: &[&str]) -> usize {
        let mut dp = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in 0..a.len() {
            for j in 0..b.len() {
                dp[i + 1][j + 1] = if a[i] == b[j] {
                    dp[i][j] + 1
                } else {
                    dp[i + 1][j].max(dp[i][j + 1])
                };
            }
        }
        dp[a.len()][b.len()]
    }

    let mut seqs: Vec<Vec<&str>> = Vec::new();
    for len in 0..=5 {
        for mask in 0..(1u32 << len) {
            let mut s = Vec::with_capacity(len);
            for bit in 0..len {
                s.push(if (mask >> bit) & 1 == 1 { "1" } else { "0" });
            }
            seqs.push(s);
        }
    }

    for a in &seqs {
        let old_str = a.join("\n");
        for b in &seqs {
            let new_str = b.join("\n");
            let diff = compute_line_diff(&old_str, &new_str);
            assert!(!diff.used_fallback);

            let expected_lcs = dp_lcs_len(a, b);
            assert_eq!(
                diff.stats.equal, expected_lcs,
                "non-optimal LCS for a={a:?}, b={b:?}"
            );
            assert_eq!(diff.stats.removed, a.len() - expected_lcs);
            assert_eq!(diff.stats.added, b.len() - expected_lcs);

            let (rec_old, rec_new) = reconstruct_old_and_new(&diff.lines);
            let exp_old: Vec<String> = a.iter().map(|s| (*s).to_owned()).collect();
            let exp_new: Vec<String> = b.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(rec_old, exp_old);
            assert_eq!(rec_new, exp_new);

            // Verify monotonic 1-based line numbering.
            let mut expect_old_no = 1usize;
            let mut expect_new_no = 1usize;
            for line in &diff.lines {
                if let Some(o) = line.old_line() {
                    assert_eq!(o, expect_old_no);
                    expect_old_no += 1;
                }
                if let Some(n) = line.new_line() {
                    assert_eq!(n, expect_new_no);
                    expect_new_no += 1;
                }
            }
        }
    }
}

#[test]
fn diff_hunk_collapsing_splits_distant_changes_and_merges_close_ones() {
    let mut old_lines: Vec<String> = (1..=30).map(|i| format!("line {i}")).collect();
    let mut new_lines = old_lines.clone();
    // Change near top (line 3) and near bottom (line 28) -> 2 separate hunks with context=2.
    new_lines[2] = "line 3 modified".into();
    new_lines[27] = "line 28 modified".into();

    let diff = compute_line_diff(&old_lines.join("\n"), &new_lines.join("\n"));
    let hunks = collapse_hunks(&diff.lines, 2);
    assert_eq!(hunks.len(), 2);
    assert_eq!(hunks[0].header(), "@@ -1,5 +1,5 @@");
    assert_eq!(hunks[1].header(), "@@ -26,5 +26,5 @@");

    // Two changes separated by 3 unchanged lines merge into 1 hunk when context=2.
    old_lines = (1..=10).map(|i| format!("row {i}")).collect();
    let mut close_new = old_lines.clone();
    close_new[1] = "row 2 changed".into();
    close_new[5] = "row 6 changed".into();
    let close_diff = compute_line_diff(&old_lines.join("\n"), &close_new.join("\n"));
    let merged_hunks = collapse_hunks(&close_diff.lines, 2);
    assert_eq!(merged_hunks.len(), 1);
    assert_eq!(merged_hunks[0].old_start, 1);
    assert_eq!(merged_hunks[0].old_count, 8);
}

#[test]
fn diff_side_by_side_alignment_pairs_modifications_and_pads_unbalanced_runs() {
    let old = "keep_top\nold_a\nold_b\nkeep_mid\nonly_removed\nkeep_bot\n";
    let new = "keep_top\nnew_a\nnew_b\nnew_c\nkeep_mid\nkeep_bot\n";
    let diff = compute_line_diff(old, new);
    let rows = build_side_by_side(&diff.lines);

    assert_eq!(rows.len(), 7);
    // Row 0: equal keep_top
    assert_eq!(
        rows[0].left.as_ref().map(|c| c.kind),
        Some(SideCellKind::Equal)
    );
    assert_eq!(
        rows[0].right.as_ref().map(|c| c.kind),
        Some(SideCellKind::Equal)
    );

    // Rows 1..=2: paired old_a/new_a and old_b/new_b
    assert_eq!(
        rows[1].left.as_ref().map(|c| c.content.as_str()),
        Some("old_a")
    );
    assert_eq!(
        rows[1].right.as_ref().map(|c| c.content.as_str()),
        Some("new_a")
    );
    assert_eq!(
        rows[2].left.as_ref().map(|c| c.content.as_str()),
        Some("old_b")
    );
    assert_eq!(
        rows[2].right.as_ref().map(|c| c.content.as_str()),
        Some("new_b")
    );

    // Row 3: extra insertion new_c padded with None on left
    assert!(rows[3].left.is_none());
    assert_eq!(
        rows[3].right.as_ref().map(|c| c.content.as_str()),
        Some("new_c")
    );
    assert_eq!(rows[3].right.as_ref().map(|c| c.line_number), Some(4));

    // Row 5: pure deletion only_removed padded with None on right
    assert_eq!(
        rows[5].left.as_ref().map(|c| c.content.as_str()),
        Some("only_removed")
    );
    assert!(rows[5].right.is_none());

    // Side-by-side hunks also mirror collapsed hunks cleanly.
    let hunks = collapse_hunks(&diff.lines, 1);
    let sbs_hunks = build_side_by_side_hunks(&hunks);
    assert_eq!(sbs_hunks.len(), hunks.len());
    assert_eq!(sbs_hunks[0].header(), hunks[0].header());
}

#[test]
fn diff_unified_format_and_parser_roundtrip_with_unicode_and_malformed_input() {
    let old = "fn greet() {\n    println!(\"こんにちは\");\n}\n";
    let new = "fn greet(name: &str) {\n    println!(\"こんにちは {name} 🚀\");\n}\n";

    let patch = format_unified_diff("a/src/lib.rs", "b/src/lib.rs", old, new, 1);
    assert!(patch.starts_with("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,3 +1,3 @@\n"));

    let parsed = parse_unified_diff(&patch);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].old_start, 1);
    assert_eq!(parsed[0].old_count, 3);
    assert_eq!(parsed[0].new_start, 1);
    assert_eq!(parsed[0].new_count, 3);
    assert_eq!(parsed[0].lines.len(), 5);

    // Malformed / truncated streaming patch + no-newline marker never panics.
    let messy = "\
--- a/x
+++ b/x
@@ -invalid +headers @@
@@ -10 +10,2 @@
 unchanged
+added line
\\ No newline at end of file
@@ -999999999999999999999999,1 +1,1 @@
-truncated";
    let messy_hunks = parse_unified_diff(messy);
    assert_eq!(messy_hunks.len(), 1);
    assert_eq!(messy_hunks[0].old_start, 10);
    assert_eq!(messy_hunks[0].old_count, 1);
    assert_eq!(messy_hunks[0].new_count, 2);
}

#[test]
fn diff_parse_unified_multifile_without_diff_git_splits_headers_cleanly() {
    // Regression test for #135: plain `diff -u` / LLM multi-file patches without
    // `diff --git` headers must not swallow the next file's `---`/`+++` headers.
    let patch = "\
--- a/one.txt
+++ b/one.txt
@@ -1,3 +1,3 @@
 a
-b
+B
 c
--- a/two.txt
+++ b/two.txt
@@ -1,2 +1,2 @@
-x
+X
 y
";
    let hunks = parse_unified_diff(patch);
    assert_eq!(hunks.len(), 2);

    assert_eq!(hunks[0].old_start, 1);
    assert_eq!(hunks[0].old_count, 3);
    assert_eq!(hunks[0].new_start, 1);
    assert_eq!(hunks[0].new_count, 3);
    assert_eq!(
        hunks[0].lines,
        vec![
            DiffLine::Equal {
                old_line: 1,
                new_line: 1,
                content: "a".to_owned(),
            },
            DiffLine::Removed {
                old_line: 2,
                content: "b".to_owned(),
            },
            DiffLine::Added {
                new_line: 2,
                content: "B".to_owned(),
            },
            DiffLine::Equal {
                old_line: 3,
                new_line: 3,
                content: "c".to_owned(),
            },
        ]
    );

    assert_eq!(hunks[1].old_start, 1);
    assert_eq!(hunks[1].old_count, 2);
    assert_eq!(hunks[1].new_start, 1);
    assert_eq!(hunks[1].new_count, 2);
    assert_eq!(
        hunks[1].lines,
        vec![
            DiffLine::Removed {
                old_line: 1,
                content: "x".to_owned(),
            },
            DiffLine::Added {
                new_line: 1,
                content: "X".to_owned(),
            },
            DiffLine::Equal {
                old_line: 2,
                new_line: 2,
                content: "y".to_owned(),
            },
        ]
    );
}

#[test]
fn diff_parse_unified_preserves_in_hunk_triple_minus_and_plus_across_multifile_boundaries() {
    // Genuine removed `-- ...` (`--- ...`) and added `++ ...` (`+++ ...`) lines inside
    // a hunk must be kept, while file-boundary `--- `/`+++ ` headers after a completed
    // hunk must split cleanly.
    let patch = "\
--- a/one.sql
+++ b/one.sql
@@ -1,3 +1,3 @@
 SELECT 1;
--- old sql comment
+++ new sql comment
 SELECT 2;
--- a/two.sql
+++ b/two.sql
@@ -1,2 +1,1 @@
 SELECT 3;
--- trailing removed comment
--- /dev/null
+++ b/three.txt
@@ -0,0 +1,2 @@
+++ first added line
+second added line
--- a/four.txt
+++ /dev/null
@@ -1,2 +0,0 @@
-deleted one
-deleted two
";
    let hunks = parse_unified_diff(patch);
    assert_eq!(hunks.len(), 4);

    assert_eq!(
        hunks[0].lines,
        vec![
            DiffLine::Equal {
                old_line: 1,
                new_line: 1,
                content: "SELECT 1;".to_owned(),
            },
            DiffLine::Removed {
                old_line: 2,
                content: "-- old sql comment".to_owned(),
            },
            DiffLine::Added {
                new_line: 2,
                content: "++ new sql comment".to_owned(),
            },
            DiffLine::Equal {
                old_line: 3,
                new_line: 3,
                content: "SELECT 2;".to_owned(),
            },
        ]
    );

    assert_eq!(
        hunks[1].lines,
        vec![
            DiffLine::Equal {
                old_line: 1,
                new_line: 1,
                content: "SELECT 3;".to_owned(),
            },
            DiffLine::Removed {
                old_line: 2,
                content: "-- trailing removed comment".to_owned(),
            },
        ]
    );

    assert_eq!(
        hunks[2].lines,
        vec![
            DiffLine::Added {
                new_line: 1,
                content: "++ first added line".to_owned(),
            },
            DiffLine::Added {
                new_line: 2,
                content: "second added line".to_owned(),
            },
        ]
    );

    assert_eq!(
        hunks[3].lines,
        vec![
            DiffLine::Removed {
                old_line: 1,
                content: "deleted one".to_owned(),
            },
            DiffLine::Removed {
                old_line: 2,
                content: "deleted two".to_owned(),
            },
        ]
    );
}

/// Renders hunks as text so expectations on the parsed structure stay readable.
fn describe_hunks(patch: &str) -> Vec<String> {
    parse_unified_diff(patch)
        .iter()
        .map(|hunk| {
            let mut out = hunk.header();
            for line in &hunk.lines {
                out.push('\n');
                out.push(line.marker());
                out.push_str(line.content());
            }
            out
        })
        .collect()
}

#[test]
fn diff_parse_unified_accepts_hunk_headers_without_ranges() {
    // Regression test for #512: apply_patch / Aider style `@@` headers carry no ranges.
    let patch = "--- a/app.py\n+++ b/app.py\n@@\n def f():\n-    return 1\n+    return 2";
    let hunks = parse_unified_diff(patch);
    assert_eq!(hunks.len(), 1);
    assert_eq!(
        hunks[0].lines,
        vec![
            DiffLine::Equal {
                old_line: 1,
                new_line: 1,
                content: "def f():".to_owned(),
            },
            DiffLine::Removed {
                old_line: 2,
                content: "    return 1".to_owned(),
            },
            DiffLine::Added {
                new_line: 2,
                content: "    return 2".to_owned(),
            },
        ]
    );
    assert_eq!(hunks[0].header(), "@@ -1,2 +1,2 @@");

    // Section text, stacked headers, several files and apply_patch markers.
    let patch = "\
*** Begin Patch
*** Update File: a.py
@@ class A:
@@ def f(): @@
-old

+new
@@
-x
--- a/b.py
+++ b/b.py
@@
+y
*** Add File: c.py
+z
*** End Patch
";
    assert_eq!(
        describe_hunks(patch),
        [
            "@@ -1,2 +1,2 @@\n-old\n \n+new",
            "@@ -1,1 +1,0 @@\n-x",
            "@@ -1,0 +1,1 @@\n+y",
            "@@ -1,0 +1,1 @@\n+z",
        ]
    );
}

#[test]
fn diff_parse_unified_overcounted_hunk_stops_at_next_file_header() {
    // Regression test for #512: the first header promises more lines than follow.
    for header in ["@@ -1,5 +1,5 @@", "@@ -1,3 +1,3 @@"] {
        for separator in ["", "\n\n"] {
            let patch = format!(
                "--- a/x.py\n+++ b/x.py\n{header}\n a\n-b\n+B\n{separator}--- a/y.py\n+++ b/y.py\n@@ -1,4 +1,4 @@\n-c\n+C\n"
            );
            let mut hunks = describe_hunks(&patch);
            if header == "@@ -1,3 +1,3 @@" && !separator.is_empty() {
                // One blank line satisfies this header's counts, so it is kept as context.
                assert_eq!(hunks[0].pop(), Some(' '));
                assert_eq!(hunks[0].pop(), Some('\n'));
            }
            assert_eq!(
                hunks,
                [
                    format!("{header}\n a\n-b\n+B"),
                    "@@ -1,4 +1,4 @@\n-c\n+C".to_owned(),
                ],
                "{patch}"
            );
        }
    }

    // A rename has labels that differ and no `a/`, `b/` prefixes, but a hunk follows it.
    let renamed = "@@ -1,9 +1,9 @@\n-b\n--- old.py\n+++ new.py\n@@ -1 +1 @@\n-c\n+C\n";
    assert_eq!(
        describe_hunks(renamed),
        ["@@ -1,9 +1,9 @@\n-b", "@@ -1,1 +1,1 @@\n-c\n+C"]
    );

    // A changed `-- ` / `++ ` line that ends a correctly counted hunk is still content.
    let comments = "@@ -1 +1 @@\n--- old note\n+++ new note\n@@ -9 +9 @@\n-c\n+C\n";
    assert_eq!(
        describe_hunks(comments),
        [
            "@@ -1,1 +1,1 @@\n--- old note\n+++ new note",
            "@@ -9,1 +9,1 @@\n-c\n+C",
        ]
    );
}

#[test]
fn diff_parse_unified_without_any_hunk_header_keeps_changed_lines() {
    // Regression test for #512: changes must never be reported as "No differences".
    let expected = ["@@ -1,2 +1,2 @@\n keep\n-old\n+new"];
    for prefix in [
        "",
        "diff --git a/x b/x\nindex 1..2 100644\n",
        "--- a/x\n+++ b/x\n",
        "@@ -N,N +N,N @@\n",
    ] {
        let patch = format!("{prefix} keep\n-old\n+new\n");
        assert_eq!(describe_hunks(&patch), expected, "{patch}");
    }

    assert!(parse_unified_diff("").is_empty());
    assert!(parse_unified_diff("just prose\n indented\n").is_empty());
    // Bullets around a well-formed patch are not changes.
    assert_eq!(
        describe_hunks("- note\n@@ -1 +1 @@\n-a\n+b\n"),
        ["@@ -1,1 +1,1 @@\n-a\n+b"]
    );
}

#[test]
fn diff_parse_unified_multifile_with_diff_git_blank_context_and_crlf() {
    let patch = concat!(
        "diff --git a/alpha.rs b/alpha.rs\r\n",
        "index 1111111..2222222 100644\r\n",
        "--- a/alpha.rs\r\n",
        "+++ b/alpha.rs\r\n",
        "@@ -1,3 +1,3 @@\r\n",
        "\r\n",
        "-let x = 1;\r\n",
        "+let x = 2;\r\n",
        " fn end() {}\r\n",
        "\\ No newline at end of file\r\n",
        "--- a/beta.rs\r\n",
        "+++ b/beta.rs\r\n",
        "@@ -5,2 +5,2 @@\r\n",
        " fn keep() {}\r\n",
        "-old();\r\n",
        "+new();\r\n",
    );
    let hunks = parse_unified_diff(patch);
    assert_eq!(hunks.len(), 2);
    assert_eq!(hunks[0].lines.len(), 4);
    assert_eq!(
        hunks[0].lines[0],
        DiffLine::Equal {
            old_line: 1,
            new_line: 1,
            content: String::new(),
        }
    );
    assert_eq!(hunks[1].old_start, 5);
    assert_eq!(hunks[1].lines.len(), 3);
}

#[test]
fn diff_handles_crlf_and_5000_line_inputs_fast() {
    let mut old_lines = Vec::with_capacity(5_000);
    let mut new_lines = Vec::with_capacity(5_000);
    for i in 0..5_000 {
        let line = format!("const ITEM_{i}: usize = {i};");
        old_lines.push(line.clone());
        if i == 1_234 {
            new_lines.push("const ITEM_1234: usize = 999_999;".to_owned());
        } else if i == 4_000 {
            new_lines.push(line);
            new_lines.push("// inserted comment".to_owned());
        } else {
            new_lines.push(line);
        }
    }

    let old_text = old_lines.join("\r\n");
    let new_text = new_lines.join("\n");

    let start = Instant::now();
    let diff = compute_line_diff(&old_text, &new_text);
    let elapsed = start.elapsed();

    assert!(!diff.used_fallback);
    assert_eq!(diff.stats.removed, 1);
    assert_eq!(diff.stats.added, 2);
    assert_eq!(diff.stats.equal, 4_999);
    assert!(
        elapsed.as_millis() < 250,
        "5,000-line diff took too long: {elapsed:?}"
    );
}

#[test]
fn diff_artifact_kind_detection_covers_html_svg_mermaid_diff_and_code() {
    // Explicit language tags & filename hints
    assert_eq!(
        detect_artifact_kind(Some("html"), "<h1>Hi</h1>"),
        ArtifactKind::Html
    );
    assert_eq!(
        detect_artifact_kind(Some("svg"), "<svg viewBox='0 0 10 10'/>"),
        ArtifactKind::Svg
    );
    assert_eq!(
        detect_artifact_kind(Some("mermaid"), "flowchart TD\nA-->B"),
        ArtifactKind::Mermaid
    );
    assert_eq!(
        detect_artifact_kind(Some("diff"), "@@ -1,1 +1,1 @@\n-a\n+b"),
        ArtifactKind::Diff
    );
    assert_eq!(
        detect_artifact_kind(Some("rust:crates/shale-core/src/diff.rs"), "pub fn f() {}"),
        ArtifactKind::Code
    );
    assert_eq!(
        detect_artifact_kind(
            Some("xml"),
            "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"
        ),
        ArtifactKind::Svg
    );
    assert_eq!(
        detect_artifact_kind(Some("text:diagram.mmd"), "A --> B"),
        ArtifactKind::Mermaid
    );

    // Content sniffing when language tag is omitted
    assert_eq!(
        detect_artifact_kind(None, "<!DOCTYPE html><html><body>hi</body></html>"),
        ArtifactKind::Html
    );
    assert_eq!(
        detect_artifact_kind(None, "  <svg width=\"100\"></svg>"),
        ArtifactKind::Svg
    );
    assert_eq!(
        detect_artifact_kind(None, "%% comment\nsequenceDiagram\nAlice->>Bob: Hi"),
        ArtifactKind::Mermaid
    );
    assert_eq!(
        detect_artifact_kind(None, "--- a/f.rs\n+++ b/f.rs\n@@ -1,1 +1,1 @@\n-a\n+b"),
        ArtifactKind::Diff
    );
    assert_eq!(
        detect_artifact_kind(None, "fn main() { println!(\"ok\"); }"),
        ArtifactKind::Code
    );

    assert!(ArtifactKind::Html.supports_rich_preview());
    assert!(ArtifactKind::Svg.supports_rich_preview());
    assert!(ArtifactKind::Mermaid.supports_rich_preview());
    assert!(ArtifactKind::Diff.supports_rich_preview());
    assert!(!ArtifactKind::Code.supports_rich_preview());
}

#[test]
fn diff_extract_fenced_artifacts_handles_closed_and_streaming_blocks() {
    let md = "\
Here are the artifacts:

```rust:crates/shale-core/src/example.rs
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}
```

```mermaid
flowchart LR
  User --> Core
```

```html title=\"preview.html\"
<!doctype html>
<p>Live</p>
```

```svg
<svg viewBox=\"0 0 24 24\"><circle cx=\"12\" cy=\"12\" r=\"10\"/></svg>
```

```diff
@@ -1,1 +1,1 @@
-old
+new
```

```python:streaming.py
def partial():
    return 42";

    let artifacts = extract_fenced_artifacts(md);
    assert_eq!(artifacts.len(), 6);

    assert_eq!(artifacts[0].kind, ArtifactKind::Code);
    assert_eq!(artifacts[0].language.as_deref(), Some("rust"));
    assert_eq!(
        artifacts[0].filename.as_deref(),
        Some("crates/shale-core/src/example.rs")
    );
    assert_eq!(artifacts[0].line_count, 3);
    assert!(artifacts[0].closed);

    assert_eq!(artifacts[1].kind, ArtifactKind::Mermaid);
    assert_eq!(artifacts[2].kind, ArtifactKind::Html);
    assert_eq!(artifacts[2].filename.as_deref(), Some("preview.html"));
    assert_eq!(artifacts[3].kind, ArtifactKind::Svg);
    assert_eq!(artifacts[4].kind, ArtifactKind::Diff);

    assert_eq!(artifacts[5].kind, ArtifactKind::Code);
    assert_eq!(artifacts[5].language.as_deref(), Some("python"));
    assert_eq!(artifacts[5].filename.as_deref(), Some("streaming.py"));
    assert!(!artifacts[5].closed);
    assert!(artifacts[5].content.contains("return 42"));
}

#[test]
fn diff_zero_context_pure_insertion_and_deletion_hunk_headers() {
    let inserted = compute_line_diff("a\nb\nc", "a\nX\nY\nb\nc");
    let ins_hunks = collapse_hunks(&inserted.lines, 0);
    assert_eq!(ins_hunks.len(), 1);
    assert_eq!(ins_hunks[0].header(), "@@ -1,0 +2,2 @@");

    let deleted = compute_line_diff("a\nX\nY\nb\nc", "a\nb\nc");
    let del_hunks = collapse_hunks(&deleted.lines, 0);
    assert_eq!(del_hunks.len(), 1);
    assert_eq!(del_hunks[0].header(), "@@ -2,2 +1,0 @@");
}

#[test]
fn diff_oversized_disjoint_input_uses_safe_fallback_and_reconstructs_losslessly() {
    let old_lines: Vec<String> = (0..10_500).map(|i| format!("old-{i}")).collect();
    let new_lines: Vec<String> = (0..10_500).map(|i| format!("new-{i}")).collect();

    let diff = compute_line_diff(&old_lines.join("\n"), &new_lines.join("\n"));
    assert!(diff.used_fallback);
    assert_eq!(diff.stats.removed, 10_500);
    assert_eq!(diff.stats.added, 10_500);
    assert_eq!(diff.stats.equal, 0);

    let (rec_old, rec_new) = reconstruct_old_and_new(&diff.lines);
    assert_eq!(rec_old, old_lines);
    assert_eq!(rec_new, new_lines);
}
