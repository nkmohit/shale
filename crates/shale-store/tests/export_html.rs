//! The shareable HTML export: hostile content, sender choices, redaction, and appearance.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use chrono::{DateTime, Duration, Utc};
use proptest::prelude::*;
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, ConversationTree, HtmlExportOptions,
    Message, MessageStatus, ProviderKind, Role, TokenUsage, ToolApprovalState, ToolCallOutput,
    ToolCallRecord, encode_base64,
};
use shale_store::{HtmlExport, export_conversation_html, html_export_title};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A complete 1x1 picture.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

const EVERYTHING: HtmlExportOptions = HtmlExportOptions {
    all_branches: true,
    tool_calls: true,
    reasoning: true,
    system_prompt: true,
    attachments: true,
    model_and_cost: true,
    redact: false,
};

fn start() -> DateTime<Utc> {
    DateTime::from_timestamp(1_760_000_000, 0).unwrap_or_default()
}

fn conversation(title: &str) -> Conversation {
    let mut conversation = Conversation::new(title);
    conversation.created_at = start();
    conversation
}

fn tree_with(title: &str, messages: Vec<Message>) -> ConversationTree {
    let conversation = conversation(title);
    let id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let mut parent = None;
    for (index, mut message) in messages.into_iter().enumerate() {
        message.conversation_id = id;
        message.parent_id = parent;
        message.created_at = start() + Duration::minutes(index as i64);
        parent = Some(tree.insert_message(message).expect("valid parent"));
    }
    tree
}

fn user(content: &str) -> Message {
    Message::user(shale_core::ConversationId::new(), None, content)
}

fn assistant(content: &str) -> Message {
    Message::assistant(
        shale_core::ConversationId::new(),
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        content,
        MessageStatus::Complete,
    )
}

fn attachment(name: &str, kind: AttachmentKind, data: Option<String>) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: name.into(),
        mime_type: "image/svg+xml\" onload=\"alert(1)".into(),
        kind,
        size_bytes: 1,
        path: None,
        data_base64: data,
        blob_sha256: None,
    }
}

