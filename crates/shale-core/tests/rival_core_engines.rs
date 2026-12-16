//! Comprehensive unit and edge-case test suite for `shale-core`'s prompt library,
//! Myers/LCS line-diff & artifact detection engine, and context-window / compaction /
//! auto-title / spend guardrail primitives.

use std::collections::BTreeMap;
use std::time::Instant;

use shale_core::{
    ArtifactKind, Attachment, AttachmentId, AttachmentKind, BudgetStatus, BudgetThresholds,
    CompactionConfig, ContextWindowBudget, ConversationId, DEFAULT_AUTO_TITLE_MAX_CHARS, DiffLine,
    FALLBACK_CONVERSATION_TITLE, Message, MessageStatus, PromptBuiltinContext, PromptCategory,
    PromptError, PromptImportMode, PromptLibrary, PromptTemplate, ProviderKind, Role, SideCellKind,
    SpendGuardrail, SpendScope, SpendStatus, build_compaction_prompt, build_side_by_side,
    build_side_by_side_hunks, calculate_context_budget, collapse_hunks, compute_line_diff,
    detect_artifact_kind, discover_template_variables, evaluate_session_and_monthly_spend,
    extract_fenced_artifacts, format_unified_diff, generate_auto_title,
    generate_auto_title_with_max_chars, parse_slash_invocation, parse_unified_diff,
    plan_branch_compaction, plan_branch_compaction_for_budget, render_template_with,
};

// ============================================================================
// 1. Prompt Library & Safe Single-Pass Template Engine (prompts.rs)
// ============================================================================

#[test]
fn prompt_library_defaults_contain_curated_developer_commands() {
    let lib = PromptLibrary::with_defaults();
    assert!(lib.len() >= 8);
    for cmd in [
        "/explain",
        "/refactor",
        "/review",
        "/test",
        "/summarize",
        "/fix",
        "/sql",
        "/commit",
    ] {
        let tpl = lib.get(cmd).expect("default template should exist");
        assert_eq!(tpl.command, cmd);
        assert!(tpl.is_builtin);
        assert!(tpl.validate().is_ok());
        // Lookup works without leading slash and case-insensitively.
        assert_eq!(lib.get(&cmd[1..].to_uppercase()), Some(tpl));
    }
}

#[test]
fn prompt_single_pass_substitution_prevents_recursive_expansion() {
    let tpl = PromptTemplate::new(
        "/inject",
        "Injection Guard",
        "Code: {{code}}\nSecret: {{secret|default_secret}}",
    );
    let mut values = BTreeMap::new();
    // Value contains another placeholder syntax that MUST NOT be expanded.
    values.insert("code".into(), "let s = \"{{secret}}\"; // {{code}}".into());
    values.insert("secret".into(), "TOP_SECRET_VALUE".into());

    let rendered = tpl.render(&values);
    assert!(rendered.is_complete());
    assert_eq!(
        rendered.text,
        "Code: let s = \"{{secret}}\"; // {{code}}\nSecret: TOP_SECRET_VALUE"
    );
    assert_eq!(rendered.resolved_variables, vec!["code", "secret"]);
    assert!(rendered.used_defaults.is_empty());
}

#[test]
fn prompt_supports_both_pipe_default_and_default_equals_syntax() {
    let tpl = PromptTemplate::new(
        "/style",
        "Style Guide",
        "Tone={{tone|default=concise}}, Lang={{lang|Rust}}, Empty={{opt|}}",
    );
    let vars = tpl.variables();
    assert_eq!(vars.len(), 3);
    assert_eq!(vars[0].name, "tone");
    assert_eq!(vars[0].default_value.as_deref(), Some("concise"));
    assert_eq!(vars[1].name, "lang");
    assert_eq!(vars[1].default_value.as_deref(), Some("Rust"));
    assert_eq!(vars[2].name, "opt");
    assert_eq!(vars[2].default_value.as_deref(), Some(""));

    let rendered = tpl.render(&BTreeMap::new());
    assert!(rendered.is_complete());
    assert_eq!(rendered.text, "Tone=concise, Lang=Rust, Empty=");
    assert_eq!(rendered.used_defaults, vec!["tone", "lang", "opt"]);
}

