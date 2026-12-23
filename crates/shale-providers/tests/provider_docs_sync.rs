//! Keeps the preset and local-runtime tables in the user docs in sync with
//! `builtin_provider_presets()` and `default_local_runtime_targets()`.

use shale_providers::{
    LocalProbeKind, LocalRuntimeTarget, PresetCategory, ProviderPreset, builtin_provider_presets,
    default_local_runtime_targets, presets_by_category,
};

const PROVIDERS_DOC: &str = include_str!("../../../docs/PROVIDERS.md");
const README: &str = include_str!("../../../README.md");

/// Returns the body rows of the table under the `### heading` line, without the
/// header and separator rows. `lines()` also strips `\r` from CRLF checkouts.
fn table_rows_under(heading: &str) -> Vec<&'static str> {
    PROVIDERS_DOC
        .lines()
        .skip_while(|line| *line != heading)
        .skip(1)
        .take_while(|line| !line.starts_with('#'))
        .filter(|line| line.starts_with('|'))
        .skip(2)
        .collect()
}

fn preset_row(preset: &ProviderPreset) -> String {
    let env_var = if preset.api_key_env_hint.is_empty() {
        "None".to_owned()
    } else {
        format!("`{}`", preset.api_key_env_hint)
    };
    format!(
        "| **{}** (`{}`) | `{}` | `{}` | {env_var} |",
        preset.display_name, preset.id, preset.base_url, preset.keychain_account
    )
}

fn runtime_row(target: &LocalRuntimeTarget) -> String {
    let base = &target.base_url;
    let probe = match target.probe_kind {
        LocalProbeKind::OllamaTags => format!("`GET {base}/api/tags`"),
        LocalProbeKind::OpenAiModels => format!("`GET {base}/models`"),
        LocalProbeKind::KoboldCpp => {
            let root = base.trim_end_matches("/v1");
            format!("`GET {base}/models`, then `GET {root}/api/v1/model`")
        }
    };
    format!(
        "| **{}** (`{}`) | {probe} |",
        target.display_name, target.preset_id
    )
}

#[test]
fn providers_doc_lists_every_builtin_preset() {
    for (heading, category) in [
        ("### Cloud Presets", PresetCategory::Cloud),
        ("### Gateway Presets", PresetCategory::Gateway),
        ("### Local Presets", PresetCategory::Local),
    ] {
        let expected: Vec<String> = presets_by_category(category)
            .iter()
            .map(preset_row)
            .collect();
        assert_eq!(
            table_rows_under(heading),
            expected,
            "docs/PROVIDERS.md `{heading}` table is out of sync with builtin_provider_presets()"
        );
    }
}

#[test]
fn providers_doc_lists_every_discoverable_local_runtime() {
    let expected: Vec<String> = default_local_runtime_targets()
        .iter()
        .map(runtime_row)
        .collect();
    assert_eq!(
        table_rows_under("### Local Runtime Discovery (8 Runtimes, On Demand)"),
        expected,
        "docs/PROVIDERS.md discovery table is out of sync with default_local_runtime_targets()"
    );
}

#[test]
fn docs_state_the_real_preset_counts() {
    let total = builtin_provider_presets().len();
    let local = presets_by_category(PresetCategory::Local).len();
    let counts = format!("{total} presets ({} cloud + {local} local)", total - local);
    for (path, text) in [("docs/PROVIDERS.md", PROVIDERS_DOC), ("README.md", README)] {
        assert!(text.contains(&counts), "{path} must state `{counts}`");
    }
}