fn tool_call(name: &str, arguments: serde_json::Value, output: &str) -> ToolCallRecord {
    let mut call = ToolCallRecord::pending("files", name, arguments);
    call.approval = ToolApprovalState::Approved;
    call.output = Some(ToolCallOutput {
        content: output.into(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    call
}

/// Exports with pictures that need no cleaning, which is the task of the app.
fn export_with(
    tree: &ConversationTree,
    system_prompt: Option<&str>,
    options: &HtmlExportOptions,
) -> HtmlExport {
    export_conversation_html(tree, system_prompt, options, &|_| Ok(None))
}

fn export(tree: &ConversationTree, options: &HtmlExportOptions) -> HtmlExport {
    let export = export_with(tree, None, options);
    assert_is_inert(&export.html);
    export
}

/// Exports one reply and returns only its rendered text.
fn render(markdown: &str) -> String {
    let html = export(&tree_with("T", vec![assistant(markdown)]), &EVERYTHING).html;
    let start = html.find("<div class=\"text\">").map_or(0, |at| at + 18);
    let end = html.rfind("</div>\n<footer>").unwrap_or(html.len());
    html[start..end].to_owned()
}

/// Checks every tag of the file against the few that the export writes. Attribute values never
/// contain `<` or `>`, so a message that broke out of its place would show up here.
#[track_caller]
fn assert_is_inert(html: &str) {
    const VOID: &[&str] = &["meta", "br", "hr", "img", "rect", "polygon", "polyline"];
    const TAGS: &[&str] = &[
        "html",
        "head",
        "title",
        "style",
        "body",
        "main",
        "header",
        "article",
        "footer",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "p",
        "div",
        "span",
        "small",
        "details",
        "summary",
        "bdi",
        "pre",
        "code",
        "blockquote",
        "ol",
        "ul",
        "li",
        "table",
        "tr",
        "th",
        "td",
        "strong",
        "em",
        "del",
        "sup",
        "a",
        "figure",
        "figcaption",
        "svg",
        "text",
    ];
    const ATTRIBUTES: &[&str] = &[
        "charset",
        "http-equiv",
        "content",
        "name",
        "class",
        "id",
        "dir",
        "start",
        "rel",
        "href",
        "title",
        "src",
        "alt",
        "role",
        "aria-label",
        "width",
        "height",
        "viewBox",
        "x",
        "y",
        "rx",
        "points",
    ];
    let mut open: Vec<&str> = Vec::new();
    let mut rest = html.strip_prefix("<!DOCTYPE html>").expect("doctype");
    while let Some(at) = rest.find('<') {
        let end = rest[at..].find('>').expect("every tag ends") + at;
        let tag = rest[at + 1..end].trim_end_matches('/');
        rest = &rest[end + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            assert_eq!(open.pop(), Some(name), "tags must nest");
            continue;
        }
        let (name, mut attributes) = tag.split_once([' ', '\n']).unwrap_or((tag, ""));
        if name == "style" {
            rest = &rest[rest.find("</style>").expect("style ends")..];
        }
        assert!(VOID.contains(&name) || TAGS.contains(&name), "tag {name}");
        if !VOID.contains(&name) {
            open.push(name);
        }
        while !attributes.trim().is_empty() {
            let (attribute, value) = attributes.trim_start().split_once("=\"").expect("quoted");
            let (value, next) = value.split_once('"').expect("quoted");
            attributes = next;
            assert!(ATTRIBUTES.contains(&attribute), "attribute {attribute}");
            match attribute {
                "href" => assert!(
                    ["http://", "https://", "mailto:", "#m"]
                        .iter()
                        .any(|start| value.to_ascii_lowercase().starts_with(start)),
                    "link {value}"
                ),
                "src" => assert!(value.starts_with("data:image/"), "source {value}"),
                _ => {}
            }
        }
        if name == "a" && !tag.contains("href=\"#m") {
            assert!(tag.contains("rel=\"noopener noreferrer\""));
        }
    }
    assert!(open.is_empty(), "unclosed: {open:?}");
    let style = &html[html.find("<style>").unwrap_or(0)..html.find("</style>").unwrap_or(0)];
    assert!(!style.contains("url(") && !style.contains("@import"));
}

#[test]
fn policy_allows_only_the_style_of_the_file_and_embedded_pictures() {
    use sha2::{Digest as _, Sha256};
    let html = export(&tree_with("T", vec![user("Hi")]), &EVERYTHING).html;
    let style = html
        .split_once("<style>")
        .and_then(|(_, rest)| rest.split_once("</style>"))
        .map_or("", |(style, _)| style);
    let hash = encode_base64(&Sha256::digest(style.as_bytes()));
    assert!(html.contains(&format!(
        "content=\"default-src 'none'; img-src data:; style-src 'sha256-{hash}'; \
         base-uri 'none'; form-action 'none'\""
    )));
    // The policy covers only what comes after it.
    assert!(html.find("Content-Security-Policy") < html.find("<style>"));
    assert!(style.contains("@media screen and (prefers-color-scheme:dark)"));
    assert!(style.contains("@media print"));
}

#[test]
fn hostile_content_stays_text_everywhere() {
    let attack = "\"'><script>alert(1)</script><img src=x onerror=alert(1)>";
    let mut reply = assistant(attack);
    reply.reasoning = Some(attack.into());
    reply.model_id = Some(attack.into());
    reply.status = MessageStatus::Error(attack.into());
    let mut call = tool_call(attack, serde_json::json!({ attack: attack }), attack);
    call.server_id = attack.into();
    reply.tool_calls = vec![call];
    reply.attachments = vec![
        attachment(attack, AttachmentKind::Image, Some(PNG.into())),
        attachment(attack, AttachmentKind::Image, Some(attack.into())),
        attachment(attack, AttachmentKind::File, None),
        attachment(
            attack,
            AttachmentKind::TextSnippet,
            Some(encode_base64(attack.as_bytes())),
        ),
    ];
    let mut tool = user(attack);
    tool.role = Role::Tool;
    let tree = tree_with(attack, vec![user(attack), reply, tool]);
    for redact in [false, true] {
        let options = HtmlExportOptions {
            redact,
            ..EVERYTHING
        };
        let html = export_with(&tree, Some(attack), &options).html;
        assert_is_inert(&html);
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }
}

#[test]
fn links_open_only_web_and_mail_addresses() {
    for markdown in [
        "[x](javascript:alert(1))",
        "[x](JaVaScRiPt:alert(1))",
        "[x](java&#10;script:alert(1))",
        "[x](&#1;javascript:alert(1))",
        "[x](data:text/html,<script>alert(1)</script>)",
        "[x](file:///etc/passwd)",
        "[x](//example.com/a)",
        "[x](relative.html)",
        "[x][r]\n\n[r]: vbscript:x",
        "<javascript:alert(1)>",
        "![x](javascript:alert(1))",
    ] {
        assert!(!render(markdown).contains("<a "), "{markdown}");
    }
    assert_eq!(
        render("[a](https://example.com/?a=1&b=\"2\")"),
        "<p dir=\"auto\"><a rel=\"noopener noreferrer\" \
         href=\"https://example.com/?a=1&amp;b=&quot;2&quot;\">a</a></p>\n"
    );
    assert!(render("[r]\n\n[r]: mailto:a@example.com").contains("href=\"mailto:a@example.com\""));
}

#[test]
fn pictures_from_the_web_never_load() {
    let html = render("![cat](https://example.com/cat.png)");
    assert!(!html.contains("<img"));
    assert!(html.contains("href=\"https://example.com/cat.png\">[picture: cat]</a>"));
    // A badge is a picture inside a link, and links cannot nest.
    let badge = render("[![ci](https://example.com/b.svg)](https://example.com/ci)");
    assert_eq!(badge.matches("<a ").count(), 1);
}

#[test]
fn only_whole_pictures_in_known_formats_are_embedded() {
    let webp = encode_base64(b"RIFF\x24\0\0\0WEBPVP8 data");
    let svg = encode_base64(b"<svg onload='alert(1)' xmlns='http://www.w3.org/2000/svg'/>");
    let huge = format!("{}{}", &PNG[..32], "A".repeat(9 * 1024 * 1024));
    let mut message = user("");
    message.attachments = [
        PNG.to_owned(),
        webp,
        svg,
        "%%%".into(),
        PNG[..21].to_owned(),
        String::new(),
        huge,
    ]
    .into_iter()
    .map(|data| attachment("p", AttachmentKind::Image, Some(data)))
    .collect();
    let html = export(&tree_with("T", vec![message]), &EVERYTHING).html;
    assert_eq!(html.matches("<img").count(), 2);
    assert!(html.contains("data:image/webp;base64,"));
    assert_eq!(html.matches("(not available)").count(), 4);
    assert_eq!(html.matches("(too large to include)").count(), 1);
}

#[test]
fn every_embedded_picture_is_cleaned_first() {
    let gif = encode_base64(b"GIF89a cleaned");
    let picture =
        |name: &str, data: &str| attachment(name, AttachmentKind::Image, Some(data.to_owned()));
    let damaged = encode_base64(b"\x89PNG\r\n\x1a\n damaged");
    let mut message = user("");
    message.attachments = vec![picture("a", PNG), picture("b", &damaged)];
    let tree = tree_with("T", vec![message]);
    let clean = |data: &str| {
        if data == PNG {
            Ok(Some(gif.clone()))
        } else {
            Err("it is <damaged>".to_owned())
        }
    };
    let html = export_conversation_html(&tree, None, &EVERYTHING, &clean).html;
    assert_is_inert(&html);
    assert!(!html.contains(PNG) && !html.contains(&damaged));
    assert!(html.contains(&format!("src=\"data:image/gif;base64,{gif}\"")));
    assert!(html.contains("<bdi>b</bdi> (not included: it is &lt;damaged&gt;)</p>"));

    // Pictures that are not in the file are not read either.
    let options = HtmlExportOptions {
        attachments: false,
        ..EVERYTHING
    };
    let _ = export_conversation_html(&tree, None, &options, &|_| panic!("cleaned in vain"));
}

#[test]
fn direction_characters_cannot_disguise_names_code_or_links() {
    let mut message = assistant("`a\u{202e}b` שלום [x](https://example.com/\u{202e}gpj.exe)");
    message.attachments = vec![attachment(
        "invoice\u{202e}fdp.exe",
        AttachmentKind::File,
        None,
    )];
    let html = export(&tree_with("T\u{2066}", vec![message]), &EVERYTHING).html;
    assert!(!html.contains(['\u{202e}', '\u{2066}']));
    assert!(html.contains("<bdi>invoice[U+202E]fdp.exe</bdi>"));
    // Ordinary right-to-left text is kept, and each paragraph finds its own direction.
    assert!(html.contains("<p dir=\"auto\">") && html.contains("שלום"));
}

#[test]
fn long_and_deeply_nested_text_is_kept() {
    let long = "x".repeat(300_000);
    assert!(render(&long).contains(&long));
    assert!(render(&format!("```rust\n{long}\n```")).contains(&long));
    let _ = render(&"a\0\u{1b}\r\n".repeat(100));
    for markdown in [
        ">".repeat(20_000),
        "> ".repeat(20_000),
        "- ".repeat(20_000),
        "*a **b ".repeat(5_000) + &"c** d*".repeat(5_000),
        "*a **b ".repeat(600) + &"c** d*".repeat(600),
        "[".repeat(5_000),
        "![".repeat(2_000) + &"](a)".repeat(2_000),
        (0..300).map(|n| " ".repeat(n * 2) + "- a\n").collect(),
    ] {
        let _ = render(&markdown);
    }
}

/// Runs `test` with as much stack as the threads that the app exports on.
fn on_a_small_stack(test: fn()) {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(test)
        .expect("thread")
        .join()
        .expect("test passes");
}

#[test]
fn text_that_would_exhaust_the_parser_is_shown_as_it_is() {
    on_a_small_stack(|| {
        for (name, markdown) in [
            ("footnotes in footnotes", "[^a]:".repeat(80_000)),
            (
                "quotes after a byte order mark",
                "\u{FEFF}".to_owned() + &">".repeat(80_000),
            ),
            (
                "lists after two byte order marks",
                "\u{FEFF}\u{FEFF}".to_owned() + &"- ".repeat(80_000),
            ),
            ("escapes in footnotes", r"[^\]a]:".repeat(50_000)),
            (
                "lists that go on in the next line",
                (0..60)
                    .map(|line| " ".repeat(line * 200) + &"+ ".repeat(100) + "a\n")
                    .collect(),
            ),
            (
                "the same with tabs",
                (0..60)
                    .map(|line| "\t".repeat(line * 50) + &"+ ".repeat(100) + "a\n")
                    .collect(),
            ),
            ("unfinished HTML", "a ".to_owned() + &"<?".repeat(250_000)),
            (
                "unfinished HTML after line breaks of Windows",
                "a <?\r\n".repeat(80_000),
            ),
            ("escaped backticks", "\\`` ".repeat(100_000)),
            ("link ends", "[".repeat(200_000) + &"]".repeat(200_000)),
            ("starts of formulas", "\\[ ".repeat(150_000)),
            ("paragraphs", "a\n\n".repeat(150_000)),
            (
                "table cells",
                "|a|a|\n|-|-|\n".to_owned() + &"|a|a|\n".repeat(80_000),
            ),
            ("emphasis", "*a ".repeat(100_000)),
            ("backticks", (1..900).map(|n| "`".repeat(n) + " ").collect()),
        ] {
            let started = std::time::Instant::now();
            let html = render(&markdown);
            println!("{name}: {:?}", started.elapsed());
            assert!(html.starts_with("<pre class=\"wrap\""), "{name}");
            let text = html.replace("&lt;", "<").replace("&gt;", ">");
            assert!(
                text.contains(markdown.replace('\r', "").trim_end()),
                "{name}"
            );
        }
    });
}

#[test]
fn text_just_below_the_limits_fits_the_stack() {
    on_a_small_stack(|| {
        for (name, markdown) in [
            ("emphasis", "*a ".repeat(1_999) + &"a* ".repeat(1_999)),
            ("strong", "*".repeat(1_999) + "a" + &"*".repeat(1_999)),
            ("quotes", ">".repeat(100) + "a"),
            ("lists", "- ".repeat(100) + "a"),
            ("footnotes", "[^a]:".repeat(100) + "a"),
            (
                "table cells",
                "|a|a|\n|-|-|\n".to_owned() + &"|a|a|\n".repeat(3_500),
            ),
            ("paragraphs", "a\n\n".repeat(7_500)),
        ] {
            let started = std::time::Instant::now();
            let html = render(&markdown);
            println!("{name}: {:?}", started.elapsed());
            assert!(!html.starts_with("<pre class=\"wrap\""), "{name}");
        }
    });
}

#[test]
fn long_ordinary_messages_are_still_formatted() {
    let row = "| `code_name` | **bold** and *more* | [docs](https://example.com/a) | 1 < 2 |\n";
    let html = render(&("| a | b | c | d |\n|---|---|---|---|\n".to_owned() + &row.repeat(500)));
    assert_eq!(html.matches("<tr>").count(), 501);

    let section = "## Part\n\nSome *text* with `code`, a_long_name and [a link](https://a.example/b).\n\n\
                   - **One**: first\n    - > quoted\n\n```json\n{\"a\": [1, 2], \"b\": \"c\"}\n```\n\n";
    let html = render(&section.repeat(700));
    assert_eq!(html.matches("<h4 ").count(), 700);
}

#[test]
fn a_code_block_with_many_stars_is_still_formatted() {
    let line = "*".repeat(80);
    let html = render(&format!(
        "**Before**\n\n```c\n/{line}\n{}```\n\n**After**",
        format!("{line}\n").repeat(60)
    ));
    assert!(html.contains("<strong>Before</strong>") && html.contains("<strong>After</strong>"));
}

#[test]
fn the_page_says_when_text_is_not_formatted() {
    let note = "Some text could not be formatted";
    let page = |text: &str| export(&tree_with("T", vec![user(text)]), &EVERYTHING).html;
    assert!(!page("**short**").contains(note));
    assert!(page(&"> ".repeat(200)).contains(note));
}

#[test]
fn a_panic_of_the_parser_does_not_stop_the_export() {
    for markdown in [
        "a\n===\n---\nb\n===",
        "- ```\n1.",
        "1. ```\n-",
        "- $$\n1.",
        "1. $$\n-",
        "- $$$$$$$$$$]\n    ```$$\n1.",
    ] {
        let mut reply = assistant(markdown);
        reply.reasoning = Some(markdown.into());
        let html = export(&tree_with("T", vec![reply, user("next")]), &EVERYTHING).html;
        assert!(html.contains("next"));
    }
    // Without a formula, this is the text that the parser gets.
    assert_eq!(
        render("a\n===\n---\nb\n==="),
        "<pre class=\"wrap\" dir=\"auto\">a\n===\n---\nb\n===</pre>\n"
    );
}

#[test]
fn a_short_message_cannot_make_a_huge_file() {
    // Text that looks like the mark of the first formula, as older versions wrote it.
    let formula = "x+".repeat(60_000);
    let marks = "\u{E000}0\u{E001}".repeat(20_000);
    let html = render(&format!("$${formula}$$\n\n{marks}"));
    assert!(html.len() < 2_000_000, "{}", html.len());
    assert!(html.contains(&marks), "the marks are ordinary text");

    // Every link repeats the address.
    let address = format!("https://example.com/{}", "a".repeat(200_000));
    let links = format!("{}\n\n[r]: {address}", "[r] ".repeat(3_000));
    let html = render(&links);
    assert!(html.len() < 2_000_000, "{}", html.len());
    assert!(html.starts_with("<pre class=\"wrap\"") && html.contains(&address));
}

#[test]
fn markdown_is_rendered_from_its_structure() {
    let html = render(
        "# Title\n\n- [x] done\n- open\n\n| a | b |\n|--|--:|\n| x<br>y | `|` |\n\n~~old~~ <b>raw</b>[^1]\n\n[^1]: Note",
    );
    assert!(html.contains("<h3 dir=\"auto\">Title</h3>"));
    assert!(html.contains("☑ done"));
    assert!(html.contains("<td dir=\"auto\">x<br>\ny</td>"));
    assert!(html.contains("<th class=\"right\" dir=\"auto\">b</th>"));
    assert!(html.contains("<del>old</del> <code class=\"html\">&lt;b&gt;</code>raw"));
    assert!(html.contains("<sup>1</sup>"));
}

#[test]
fn math_is_shown_as_symbols_and_kept_as_text_in_code() {
    let html = render("It costs $5. Let $a_1 * b_2 * c$ be\n\n$$\\alpha^2$$\n\n- `$x$` and ~~~$y$");
    assert!(html.contains("<span class=\"math\" title=\"a_1 * b_2 * c\">"));
    assert!(html.contains("<span class=\"math display\" title=\"\\alpha^2\">α²</span>"));
    assert!(html.contains("<code>$x$</code>"));
    assert!(html.contains("costs $5."));
    assert!(!html.contains(['\u{E000}', '\u{E001}']));
    // A message can contain the marks that the exporter uses itself.
    let html = render("\u{E000}0\u{E001} $x$");
    assert!(html.contains("\u{E000}0\u{E001} <span class=\"math\" title=\"x\">"));
    // A formula also comes back in the names of footnotes.
    assert!(!render("a[^$x$]\n\n[^$x$]: b").contains('\u{E000}'));
}

#[test]
fn a_formula_in_a_list_item_does_not_end_the_item() {
    let html = render("- a\n\n  $$x^2$$\n\n    b\n- c");
    assert_eq!(html.matches("<ul>").count(), 1, "{html}");
    assert!(html.contains("title=\"x^2\""), "{html}");
    assert!(!html.contains("<pre>"), "{html}");
}

#[test]
fn diagrams_are_drawn_with_escaped_labels() {
    let html = render("```mermaid\ngraph TD\nA[\"<img src=x>\"] -->|yes| B{Choice}\n```");
    assert!(html.contains("<svg ") && html.contains("Choice</text>"));
    assert!(html.contains("Diagram source"));
    assert!(render("```mermaid\nnot a diagram\n```").contains("not a diagram"));
}

#[test]
fn sender_choices_decide_what_goes_in() {
    let mut reply = assistant("Answer");
    reply.reasoning = Some("secret thought".into());
    reply.tool_calls = vec![tool_call(
        "read",
        serde_json::json!({"a": 1}),
        "tool output",
    )];
    reply.attachments = vec![attachment("plan.pdf", AttachmentKind::File, None)];
    reply.usage = Some(TokenUsage {
        input_tokens: 1000,
        output_tokens: 500,
        ..TokenUsage::default()
    });
    let mut tree = tree_with("T", vec![user("Question"), reply]);
    let root = tree.current_active_path()[0].id;
    let id = tree.conversation().id;
    let active = tree.conversation().active_leaf;
    let mut other = assistant("Other answer");
    other.conversation_id = id;
    other.parent_id = Some(root);
    other.created_at = start() + Duration::hours(1);
    tree.insert_message(other).expect("valid parent");
    tree.switch_to_branch(active.expect("active leaf"))
        .expect("known leaf");

    let all = export_with(&tree, Some("Be kind"), &EVERYTHING).html;
    assert_is_inert(&all);
    let nothing = HtmlExportOptions {
        model_and_cost: false,
        redact: false,
        ..HtmlExportOptions::default()
    };
    let least = export_with(&tree, Some("Be kind"), &nothing).html;
    for part in [
        "Be kind",
        "secret thought",
        "tool output",
        "plan.pdf",
        "gpt-4.1",
        "1000 tokens in, 500 out · about $",
        "Other answer",
    ] {
        assert!(all.contains(part), "{part} is missing");
        assert!(!least.contains(part), "{part} was not chosen");
    }
    assert!(all.contains("continues from <a href=\"#m1\">message 1</a>"));
    assert!(!all.contains("Not included"));
    assert!(least.contains("Answer"));
    assert!(least.contains(
        "Not included: system prompt, reasoning, tool calls and results, attachments, \
         1 other branch."
    ));
}

#[test]
fn every_message_of_every_branch_is_exported_once() {
    let mut tree = tree_with("T", vec![user("m0"), assistant("m1"), user("m2")]);
    let id = tree.conversation().id;
    let path: Vec<_> = tree.current_active_path().iter().map(|m| m.id).collect();
    for (index, parent) in [None, Some(path[0]), Some(path[1]), Some(path[2])]
        .into_iter()
        .enumerate()
    {
        for copy in 0..2 {
            let mut message = user(&format!("b{index}{copy}"));
            message.conversation_id = id;
            message.parent_id = parent;
            tree.insert_message(message).expect("valid parent");
        }
    }
    // The active branch ends in the middle, so what follows it is another branch.
    tree.conversation_mut().active_leaf = Some(path[1]);
    let html = export(&tree, &EVERYTHING).html;
    assert_eq!(html.matches("<article").count(), tree.len());
    for message in tree.all_messages() {
        assert_eq!(html.matches(&format!(">{}<", message.content)).count(), 1);
    }
}

#[test]
fn redaction_covers_every_part_and_counts() {
    let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789 /Users/jane/a.txt jane@example.com \
                  https://example.com/p?token=abc";
    let mut reply = assistant(&format!(
        "{secret}\n\n```sh\n{secret}\n```\n\njane&#64;example.org [mail](mailto:jane%40example.net)"
    ));
    reply.reasoning = Some(secret.into());
    reply.status = MessageStatus::Error(secret.into());
    reply.model_id = Some("/Users/jane/model.gguf".into());
    reply.tool_calls = vec![tool_call(
        secret,
        serde_json::json!({ secret: [secret] }),
        secret,
    )];
    reply.attachments = vec![
        attachment("/Users/jane/b.pdf", AttachmentKind::File, None),
        attachment(
            "jane@example.com",
            AttachmentKind::TextSnippet,
            Some(encode_base64(secret.as_bytes())),
        ),
    ];
    let tree = tree_with(secret, vec![user(secret), reply]);
    let options = HtmlExportOptions {
        redact: true,
        ..EVERYTHING
    };
    let result = export_with(&tree, Some(secret), &options);
    assert_is_inert(&result.html);
    for private in ["ghp_", "jane", "token=abc"] {
        assert!(!result.html.contains(private), "{private} is still there");
    }
    // Title, prompt, question, reasoning, answer and its code, error, and in the tool call its
    // name, argument name, argument and result, and the attached text.
    assert_eq!(result.redactions.keys, 12);
    assert!(result.redactions.folder_paths >= 14);
    assert!(result.redactions.total() > 40);
    assert!(result.html.contains("Others can still be in this file"));
    assert!(!html_export_title(&tree, &options).contains("jane"));

    let plain = export(&tree, &EVERYTHING);
    assert_eq!(plain.redactions.total(), 0);
    assert!(!plain.html.contains("looked for private details"));
}

#[test]
fn attachment_sources_and_unfinished_replies_follow_the_other_exports() {
    let mut local = attachment("a.txt", AttachmentKind::File, None);
    local.path = Some("/Users/jane/a.txt".into());
    let mut web = attachment("example.com/private-token/x", AttachmentKind::File, None);
    web.path = Some("https://example.com/private-token/x".into());
    let mut running = assistant("Part");
    running.status = MessageStatus::Streaming;
    running.attachments = vec![local, web];
    let mut pending = assistant("");
    pending.status = MessageStatus::Pending;
    let mut filtered = assistant("");
    filtered.status = MessageStatus::EndedEarly(shale_core::StopReason::ContentFilter {
        provider_reason: "<SAFETY>".into(),
    });
    let html = export(
        &tree_with("T", vec![running, pending, filtered]),
        &EVERYTHING,
    )
    .html;
    assert!(html.contains("safety filter (&lt;SAFETY&gt;)"));
    assert!(!html.contains("jane") && !html.contains("private-token"));
    assert_eq!(
        html.matches("Generation in progress at export time.")
            .count(),
        2
    );
}

#[test]
fn golden_file_for_code_math_tool_call_and_picture() -> TestResult {
    let mut question = user("Look at this\nplease");
    question.attachments = vec![attachment(
        "dot.png",
        AttachmentKind::Image,
        Some(PNG.into()),
    )];
    let mut answer = assistant(
        "The area is $\\pi r^2$:\n\n```rust\n// Area\nfn area(r: f64) -> f64 { 3.14 * r * r }\n```\n\nSee [docs](https://example.com/a).",
    );
    answer.reasoning = Some("A *circle*.".into());
    answer.tool_calls = vec![tool_call(
        "read_file",
        serde_json::json!({"path": "/Users/jane/area.rs"}),
        "3.14",
    )];
    let tree = tree_with("Area of a circle", vec![question, answer]);
    let options = HtmlExportOptions {
        redact: true,
        ..EVERYTHING
    };
    let html = export(&tree, &options).html;
    // The style follows the theme and has its own test.
    let (before, rest) = html.split_once("<style>").ok_or("style")?;
    let (_, after) = rest.split_once("</style>").ok_or("style")?;
    let hash_start = before.find("sha256-").ok_or("hash")?;
    let hash_end = hash_start + before[hash_start..].find('\'').ok_or("hash")?;
    let actual = format!(
        "{}sha256-HASH{}<style>STYLE</style>{after}",
        &before[..hash_start],
        &before[hash_end..]
    );

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/export.html");
    if std::env::var_os("SHALE_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &actual)?;
    }
    let expected = std::fs::read_to_string(&path)?.replace("\r\n", "\n");
    assert_eq!(actual, expected);
    Ok(())
}

/// The time for this is measured by gate 10 of `shale-bench ci`, in an optimized build.
#[test]
fn a_thousand_messages_are_exported_completely() {
    let messages = (0..1_000)
        .map(|index| {
            if index % 2 == 0 {
                user("How do I read `config.toml` in /Users/jane/app?")
            } else {
                assistant(
                    "Use **serde**:\n\n- add the crate\n- derive `Deserialize`\n\n```rust\nlet c: Config = toml::from_str(&text)?;\n```\n\nSee https://example.com/docs?page=2.",
                )
            }
        })
        .collect();
    let tree = tree_with("Long", messages);
    let options = HtmlExportOptions {
        redact: true,
        ..EVERYTHING
    };
    let export = export_with(&tree, None, &options);
    assert_eq!(export.html.matches("<article").count(), 1_000);
    assert_eq!(export.html.matches("<ul>").count(), 500);
    assert_eq!(export.redactions.folder_paths, 500);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn any_mix_of_markdown_and_html_stays_inert(
        parts in prop::collection::vec(
            prop::sample::select(vec![
                "<", ">", "\"", "'", "&", "`", "```", "\n", "\n\n", "[", "]", "(", ")", "![", "](",
                "<script>", "</div>", "<!--", "-->", "javascript:", "https://a.b/", "x@y.zz", "$",
                "$$", "\\[", "\\]", "*", "**", "_", "~~", "|", "|--|\n", "- ", "1. ", "> ", "# ",
                "[a]: ", "[^1]", "```mermaid\ngraph TD\nA-->B\n", "\\", "\u{E000}0\u{E001}", "&#60;",
                "onerror=x ", "text ", "\u{202e}", "\0", "é",
            ]),
            0..40,
        ),
        redact in any::<bool>(),
    ) {
        let mut reply = assistant(&parts.concat());
        reply.reasoning = Some(parts.concat());
        let options = HtmlExportOptions { redact, ..EVERYTHING };
        let _ = export(&tree_with(&parts.concat(), vec![reply]), &options);
    }
}

fn local_citation(
    index: usize,
    folder_name: &str,
    relative_path: &str,
    start_line: usize,
    end_line: usize,
) -> shale_core::KnowledgeCitation {
    shale_core::KnowledgeCitation {
        citation_index: index,
        folder_id: "/Users/alice/private-folder-id".into(),
        folder_name: folder_name.into(),
        relative_path: relative_path.into(),
        start_line,
        end_line,
        excerpt: "PRIVATE-EXCERPT-NEVER-IN-HTML".into(),
        score: 0.9,
        url: None,
        file_hash: Some("deadbeef".into()),
        file_status: shale_core::KnowledgeFileStatus::Changed,
    }
}

fn web_citation(index: usize, title: &str, url: &str) -> shale_core::KnowledgeCitation {
    shale_core::KnowledgeCitation {
        citation_index: index,
        folder_id: "shale_web".into(),
        folder_name: "Web".into(),
        relative_path: title.into(),
        start_line: 0,
        end_line: 0,
        excerpt: "PRIVATE-WEB-EXCERPT".into(),
        score: 0.8,
        url: Some(url.into()),
        file_hash: None,
        file_status: shale_core::KnowledgeFileStatus::Unknown,
    }
}

#[test]
fn citations_render_as_portable_sources_without_leaking_local_paths_or_excerpts() {
    let mut reply = assistant("Grounded answer [1][2][3][4][5][6].");
    reply.citations = vec![
        local_citation(1, "docs", "guide/setup.md", 12, 48),
        local_citation(
            2,
            "/Users/alice/secret-kb",
            "/Users/alice/secret-kb/internal/plan.md",
            7,
            7,
        ),
        local_citation(
            3,
            r"C:\Users\alice\work",
            r"C:\Users\alice\work\todo.md",
            3,
            9,
        ),
        local_citation(4, "docs", "../../etc/passwd", 3, 9),
        web_citation(
            5,
            "Release Notes",
            "https://user:pass@example.com/private/token?api_key=123#tok=456",
        ),
        web_citation(
            6,
            "https://docs.example.org/s/secret?x=1",
            "https://docs.example.org/s/secret?x=1",
        ),
        // Invalid or duplicate citations must be filtered out by `portable_list`.
        local_citation(0, "docs", "zero.md", 1, 2),
        local_citation(usize::MAX, "docs", "max.md", 1, 2),
        local_citation(1, "docs", "duplicate.md", 1, 2),
        web_citation(7, "Local file", "file:///Users/alice/secret.html"),
        web_citation(8, "Script", "javascript:alert(1)"),
    ];
    let tree = tree_with("Cited chat", vec![user("Question"), reply]);

    for redact in [false, true] {
        let options = HtmlExportOptions {
            redact,
            ..EVERYTHING
        };
        let first = export(&tree, &options);
        let second = export(&tree, &options);
        assert_eq!(first.html, second.html, "HTML export must be deterministic");
        let html = first.html;

        assert!(!html.contains("Not included"), "{html}");
        assert!(
            html.contains("<details class=\"box\"><summary>Sources (6)</summary>\n<ul>\n"),
            "{html}"
        );
        assert!(
            html.contains("<li dir=\"auto\">[1] <code>docs/guide/setup.md:12-48</code></li>"),
            "{html}"
        );
        assert!(
            html.contains("<li dir=\"auto\">[2] <code>secret-kb/plan.md:7</code></li>"),
            "{html}"
        );
        assert!(
            html.contains("<li dir=\"auto\">[3] <code>work/todo.md:3-9</code></li>"),
            "{html}"
        );
        assert!(
            html.contains("<li dir=\"auto\">[4] <code>docs/passwd:3-9</code></li>"),
            "{html}"
        );
        assert!(
            html.contains(
                "<li dir=\"auto\">[5] <bdi>Release Notes</bdi> · \
                 <a rel=\"noopener noreferrer\" href=\"https://example.com\">\
                 <bdi>https://example.com</bdi></a></li>"
            ),
            "{html}"
        );
        assert!(
            html.contains(
                "<li dir=\"auto\">[6] <a rel=\"noopener noreferrer\" \
                 href=\"https://docs.example.org\"><bdi>https://docs.example.org</bdi></a></li>"
            ),
            "{html}"
        );

        for leaked in [
            "alice",
            "/Users/",
            "C:\\Users",
            "internal/",
            "../../etc",
            "private-folder-id",
            "PRIVATE-EXCERPT-NEVER-IN-HTML",
            "PRIVATE-WEB-EXCERPT",
            "user:pass",
            "private/token",
            "api_key=123",
            "tok=456",
            "zero.md",
            "max.md",
            "duplicate.md",
            "file://",
            "javascript:",
        ] {
            assert!(
                !html.contains(leaked),
                "leaked {leaked:?} (redact={redact})"
            );
        }
    }
}

#[test]
fn citations_and_fallback_model_escape_hostile_html_and_honor_redaction_and_options() {
    let attack = "\"'><script>alert(1)</script><img src=x onerror=alert(1)>";
    let mut reply = assistant("Recovered cleanly.");
    reply.model_id = Some("gpt-4o-mini".into());
    reply.fallback_from_model = Some(format!("{attack} \u{202e} /Users/jane/primary.gguf"));
    reply.citations = vec![
        local_citation(
            1,
            "docs",
            &format!("notes/jane@example.com/{attack}.md"),
            4,
            8,
        ),
        web_citation(
            2,
            &format!("{attack} ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
            "https://example.com/secret?token=abc",
        ),
    ];
    let tree = tree_with("Fallback & XSS", vec![user("Hi"), reply]);

    // With redaction OFF: hostile HTML and bidi chars are escaped, fallback is shown.
    let plain = export(&tree, &EVERYTHING);
    assert_eq!(plain.redactions.total(), 0);
    assert!(plain.html.contains("gpt-4o-mini (fallback from "));
    assert!(plain.html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(plain.html.contains("[U+202E]"));
    assert!(!plain.html.contains('\u{202e}'));
    // Header lists answering model only, not the failed primary model.
    let header = plain.html.split("</header>").next().unwrap_or("");
    assert!(header.contains("gpt-4o-mini"));
    assert!(!header.contains("primary.gguf"));

    // With redaction ON: private details in citations and fallback_from_model are redacted & counted.
    let redacted = export(
        &tree,
        &HtmlExportOptions {
            redact: true,
            ..EVERYTHING
        },
    );
    assert!(!redacted.html.contains("jane"));
    assert!(!redacted.html.contains("ghp_"));
    assert!(!redacted.html.contains("token=abc"));
    assert!(redacted.redactions.folder_paths >= 1);
    assert!(redacted.redactions.mail_addresses >= 1);
    assert!(redacted.redactions.keys >= 1);
    assert!(redacted.html.contains("‹path-removed›"));
    assert!(redacted.html.contains("‹mail-address-removed›"));
    assert!(redacted.html.contains("‹key-removed›"));

    // When model_and_cost is false, fallback_from_model is hidden too.
    let no_model = export(
        &tree,
        &HtmlExportOptions {
            model_and_cost: false,
            redact: false,
            ..EVERYTHING
        },
    );
    assert!(!no_model.html.contains("gpt-4o-mini"));
    assert!(!no_model.html.contains("fallback from"));
    assert!(!no_model.html.contains("primary.gguf"));

    // Edge cases: fallback_from_model without model_id, with empty/blank model_id,
    // and with blank fallback_from_model.
    let mut no_model_id = assistant("Fallback without model_id");
    no_model_id.model_id = None;
    no_model_id.fallback_from_model = Some("claude-sonnet-4".into());
    let mut empty_model_id = assistant("Fallback with empty model_id");
    empty_model_id.model_id = Some(String::new());
    empty_model_id.fallback_from_model = Some("claude-opus-4".into());
    let mut blank_model_id = assistant("Fallback with blank model_id");
    blank_model_id.model_id = Some("   ".into());
    blank_model_id.fallback_from_model = Some("gemini-2.5-pro".into());
    let mut blank_fallback = assistant("Blank fallback");
    blank_fallback.model_id = Some("gpt-4.1".into());
    blank_fallback.fallback_from_model = Some("   \t  ".into());
    let edge_html = export(
        &tree_with(
            "Edge cases",
            vec![no_model_id, empty_model_id, blank_model_id, blank_fallback],
        ),
        &EVERYTHING,
    )
    .html;
    assert!(edge_html.contains("UTC · fallback from claude-sonnet-4</footer>"));
    assert!(edge_html.contains("UTC · fallback from claude-opus-4</footer>"));
    assert!(edge_html.contains("UTC · fallback from gemini-2.5-pro</footer>"));
    assert!(edge_html.contains("UTC · gpt-4.1</footer>"));
    assert!(!edge_html.contains("UTC ·  (fallback from"));
    assert!(!edge_html.contains("(fallback from )"));
}
