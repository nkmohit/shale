//! Conversion of `tools/call` results into [`ToolCallOutput`].

use serde_json::Value;
use shale_core::{
    MAX_TOOL_IMAGES_PER_CALL, MAX_TOOL_OUTPUT_PARTS, Message, Role, ToolCallOutput, ToolImage,
    ToolOutputPart, decode_untrusted_base64, hidden_images_note, sniff_audio_mime,
};

use crate::redact::scrub_strings;

/// Maximum size of `ToolCallOutput.content` stored for audit/display.
pub const MAX_OUTPUT_BYTES: usize = 512 * 1024;

/// Longest reason quoted in the note about an output schema mismatch.
const MAX_MISMATCH_REASON_BYTES: usize = 1024;

/// Default maximum bytes of a single tool output sent back to the model.
pub const DEFAULT_MODEL_TOOL_OUTPUT_PER_CALL_BYTES: usize = 32 * 1024;

/// Default maximum total bytes of tool outputs across a turn/conversation sent back to the model.
pub const DEFAULT_MODEL_TOOL_OUTPUT_TOTAL_BYTES: usize = 128 * 1024;

/// Minimum total tool-output budget when derived from a small model context window.
const MIN_CONTEXT_TOOL_OUTPUT_TOTAL_BYTES: usize = 4 * 1024;

/// Minimum per-call tool-output budget when derived from a small model context window.
const MIN_CONTEXT_TOOL_OUTPUT_PER_CALL_BYTES: usize = 2 * 1024;

/// Maximum per-call tool-output budget when derived from a large model context window.
const MAX_CONTEXT_TOOL_OUTPUT_PER_CALL_BYTES: usize = 64 * 1024;

/// Longest resource URI kept as a typed part. Longer ones stay in the text only.
const MAX_RESOURCE_URI_BYTES: usize = 2 * 1024;

/// Longest server-declared MIME type repeated in a placeholder.
const MAX_DECLARED_MIME_CHARS: usize = 64;

/// Rough bytes per token used to turn token counts into byte budgets.
const ESTIMATED_BYTES_PER_TOKEN: usize = 4;

/// Most tokens of tool output, by estimate, sent back to a model however large its
/// context window is.
///
/// Some models with large windows charge a higher rate for the whole request once
/// the prompt passes a threshold (five times the rate above 100,000 tokens on Claude
/// Haiku 5.5, for example). A plain share of a 1M-token window would let tool output
/// alone cross that step. This leaves room below it for the rest of the prompt.
const MAX_CONTEXT_TOOL_OUTPUT_TOTAL_TOKENS: usize = 50_000;

/// Most shortened outputs that share the budget: older ones are omitted rather than
/// cutting each below this fraction of the total.
const MAX_SHORTENED_OUTPUTS: usize = 32;

/// Smallest size worth shortening an output to, since the notice takes about 100 bytes.
const MIN_SHORTENED_OUTPUT_BYTES: usize = 256;

/// Bytes that providers add around each imported tool row: the frame and the line that mark
/// it as untrusted, and its `<tool_result>` tags.
///
/// Counted per row, because a chat with many small rows would otherwise send far more
/// framing than text.
const IMPORTED_OUTPUT_FRAME_BYTES: usize = 384;

/// Marker appended to truncated output.
pub const TRUNCATION_MARKER: &str = "[truncated]";

/// Prefix used when a tool output is omitted because the total model budget was exhausted.
pub const TOOL_OUTPUT_OMITTED_PREFIX: &str = "[tool output omitted: ";

/// Model-facing byte budgets for tool outputs sent back to a provider.
///
/// Full tool outputs (up to [`MAX_OUTPUT_BYTES`]) are preserved in storage and
/// UI display; this budget constrains only the copy sent to the model so many
/// parallel calls or multi-round tool loops cannot overflow the context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolOutputBudget {
    /// Maximum UTF-8 bytes allowed for any single tool call output.
    pub per_call_bytes: usize,
    /// Maximum cumulative UTF-8 bytes allowed across all tool outputs sent to the model.
    /// Images count with their estimated tokens, at four bytes each.
    pub total_bytes: usize,
}

impl Default for ToolOutputBudget {
    fn default() -> Self {
        Self {
            per_call_bytes: DEFAULT_MODEL_TOOL_OUTPUT_PER_CALL_BYTES,
            total_bytes: DEFAULT_MODEL_TOOL_OUTPUT_TOTAL_BYTES,
        }
    }
}

impl ToolOutputBudget {
    /// Creates an explicit budget, ensuring `per_call_bytes <= total_bytes`.
    #[must_use]
    pub const fn new(per_call_bytes: usize, total_bytes: usize) -> Self {
        let per_call = if per_call_bytes > total_bytes {
            total_bytes
        } else {
            per_call_bytes
        };
        Self {
            per_call_bytes: per_call,
            total_bytes,
        }
    }

    /// Derives a model-facing tool-output budget from a model's context window
    /// (in tokens). Falls back to [`Self::default`] when unknown or zero.
    ///
    /// Reserves roughly 25% of the context window (~4 bytes/token) for cumulative
    /// tool outputs, but never more than 50,000 estimated tokens, because of price
    /// steps on models with large windows. Each individual call gets roughly 1/12
    /// of the context window. Both have conservative floor and ceiling bounds.
    #[must_use]
    pub fn for_context_window(context_window_tokens: Option<u32>) -> Self {
        let Some(tokens) = context_window_tokens.filter(|&t| t > 0) else {
            return Self::default();
        };
        let window_bytes = (tokens as usize).saturating_mul(ESTIMATED_BYTES_PER_TOKEN);
        let total_bytes = (window_bytes / 4).clamp(
            MIN_CONTEXT_TOOL_OUTPUT_TOTAL_BYTES,
            MAX_CONTEXT_TOOL_OUTPUT_TOTAL_TOKENS * ESTIMATED_BYTES_PER_TOKEN,
        );
        let per_call_bytes = (window_bytes / 12)
            .clamp(
                MIN_CONTEXT_TOOL_OUTPUT_PER_CALL_BYTES,
                MAX_CONTEXT_TOOL_OUTPUT_PER_CALL_BYTES,
            )
            .min(total_bytes);
        Self {
            per_call_bytes,
            total_bytes,
        }
    }
}

/// Summary of adjustments performed by [`apply_tool_output_budget`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolOutputBudgetReport {
    /// Total number of tool outputs inspected.
    pub outputs_seen: usize,
    /// Number of tool outputs truncated to fit the per-call or total budget.
    pub outputs_truncated: usize,
    /// Number of tool outputs omitted because the total budget was exhausted.
    pub outputs_omitted: usize,
    /// Total UTF-8 bytes across all tool outputs before budgeting.
    pub original_bytes: usize,
    /// Total bytes across all tool outputs after budgeting, with the estimate for images
    /// and without omission notices.
    /// Imported tool rows count at the size they are sent, with framing and escaping.
    pub kept_bytes: usize,
}

/// Truncates `text` to at most `max_bytes` bytes on a UTF-8 character
/// boundary, appending [`TRUNCATION_MARKER`] (included in the budget).
#[must_use]
pub fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let suffix = format!("\n{TRUNCATION_MARKER}");
    let budget = max_bytes.saturating_sub(suffix.len());
    let cut = floor_char_boundary(text, budget);
    if cut == 0 {
        return TRUNCATION_MARKER.to_owned();
    }
    let mut out = String::with_capacity(cut + suffix.len());
    out.push_str(&text[..cut]);
    out.push_str(&suffix);
    out
}

