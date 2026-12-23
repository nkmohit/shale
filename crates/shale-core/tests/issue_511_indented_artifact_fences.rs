//! Regression tests for Issue #511: fenced artifacts inside list items must have the list
//! indentation removed, at any nesting depth, exactly as CommonMark defines the code text.

use shale_core::{
    ConversationId, DetectedArtifact, Message, MessageStatus, ProviderKind,
    extract_fenced_artifacts, extract_message_artifacts,
};

/// Extracts the single artifact that `markdown` is expected to contain.
fn only_artifact(markdown: &str) -> DetectedArtifact {
    let mut artifacts = extract_fenced_artifacts(markdown);
    assert_eq!(artifacts.len(), 1, "artifacts of {markdown:?}");
    artifacts.remove(0)
}

fn contents(markdown: &str) -> Vec<String> {
    extract_fenced_artifacts(markdown)
        .into_iter()
        .map(|artifact| artifact.content)
        .collect()
}

#[test]
fn fence_in_numbered_step_loses_the_list_indentation() {
    let markdown =
        "1. Create `main.py`:\n   ```python\n   def main():\n       print(\"hi\")\n   ```\n";
    let artifact = only_artifact(markdown);
    assert_eq!(artifact.content, "def main():\n    print(\"hi\")");
    assert_eq!(artifact.language.as_deref(), Some("python"));
    assert_eq!(artifact.line_count, 2);
    assert!(artifact.closed);
    assert_eq!(
        &markdown[artifact.byte_range()],
        "   ```python\n   def main():\n       print(\"hi\")\n   ```\n"
    );
}

#[test]
fn fence_in_second_level_list_item_is_extracted() {
    let artifact = only_artifact(
        "- L1\n    - L2:\n      ```bash\n      if true; then\n        echo hi\n      fi\n      ```\n",
    );
    assert_eq!(artifact.language.as_deref(), Some("bash"));
    assert_eq!(artifact.content, "if true; then\n  echo hi\nfi");
}

#[test]
fn deeply_nested_and_sibling_fences_are_extracted_in_order() {
    let markdown = "\
1. one

   ```yaml
   a:
     b: 1
   ```

2. two
   - nested
     1. deeper

        ~~~yaml
        c:

          d: 2
        ~~~
   - after

     ```yaml
     e: 3
     ```

```yaml
f: 4
```
";
    assert_eq!(
        contents(markdown),
        ["a:\n  b: 1", "c:\n\n  d: 2", "e: 3", "f: 4"]
    );
}

#[test]
fn wide_and_two_digit_markers_set_the_content_offset() {
    assert_eq!(
        contents("10. ten\n\n    ```sh\n    a\n      b\n    ```\n"),
        ["a\n  b"]
    );
    assert_eq!(contents("-   wide\n\n    ```sh\n    a\n    ```\n"), ["a"]);
}

#[test]
fn only_up_to_the_opening_fence_indentation_is_removed() {
    // CommonMark examples 131 to 133.
    assert_eq!(contents(" ```\n aaa\naaa\n```\n"), ["aaa\naaa"]);
    assert_eq!(
        contents("  ```\naaa\n  aaa\naaa\n  ```\n"),
        ["aaa\naaa\naaa"]
    );
    assert_eq!(
        contents("   ```\n   aaa\n    aaa\n  aaa\n   ```\n"),
        ["aaa\n aaa\naaa"]
    );
    // Inside a list item the fence may be indented further than the item's content.
    assert_eq!(
        contents("- a\n\n    ```\n    x\n      y\n   z\n    ```\n"),
        ["x\n  y\nz"]
    );
}

#[test]
fn tabs_count_as_columns_up_to_the_next_tab_stop() {
    assert_eq!(
        contents("-\ttabbed\n\n\t```make\n\tall:\n\t\techo hi\n\t```\n"),
        ["all:\n\techo hi"]
    );
    // The item's content starts at column 2, so half of the tab belongs to the code.
    assert_eq!(contents("- a\n  ```\n\tx\n  ```\n"), ["  x"]);
    // At the top level a tab is four columns, which is indented code and not a fence.
    assert_eq!(contents("\t```\n\tx\n\t```\n"), Vec::<String>::new());
}