#[test]
fn prompt_handles_escaped_delimiters_and_triple_braces() {
    let tpl = PromptTemplate::new(
        "/escape",
        "Escapes",
        r"Literal: \{{not_a_var}}, Real: \\{{name}}, JSON: {{{key}}}",
    );
    let vars = tpl.variables();
    assert_eq!(
        vars.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(),
        vec!["name", "key"]
    );

    let mut values = BTreeMap::new();
    values.insert("name".into(), "Shale".into());
    values.insert("key".into(), "\"ok\":true".into());
    let rendered = tpl.render(&values);
    assert_eq!(
        rendered.text,
        r#"Literal: {{not_a_var}}, Real: \Shale, JSON: {"ok":true}"#
    );
}

#[test]
fn prompt_malformed_and_unclosed_placeholders_never_panic() {
    let cases = [
        "Unclosed {{foo without end",
        "Empty {{}} and spaces {{   }}",
        "Invalid name {{123invalid}} and {{bad name}}",
        "Newline inside {{foo\nbar}} stays literal",
        "Nested {{outer {{inner|ok}}}} keeps outer literal",
        "Unicode 日本語 {{変数}} and {{lang|日本語}} 🚀",
    ];

    for raw in cases {
        let rendered = render_template_with(raw, |_| None);
        assert!(!rendered.text.is_empty());
    }

    let nested = render_template_with("Nested {{outer {{inner|ok}}}}", |_| None);
    assert_eq!(nested.text, "Nested {{outer ok}}");
    assert_eq!(nested.used_defaults, vec!["inner"]);

    let unicode = render_template_with("Hello {{lang|日本語}} 🚀", |_| None);
    assert_eq!(unicode.text, "Hello 日本語 🚀");
}

#[test]
fn prompt_repeated_variable_deduplicated_in_discovery_and_substituted_everywhere() {
    let tpl = PromptTemplate::new(
        "/repeat",
        "Repeated",
        "Write {{lang|Rust}} code in ```{{lang}}``` with {{lang}} idioms.",
    );
    let vars = tpl.variables();
    assert_eq!(vars.len(), 1);
    assert_eq!(vars[0].name, "lang");
    assert_eq!(vars[0].default_value.as_deref(), Some("Rust"));
    assert_eq!(vars[0].occurrences, 3);

    let mut values = BTreeMap::new();
    values.insert("lang".into(), "Go".into());
    let rendered = tpl.render(&values);
    assert_eq!(rendered.text, "Write Go code in ```Go``` with Go idioms.");
    assert_eq!(rendered.resolved_variables, vec!["lang"]);
}

#[test]
fn prompt_builtin_context_resolution_and_strict_mode() {
    let tpl = PromptTemplate::new(
        "/ctx",
        "Context Aware",
        "Date={{date}} Model={{model}} Clip={{clipboard}} Task={{task}}",
    );
    let user_vars = tpl.user_variables();
    assert_eq!(user_vars.len(), 1);
    assert_eq!(user_vars[0].name, "task");
    assert!(!user_vars[0].is_builtin);

    let all_vars = tpl.variables();
    assert_eq!(all_vars.len(), 4);
    assert!(all_vars.iter().take(3).all(|v| v.is_builtin));

    let builtins = PromptBuiltinContext {
        date: Some("2026-12-13".into()),
        model: Some("claude-sonnet-4".into()),
        clipboard: Some("fn main() {}".into()),
        selection: None,
    };
    let mut values = BTreeMap::new();
    values.insert("task".into(), "benchmark".into());
    let rendered = tpl.render_with_context(&values, &builtins);
    assert!(rendered.is_complete());
    assert_eq!(
        rendered.text,
        "Date=2026-12-13 Model=claude-sonnet-4 Clip=fn main() {} Task=benchmark"
    );

    // Strict mode fails when required variables are missing.
    let err = tpl
        .render_strict(&BTreeMap::new())
        .expect_err("missing variables should fail strict render");
    match err {
        PromptError::MissingVariables(missing) => {
            assert_eq!(missing, vec!["date", "model", "clipboard", "task"]);
        }
        other => panic!("unexpected error variant: {other:?}"),
    }
}