/// Finds the largest byte index `<= max_bytes` that is a valid UTF-8 character
/// boundary in `text`.
#[must_use]
pub(crate) fn floor_char_boundary(text: &str, max_bytes: usize) -> usize {
    let mut cut = max_bytes.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

/// Bytes that `c` takes in an imported tool row, which providers XML-escape.
fn escaped_len(c: char) -> usize {
    match c {
        '&' => "&amp;".len(),
        '<' | '>' => "&lt;".len(),
        _ => c.len_utf8(),
    }
}

fn format_per_call_truncation_notice(per_call_bytes: usize, original_bytes: usize) -> String {
    format!(
        "\n[truncated: tool output exceeded per-call budget of {per_call_bytes} bytes ({original_bytes} bytes total)]"
    )
}

fn format_total_truncation_notice(total_bytes: usize, original_bytes: usize) -> String {
    format!(
        "\n[truncated: total tool output budget of {total_bytes} bytes reached ({original_bytes} bytes total)]"
    )
}

fn format_omitted_notice(total_bytes: usize, original_bytes: usize) -> String {
    format!(
        "{TOOL_OUTPUT_OMITTED_PREFIX}total tool output budget of {total_bytes} bytes exceeded ({original_bytes} bytes omitted)]"
    )
}

fn format_omitted_imports_notice(total_bytes: usize, rows: usize, original_bytes: usize) -> String {
    format!(
        "{TOOL_OUTPUT_OMITTED_PREFIX}{rows} imported tool output(s), {original_bytes} bytes in total, exceeded the total tool output budget of {total_bytes} bytes]"
    )
}

/// Where the text of a tool output lives in the history.
enum OutputSource<'a> {
    /// Result of a tool call that Shale ran.
    Native(&'a mut ToolCallOutput),
    /// Content of a [`Role::Tool`] row, which comes from an imported chat.
    Imported(&'a mut String),
}

impl OutputSource<'_> {
    fn text(&self) -> &str {
        match self {
            Self::Native(output) => &output.content,
            Self::Imported(content) => content,
        }
    }

    /// Replaces the text. The structured copy is dropped, since it would still hold
    /// everything that was cut.
    fn set_text(&mut self, text: String) {
        match self {
            Self::Native(output) => {
                output.content = text;
                output.structured_content = None;
            }
            Self::Imported(content) => **content = text,
        }
    }

    /// Bytes this output adds to a request.
    fn sent_bytes(&self) -> usize {
        match self {
            Self::Native(output) => output.content.len(),
            Self::Imported(content) => {
                IMPORTED_OUTPUT_FRAME_BYTES + content.chars().map(escaped_len).sum::<usize>()
            }
        }
    }

    /// Longest prefix of the first `text_bytes` bytes that takes at most `max_bytes`
    /// in a request, ending on a UTF-8 character boundary.
    fn prefix_that_fits(&self, text_bytes: usize, max_bytes: usize) -> &str {
        let text = &self.text()[..text_bytes];
        match self {
            Self::Native(_) => &text[..floor_char_boundary(text, max_bytes)],
            Self::Imported(_) => {
                let mut remaining = max_bytes.saturating_sub(IMPORTED_OUTPUT_FRAME_BYTES);
                let cut = text.char_indices().find_map(|(index, c)| {
                    let Some(left) = remaining.checked_sub(escaped_len(c)) else {
                        return Some(index);
                    };
                    remaining = left;
                    None
                });
                &text[..cut.unwrap_or(text.len())]
            }
        }
    }
}

/// One tool output inside a [`BudgetRound`], with its size before budgeting.
struct BudgetedOutput<'a> {
    source: OutputSource<'a>,
    original_bytes: usize,
    /// Leading bytes of the text that are still the tool's own rather than a
    /// truncation notice.
    text_bytes: usize,
    /// Current size in a request, see [`OutputSource::sent_bytes`].
    sent_bytes: usize,
    /// Share of the budget that the images of this output take.
    image_bytes: usize,
    fit: OutputFit,
}

/// How a tool output was adjusted to fit the budget.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputFit {
    Kept,
    Truncated,
    Omitted,
}

/// Tool outputs that were first sent to the model together, in call order, or
/// imported tool rows that directly follow each other.
struct BudgetRound<'a> {
    outputs: Vec<BudgetedOutput<'a>>,
}

/// Splits tool outputs into chronological rounds.
///
/// The live tool loop appends one message per round, while a persisted turn holds
/// all of its rounds in one message, told apart by `round_index`. Both shapes must
/// give the same rounds, otherwise the prefix would change when a turn is reloaded.
/// Consecutive imported [`Role::Tool`] rows form one round.
fn tool_output_rounds(messages: &mut [Message]) -> Vec<BudgetRound<'_>> {
    let mut rounds: Vec<BudgetRound<'_>> = Vec::new();
    let mut previous_was_tool_row = false;
    for msg in messages.iter_mut() {
        let is_tool_row = msg.role == Role::Tool;
        let has_text = !msg.content.trim().is_empty();
        if is_tool_row && has_text {
            let output = BudgetedOutput::new(OutputSource::Imported(&mut msg.content));
            match rounds.last_mut().filter(|_| previous_was_tool_row) {
                Some(round) => round.outputs.push(output),
                None => rounds.push(BudgetRound {
                    outputs: vec![output],
                }),
            }
        }
        // An empty row is not sent, so it neither starts nor ends a round.
        previous_was_tool_row = is_tool_row && (previous_was_tool_row || has_text);
        for calls in msg
            .tool_calls
            .chunk_by_mut(|a, b| a.round_index == b.round_index)
        {
            let outputs: Vec<BudgetedOutput<'_>> = calls
                .iter_mut()
                .filter_map(|tc| tc.output.as_mut())
                .map(|output| BudgetedOutput::new(OutputSource::Native(output)))
                .collect();
            if !outputs.is_empty() {
                rounds.push(BudgetRound { outputs });
            }
        }
    }
    rounds
}

impl BudgetRound<'_> {
    /// Fits this round into `budget` on its own, spending bytes in call order.
    fn fit_to_budget(&mut self, budget: ToolOutputBudget) {
        let effective_per_call = budget.per_call_bytes.min(budget.total_bytes);
        let mut remaining = budget.total_bytes;

        for entry in &mut self.outputs {
            entry.drop_images_over(remaining);
            remaining -= entry.image_bytes;
            let allowed = effective_per_call.min(remaining);
            if remaining > 0 && entry.sent_bytes <= allowed {
                remaining -= entry.sent_bytes;
                continue;
            }

            let notice = if remaining < effective_per_call {
                format_total_truncation_notice(budget.total_bytes, entry.original_bytes)
            } else {
                format_per_call_truncation_notice(effective_per_call, entry.original_bytes)
            };
            if entry.shorten(allowed, &notice) {
                remaining -= entry.sent_bytes;
            } else {
                remaining = 0;
                entry.omit(budget);
            }
        }
    }

    fn kept_bytes(&self) -> usize {
        self.outputs.iter().map(BudgetedOutput::kept_bytes).sum()
    }
}