#[test]
fn four_extra_columns_are_indented_code_or_paragraph_text() {
    assert_eq!(
        contents("- a\n\n      ```\n      x\n      ```\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        contents("text\n    ```\n    x\n    ```\n"),
        Vec::<String>::new()
    );
    // A closing fence may be indented by at most three columns relative to the item.
    assert_eq!(
        contents("- a\n  ```\n  x\n      ```\n  ```\n"),
        ["x\n    ```"]
    );
}

#[test]
fn fence_on_the_marker_line_is_extracted_without_the_marker() {
    let markdown = "- ```rust\n  fn a() {}\n  ```\n";
    let artifact = only_artifact(markdown);
    assert_eq!(artifact.content, "fn a() {}");
    assert_eq!(
        &markdown[artifact.byte_range()],
        "```rust\n  fn a() {}\n  ```\n"
    );
}

#[test]
fn leaving_the_list_item_ends_an_unclosed_fence() {
    let artifact = only_artifact("- a\n  ```sh\n  echo hi\n\nAfter the list.\n");
    assert_eq!(artifact.content, "echo hi\n");
    assert!(
        artifact.closed,
        "no more text can join it, so it is not streaming"
    );
}

#[test]
fn numbered_line_inside_a_paragraph_does_not_open_a_list() {
    // Only a list that starts at 1 interrupts a paragraph. The fence is therefore at the top
    // level and just its own three columns are removed.
    assert_eq!(
        contents("It was\n1984. A year\n   ```\n       x\n   ```\n"),
        ["    x"]
    );
    assert_eq!(
        contents("Steps:\n1. a\n    - b\n      ```\n      x\n      ```\n"),
        ["x"]
    );
}

#[test]
fn blockquoted_fences_are_still_not_artifacts() {
    assert_eq!(
        contents("> ```\n> quoted\n> ```\n\n```\nplain\n```\n"),
        ["plain"]
    );
    assert_eq!(
        contents("- > ```\n  > quoted\n\n  ```\n  plain\n  ```\n"),
        ["plain"]
    );
}

#[test]
fn crlf_line_endings_are_kept_inside_the_code() {
    assert_eq!(
        contents("1. a\r\n   ```py\r\n   x\r\n\r\n     y\r\n   ```\r\n"),
        ["x\r\n\r\n  y"]
    );
}

#[test]
fn streaming_fence_in_a_list_grows_without_indentation_flicker() {
    let open_fence = "1. a\n   - b\n     ```python\n";
    let code = "     def f():\n\n         return 1\n";
    let expected = "def f():\n\n    return 1\n";
    for (end, _) in code.char_indices() {
        let artifact = only_artifact(&format!("{open_fence}{}", &code[..end]));
        assert!(!artifact.closed);
        assert_eq!(artifact.language.as_deref(), Some("python"));
        assert!(
            expected.starts_with(&artifact.content),
            "{:?} is not a prefix of the final code",
            artifact.content
        );
    }

    let streaming = only_artifact(&format!("{open_fence}{code}"));
    assert_eq!(streaming.content, expected);
    assert!(!streaming.closed);

    let done = only_artifact(&format!("{open_fence}{code}     ```"));
    assert_eq!(done.content, expected.trim_end());
    assert!(done.closed);

    let just_opened = only_artifact(open_fence.trim_end());
    assert_eq!(just_opened.content, "");
    assert!(!just_opened.closed);
}

#[test]
fn long_script_in_a_numbered_step_becomes_a_dedented_message_artifact() {
    let script: Vec<String> = (0..12)
        .map(|index| format!("{}step_{index}()", "    ".repeat(index % 3)))
        .collect();
    let indented: String = script
        .iter()
        .map(|line| format!("      {line}\n"))
        .collect();
    let message = Message::assistant(
        ConversationId::new(),
        None,
        ProviderKind::OpenAi,
        "model",
        format!("- Setup\n    - Create the script:\n      ```python\n{indented}      ```\n"),
        MessageStatus::Complete,
    );
    let artifacts = extract_message_artifacts(&message);
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0].content, script.join("\n"));
    assert_eq!(artifacts[0].line_count, 12);
}

#[test]
fn hostile_nesting_is_scanned_in_linear_time() {
    // Unbounded container tracking would take minutes on these inputs.
    let markers = format!("{}x\n{}", "- ".repeat(50_000), "\n".repeat(50_000));
    assert!(extract_fenced_artifacts(&markers).is_empty());
    let quotes = "> ".repeat(100_000);
    assert!(extract_fenced_artifacts(&quotes).is_empty());
}