#[test]
fn prompt_fuzzy_prefix_search_ranking_and_usage_boost() {
    let mut lib = PromptLibrary::with_defaults();

    // Prefix `/rev` ranks `/review` first.
    let rev = lib.search("/rev");
    assert!(!rev.is_empty());
    assert_eq!(rev[0].template.command, "/review");

    // Fuzzy subsequence `rfct` matches `/refactor`.
    let fuzzy = lib.search("rfct");
    assert!(fuzzy.iter().any(|m| m.template.command == "/refactor"));
    assert_eq!(fuzzy[0].template.command, "/refactor");

    // Tag match `tldr` finds `/summarize`.
    let tag_hits = lib.search("tldr");
    assert!(tag_hits.iter().any(|m| m.template.command == "/summarize"));

    // Usage count promotes frequently used prompts on empty query.
    assert!(lib.record_use("/sql"));
    assert!(lib.record_use("/sql"));
    assert!(lib.record_use("commit"));
    let all_ranked = lib.search("/");
    assert_eq!(all_ranked[0].template.command, "/sql");
    assert_eq!(all_ranked[1].template.command, "/commit");
}

#[test]
fn prompt_json_export_import_roundtrip_and_modes() {
    let mut lib = PromptLibrary::with_defaults();
    let mut custom = PromptTemplate::new(
        "bench",
        "Microbenchmark",
        "Benchmark {{target}} in {{lang|Rust}}",
    );
    custom.category = PromptCategory::Coding;
    custom.tags = vec!["perf".into()];
    lib.upsert(custom).expect("valid custom prompt");

    let exported = lib.export_json().expect("export json");

    // Replace mode into empty library roundtrips cleanly.
    let mut target = PromptLibrary::new();
    let report = target
        .import_json(&exported, PromptImportMode::Replace)
        .expect("import replace");
    assert_eq!(report.added, lib.len());
    assert_eq!(report.updated, 0);
    assert_eq!(report.skipped, 0);
    assert_eq!(target, lib);

    // SkipExisting mode ignores already-present commands.
    let skip_report = target
        .import_json(&exported, PromptImportMode::SkipExisting)
        .expect("import skip existing");
    assert_eq!(skip_report.added, 0);
    assert_eq!(skip_report.updated, 0);
    assert_eq!(skip_report.skipped, lib.len());

    // Merge mode updates existing commands and supports plain JSON arrays.
    let raw_array = r#"[{"id":"custom:bench","command":"bench","title":"Updated Bench","body":"Run bench on {{target}}"}]"#;
    let merge_report = target
        .import_json(raw_array, PromptImportMode::Merge)
        .expect("import plain array");
    assert_eq!(merge_report.updated, 1);
    assert_eq!(
        target.get("/bench").map(|t| t.title.as_str()),
        Some("Updated Bench")
    );
}

#[test]
fn prompt_import_atomic_validation_and_schema_version_check() {
    let mut lib = PromptLibrary::with_defaults();
    let before = lib.clone();

    // Unsupported future schema version fails cleanly.
    let future_schema = r#"{"schema_version": 99, "templates": []}"#;
    assert!(matches!(
        lib.import_json(future_schema, PromptImportMode::Replace),
        Err(PromptError::UnsupportedSchemaVersion { found: 99, .. })
    ));
    assert_eq!(lib, before);

    // Second item invalid -> atomic rollback keeps library unchanged.
    let partially_invalid = r#"[
        {"id":"ok","command":"/ok","title":"Valid","body":"Hello"},
        {"id":"bad","command":"/bad cmd!","title":"Invalid","body":"Oops"}
    ]"#;
    assert!(matches!(
        lib.import_json(partially_invalid, PromptImportMode::Merge),
        Err(PromptError::InvalidCommand(_))
    ));
    assert_eq!(lib, before);
}

#[test]
fn prompt_parse_slash_invocation_and_crud_helpers() {
    assert_eq!(
        parse_slash_invocation("/Review focus on mutex"),
        Some(("/review".into(), "focus on mutex"))
    );
    assert_eq!(
        parse_slash_invocation("  /explain  "),
        Some(("/explain".into(), ""))
    );
    assert_eq!(parse_slash_invocation("plain text"), None);
    assert_eq!(parse_slash_invocation("/"), None);
    assert_eq!(parse_slash_invocation("/bad!cmd arg"), None);

    let mut lib = PromptLibrary::new();
    let tpl = PromptTemplate::new("/hello", "Hello", "Hi {{user|world}}");
    lib.upsert(tpl).expect("insert");
    assert_eq!(lib.len(), 1);
    let removed = lib.remove("hello");
    assert!(removed.is_some());
    assert!(lib.is_empty());
}

