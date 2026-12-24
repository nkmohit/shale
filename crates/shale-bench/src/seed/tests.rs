use super::corpus::generate_corpus;
use super::sqlite::sanitize_fts5_query;
use super::text::{CodeLang, generate_fenced_code_block};
use super::{DEFAULT_SEED, SeedConfig};

#[test]
fn seed_generator_is_byte_for_byte_deterministic() {
    let cfg = SeedConfig::custom(DEFAULT_SEED, 250, 25);
    let a = generate_corpus(cfg).expect("first seed run");
    let b = generate_corpus(cfg).expect("second seed run");
    assert_eq!(a, b);
    assert_eq!(a.total_messages, 250);
    assert_eq!(a.total_conversations, 10);

    let json_a = serde_json::to_string(&a).expect("serialize a");
    let json_b = serde_json::to_string(&b).expect("serialize b");
    assert_eq!(json_a, json_b);
}

#[test]
fn code_blocks_respect_15_to_80_line_bounds_across_all_languages() {
    for &lang in CodeLang::ALL {
        for target in [15usize, 32, 80] {
            let block = generate_fenced_code_block(lang, target, "sqlite", "wal", 4);
            let all_lines: Vec<&str> = block.lines().collect();
            // Opening ```lang + `target` inner lines + closing ```
            assert_eq!(all_lines.len(), target + 2);
            assert!(all_lines[0].starts_with("```"));
            assert_eq!(all_lines[all_lines.len() - 1], "```");
        }
    }
}

#[test]
fn fts5_sanitizer_neutralizes_punctuation_and_operators() {
    assert_eq!(sanitize_fts5_query("   "), None);
    assert_eq!(
        sanitize_fts5_query("a-b OR NEAR( \"unbalanced"),
        Some("\"ab\" \"OR\" \"NEAR\" \"unbalanced\"".to_owned())
    );
    assert_eq!(
        sanitize_fts5_query("checkpoint* sqlite"),
        Some("checkpoint* \"sqlite\"".to_owned())
    );
    assert_eq!(
        sanitize_fts5_query("\"frame windows\""),
        Some("\"frame windows\"".to_owned())
    );
}
