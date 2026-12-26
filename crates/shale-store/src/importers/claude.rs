//! Parser for Anthropic Claude `conversations.json` exports.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use shale_core::{Attachment, AttachmentId, AttachmentKind, ProviderKind, Role};

use crate::embedded_document::{
    EditNumbers, clean_document_name, clean_language, language_for_document_type, render_document,
    render_partial_edit,
};
use crate::error::{StoreError, StoreResult};

use super::common::{
    ParsedBody, ParsedConversation, ParsedGraphNode, ParsedMessage, derive_uuid,
    extract_content_and_reasoning, extract_content_blocks, extract_model_name, extract_str,
    infer_provider, parse_role, parse_timestamp,
};
use super::raw_json::{list_items, object_fields, parse_part, parse_root};
use super::types::ImportReport;

pub(super) fn parse_claude(
    text: &str,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let format = report.format;
    let root = parse_root(text, format)?;
    let items = if let Some(items) = list_items(root, format)? {
        items
    } else if let Some(fields) = object_fields(root, format)? {
        match fields.get("conversations") {
            Some(list) => list_items(list, format)?.unwrap_or_else(|| vec![root]),
            None => vec![root],
        }
    } else {
        return Err(StoreError::Import(
            "Claude export must be a JSON array or conversation object".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let item = parse_part(item, format)?;
        let Some(obj) = item.as_object() else {
            report.skipped += 1;
            report.push_warning("skipped non-object entry in Claude export");
            continue;
        };

        let source_id = extract_str(obj, &["uuid", "id"]);
        let title = extract_str(obj, &["name", "title"]);
        let created_at = parse_timestamp(obj.get("created_at"));
        let updated_at = parse_timestamp(obj.get("updated_at"));
        let conv_model = extract_model_name(obj.get("model"));

        let Some(raw_msgs) = obj.get("chat_messages").and_then(Value::as_array) else {
            report.skipped += 1;
            report.push_warning("skipped Claude conversation missing chat_messages array");
            continue;
        };

        // Detect whether this Claude conversation carries valid parent_message_uuid links.
        let mut msg_ids: HashSet<String> = HashSet::new();
        for rm in raw_msgs {
            if let Some(id) = rm.as_object().and_then(|m| extract_str(m, &["uuid", "id"])) {
                msg_ids.insert(id);
            }
        }
        let has_tree_links = raw_msgs.iter().any(|rm| {
            rm.as_object()
                .and_then(|m| extract_str(m, &["parent_message_uuid", "parent_id"]))
                .is_some_and(|p| msg_ids.contains(&p))
        });

        let mut parsed_linear: Vec<ParsedMessage> = Vec::new();
        let mut parsed_nodes: Vec<ParsedGraphNode> = Vec::new();
        let mut children_map: HashMap<String, Vec<String>> = HashMap::new();
        let mut artifacts = ArtifactRenderer::default();
        let mut attachment_names = AttachmentNames::default();
        let mut skipped_messages = SkippedMessages::default();

        for (idx, rm) in raw_msgs.iter().enumerate() {
            let Some(mobj) = rm.as_object() else {
                skipped_messages.malformed += 1;
                continue;
            };
            let role_raw = mobj
                .get("sender")
                .or_else(|| mobj.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(role) = parse_role(role_raw) else {
                skipped_messages.add_unknown_sender(role_raw);
                continue;
            };

            let (content_from_blocks, reasoning) =
                extract_content_blocks(mobj.get("content"), "\n\n", |block| {
                    artifacts.render(block)
                });
            let fallback_text = mobj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            // The message-level text is used only when the blocks hold no prose of
            // their own, so an artifact on its own must not hide it.
            let has_prose = !extract_content_and_reasoning(mobj.get("content"))
                .0
                .trim()
                .is_empty();
            let mut sections = if has_prose {
                vec![content_from_blocks]
            } else {
                vec![fallback_text, content_from_blocks]
            };
            sections.extend(attached_text_sections(mobj, &mut attachment_names));
            sections.retain(|section| !section.trim().is_empty());

            let msg_source_id = extract_str(mobj, &["uuid", "id"]);
            let attachments = parse_claude_attachments(mobj, msg_source_id.as_deref(), idx);
            // A blank message would be dropped when the tree is built, together with
            // the file names or the thinking that it carries.
            if sections.is_empty() {
                if !attachments.is_empty() {
                    sections.push(attachment_placeholder(&attachments));
                } else if reasoning.is_some() {
                    sections.push("*[thinking without an answer]*".to_owned());
                }
            }
            let content = sections.join("\n\n");

            let model_id = if role == Role::Assistant {
                extract_model_name(mobj.get("model")).or_else(|| conv_model.clone())
            } else {
                None
            };
            let provider_id =
                infer_provider(role, model_id.as_deref(), Some(ProviderKind::Anthropic));
            let msg_time =
                parse_timestamp(mobj.get("created_at").or_else(|| mobj.get("updated_at")));

            let pm = ParsedMessage {
                source_id: msg_source_id.clone(),
                role,
                content,
                reasoning,
                model_id,
                provider_id,
                created_at: msg_time,
                attachments,
            };

            if has_tree_links {
                let node_id = msg_source_id.unwrap_or_else(|| format!("claude-node-{idx}"));
                let parent_id = extract_str(mobj, &["parent_message_uuid", "parent_id"])
                    .filter(|p| msg_ids.contains(p));
                if let Some(ref pid) = parent_id {
                    children_map
                        .entry(pid.clone())
                        .or_default()
                        .push(node_id.clone());
                }
                parsed_nodes.push(ParsedGraphNode {
                    source_id: node_id,
                    parent_source_id: parent_id,
                    children_order: Vec::new(),
                    message: Some(pm),
                });
            } else {
                parsed_linear.push(pm);
            }
        }

        let mut warnings = artifacts.warnings();
        warnings.extend(skipped_messages.warnings());

        if has_tree_links {
            for node in &mut parsed_nodes {
                if let Some(kids) = children_map.remove(&node.source_id) {
                    node.children_order = kids;
                }
            }
            let active_leaf = extract_str(obj, &["current_leaf_message_uuid"]);
            out.push(ParsedConversation {
                source_id,
                title,
                created_at,
                updated_at,
                body: ParsedBody::Graph {
                    nodes: parsed_nodes,
                    active_leaf_source_id: active_leaf,
                },
                warnings,
            });
        } else {
            out.push(ParsedConversation {
                source_id,
                title,
                created_at,
                updated_at,
                body: ParsedBody::Linear(parsed_linear),
                warnings,
            });
        }
    }

    Ok(out)
}

/// Counts the messages of one conversation that cannot be read at all.
#[derive(Default)]
struct SkippedMessages {
    malformed: usize,
    unknown_sender: usize,
    /// First unknown sender that has a name, shown as an example.
    example_sender: Option<String>,
}

impl SkippedMessages {
    fn add_unknown_sender(&mut self, sender: &str) {
        if self.example_sender.is_none() && !sender.trim().is_empty() {
            self.example_sender = Some(clean_document_name(sender));
        }
        self.unknown_sender += 1;
    }

    fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.malformed > 0 {
            warnings.push(format!("{} malformed message(s) skipped", self.malformed));
        }
        if self.unknown_sender > 0 {
            let example = self
                .example_sender
                .as_ref()
                .map(|sender| format!(", such as {sender:?}"))
                .unwrap_or_default();
            warnings.push(format!(
                "{} message(s) from an unknown sender skipped{example}",
                self.unknown_sender
            ));
        }
        warnings
    }
}

/// Artifact type that says only "code", without naming the language.
const CODE_ARTIFACT_TYPE: &str = "application/vnd.ant.code";

/// Renders the `artifacts` tool calls of one conversation and counts the calls of
/// other tools, which are not imported.
#[derive(Default)]
struct ArtifactRenderer {
    /// Name and fence language by artifact id, for calls that omit them.
    identities: HashMap<String, (String, String)>,
    edit_numbers: EditNumbers,
    partial_edits: usize,
    without_content: usize,
    dropped_tool_calls: usize,
}

impl ArtifactRenderer {
    fn render(&mut self, block: &serde_json::Map<String, Value>) -> Option<String> {
        // Besides `tool_use` there are variants such as `server_tool_use`. Results
        // are separate blocks and belong to a call that is counted here.
        let is_tool_call = block
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|block_type| block_type.ends_with("tool_use"));
        if !is_tool_call {
            return None;
        }
        let is_artifact = block.get("name").and_then(Value::as_str) == Some("artifacts");
        let Some(input) = block
            .get("input")
            .and_then(Value::as_object)
            .filter(|_| is_artifact)
        else {
            self.dropped_tool_calls += 1;
            return None;
        };

        let id = extract_str(input, &["id"]);
        let known = id.as_ref().and_then(|id| self.identities.get(id)).cloned();
        let (known_name, known_language) = known.unzip();
        let name = extract_str(input, &["title"])
            .map(|title| clean_document_name(&title))
            .or(known_name)
            .unwrap_or_else(|| clean_document_name(id.as_deref().unwrap_or("")));
        let language = extract_str(input, &["language"])
            .map(|language| clean_language(&language))
            .or_else(|| {
                extract_str(input, &["type"])
                    .filter(|t| !t.eq_ignore_ascii_case(CODE_ARTIFACT_TYPE))
                    .map(|t| language_for_document_type(&t))
            })
            .or(known_language)
            .unwrap_or_else(|| "text".to_owned());
        if let Some(id) = id {
            self.identities.insert(id, (name.clone(), language.clone()));
        }
        let name = self.edit_numbers.shown_name(name);

        // Read untrimmed: leading indentation is part of the document.
        let text = |key: &str| {
            input
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        };
        if let Some(body) = text("content") {
            return Some(render_document("Artifact", &name, &language, body));
        }
        if input.contains_key("old_str") || input.contains_key("new_str") {
            self.partial_edits += 1;
            let replacement = text("new_str").unwrap_or("");
            return Some(render_partial_edit(
                "Artifact",
                &name,
                &language,
                &[replacement],
                &mut self.edit_numbers,
            ));
        }
        self.without_content += 1;
        Some(format!("*[artifact: {name}]*"))
    }

    /// Describes what could not be imported in full, at most one line per kind.
    fn warnings(&self) -> Vec<String> {
        [
            (
                self.partial_edits,
                "partial artifact edit(s) imported as changed text only",
            ),
            (self.without_content, "artifact(s) without document content"),
            (
                self.dropped_tool_calls,
                "tool call(s) and their output not imported",
            ),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect()
    }
}

/// Gives every attached text of one conversation its own name.
///
/// The artifact pane treats blocks with the same title as revisions of one document,
/// but unrelated pastes are often all called `paste.txt`. Leaving the title off would
/// not separate them: long untitled blocks are grouped by language instead.
#[derive(Default)]
struct AttachmentNames {
    /// Lowercase names in use, each with the number to try for its next repeat.
    /// The pane compares titles without regard to ASCII case.
    next_number: HashMap<String, usize>,
}

impl AttachmentNames {
    fn unique(&mut self, name: String) -> String {
        let key = name.to_ascii_lowercase();
        let Some(&first_free) = self.next_number.get(&key) else {
            self.next_number.insert(key, 2);
            return name;
        };
        // Resuming at the stored number keeps many repeats of one name linear.
        let mut number = first_free;
        loop {
            let candidate = format!("{name} ({number})");
            number += 1;
            let candidate_key = candidate.to_ascii_lowercase();
            if !self.next_number.contains_key(&candidate_key) {
                self.next_number.insert(candidate_key, 2);
                self.next_number.insert(key, number);
                return candidate;
            }
        }
    }
}

/// Renders the text that Claude extracted from long pastes and uploaded files.
fn attached_text_sections(
    mobj: &serde_json::Map<String, Value>,
    names: &mut AttachmentNames,
) -> Vec<String> {
    mobj.get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|attachment| {
            let body = attachment
                .get("extracted_content")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())?;
            let name = extract_str(attachment, &["file_name", "name"])
                .unwrap_or_else(|| "attachment".to_owned());
            let name = names.unique(clean_document_name(&name));
            Some(render_document("Attached", &name, "text", body))
        })
        .collect()
}