#[test]
fn prompt_discover_variables_preserves_order_and_later_default() {
    let vars = discover_template_variables("{{a}} then {{b|x}} then {{a|fallback_a}}");
    assert_eq!(vars.len(), 2);
    assert_eq!(vars[0].name, "a");
    assert_eq!(vars[0].default_value.as_deref(), Some("fallback_a"));
    assert_eq!(vars[0].occurrences, 2);
    assert_eq!(vars[1].name, "b");
    assert_eq!(vars[1].default_value.as_deref(), Some("x"));
}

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

// ============================================================================
// 3. Context-Window Budget, Branch Compaction, Auto-Title & Spend Guardrails
// ============================================================================

fn sample_attachment(kind: AttachmentKind, name: &str, size_bytes: u64) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: name.into(),
        mime_type: match kind {
            AttachmentKind::Image => "image/png".into(),
            AttachmentKind::File | AttachmentKind::TextSnippet => "text/plain".into(),
        },
        kind,
        size_bytes,
        path: None,
        data_base64: None,
    }
}

fn make_turn(conv: ConversationId, role: Role, content: &str) -> Message {
    match role {
        Role::System => Message::system(conv, None, content),
        Role::User => Message::user(conv, None, content),
        Role::Assistant => Message::assistant(
            conv,
            None,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            content,
            MessageStatus::Complete,
        ),
        Role::Tool => {
            let mut m = Message::user(conv, None, content);
            m.role = Role::Tool;
            m
        }
    }
}

#[test]
fn context_budget_status_transitions_healthy_warning_critical() {
    let healthy = ContextWindowBudget::from_counts(500, 1_000);
    assert_eq!(healthy.status, BudgetStatus::Healthy);
    assert!((healthy.utilization_pct - 50.0).abs() < 1e-6);
    assert_eq!(healthy.remaining_tokens, 500);
    assert!(!healthy.is_over_budget());
    assert!(!healthy.should_suggest_compaction());

    let warning = ContextWindowBudget::from_counts(750, 1_000);
    assert_eq!(warning.status, BudgetStatus::Warning);
    assert!(!warning.should_suggest_compaction());

    let suggest_compact = ContextWindowBudget::from_counts(850, 1_000);
    assert_eq!(suggest_compact.status, BudgetStatus::Warning);
    assert!(suggest_compact.should_suggest_compaction());

    let critical = ContextWindowBudget::from_counts(900, 1_000);
    assert_eq!(critical.status, BudgetStatus::Critical);
    assert!(critical.should_suggest_compaction());

    let over = ContextWindowBudget::from_counts(1_250, 1_000);
    assert_eq!(over.status, BudgetStatus::Critical);
    assert_eq!(over.remaining_tokens, 0);
    assert!(over.is_over_budget());
    assert!(over.utilization_pct > 120.0);
}

#[test]
fn context_budget_zero_limit_and_custom_thresholds_edge_cases() {
    let empty_zero = ContextWindowBudget::from_counts(0, 0);
    assert_eq!(empty_zero.status, BudgetStatus::Healthy);
    assert_eq!(empty_zero.utilization_pct, 0.0);

    let used_zero = ContextWindowBudget::from_counts(10, 0);
    assert_eq!(used_zero.status, BudgetStatus::Critical);
    assert!(used_zero.is_over_budget());

    let custom = ContextWindowBudget::from_counts_with_thresholds(
        600,
        1_000,
        BudgetThresholds {
            warning_pct: 50.0,
            critical_pct: 80.0,
        },
    );
    assert_eq!(custom.status, BudgetStatus::Warning);
}

