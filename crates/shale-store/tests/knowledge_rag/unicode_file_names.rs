use std::fs;

use super::mem_store;
use tempfile::tempdir;

#[test]
fn list_indexed_files_ignores_unicode_case_and_normalization_form() {
    let dir = tempdir().expect("tempdir");
    let docs = dir.path().join("docs");
    fs::create_dir_all(&docs).expect("docs dir");
    for name in ["Résumé.md", "cafe\u{301}.md", "my_file.md", "my-file.md"] {
        fs::write(docs.join(name), "some indexed text\n").expect("write");
    }

    let store = mem_store();
    let folder = store.add_knowledge_folder("Über", &docs).expect("add");
    store.index_knowledge_folder(&folder.id).expect("index");

    let paths = |query: &str, limit: usize| -> Vec<String> {
        store
            .list_indexed_files(query, limit)
            .expect("list")
            .into_iter()
            .map(|file| file.relative_path)
            .collect()
    };
    assert_eq!(paths("résumé", 50).len(), 1);
    assert_eq!(paths("RE\u{301}SUME\u{301}", 50).len(), 1);
    assert_eq!(paths("café", 50).len(), 1);
    assert_eq!(paths("über", 50).len(), 4);
    // The query is a literal substring, so `_` is not a wildcard.
    assert_eq!(paths("my_file", 50), ["my_file.md"]);
    // The limit counts matches, not scanned rows.
    assert_eq!(paths("résumé", 1).len(), 1);
    assert_eq!(paths("", 2).len(), 2);
}