/// Stands in for the text of a message that consists only of files, whose content
/// is not part of the export.
fn attachment_placeholder(attachments: &[Attachment]) -> String {
    let mut names: Vec<String> = Vec::with_capacity(attachments.len());
    let mut listed: HashSet<String> = HashSet::with_capacity(attachments.len());
    for attachment in attachments {
        // An export can list one file under both `attachments` and `files`.
        let name = clean_document_name(&attachment.name);
        if listed.insert(name.clone()) {
            names.push(name);
        }
    }
    let label = if names.len() == 1 {
        "attachment"
    } else {
        "attachments"
    };
    format!("*[{label}: {}]*", names.join(", "))
}

fn parse_claude_attachments(
    mobj: &serde_json::Map<String, Value>,
    msg_id: Option<&str>,
    msg_idx: usize,
) -> Vec<Attachment> {
    let mut attachments = Vec::new();
    let salt = msg_id.unwrap_or("msg");

    if let Some(arr) = mobj.get("attachments").and_then(Value::as_array) {
        for (i, a) in arr.iter().enumerate() {
            if let Some(ao) = a.as_object() {
                let name = extract_str(ao, &["file_name", "name"])
                    .unwrap_or_else(|| "attachment".to_owned());
                let mime_type = resolve_mime_type(ao, &name);
                let size_bytes = ao
                    .get("file_size")
                    .or_else(|| ao.get("size"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                attachments.push(Attachment {
                    id: AttachmentId::from_uuid(derive_uuid(
                        "claude-attachment",
                        salt,
                        &format!("{msg_idx}:{i}:{name}"),
                    )),
                    name,
                    kind: if mime_type.starts_with("image/") {
                        AttachmentKind::Image
                    } else {
                        AttachmentKind::File
                    },
                    mime_type,
                    size_bytes,
                    path: None,
                    data_base64: None,
                    blob_sha256: None,
                });
            }
        }
    }

    if let Some(files) = mobj.get("files").and_then(Value::as_array) {
        for (i, f) in files.iter().enumerate() {
            if let Some(fo) = f.as_object() {
                let name = extract_str(fo, &["file_name", "name"])
                    .unwrap_or_else(|| "attachment".to_owned());
                let mime_type = resolve_mime_type(fo, &name);
                attachments.push(Attachment {
                    id: AttachmentId::from_uuid(derive_uuid(
                        "claude-file",
                        salt,
                        &format!("{msg_idx}:{i}:{name}"),
                    )),
                    name,
                    kind: if mime_type.starts_with("image/") {
                        AttachmentKind::Image
                    } else {
                        AttachmentKind::File
                    },
                    mime_type,
                    size_bytes: fo.get("file_size").and_then(Value::as_u64).unwrap_or(0),
                    path: None,
                    data_base64: None,
                    blob_sha256: None,
                });
            }
        }
    }

    attachments
}

/// Claude stores either a full MIME type or a short extension such as `txt` in
/// `file_type`. Anything that is not a MIME type is mapped through the known
/// extensions, then through the extension of the file name.
fn resolve_mime_type(file: &serde_json::Map<String, Value>, name: &str) -> String {
    let declared = extract_str(file, &["file_type", "mime_type"]);
    if let Some(mime_type) = declared.as_ref().filter(|t| t.contains('/')) {
        return mime_type.clone();
    }
    declared
        .as_deref()
        .and_then(|short_type| mime_from_extension(short_type.trim_start_matches('.')))
        .or_else(|| {
            name.rsplit_once('.')
                .and_then(|(_, extension)| mime_from_extension(extension))
        })
        .unwrap_or("application/octet-stream")
        .to_owned()
}

fn mime_from_extension(extension: &str) -> Option<&'static str> {
    Some(match extension.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" | "text" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/yaml",
        "rtf" => "application/rtf",
        "epub" => "application/epub+zip",
        "zip" => "application/zip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        // Source code has no widely registered types; plain text is accurate.
        "py" | "rs" | "go" | "c" | "h" | "cpp" | "hpp" | "java" | "kt" | "swift" | "rb" | "php"
        | "ts" | "tsx" | "jsx" | "sh" | "sql" | "toml" | "ini" => "text/plain",
        _ => return None,
    })
}
