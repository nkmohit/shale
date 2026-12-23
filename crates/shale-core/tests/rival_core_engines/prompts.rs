use super::*;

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
fn slash_argument_keeps_first_line_indentation() {
    assert_eq!(
        parse_slash_invocation("/explain\n    if x:\n        y()\n"),
        Some(("/explain".into(), "    if x:\n        y()"))
    );
}

#[test]
fn variables_to_ask_adds_builtins_without_value_or_default() {
    let tpl = PromptTemplate::new(
        "/tr",
        "Translate",
        "{{selection}} {{clipboard|none}} {{model}} {{lang|French}} {{date}}",
    );
    let builtins = PromptBuiltinContext {
        date: Some("2026-12-20".into()),
        ..PromptBuiltinContext::default()
    };
    let names: Vec<_> = tpl
        .variables_to_ask(&builtins)
        .into_iter()
        .map(|v| v.name)
        .collect();
    assert_eq!(names, ["selection", "model", "lang"]);
}

#[test]
fn default_on_a_later_occurrence_fills_earlier_ones() {
    let tpl = PromptTemplate::new("/d", "Default", "{{lang}} and {{lang|Rust}}");
    let rendered = tpl.render(&BTreeMap::new());
    assert_eq!(rendered.text, "Rust and Rust");
    assert!(rendered.is_complete());
}