#[test]
fn context_budget_breakdown_counts_system_history_attachments_draft_without_double_count() {
    let conv = ConversationId::new();
    let u1 = make_turn(
        conv,
        Role::User,
        "Explain how Myers diff finds the middle snake.",
    );
    let a1 = make_turn(
        conv,
        Role::Assistant,
        "Myers searches forward and backward diagonals until paths overlap in linear space.",
    );
    let path = vec![&u1, &a1];
    let attachments = vec![
        sample_attachment(AttachmentKind::Image, "arch.png", 120_000),
        sample_attachment(AttachmentKind::File, "diff.rs", 4_000),
    ];

    let large_model = calculate_context_budget(
        Some("You are a Rust systems engineer."),
        &path,
        "Can you benchmark it?",
        &attachments,
        200_000,
    );
    assert!(large_model.breakdown.system_tokens > 0);
    assert!(large_model.breakdown.history_tokens > 0);
    assert!(large_model.breakdown.attachment_tokens > 1_000);
    assert!(large_model.breakdown.draft_tokens > 0);
    assert_eq!(large_model.used_tokens, large_model.breakdown.total());
    assert_eq!(large_model.status, BudgetStatus::Healthy);

    // Switching to a tiny 1k local context window immediately flips status to Critical.
    let small_model = calculate_context_budget(
        Some("You are a Rust systems engineer."),
        &path,
        "Can you benchmark it?",
        &attachments,
        1_000,
    );
    assert_eq!(small_model.used_tokens, large_model.used_tokens);
    assert_eq!(small_model.status, BudgetStatus::Critical);
    assert!(small_model.is_over_budget());
}

#[test]
fn branch_compaction_keeps_system_pinned_and_recent_turns_deterministically() {
    let conv = ConversationId::new();
    let sys = make_turn(conv, Role::System, "System persona rules.");
    let m1 = make_turn(
        conv,
        Role::User,
        "Turn 1: initial question about architecture.",
    );
    let m2 = make_turn(
        conv,
        Role::Assistant,
        "Turn 2: pinned critical ADR decision.",
    );
    let m3 = make_turn(conv, Role::User, "Turn 3: follow-up details.");
    let m4 = make_turn(conv, Role::Assistant, "Turn 4: long explanation text.");
    let m5 = make_turn(conv, Role::User, "Turn 5: recent question.");
    let m6 = make_turn(conv, Role::Assistant, "Turn 6: recent answer.");

    let path = vec![&sys, &m1, &m2, &m3, &m4, &m5, &m6];
    let pinned = vec![m2.id];
    let config = CompactionConfig {
        keep_recent_turns: 2,
        target_utilization_pct: 50.0,
        summary_token_reserve: 16,
        min_compact_messages: 2,
    };

    let plan = plan_branch_compaction(&path, &pinned, &config);
    assert!(plan.should_compact());
    assert_eq!(plan.preserved_system_messages, vec![sys.id]);
    assert_eq!(plan.preserved_pinned_messages, vec![m2.id]);
    assert_eq!(plan.messages_to_summarize, vec![m1.id, m3.id, m4.id]);
    assert_eq!(plan.preserved_recent_messages, vec![m5.id, m6.id]);
    assert!(plan.tokens_to_compact > 0);

    // Re-running yields identical deterministic plan.
    let plan2 = plan_branch_compaction(&path, &pinned, &config);
    assert_eq!(plan, plan2);

    // Summarization prompt includes all targeted turns.
    let prompt = build_compaction_prompt(&[&m1, &m3, &m4]);
    assert!(prompt.contains("Key Decisions"));
    assert!(prompt.contains("Turn 1"));
    assert!(prompt.contains("Turn 4"));
}

#[test]
fn branch_compaction_noop_when_insufficient_eligible_turns() {
    let conv = ConversationId::new();
    let sys = make_turn(conv, Role::System, "System");
    let u1 = make_turn(conv, Role::User, "Hello");
    let a1 = make_turn(conv, Role::Assistant, "World");
    let path = vec![&sys, &u1, &a1];

    let plan = plan_branch_compaction(&path, &[], &CompactionConfig::default());
    assert!(!plan.should_compact());
    assert!(plan.messages_to_summarize.is_empty());
    assert_eq!(plan.estimated_tokens_after, plan.tokens_before);
    assert_eq!(plan.estimated_tokens_saved, 0);
}