impl<'a> BudgetedOutput<'a> {
    fn new(source: OutputSource<'a>) -> Self {
        let image_bytes = match &source {
            OutputSource::Native(output) => output
                .images()
                .map(|image| image.estimated_tokens() * ESTIMATED_BYTES_PER_TOKEN)
                .sum(),
            OutputSource::Imported(_) => 0,
        };
        Self {
            original_bytes: source.text().len(),
            text_bytes: source.text().len(),
            sent_bytes: source.sent_bytes(),
            image_bytes,
            source,
            fit: OutputFit::Kept,
        }
    }

    /// Bytes this output takes from the budget. Omission notices are not counted.
    fn kept_bytes(&self) -> usize {
        match self.fit {
            OutputFit::Omitted => 0,
            OutputFit::Kept | OutputFit::Truncated => self.sent_bytes + self.image_bytes,
        }
    }

    /// Removes the images when they would not leave enough of `max_bytes` for the text.
    fn drop_images_over(&mut self, max_bytes: usize) {
        let text_share = self
            .sent_bytes
            .min(MIN_SHORTENED_OUTPUT_BYTES)
            .min(max_bytes / 2);
        if self.image_bytes == 0 || self.image_bytes + text_share <= max_bytes {
            return;
        }
        let OutputSource::Native(output) = &mut self.source else {
            return;
        };
        let dropped = output.remove_images();
        // In front, so that it survives when the text is shortened too.
        let note = hidden_images_note(dropped, dropped);
        output.content = format!("{note}\n{}", output.content);
        self.text_bytes += note.len() + 1;
        self.image_bytes = 0;
        self.sent_bytes = self.source.sent_bytes();
        self.fit = OutputFit::Truncated;
    }

    /// Cuts the text of this output to at most `max_bytes` including `notice`. Returns `false`,
    /// changing nothing, when not even one character would fit.
    fn shorten(&mut self, max_bytes: usize, notice: &str) -> bool {
        let payload_bytes = max_bytes.saturating_sub(notice.len());
        let text = self.source.prefix_that_fits(self.text_bytes, payload_bytes);
        if text.is_empty() {
            return false;
        }
        self.text_bytes = text.len();
        let shortened = format!("{text}{notice}");
        self.source.set_text(shortened);
        self.sent_bytes = self.source.sent_bytes();
        self.fit = OutputFit::Truncated;
        true
    }

    /// Removes this output. A native result keeps a notice, because every call needs a
    /// result. An imported row is cleared, and [`note_omitted_imports`] writes one notice
    /// for all of them.
    fn omit(&mut self, budget: ToolOutputBudget) {
        let replacement = match self.source {
            OutputSource::Native(_) => {
                format_omitted_notice(budget.total_bytes, self.original_bytes)
            }
            OutputSource::Imported(_) => String::new(),
        };
        self.source.set_text(replacement);
        if let OutputSource::Native(output) = &mut self.source {
            output.parts.clear();
        }
        self.image_bytes = 0;
        self.sent_bytes = self.source.sent_bytes();
        self.text_bytes = 0;
        self.fit = OutputFit::Omitted;
    }
}

