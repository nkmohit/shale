//! Regression tests for Issue #511: fenced artifacts inside list items must have the list
//! indentation removed, at any nesting depth, without changing how the code lines are indented
//! relative to each other.

use proptest::prelude::*;
use shale_core::markdown::{MarkdownBlockKind, split_markdown_blocks};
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
    // The inputs of CommonMark examples 131 to 133. CommonMark dedents each line on its own,
    // which would change the code: only the indentation that all lines share is removed.
    assert_eq!(contents(" ```\n aaa\naaa\n```\n"), [" aaa\naaa"]);
    assert_eq!(
        contents("  ```\naaa\n  aaa\naaa\n  ```\n"),
        ["aaa\n  aaa\naaa"]
    );
    assert_eq!(
        contents("   ```\n   aaa\n    aaa\n  aaa\n   ```\n"),
        [" aaa\n  aaa\naaa"]
    );
    // Inside a list item the fence may be indented further than the item's content.
    assert_eq!(
        contents("- a\n\n    ```\n    x\n      y\n   z\n    ```\n"),
        [" x\n   y\nz"]
    );
}

#[test]
fn tabs_count_as_columns_up_to_the_next_tab_stop() {
    assert_eq!(
        contents("-\ttabbed\n\n\t```make\n\tall:\n\t\techo hi\n\t```\n"),
        ["all:\n\techo hi"]
    );
    // The item's content starts at column 2, so half of the tab belongs to the code.
    // It stays a tab, as in the recipe of a Makefile.
    assert_eq!(contents("- a\n  ```\n\tx\n  ```\n"), ["\tx"]);
    assert_eq!(
        contents("1. a\n   ```make\n   build:\n\tgo build\n   ```\n"),
        ["build:\n\tgo build"]
    );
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

/// A file name and its code.
type NamedFile = (String, String);

/// Named files as the extraction before #511 found them: it paired the fences of the top-level
/// block splitter, which ignores list items. It kept all indentation, so what all code lines
/// share is removed here, up to the indentation of the opening fence.
fn files_before_511(markdown: &str) -> Vec<NamedFile> {
    split_markdown_blocks(markdown)
        .iter()
        .filter_map(|block| {
            let MarkdownBlockKind::CodeFence { closed, .. } = block.kind else {
                return None;
            };
            let text = block.as_str(markdown).replace("\r\n", "\n");
            let text = if closed { text.trim_end() } else { &text };
            let lines: Vec<&str> = text.split('\n').collect();
            let (_, name) = lines.first()?.split_once(':')?;
            let code = lines.get(1..lines.len() - usize::from(closed))?;
            let shared = code
                .iter()
                .filter(|line| {
                    !line.trim().is_empty() && !line.trim_start_matches(' ').starts_with('\t')
                })
                .map(|line| leading_spaces(line))
                .fold(leading_spaces(lines.first()?), usize::min);
            let code: Vec<&str> = code
                .iter()
                .map(|line| &line[shared.min(leading_spaces(line))..])
                .collect();
            (!name.trim().is_empty()).then(|| (name.trim().to_owned(), code.join("\n")))
        })
        .collect()
}

fn leading_spaces(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Named files that the artifact pane lists for a reply with this text and status.
fn listed_files(markdown: &str, status: MessageStatus) -> Vec<NamedFile> {
    let message = Message::assistant(
        ConversationId::new(),
        None,
        ProviderKind::OpenAi,
        "model",
        markdown.to_owned(),
        status,
    );
    extract_message_artifacts(&message)
        .into_iter()
        .filter_map(|artifact| Some((artifact.filename?, artifact.content)))
        .collect()
}

/// Checks that `markdown` lists the files it listed before #511 with the same code, when it is
/// finished and after every character while it streams. Only line endings are not compared.
fn assert_no_file_is_lost(markdown: &str) {
    let listed = |text: &str, status| -> Vec<NamedFile> {
        listed_files(text, status)
            .into_iter()
            .map(|(name, code)| (name, code.replace("\r\n", "\n")))
            .collect()
    };
    assert_eq!(
        listed(markdown, MessageStatus::Complete),
        files_before_511(markdown),
        "finished reply {markdown:?}"
    );
    for (end, _) in markdown.char_indices() {
        let prefix = &markdown[..end];
        assert_eq!(
            listed(prefix, MessageStatus::Streaming),
            files_before_511(prefix),
            "streaming reply {prefix:?}"
        );
    }
}

#[test]
fn code_or_closing_fence_at_column_zero_loses_no_file() {
    let next_file = "\n2. Start it:\n   ```bash:start.sh\n   ./app\n   ```\n";
    let cases = [
        (
            "heredoc body at column 0",
            "1. Write the config:\n   ```bash:setup.sh\n   cat > app.conf <<'EOF'\nport = 80\nEOF\n   ```\n",
            "setup.sh",
            "   cat > app.conf <<'EOF'\nport = 80\nEOF",
        ),
        (
            "all code at column 0",
            "1. Create it:\n   ```python:a.py\ndef f():\n    return 1\n\nf()\n   ```\n",
            "a.py",
            "def f():\n    return 1\n\nf()",
        ),
        (
            "only the closing fence at column 0",
            "1. Create it:\n   ```python:a.py\n   def f():\n       return 1\n```\n",
            "a.py",
            "def f():\n    return 1",
        ),
        (
            "everything after the opening fence at column 0",
            "1. Create it:\n   ```python:a.py\nx = 1\n```\n",
            "a.py",
            "x = 1",
        ),
        (
            "blank line before code at column 0",
            "1. Create it:\n   ```python:a.py\n   import os\n\nprint(os.name)\n   ```\n",
            "a.py",
            "   import os\n\nprint(os.name)",
        ),
        (
            "code that looks like list items",
            "1. Create it:\n   ```yaml:a.yml\nsteps:\n- one\n- two\n   ```\n",
            "a.yml",
            "steps:\n- one\n- two",
        ),
        (
            "all code at column 0 with a fence inside",
            "1. Create it:\n   ```markdown:README.md\n# App\n```sh\nrun\n```\n",
            "README.md",
            "# App\n```sh\nrun",
        ),
        (
            "Windows line endings",
            "1. Create it:\r\n   ```python:a.py\r\n   x\r\ny\r\n   ```\r\n",
            "a.py",
            "   x\r\ny",
        ),
        (
            "Markdown file with a fence in a numbered list",
            "1. Create it:\n\n   ```markdown:README.md\n   # App\n\n   1. Install:\n      ```bash\n      npm install\n      ```\n   2. Done\n   ```\n",
            "README.md",
            "# App\n\n1. Install:\n   ```bash\n   npm install\n   ```\n2. Done",
        ),
        (
            "Markdown file with two fences in a bullet list",
            "- Create it:\n  ```markdown:README.md\n  - Install:\n    ```\n    npm install\n    ```\n  - Run:\n    ```sh\n    npm start\n    ```\n  ```\n",
            "README.md",
            "- Install:\n  ```\n  npm install\n  ```\n- Run:\n  ```sh\n  npm start\n  ```",
        ),
        (
            "Markdown file with a fence and text at column 0",
            "1. Create it:\n   ```markdown:README.md\n   - Install:\n     ```bash\n     npm install\n     ```\nDone\n   ```\n",
            "README.md",
            "   - Install:\n     ```bash\n     npm install\n     ```\nDone",
        ),
        (
            "code at column 0 in step 10",
            "10. Create it:\n   ```yaml:b.yml\nservices:\n  web:\n    image: x\n   ```\n",
            "b.yml",
            "services:\n  web:\n    image: x",
        ),
        (
            "code at column 0 under a bold step title",
            "**Step 1**\n   ```diff:a.diff\n@@ -1,2 +1,2 @@\n same\n-old\n+new\n   ```\n",
            "a.diff",
            "@@ -1,2 +1,2 @@\n same\n-old\n+new",
        ),
        (
            "indented code in step 10",
            "10. Create it:\n   ```yaml:b.yml\n   a:\n     b: 1\n   ```\n",
            "b.yml",
            "a:\n  b: 1",
        ),
        (
            "Makefile at column 0 in step 10",
            "10. Create it:\n   ```make:Makefile\nbuild:\n\tgo build\n   ```\n",
            "Makefile",
            "build:\n\tgo build",
        ),
        (
            "Makefile whose recipe starts with only a tab",
            "1. Create it:\n   ```make:Makefile\n   build:\n\tgo build\n   ```\n",
            "Makefile",
            "build:\n\tgo build",
        ),
    ];
    for (case, step, name, code) in cases {
        let markdown = format!("{step}{next_file}");
        assert_eq!(
            listed_files(&markdown, MessageStatus::Complete),
            [
                (name.to_owned(), code.to_owned()),
                ("start.sh".to_owned(), "./app".to_owned()),
            ],
            "{case}"
        );
        assert_no_file_is_lost(&markdown);
    }
}

#[test]
fn nested_fence_with_text_at_column_zero_keeps_its_code() {
    let next_file = "\n   - next\n     ```sh:next.sh\n     go\n     ```\n";
    for (body, code) in [
        (
            "     cat <<EOF\nport\nEOF\n     ```\n",
            "     cat <<EOF\nport\nEOF",
        ),
        ("     x\n       y\n```\n", "x\n  y"),
        ("x\n```\n", "x"),
    ] {
        let markdown = format!("1. a\n   - b\n     ```sh:a.sh\n{body}{next_file}");
        assert_eq!(contents(&markdown), [code, "go"], "{markdown:?}");
    }
    // The nested fence is never closed, so the two bare fences are a block of their own.
    assert_eq!(
        contents("1. a\n   - b\n     ```sh\n     x\n\n```\nplain\n```\n"),
        ["x\n", "plain"]
    );
}

#[test]
fn closing_fence_that_is_indented_too_far_still_closes() {
    let step = "1. a\n   ```sh:a.sh\n   x\n     ```\n";
    assert_eq!(contents(step), ["x"]);
    let next_file = "2. b\n   ```sh:b.sh\n   y\n   ```\n";
    assert_eq!(contents(&format!("{step}{next_file}")), ["x", "y"]);
}

#[test]
fn list_item_that_only_mentions_a_fence_does_not_take_the_next_file() {
    assert_eq!(
        listed_files(
            "Fences:\n\n- ~~~ is one of them\n\nExample:\n\n```sh:a.sh\nx\n```\n",
            MessageStatus::Complete
        ),
        [("a.sh".to_owned(), "x".to_owned())]
    );
}

#[test]
fn unclosed_fence_ends_before_the_next_file() {
    assert_eq!(
        contents("1. a\n   ```sh:a.sh\n   x\n\n2. b\n   ```sh:b.sh\n   y\n   ```\n"),
        ["x\n", "y"]
    );
}

#[test]
fn reply_that_was_cut_off_keeps_code_at_column_zero() {
    let code = "   cat <<EOF\n\nport = 80\n";
    let markdown = format!("1. a\n   ```sh:a.sh\n{code}");
    for status in [
        MessageStatus::Cancelled,
        MessageStatus::Error("connection lost".to_owned()),
    ] {
        assert_eq!(
            listed_files(&markdown, status),
            [("a.sh".to_owned(), code.to_owned())]
        );
    }
}

/// One numbered step with a named file, whose code lines and closing fence each keep or lose
/// the list indentation.
fn step_with_file() -> impl Strategy<Value = String> {
    let indent = prop_oneof![Just("   "), Just("")];
    let code = prop::sample::select(vec![
        "x = 1",
        "    y()",
        "",
        "- item",
        "1. one",
        "# note",
        "> quote",
        "---",
        "a | b",
        "EOF",
        "\ttab",
        "      ```sh\n      run\n      ```",
        "    - a\n      ```\n      b\n     ```",
    ]);
    (
        prop::collection::vec((indent.clone(), code), 0..5),
        indent,
        prop::sample::select(vec!["", "\n", "\n   Then:\n\n", "\nProse.\n\n"]),
    )
        .prop_map(|(lines, closing_indent, after)| {
            let code: String = lines
                .iter()
                .map(|(indent, code)| format!("{indent}{code}\n"))
                .collect();
            format!("   ```py:file.py\n{code}{closing_indent}```\n{after}")
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn closed_files_in_steps_are_never_lost(steps in prop::collection::vec(step_with_file(), 1..4), first in 1usize..12) {
        let markdown: String = steps
            .iter()
            .enumerate()
            .map(|(index, step)| format!("{}. Step:\n{step}", index + first))
            .collect();
        assert_no_file_is_lost(&markdown);
    }
}