#[test]
fn branch_compaction_for_budget_selects_minimal_prefix_to_meet_target() {
    let conv = ConversationId::new();
    let filler = "word ".repeat(80);
    let turns: Vec<Message> = (0..10)
        .map(|i| {
            let role = if i % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            };
            make_turn(conv, role, &format!("Turn {i}: {filler}"))
        })
        .collect();
    let refs: Vec<&Message> = turns.iter().collect();

    let cfg = CompactionConfig {
        keep_recent_turns: 2,
        target_utilization_pct: 50.0,
        summary_token_reserve: 40,
        min_compact_messages: 2,
    };

    // Huge context window -> already under 50% target -> no compaction needed.
    let ample = plan_branch_compaction_for_budget(&refs, &[], 100_000, &cfg);
    assert!(!ample.should_compact());

    // Tight context window -> compacts oldest turns until projected <= 50% of limit.
    let total_tokens = ample.tokens_before;
    let tight_limit = total_tokens; // currently 100% utilized, target is 50%
    let tight = plan_branch_compaction_for_budget(&refs, &[], tight_limit, &cfg);
    assert!(tight.should_compact());
    assert!(tight.messages_to_summarize.len() >= 2);
    assert!(tight.messages_to_summarize.len() <= 8);
    assert!(tight.estimated_tokens_after <= tight_limit / 2);
    // Selected messages are strictly the oldest chronological prefix.
    for (idx, id) in tight.messages_to_summarize.iter().enumerate() {
        assert_eq!(*id, turns[idx].id);
    }
}