/// Leaves a single notice, in place of the first omitted imported row, for all of them.
///
/// Providers skip the other rows. A notice in each could fill a small context window on
/// its own, since an imported chat can hold any number of rows.
fn note_omitted_imports(rounds: &mut [BudgetRound<'_>], budget: ToolOutputBudget) {
    let mut omitted: Vec<&mut BudgetedOutput<'_>> = rounds
        .iter_mut()
        .flat_map(|round| &mut round.outputs)
        .filter(|entry| {
            entry.fit == OutputFit::Omitted && matches!(entry.source, OutputSource::Imported(_))
        })
        .collect();
    let rows = omitted.len();
    let original_bytes = omitted.iter().map(|entry| entry.original_bytes).sum();
    if let Some(first) = omitted.first_mut() {
        first.source.set_text(format_omitted_imports_notice(
            budget.total_bytes,
            rows,
            original_bytes,
        ));
    }
}

/// Size to which the largest of `sizes` must be cut so that all of them together
/// fit `target_bytes`, or `None` when they already do. Smaller ones stay whole.
fn largest_size_that_fits(mut sizes: Vec<usize>, target_bytes: usize) -> Option<usize> {
    sizes.sort_unstable();
    let mut remaining = target_bytes;
    for (index, &size) in sizes.iter().enumerate() {
        let equal_share = remaining / (sizes.len() - index);
        if size > equal_share {
            return Some(equal_share);
        }
        remaining -= size;
    }
    None
}

/// Shortens the outputs of `older` rounds, largest first, until they use at most
/// `target_bytes`.
///
/// Outputs are omitted, oldest first, only when there are so many that the
/// shortened ones would be too small to be of use.
fn shrink_older_rounds(
    older: &mut [BudgetRound<'_>],
    target_bytes: usize,
    budget: ToolOutputBudget,
) {
    let mut min_shortened_bytes =
        (budget.total_bytes / MAX_SHORTENED_OUTPUTS).max(MIN_SHORTENED_OUTPUT_BYTES);
    let mut kept: Vec<&mut BudgetedOutput<'_>> = older
        .iter_mut()
        .flat_map(|round| &mut round.outputs)
        .filter(|entry| entry.fit != OutputFit::Omitted)
        .collect();
    if kept
        .iter()
        .any(|entry| matches!(entry.source, OutputSource::Imported(_)))
    {
        // The framing of an imported row must not use up the room for its text.
        min_shortened_bytes += IMPORTED_OUTPUT_FRAME_BYTES;
    }

    while let Some(max_bytes) =
        largest_size_that_fits(kept.iter().map(|e| e.kept_bytes()).collect(), target_bytes)
    {
        if max_bytes >= min_shortened_bytes {
            for entry in &mut kept {
                if entry.kept_bytes() > max_bytes {
                    entry.drop_images_over(max_bytes);
                    let max_text_bytes = max_bytes - entry.image_bytes;
                    if entry.sent_bytes <= max_text_bytes {
                        continue;
                    }
                    let notice =
                        format_total_truncation_notice(budget.total_bytes, entry.original_bytes);
                    if !entry.shorten(max_text_bytes, &notice) {
                        entry.omit(budget);
                    }
                }
            }
            return;
        }
        // Outputs within the limit stay: dropping them would not help the large ones.
        let Some(oldest_too_large) = kept.iter().position(|e| e.kept_bytes() > max_bytes) else {
            return;
        };
        kept.remove(oldest_too_large).omit(budget);
    }
}

/// Bytes that the older rounds may keep once a new round of `newest_bytes` made the
/// history exceed `total_bytes`.
///
/// Shrinking to exactly the budget would rewrite the history again on every
/// following round. Leaving room for three more rounds like the new one, and for at
/// least an eighth of the budget, keeps the prompt prefix stable in between. A small
/// result therefore costs older ones little. A quarter of what the new round leaves
/// over always stays with the older rounds.
fn older_rounds_target(newest_bytes: usize, total_bytes: usize) -> usize {
    let available = total_bytes.saturating_sub(newest_bytes);
    let headroom = newest_bytes
        .saturating_mul(3)
        .max(total_bytes / 8)
        .min(available - available / 4);
    available - headroom
}

/// Enforces `budget` in place across all tool outputs in `messages` before
/// sending them to a model provider: the results of native tool calls and the
/// [`Role::Tool`] rows of imported chats.
///
/// Each tool round is first fitted on its own: outputs are capped to
/// `budget.per_call_bytes` and, in call order, to `budget.total_bytes`, being
/// truncated on a UTF-8 character boundary with a clear annotation or replaced
/// with an omission notice. Rounds are then added oldest to newest. When the next
/// one would exceed `budget.total_bytes`, the largest older outputs are shortened to
/// make room, so the newest round is never starved by older ones and a small new
/// result does not cost the model a whole earlier round. Images count too, and an
/// output loses its images before its text is shortened below a useful size.
///
/// Providers cache prompts by exact prefix, so rewriting an early output makes
/// everything after it uncached. Each shrink therefore leaves room for further
/// rounds that change nothing before them (see [`older_rounds_target`]). The outcome
/// for a history depends only on that history and `budget`, and appending a round
/// never restores removed text, so no decision has to be stored between requests,
/// turns or app restarts.
///
/// Intended to be called on a request-local clone of conversation history so
/// stored/in-memory history remains unmodified. Never panics on any UTF-8 input
/// or budget size.
pub fn apply_tool_output_budget(
    messages: &mut [Message],
    budget: ToolOutputBudget,
) -> ToolOutputBudgetReport {
    let mut rounds = tool_output_rounds(messages);
    let mut kept_bytes = 0usize;

    for newest in 0..rounds.len() {
        rounds[newest].fit_to_budget(budget);
        let newest_bytes = rounds[newest].kept_bytes();
        kept_bytes = kept_bytes.saturating_add(newest_bytes);
        if kept_bytes > budget.total_bytes {
            let older = &mut rounds[..newest];
            let target_bytes = older_rounds_target(newest_bytes, budget.total_bytes);
            shrink_older_rounds(older, target_bytes, budget);
            kept_bytes = newest_bytes + older.iter().map(BudgetRound::kept_bytes).sum::<usize>();
        }
    }

    note_omitted_imports(&mut rounds, budget);

    let mut report = ToolOutputBudgetReport {
        kept_bytes,
        ..ToolOutputBudgetReport::default()
    };
    for entry in rounds.iter().flat_map(|round| &round.outputs) {
        report.outputs_seen += 1;
        report.original_bytes = report.original_bytes.saturating_add(entry.original_bytes);
        match entry.fit {
            OutputFit::Kept => {}
            OutputFit::Truncated => report.outputs_truncated += 1,
            OutputFit::Omitted => report.outputs_omitted += 1,
        }
    }
    report
}

fn decoded_len(base64: &str) -> usize {
    let trimmed = base64.trim_end_matches('=');
    trimmed.len() * 3 / 4
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// Server-declared MIME type, made safe to repeat inside a one-line placeholder.
fn declared_mime(value: &Value) -> String {
    let mime: String = str_field(value, "mimeType")
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '[' | ']'))
        .take(MAX_DECLARED_MIME_CHARS)
        .collect();
    if mime.is_empty() {
        "unknown".to_owned()
    } else {
        mime
    }
}

/// Collects the text and typed parts of one tool result.
#[derive(Default)]
struct ResultParts {
    lines: Vec<String>,
    parts: Vec<ToolOutputPart>,
    image_count: usize,
}

impl ResultParts {
    fn push_part(&mut self, part: ToolOutputPart) {
        if self.parts.len() < MAX_TOOL_OUTPUT_PARTS {
            self.parts.push(part);
        }
    }

    /// Keeps `image` and returns its placeholder.
    fn keep_image(&mut self, image: ToolImage) -> String {
        let placeholder = image.placeholder();
        self.image_count += 1;
        self.push_part(ToolOutputPart::Image(image));
        placeholder
    }

    fn at_image_limit(&self) -> bool {
        self.image_count >= MAX_TOOL_IMAGES_PER_CALL || self.parts.len() >= MAX_TOOL_OUTPUT_PARTS
    }

    fn add_image(&mut self, part: &Value) -> String {
        let data = str_field(part, "data").unwrap_or_default();
        let reason = if self.at_image_limit() {
            format!("limit is {MAX_TOOL_IMAGES_PER_CALL} images per tool call")
        } else {
            match ToolImage::from_base64(data) {
                Ok(image) => return self.keep_image(image),
                Err(err) => err.to_string(),
            }
        };
        format!(
            "[image: unavailable, {reason} (declared {}, {} bytes)]",
            declared_mime(part),
            decoded_len(data)
        )
    }

    fn add_audio(&mut self, part: &Value) -> String {
        let data = str_field(part, "data").unwrap_or_default();
        // The container is identified by its first bytes, so decode only those.
        let head = data.get(..data.len().min(16)).unwrap_or_default();
        let detected = decode_untrusted_base64(head).and_then(|bytes| sniff_audio_mime(&bytes));
        let size = decoded_len(data);
        let Some(mime) = detected else {
            return format!(
                "[audio: unavailable, unrecognized format (declared {}, {size} bytes)]",
                declared_mime(part)
            );
        };
        self.push_part(ToolOutputPart::Audio {
            mime_type: mime.to_owned(),
            size_bytes: size as u64,
        });
        format!("[audio: {mime}, {size} bytes]")
    }

    fn add_resource(&mut self, resource: &Value) -> String {
        if let Some(text) = str_field(resource, "text") {
            return text.to_owned();
        }
        let uri = str_field(resource, "uri").unwrap_or_default();
        let blob = str_field(resource, "blob").unwrap_or_default();
        if !self.at_image_limit()
            && let Ok(image) = ToolImage::from_base64(blob)
        {
            let placeholder = self.keep_image(image);
            return format!("[resource: {uri}]\n{placeholder}");
        }
        format!(
            "[resource: {uri} ({}, {} bytes)]",
            declared_mime(resource),
            decoded_len(blob)
        )
    }

    fn add(&mut self, part: &Value) {
        let line = match str_field(part, "type").unwrap_or_default() {
            "text" => str_field(part, "text").unwrap_or_default().to_owned(),
            "image" => self.add_image(part),
            "audio" => self.add_audio(part),
            "resource" => match part.get("resource") {
                Some(resource) => self.add_resource(resource),
                None => "[resource: missing]".to_owned(),
            },
            "resource_link" => {
                let uri = str_field(part, "uri").unwrap_or_default();
                if !uri.is_empty() && uri.len() <= MAX_RESOURCE_URI_BYTES {
                    self.push_part(ToolOutputPart::ResourceLink {
                        uri: uri.to_owned(),
                    });
                }
                format!("[resource: {uri}]")
            }
            other => format!("[unsupported content type: {other}]"),
        };
        self.lines.push(line);
    }
}

/// Maps a `tools/call` `result` object to the output shown to the model.
///
/// Text is capped at [`MAX_OUTPUT_BYTES`]. Images and audio are identified from
/// their bytes, never from the declared MIME type, and images outside the
/// `shale_core::tool_media` limits are replaced by a placeholder that says why.
/// Content annotations and any other server-provided metadata are ignored.
#[must_use]
pub fn format_tool_result(result: &Value) -> ToolCallOutput {
    format_scrubbed_tool_result(result, str::to_owned)
}

/// [`format_tool_result`] that passes the text of a failed call through `scrub`.
///
/// An exception often quotes the server's configuration, such as a connection
/// string. A successful result is data the user asked for and stays as it is: an
/// env value can be an ordinary word or path that the result needs.
pub(crate) fn format_scrubbed_tool_result(
    result: &Value,
    scrub: impl Fn(&str) -> String,
) -> ToolCallOutput {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut collected = ResultParts::default();
    for part in result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collected.add(part);
    }
    let mut structured = result
        .get("structuredContent")
        .filter(|v| !v.is_null())
        .cloned();
    let mut content = collected.lines.join("\n");
    // Before the content is cut: half a credential would no longer match.
    if is_error {
        content = scrub(&content);
        structured = structured.map(|value| scrub_strings(&value, &scrub));
        for part in &mut collected.parts {
            if let ToolOutputPart::ResourceLink { uri } = part {
                *uri = scrub(uri);
            }
        }
    }
    if content.is_empty()
        && let Some(structured) = &structured
    {
        content = structured.to_string();
    }
    let structured = structured.filter(|v| v.to_string().len() <= MAX_OUTPUT_BYTES);
    ToolCallOutput {
        content: truncate_utf8(&content, MAX_OUTPUT_BYTES),
        is_error,
        structured_content: structured,
        parts: collected.parts,
    }
}