#[test]
fn auto_title_strips_markdown_fenced_code_and_urls_and_title_cases() {
    let messy = "\
## Please help me debug **async** `tokio::select` deadlock!
Check https://example.com/docs/tokio and [this guide](https://rust-lang.org/book):
![diagram](https://img.example.com/flow.png)
```rust
fn main() {
    panic!(\"should never appear in title\");
}
```";

    let title = generate_auto_title(messy);
    assert!(title.chars().count() <= DEFAULT_AUTO_TITLE_MAX_CHARS);
    assert!(!title.contains("https://"));
    assert!(!title.contains("panic"));
    assert!(!title.contains("**"));
    assert!(!title.contains('#'));
    assert!(!title.contains('`'));
    assert_eq!(title, "Debug Async tokio::select Deadlock");
}

#[test]
fn auto_title_preserves_acronyms_camel_case_and_enforces_52_char_cap() {
    let prompt = "Can you optimize sqlite fts and gpui api for ConversationTree search across huge local repositories with zero latency?";
    let title = generate_auto_title(prompt);
    assert!(
        title.chars().count() <= 52,
        "title exceeded 52 chars ({}): {title}",
        title.chars().count()
    );
    assert!(title.contains("SQLite"));
    assert!(title.contains("FTS"));
    assert!(title.contains("GPUI"));
    assert!(title.contains("API"));
    assert!(title.ends_with('…'));

    let camel_prompt = "Refactor ConversationTree sibling switching in gpui";
    let camel_title = generate_auto_title(camel_prompt);
    assert_eq!(
        camel_title,
        "Refactor ConversationTree Sibling Switching in GPUI"
    );
    assert!(camel_title.chars().count() <= 52);

    // Deterministic output across repeated calls.
    assert_eq!(title, generate_auto_title(prompt));
}

#[test]
fn auto_title_fallbacks_cleanly_on_empty_url_only_and_unicode_prompts() {
    assert_eq!(generate_auto_title(""), FALLBACK_CONVERSATION_TITLE);
    assert_eq!(
        generate_auto_title("   \n\t  "),
        FALLBACK_CONVERSATION_TITLE
    );
    assert_eq!(
        generate_auto_title("https://example.com/only-a-url"),
        FALLBACK_CONVERSATION_TITLE
    );
    assert_eq!(
        generate_auto_title("```rust\nlet x = 1;\n```"),
        FALLBACK_CONVERSATION_TITLE
    );

    // Unicode / CJK prompt truncates cleanly on char boundaries without panicking.
    let cjk = "日本語のテキスト検索エンジンを最適化するためのインデックス設計とメモリ使用量の削減方法について教えてください";
    let cjk_title = generate_auto_title_with_max_chars(cjk, 20);
    assert!(cjk_title.chars().count() <= 20);
    assert!(!cjk_title.is_empty());
}

#[test]
fn auto_title_strips_inline_code_statements_and_html_tags() {
    let prompt = "<div>Fix error</div> when running `let x = foo(); bar(x);` in postgres";
    let title = generate_auto_title(prompt);
    assert!(!title.contains("<div>"));
    assert!(!title.contains("foo()"));
    assert!(title.contains("Postgres"));
    assert!(title.chars().count() <= DEFAULT_AUTO_TITLE_MAX_CHARS);
}

#[test]
fn spend_guardrail_evaluates_ok_soft_and_hard_limits_with_projection() {
    let guard = SpendGuardrail::from_budget_ratio(25.0, 0.80);
    assert!((guard.soft_limit_usd - 20.0).abs() < 1e-9);
    assert!((guard.hard_limit_usd - 25.0).abs() < 1e-9);

    let ok = guard.evaluate(SpendScope::Monthly, 12.50, 0.50);
    assert_eq!(ok.status, SpendStatus::Ok);
    assert!(!ok.should_warn);
    assert!(!ok.should_block);
    assert!((ok.utilization_pct - 52.0).abs() < 1e-6);
    assert!((ok.remaining_before_hard_usd - 12.0).abs() < 1e-6);

    // Projected turn pushes spend from $19.80 -> $20.10 (crosses $20 soft limit).
    let soft = guard.evaluate(SpendScope::Monthly, 19.80, 0.30);
    assert_eq!(soft.status, SpendStatus::SoftLimitReached);
    assert!(soft.should_warn);
    assert!(!soft.should_block);

    // Exact $25.00 hits hard limit cleanly despite floating-point representation.
    let hard = guard.evaluate(SpendScope::Monthly, 24.70, 0.30);
    assert_eq!(hard.status, SpendStatus::HardLimitReached);
    assert!(hard.should_warn);
    assert!(hard.should_block);
    assert_eq!(hard.remaining_before_hard_usd, 0.0);
}

#[test]
fn spend_guardrail_transition_fires_once_per_threshold_crossing() {
    let guard = SpendGuardrail::new(20.0, 25.0);

    // Staying below soft limit -> no crossing.
    let t1 = guard.evaluate_transition(SpendScope::Monthly, 5.0, 15.0);
    assert_eq!(t1.newly_crossed, None);

    // Crossing 80% ($20) -> fires SoftLimitReached once.
    let t2 = guard.evaluate_transition(SpendScope::Monthly, 19.5, 20.5);
    assert_eq!(t2.newly_crossed, Some(SpendStatus::SoftLimitReached));

    // Subsequent spend still in [20, 25) -> does NOT re-fire.
    let t3 = guard.evaluate_transition(SpendScope::Monthly, 20.5, 23.0);
    assert_eq!(t3.newly_crossed, None);
    assert_eq!(t3.status, SpendStatus::SoftLimitReached);

    // Crossing 100% ($25) -> fires HardLimitReached once.
    let t4 = guard.evaluate_transition(SpendScope::Monthly, 23.0, 25.2);
    assert_eq!(t4.newly_crossed, Some(SpendStatus::HardLimitReached));

    // Further spend past hard limit -> does NOT re-fire.
    let t5 = guard.evaluate_transition(SpendScope::Monthly, 25.2, 28.0);
    assert_eq!(t5.newly_crossed, None);
    assert!(t5.should_block);
}

#[test]
fn spend_guardrail_combined_session_monthly_and_sanitization() {
    // NaN / negative limits sanitize safely to disabled (0.0) without panicking.
    let disabled = SpendGuardrail::new(f64::NAN, -10.0);
    let eval = disabled.evaluate(SpendScope::Session, 999.0, 10.0);
    assert_eq!(eval.status, SpendStatus::Ok);
    assert!(!eval.should_block);

    // Soft > Hard clamps soft to hard.
    let clamped = SpendGuardrail::new(50.0, 10.0);
    assert_eq!(clamped.soft_limit_usd, 10.0);
    assert_eq!(clamped.hard_limit_usd, 10.0);

    // Combined session + monthly takes the stricter status.
    let session_guard = SpendGuardrail::new(1.0, 2.0);
    let monthly_guard = SpendGuardrail::new(20.0, 25.0);
    let combined =
        evaluate_session_and_monthly_spend(&session_guard, 1.90, &monthly_guard, 5.0, 0.25);
    assert_eq!(combined.session.status, SpendStatus::HardLimitReached);
    assert_eq!(combined.monthly.status, SpendStatus::Ok);
    assert_eq!(combined.effective_status, SpendStatus::HardLimitReached);
    assert!(combined.should_block);
}

#[test]
fn prompt_validation_rejects_empty_title_body_and_invalid_commands() {
    let mut lib = PromptLibrary::new();

    let empty_cmd = PromptTemplate::new("/", "Title", "Body");
    assert!(matches!(
        lib.upsert(empty_cmd),
        Err(PromptError::InvalidCommand(_))
    ));

    let bad_chars = PromptTemplate::new("/bad cmd!", "Title", "Body");
    assert!(matches!(
        lib.upsert(bad_chars),
        Err(PromptError::InvalidCommand(_))
    ));

    let empty_title = PromptTemplate::new("/valid", "   ", "Body");
    assert!(matches!(
        lib.upsert(empty_title),
        Err(PromptError::EmptyTitle)
    ));

    let empty_body = PromptTemplate::new("/valid", "Title", "\n\t ");
    assert!(matches!(
        lib.upsert(empty_body),
        Err(PromptError::EmptyBody)
    ));
}

#[test]
fn prompt_fuzzy_search_scales_smoothly_across_1000_templates() {
    let mut lib = PromptLibrary::with_defaults();
    for i in 0..1_000 {
        let mut tpl = PromptTemplate::new(
            format!("snippet_{i}"),
            format!("Developer Workflow Snippet {i}"),
            format!("Run step {i} on {{{{target}}}}"),
        );
        tpl.tags = vec![format!("tag{i}"), "workflow".into()];
        lib.upsert(tpl).expect("valid synthetic template");
    }

    let start = Instant::now();
    let hits = lib.search("rev");
    let elapsed = start.elapsed();

    assert!(!hits.is_empty());
    assert_eq!(hits[0].template.command, "/review");
    assert!(
        elapsed.as_millis() < 50,
        "1,000-template fuzzy search took too long: {elapsed:?}"
    );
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

#[test]
fn context_budget_whitespace_system_and_empty_draft_contribute_zero_tokens() {
    let budget = calculate_context_budget(Some("   \n\t "), &[], "", &[], 128_000);
    assert_eq!(budget.used_tokens, 0);
    assert_eq!(budget.remaining_tokens, 128_000);
    assert_eq!(budget.utilization_pct, 0.0);
    assert_eq!(budget.status, BudgetStatus::Healthy);
    assert_eq!(budget.breakdown.system_tokens, 0);
    assert_eq!(budget.breakdown.history_tokens, 0);
    assert_eq!(budget.breakdown.attachment_tokens, 0);
    assert_eq!(budget.breakdown.draft_tokens, 0);
}

#[test]
fn branch_compaction_preserves_pinned_messages_even_among_oldest_or_tail_turns() {
    let conv = ConversationId::new();
    let t0 = make_turn(conv, Role::User, "Pinned first turn");
    let t1 = make_turn(conv, Role::Assistant, "Old unpinned 1");
    let t2 = make_turn(conv, Role::User, "Old unpinned 2");
    let t3 = make_turn(conv, Role::Assistant, "Pinned middle turn");
    let t4 = make_turn(conv, Role::User, "Recent unpinned 1");
    let t5 = make_turn(conv, Role::Assistant, "Pinned last turn");

    let path = vec![&t0, &t1, &t2, &t3, &t4, &t5];
    let pinned = vec![t0.id, t3.id, t5.id];
    let cfg = CompactionConfig {
        keep_recent_turns: 1,
        target_utilization_pct: 50.0,
        summary_token_reserve: 12,
        min_compact_messages: 2,
    };

    let plan = plan_branch_compaction(&path, &pinned, &cfg);
    assert!(plan.should_compact());
    assert_eq!(plan.preserved_pinned_messages, vec![t0.id, t3.id, t5.id]);
    assert_eq!(plan.messages_to_summarize, vec![t1.id, t2.id]);
    assert_eq!(plan.preserved_recent_messages, vec![t4.id]);
}