/// Marks a result that does not conform to the tool's declared `outputSchema`.
///
/// The original content is kept, because the tool did run: hiding what it
/// returned could lead the model to repeat a call that already had effects. For
/// the same reason the note comes on top of [`MAX_OUTPUT_BYTES`]: the end of a
/// long result is not cut to make room for it.
#[must_use]
pub(crate) fn mark_schema_mismatch(output: ToolCallOutput, reason: &str) -> ToolCallOutput {
    let reason = truncate_utf8(reason, MAX_MISMATCH_REASON_BYTES);
    let content = format!(
        "[The tool ran, but its result does not match the output schema the server declared: \
         {reason}. The call may have had side effects, so do not assume it is safe to retry. \
         The result as returned follows.]\n{}",
        output.content
    );
    ToolCallOutput {
        content,
        is_error: true,
        structured_content: output.structured_content,
        parts: output.parts,
    }
}

/// Builds an error output for failures outside the tool itself.
#[must_use]
pub fn error_output(message: impl AsRef<str>) -> ToolCallOutput {
    ToolCallOutput {
        content: truncate_utf8(message.as_ref(), MAX_OUTPUT_BYTES),
        is_error: true,
        structured_content: None,
        parts: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use shale_core::{ConversationId, MessageStatus, ProviderKind, ToolCallRecord};

    fn assistant_msg_with_outputs(outputs: Vec<String>) -> Message {
        let mut msg = Message::assistant(
            ConversationId::new(),
            None,
            ProviderKind::OpenAi,
            "gpt-4o",
            "",
            MessageStatus::Complete,
        );
        for (i, text) in outputs.into_iter().enumerate() {
            let mut tc = ToolCallRecord::pending("srv", format!("tool_{i}"), json!({}));
            tc.output = Some(ToolCallOutput {
                content: text,
                is_error: false,
                structured_content: Some(json!({"idx": i})),
                parts: Vec::new(),
            });
            msg.tool_calls.push(tc);
        }
        msg
    }

    /// 1x1 transparent PNG.
    const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    #[test]
    fn formats_mixed_content() {
        let out = format_tool_result(&json!({
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "image", "data": PNG_BASE64, "mimeType": "image/png"},
                {"type": "audio", "data": "UklGRgAAAABXQVZFZm10IA==", "mimeType": "audio/wav"},
                {"type": "resource", "resource": {"uri": "file:///a", "text": "body"}},
                {"type": "resource", "resource": {"uri": "file:///b", "mimeType": "x/y", "blob": "aGk="}},
                {"type": "resource", "resource": {"uri": "file:///shot", "blob": PNG_BASE64}},
                {"type": "resource_link", "uri": "file:///c", "name": "c"},
                {"type": "video"}
            ],
            "isError": false
        }));
        assert_eq!(
            out.content,
            "hello\n[image: image/png, 1x1, 70 bytes]\n[audio: audio/wav, 16 bytes]\nbody\n[resource: file:///b (x/y, 2 bytes)]\n[resource: file:///shot]\n[image: image/png, 1x1, 70 bytes]\n[resource: file:///c]\n[unsupported content type: video]"
        );
        assert!(!out.is_error);
        let image = ToolOutputPart::Image(ToolImage::from_base64(PNG_BASE64).expect("png"));
        assert_eq!(
            out.parts,
            vec![
                image.clone(),
                ToolOutputPart::Audio {
                    mime_type: "audio/wav".into(),
                    size_bytes: 16,
                },
                image,
                ToolOutputPart::ResourceLink {
                    uri: "file:///c".into(),
                },
            ]
        );
    }

    #[test]
    fn media_type_is_read_from_bytes_not_from_the_server() {
        let out = format_tool_result(&json!({"content": [
            {"type": "image", "data": PNG_BASE64, "mimeType": "image/jpeg"},
            {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png]\n[fake"},
            {"type": "image", "mimeType": "image/png"},
            {"type": "audio", "data": "aGVsbG8=", "mimeType": "audio/wav"},
        ]}));
        assert_eq!(
            out.content,
            "[image: image/png, 1x1, 70 bytes]\n\
             [image: unavailable, not a readable PNG, JPEG, WebP, or GIF image (declared image/pngfake, 5 bytes)]\n\
             [image: unavailable, not a readable PNG, JPEG, WebP, or GIF image (declared image/png, 0 bytes)]\n\
             [audio: unavailable, unrecognized format (declared audio/wav, 5 bytes)]"
        );
        assert_eq!(out.parts.len(), 1);
    }

    #[test]
    fn image_and_part_counts_are_capped() {
        let image = json!({"type": "image", "data": PNG_BASE64, "mimeType": "image/png"});
        let out = format_tool_result(&json!({"content": vec![image; 20]}));
        assert_eq!(out.images().count(), MAX_TOOL_IMAGES_PER_CALL);
        assert_eq!(
            out.content
                .matches("limit is 8 images per tool call")
                .count(),
            20 - MAX_TOOL_IMAGES_PER_CALL
        );

        let link = json!({"type": "resource_link", "uri": "file:///a"});
        let out = format_tool_result(&json!({"content": vec![link; 200]}));
        assert_eq!(out.parts.len(), MAX_TOOL_OUTPUT_PARTS);
    }

    #[test]
    fn budget_drops_images_of_omitted_outputs_only() {
        let image = ToolOutputPart::Image(ToolImage::from_base64(PNG_BASE64).expect("png"));
        let mut msgs = vec![
            assistant_msg_with_outputs(vec!["old".repeat(100)]),
            assistant_msg_with_outputs(vec!["new".repeat(100)]),
        ];
        for msg in &mut msgs {
            let output = msg.tool_calls[0].output.as_mut().expect("output");
            output.parts.push(image.clone());
        }
        apply_tool_output_budget(&mut msgs, ToolOutputBudget::new(200, 200));
        let images = |msg: &Message| {
            let output = msg.tool_calls[0].output.as_ref().expect("output");
            output.images().count()
        };
        assert_eq!(images(&msgs[0]), 0);
        assert_eq!(images(&msgs[1]), 1);
    }

    #[test]
    fn images_count_in_the_budget() {
        // A header is enough: 1200x1000 pixels are estimated at 1,600 tokens.
        let mut header = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        header.extend(1200u32.to_be_bytes());
        header.extend(1000u32.to_be_bytes());
        header.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
        let image = ToolImage::from_base64(&shale_core::encode_base64(&header)).expect("png");
        let image_bytes = 1_600 * ESTIMATED_BYTES_PER_TOKEN;

        let screenshots = |rounds: usize, total_bytes: usize| {
            let mut msgs: Vec<Message> = (0..rounds)
                .map(|_| {
                    let mut msg = assistant_msg_with_outputs(vec![image.placeholder()]);
                    let output = msg.tool_calls[0].output.as_mut().expect("output");
                    output.parts.push(ToolOutputPart::Image(image.clone()));
                    msg
                })
                .collect();
            let budget = ToolOutputBudget::new(total_bytes, total_bytes);
            let report = apply_tool_output_budget(&mut msgs, budget);
            assert!(report.kept_bytes <= total_bytes, "{report:?}");
            let outputs: Vec<ToolCallOutput> = msgs
                .into_iter()
                .filter_map(|msg| msg.tool_calls[0].output.clone())
                .collect();
            outputs
        };

        // The newest screenshot stays, older ones make room and say so.
        let outputs = screenshots(6, 3 * image_bytes);
        let last = outputs.last().expect("output");
        assert_eq!(last.images().count(), 1);
        assert_eq!(last.content, image.placeholder());
        assert_eq!(outputs[0].images().count(), 0);
        assert!(outputs[0].content.starts_with("[1 of 1 images"));
        assert!(outputs[0].content.ends_with(&image.placeholder()));

        // One that alone exceeds the budget is described only.
        let outputs = screenshots(1, image_bytes);
        assert_eq!(outputs[0].images().count(), 0);
        assert!(outputs[0].content.ends_with(&image.placeholder()));
    }

    #[test]
    fn is_error_and_structured_content_pass_through() {
        let out = format_tool_result(&json!({
            "content": [], "isError": true, "structuredContent": {"a": 1}
        }));
        assert!(out.is_error);
        assert_eq!(out.content, r#"{"a":1}"#);
        assert_eq!(out.structured_content, Some(json!({"a": 1})));
    }

    #[test]
    fn truncates_on_char_boundary_with_marker() {
        let text = "€".repeat(1000); // 3 bytes each
        for max in [11usize, 12, 13, 14, 15, 16, 100, 101] {
            let out = truncate_utf8(&text, max);
            assert!(out.len() <= max, "{} > {max}", out.len());
            assert!(out.ends_with(TRUNCATION_MARKER));
        }
        assert_eq!(truncate_utf8("short", 100), "short");
        // Budget smaller than the marker still yields valid output.
        assert!(truncate_utf8(&text, 3).ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn huge_results_are_capped() {
        let big = "é".repeat(MAX_OUTPUT_BYTES);
        let out = format_tool_result(&json!({"content": [{"type": "text", "text": big}]}));
        assert!(out.content.len() <= MAX_OUTPUT_BYTES);
        assert!(out.content.ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn schema_mismatch_note_does_not_cut_a_result_at_the_size_limit() {
        let output = ToolCallOutput {
            content: format!("{}end", "x".repeat(MAX_OUTPUT_BYTES - 3)),
            is_error: false,
            structured_content: Some(json!({"count": "1"})),
            parts: Vec::new(),
        };
        let marked = mark_schema_mismatch(output.clone(), &"r".repeat(100_000));
        assert!(marked.is_error);
        assert!(marked.content.ends_with(&output.content));
        assert_eq!(marked.structured_content, output.structured_content);
        assert!(marked.content.len() < MAX_OUTPUT_BYTES + 2 * MAX_MISMATCH_REASON_BYTES);
    }

    #[test]
    fn budget_scales_with_context_window() {
        assert_eq!(
            ToolOutputBudget::for_context_window(None),
            ToolOutputBudget::default()
        );
        assert_eq!(
            ToolOutputBudget::for_context_window(Some(0)),
            ToolOutputBudget::default()
        );
        let small = ToolOutputBudget::for_context_window(Some(4_096));
        let medium = ToolOutputBudget::for_context_window(Some(32_768));
        let large = ToolOutputBudget::for_context_window(Some(200_000));
        let huge = ToolOutputBudget::for_context_window(Some(2_000_000));
        assert!(small.total_bytes < medium.total_bytes);
        assert!(medium.total_bytes < large.total_bytes);
        assert!(small.per_call_bytes <= small.total_bytes);
        // A quarter of the window at ~4 bytes per token, up to 50,000 tokens.
        assert_eq!(medium.total_bytes, 32_768);
        assert_eq!(large.total_bytes, 200_000);
        assert_eq!(huge.total_bytes, 200_000);
        assert_eq!(huge.per_call_bytes, MAX_CONTEXT_TOOL_OUTPUT_PER_CALL_BYTES);
    }

    #[test]
    fn budget_enforces_per_call_and_total_across_parallel_calls() {
        // 20 parallel calls at 2 KiB each = 40 KiB raw, budgeted to 512 B/call and 2048 B total.
        let mut msgs = vec![assistant_msg_with_outputs(
            (0..20)
                .map(|i| format!("call-{i:02}:{}", "x".repeat(2048)))
                .collect(),
        )];
        let budget = ToolOutputBudget::new(512, 2048);
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert_eq!(report.outputs_seen, 20);
        assert_eq!(report.outputs_truncated, 4);
        assert_eq!(report.outputs_omitted, 16);
        assert!(report.kept_bytes <= budget.total_bytes);

        let calls = &msgs[0].tool_calls;
        for tc in &calls[..4] {
            let out = tc.output.as_ref().expect("output present");
            assert!(out.content.len() <= budget.per_call_bytes);
            assert!(out.content.contains("[truncated:"));
            assert!(out.structured_content.is_none());
        }
        for tc in &calls[4..] {
            let out = tc.output.as_ref().expect("output present");
            assert!(out.content.starts_with(TOOL_OUTPUT_OMITTED_PREFIX));
            assert!(out.structured_content.is_none());
        }
    }

    #[test]
    fn budget_truncation_is_utf8_safe_and_prioritizes_newest_messages() {
        let emoji_payload = "🚀日本語€".repeat(200);
        let mut msgs = vec![
            assistant_msg_with_outputs(vec![format!("old:{emoji_payload}")]),
            assistant_msg_with_outputs(vec![
                format!("new-0:{emoji_payload}"),
                format!("new-1:{emoji_payload}"),
            ]),
        ];
        let budget = ToolOutputBudget::new(300, 450);
        let report = apply_tool_output_budget(&mut msgs, budget);
        assert!(report.kept_bytes <= budget.total_bytes);
        assert_eq!(report.outputs_truncated, 2);
        assert_eq!(report.outputs_omitted, 1);

        // Newest message keeps both of its tool calls (truncated to fit budget).
        let new_0 = &msgs[1].tool_calls[0]
            .output
            .as_ref()
            .expect("output")
            .content;
        let new_1 = &msgs[1].tool_calls[1]
            .output
            .as_ref()
            .expect("output")
            .content;
        assert!(new_0.starts_with("new-0:"));
        assert!(new_0.len() <= budget.per_call_bytes);
        assert!(new_0.contains("[truncated:"));
        assert!(new_1.starts_with("new-1:"));
        assert!(new_1.len() <= budget.per_call_bytes);
        assert!(new_1.contains("[truncated:"));

        // Older message yields budget and is omitted once total budget is exhausted.
        let old = &msgs[0].tool_calls[0]
            .output
            .as_ref()
            .expect("output")
            .content;
        assert!(old.starts_with(TOOL_OUTPUT_OMITTED_PREFIX));
    }

    #[test]
    fn budget_prioritizes_newer_rounds_over_older_turns_preserving_call_order() {
        // Turn 1 alone exceeds total_bytes (1024 B), followed by Turn 2 with 3 parallel calls.
        let mut msgs = vec![
            assistant_msg_with_outputs(vec![
                format!("turn1-call0:{}", "a".repeat(2048)),
                format!("turn1-call1:{}", "b".repeat(2048)),
            ]),
            assistant_msg_with_outputs(vec![
                format!("turn2-call0:{}", "c".repeat(2048)),
                format!("turn2-call1:{}", "d".repeat(2048)),
                format!("turn2-call2:{}", "e".repeat(2048)),
            ]),
        ];
        let budget = ToolOutputBudget::new(512, 1024);
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert_eq!(report.outputs_seen, 5);
        assert_eq!(report.outputs_truncated, 2);
        assert_eq!(report.outputs_omitted, 3);
        assert!(report.kept_bytes <= budget.total_bytes);

        // Within the newest message, forward call order is preserved: call 0 and call 1 are kept,
        // call 2 is omitted once total_bytes is exhausted.
        let t2_c0 = &msgs[1].tool_calls[0]
            .output
            .as_ref()
            .expect("output")
            .content;
        let t2_c1 = &msgs[1].tool_calls[1]
            .output
            .as_ref()
            .expect("output")
            .content;
        let t2_c2 = &msgs[1].tool_calls[2]
            .output
            .as_ref()
            .expect("output")
            .content;
        assert!(t2_c0.starts_with("turn2-call0:"));
        assert!(t2_c0.len() <= budget.per_call_bytes);
        assert!(t2_c1.starts_with("turn2-call1:"));
        assert!(t2_c1.len() <= budget.per_call_bytes);
        assert!(t2_c2.starts_with(TOOL_OUTPUT_OMITTED_PREFIX));

        // All tool outputs from Turn 1 are omitted so Turn 2 is never starved.
        for tc in &msgs[0].tool_calls {
            let out = tc.output.as_ref().expect("output");
            assert!(out.content.starts_with(TOOL_OUTPUT_OMITTED_PREFIX));
            assert!(out.structured_content.is_none());
        }
    }

    #[test]
    fn budget_does_not_poison_when_real_output_starts_with_omitted_prefix() {
        let sentinel_like = format!("{TOOL_OUTPUT_OMITTED_PREFIX}literal line from output.rs]");
        let follow_up = "real subsequent tool output that must be preserved".to_owned();
        let mut msgs = vec![
            assistant_msg_with_outputs(vec![follow_up.clone()]),
            assistant_msg_with_outputs(vec![sentinel_like.clone(), follow_up.clone()]),
        ];
        let budget = ToolOutputBudget::new(512, 2048);
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert_eq!(report.outputs_seen, 3);
        assert_eq!(report.outputs_truncated, 0);
        assert_eq!(report.outputs_omitted, 0);
        assert_eq!(
            msgs[1].tool_calls[0]
                .output
                .as_ref()
                .expect("output")
                .content,
            sentinel_like
        );
        assert_eq!(
            msgs[1].tool_calls[1]
                .output
                .as_ref()
                .expect("output")
                .content,
            follow_up
        );
        assert_eq!(
            msgs[0].tool_calls[0]
                .output
                .as_ref()
                .expect("output")
                .content,
            follow_up
        );
    }

    /// Runs a tool loop that appends one round of `round_bytes` per request and
    /// returns the rounds whose request rewrote something sent in the previous one.
    fn rounds_that_rewrite_history(
        budget: ToolOutputBudget,
        rounds: usize,
        round_bytes: usize,
    ) -> Vec<usize> {
        let mut history: Vec<Message> = Vec::new();
        let mut previous_request = String::new();
        let mut rewrites = Vec::new();
        for round in 0..rounds {
            history.push(assistant_msg_with_outputs(vec!["x".repeat(round_bytes)]));
            let mut request = history.clone();
            let report = apply_tool_output_budget(&mut request, budget);
            assert!(report.kept_bytes <= budget.total_bytes);
            let newest = request[round].tool_calls[0].output.as_ref();
            assert_eq!(newest.expect("output").content.len(), round_bytes);

            let before_newest = serde_json::to_string(&request[..round]).expect("serialize");
            if round > 0 && before_newest != previous_request {
                rewrites.push(round);
            }
            previous_request = serde_json::to_string(&request).expect("serialize");
        }
        rewrites
    }

    #[test]
    fn budget_keeps_request_prefix_stable_across_tool_rounds() {
        const ROUND_BYTES: usize = 30 * 1024;
        let rewrites = |budget| rounds_that_rewrite_history(budget, 10, ROUND_BYTES);

        // 10 x 30 KiB overflows the budget of 200k-token and larger windows once.
        for window in [200_000, 1_000_000] {
            let budget = ToolOutputBudget::for_context_window(Some(window));
            assert_eq!(rewrites(budget), vec![6]);
        }

        // The 128 KiB default holds only four such rounds, so ten need two shrinks.
        assert_eq!(rewrites(ToolOutputBudget::default()), vec![4, 7]);
    }

    fn output_text(msg: &Message, call: usize) -> &str {
        &msg.tool_calls[call]
            .output
            .as_ref()
            .expect("output")
            .content
    }

    #[test]
    fn tiny_result_shortens_a_budget_filling_round_instead_of_evicting_it() {
        // Three 60 KB files read in parallel fill the budget of a 128k-token window.
        let budget = ToolOutputBudget::for_context_window(Some(128_000));
        let mut msgs = vec![
            assistant_msg_with_outputs(vec!["f".repeat(60_000); 3]),
            assistant_msg_with_outputs(vec!["twenty bytes of text".to_owned()]),
        ];
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert_eq!(report.outputs_omitted, 0);
        assert!(report.kept_bytes <= budget.total_bytes);
        assert_eq!(output_text(&msgs[1], 0), "twenty bytes of text");
        for call in 0..3 {
            let text = output_text(&msgs[0], call);
            assert!(text.starts_with("ffff"));
            assert_eq!(text.matches("[truncated:").count(), 1);
            assert!(
                text.len() > budget.per_call_bytes * 4 / 5,
                "file {call} was cut to {} bytes",
                text.len()
            );
        }
    }

    #[test]
    fn largest_outputs_are_shortened_first_and_smaller_ones_stay_whole() {
        let budget = ToolOutputBudget::new(8_000, 16_000);
        let small = "s".repeat(1_500);
        let mut msgs = vec![
            assistant_msg_with_outputs(vec![small.clone()]),
            assistant_msg_with_outputs(vec!["a".repeat(8_000), "b".repeat(6_000)]),
            assistant_msg_with_outputs(vec![small.clone()]),
        ];
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert_eq!((report.outputs_truncated, report.outputs_omitted), (2, 0));
        assert_eq!(output_text(&msgs[0], 0), small);
        assert_eq!(output_text(&msgs[2], 0), small);
        // 14,500 bytes are left for older rounds, less three rounds of headroom.
        let (a, b) = (output_text(&msgs[1], 0), output_text(&msgs[1], 1));
        assert_eq!((a.len(), b.len()), (4_250, 4_250));
    }

    #[test]
    fn outputs_are_omitted_oldest_first_when_too_many_to_shorten() {
        let budget = ToolOutputBudget::new(1_000, 8_000);
        let mut msgs: Vec<Message> = (0..200)
            .map(|_| assistant_msg_with_outputs(vec!["x".repeat(900)]))
            .collect();
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert!(report.kept_bytes <= budget.total_bytes);
        let omitted: Vec<bool> = msgs
            .iter()
            .map(|m| output_text(m, 0).starts_with(TOOL_OUTPUT_OMITTED_PREFIX))
            .collect();
        assert!(omitted[0]);
        assert!(omitted.is_sorted_by(|older, newer| older >= newer));
        for msg in msgs.iter().filter(|m| output_text(m, 0).starts_with('x')) {
            assert!(output_text(msg, 0).len() >= MIN_SHORTENED_OUTPUT_BYTES);
        }
    }

    #[test]
    fn budget_decisions_match_between_live_rounds_and_persisted_turn() {
        let budget = ToolOutputBudget::new(512, 2048);
        let mut live: Vec<Message> = (0..12)
            .map(|i| assistant_msg_with_outputs(vec![format!("{i}").repeat(700); 1 + i % 2]))
            .collect();
        let mut persisted = assistant_msg_with_outputs(Vec::new());
        for (round, msg) in live.iter().enumerate() {
            for tc in &msg.tool_calls {
                let mut tc = tc.clone();
                tc.round_index = u32::try_from(round).ok();
                persisted.tool_calls.push(tc);
            }
        }
        let mut persisted = vec![persisted];

        let live_report = apply_tool_output_budget(&mut live, budget);
        let persisted_report = apply_tool_output_budget(&mut persisted, budget);

        assert!(live_report.outputs_omitted > 0);
        assert_eq!(live_report, persisted_report);
        let contents = |messages: &[Message]| -> Vec<String> {
            messages
                .iter()
                .flat_map(|m| &m.tool_calls)
                .map(|tc| tc.output.as_ref().expect("output").content.clone())
                .collect()
        };
        assert_eq!(contents(&live), contents(&persisted));
    }

    fn tool_row(text: impl Into<String>) -> Message {
        Message::tool(ConversationId::new(), None, text)
    }

    /// Bytes that the imported rows add to a request, without the omission notice.
    fn sent_row_bytes(messages: &mut [Message]) -> usize {
        messages
            .iter_mut()
            .filter(|m| m.role == Role::Tool && !m.content.is_empty())
            .filter(|m| !m.content.starts_with(TOOL_OUTPUT_OMITTED_PREFIX))
            .map(|m| OutputSource::Imported(&mut m.content).sent_bytes())
            .sum()
    }

    #[test]
    fn oversized_imported_row_is_shortened_like_a_native_output() {
        // A 40 KB row on a model with an 8,192-token window.
        let budget = ToolOutputBudget::for_context_window(Some(8_192));
        let mut msgs = vec![tool_row("é".repeat(20_000))];
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert_eq!((report.outputs_seen, report.outputs_truncated), (1, 1));
        assert!(msgs[0].content.starts_with('é'));
        assert!(msgs[0].content.contains("[truncated: tool output exceeded"));
        assert!(sent_row_bytes(&mut msgs) <= budget.per_call_bytes);
        assert!(msgs[0].content.len() > budget.per_call_bytes / 2);
    }

    #[test]
    fn imported_rows_and_native_outputs_share_one_budget() {
        let budget = ToolOutputBudget::for_context_window(Some(8_192));
        let mut msgs = vec![
            tool_row("i".repeat(40_000)),
            tool_row("j".repeat(40_000)),
            assistant_msg_with_outputs(vec!["n".repeat(40_000); 2]),
            tool_row("k".repeat(40_000)),
        ];
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert_eq!(report.outputs_seen, 5);
        let native: usize = (0..2).map(|call| output_text(&msgs[2], call).len()).sum();
        let sent = sent_row_bytes(&mut msgs) + native;
        assert_eq!(sent, report.kept_bytes);
        assert!(sent <= budget.total_bytes, "{sent}");
        assert!(msgs[3].content.starts_with('k'));
    }

    #[test]
    fn escaping_and_framing_of_imported_rows_count_against_the_budget() {
        let budget = ToolOutputBudget::new(4_000, 8_000);
        for text in ["<&>".repeat(3_000), "ok".to_owned()] {
            let mut msgs = vec![tool_row(text); 500];
            let report = apply_tool_output_budget(&mut msgs, budget);
            assert!(report.outputs_omitted > 0);
            assert_eq!(sent_row_bytes(&mut msgs), report.kept_bytes);
            assert!(report.kept_bytes <= budget.total_bytes);
        }
    }

    #[test]
    fn omitted_imported_rows_share_one_notice() {
        let budget = ToolOutputBudget::for_context_window(Some(8_192));
        let mut msgs: Vec<Message> = (0..300)
            .flat_map(|_| {
                [
                    tool_row("x".repeat(5_000)),
                    assistant_msg_with_outputs(Vec::new()),
                ]
            })
            .collect();
        let report = apply_tool_output_budget(&mut msgs, budget);

        assert!(report.outputs_omitted > 250);
        assert!(report.outputs_omitted < report.outputs_seen);
        assert!(msgs[0].content.starts_with(&format!(
            "{TOOL_OUTPUT_OMITTED_PREFIX}{} imported tool output(s)",
            report.outputs_omitted
        )));
        let cleared = msgs
            .iter()
            .filter(|m| m.role == Role::Tool && m.content.is_empty())
            .count();
        assert_eq!(cleared, report.outputs_omitted - 1);
        // The newest row is never starved by the older ones.
        assert!(msgs[598].content.starts_with('x'));
    }

    #[test]
    fn imported_rows_keep_the_request_prefix_stable_across_tool_rounds() {
        let budget = ToolOutputBudget::for_context_window(Some(128_000));
        let mut history = vec![tool_row("i".repeat(120_000)); 5];
        let mut previous = String::new();
        let mut rewrites = 0;
        for round in 0..8 {
            history.push(assistant_msg_with_outputs(vec!["n".repeat(1_000)]));
            let mut request = history.clone();
            apply_tool_output_budget(&mut request, budget);
            let before_newest =
                serde_json::to_string(&request[..request.len() - 1]).expect("serialize");
            rewrites += usize::from(round > 0 && before_newest != previous);
            previous = serde_json::to_string(&request).expect("serialize");
        }
        assert_eq!(rewrites, 0);
    }

    #[test]
    fn tiny_and_zero_budgets_never_panic() {
        for total in [0usize, 1, 5, 32, 80, 120] {
            let mut msgs = vec![assistant_msg_with_outputs(vec![
                "🔥".repeat(100),
                "é".repeat(100),
            ])];
            let report = apply_tool_output_budget(&mut msgs, ToolOutputBudget::new(total, total));
            assert!(report.kept_bytes <= total);
            for tc in &msgs[0].tool_calls {
                let text = &tc.output.as_ref().expect("output").content;
                assert!(!text.is_empty());
            }
        }
    }
}
