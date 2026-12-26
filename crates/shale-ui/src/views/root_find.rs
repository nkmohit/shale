//! Find in chat: open, close, step through the matches and scroll to them.

use gpui_kit::{Context, ListOffset, Pixels, Window, px};
use shale_core::{Message, MessageId};

use crate::state::{InChatFindField, InChatFindMatch};

use super::ShaleRootView;

impl ShaleRootView {
    /// Opens the floating In-Chat Find bar (`Cmd/Ctrl-F`) and focuses its search input.
    pub fn open_in_chat_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_command_palette(window, cx);
        self.close_quick_ask_state(cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.dialog_overlay_origin = None;
        self.state.notification_history_open = false;
        let was_open = self.state.in_chat_find_open;
        let old_rows = if was_open {
            self.state.in_chat_find_matched_rows.clone()
        } else {
            Vec::new()
        };
        self.state.in_chat_find_open = true;
        self.state.recompute_in_chat_find_matches();
        self.sync_highlighted_in_chat_match();
        let new_rows = self.state.in_chat_find_matched_rows.clone();
        if !was_open || old_rows != new_rows {
            self.remeasure_changed_find_rows(&old_rows, &new_rows, cx);
        }
        self.state.announce_in_chat_find_counter();
        self.scroll_to_current_in_chat_match(cx);
        let find_input = self.ensure_in_chat_find_input(window, cx);
        find_input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Closes the floating In-Chat Find bar and returns keyboard focus to the root view.
    pub fn close_in_chat_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_in_chat_find_state(cx);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Updates In-Chat Find query, recomputes matches, and remeasures only affected rows.
    pub(super) fn apply_in_chat_find_query_change(
        &mut self,
        query: String,
        cx: &mut Context<Self>,
    ) {
        if query == self.state.in_chat_find_query {
            return;
        }
        let old_rows = self.state.in_chat_find_matched_rows.clone();
        let old_matches = self.state.in_chat_find_matches.clone();
        self.state.in_chat_find_query = query;
        self.state.in_chat_find_current = 0;
        self.state.recompute_in_chat_find_matches();
        self.sync_highlighted_in_chat_match();
        if old_matches != self.state.in_chat_find_matches {
            let new_rows = self.state.in_chat_find_matched_rows.clone();
            self.remeasure_changed_find_rows(&old_rows, &new_rows, cx);
        }
        self.state.announce_in_chat_find_counter();
        self.scroll_to_current_in_chat_match(cx);
    }

    /// Closes In-Chat Find state, collapses any reasoning drawers auto-expanded by Find,
    /// and remeasures only the previously highlighted or auto-expanded rows.
    pub(super) fn close_in_chat_find_state(&mut self, cx: &mut Context<Self>) {
        let mut affected_rows = self.state.in_chat_find_matched_rows.clone();
        if !self.state.in_chat_find_auto_expanded_reasoning.is_empty() {
            let auto_expanded: Vec<MessageId> = self
                .state
                .in_chat_find_auto_expanded_reasoning
                .drain()
                .collect();
            for msg_id in &auto_expanded {
                self.state.expanded_reasoning.remove(msg_id);
            }
            for (row_ix, msg) in self.state.active_messages().iter().enumerate() {
                if auto_expanded.contains(&msg.id) {
                    affected_rows.push(row_ix);
                }
            }
        }
        if !self
            .state
            .in_chat_find_auto_expanded_tool_outputs
            .is_empty()
        {
            let auto_expanded: Vec<shale_core::ToolCallId> = self
                .state
                .in_chat_find_auto_expanded_tool_outputs
                .drain()
                .collect();
            for tc_id in &auto_expanded {
                self.state.expanded_tool_outputs.remove(tc_id);
            }
            for (row_ix, msg) in self.state.active_messages().iter().enumerate() {
                if msg
                    .tool_calls
                    .iter()
                    .any(|tc| auto_expanded.contains(&tc.id))
                {
                    affected_rows.push(row_ix);
                }
            }
        }
        affected_rows.sort_unstable();
        affected_rows.dedup();
        self.state.in_chat_find_open = false;
        self.state.highlighted_message_id = None;
        self.remeasure_changed_find_rows(&affected_rows, &[], cx);
    }

    /// Remeasures only the union of `old_rows` and `new_rows` (both sorted and deduplicated),
    /// coalescing adjacent row indices into contiguous `remeasure_items` ranges.
    fn remeasure_changed_find_rows(
        &mut self,
        old_rows: &[usize],
        new_rows: &[usize],
        cx: &mut Context<Self>,
    ) {
        if old_rows.is_empty() && new_rows.is_empty() {
            return;
        }
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
        let mut push_row = |row: usize| {
            if let Some(last) = ranges.last_mut()
                && last.end == row
            {
                last.end = row + 1;
            } else if ranges.last().is_none_or(|last| last.end < row) {
                ranges.push(row..row + 1);
            }
        };
        let (mut i, mut j) = (0usize, 0usize);
        while i < old_rows.len() && j < new_rows.len() {
            match old_rows[i].cmp(&new_rows[j]) {
                std::cmp::Ordering::Less => {
                    push_row(old_rows[i]);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    push_row(new_rows[j]);
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    push_row(old_rows[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        for &row in &old_rows[i..] {
            push_row(row);
        }
        for &row in &new_rows[j..] {
            push_row(row);
        }

        if ranges.is_empty() {
            return;
        }
        self.scroller.update(cx, |s, cx| {
            for range in ranges {
                s.remeasure_items(range, cx);
            }
        });
    }

    /// Advances In-Chat Find to the next occurrence and scrolls `MessageScroller` directly to it.
    pub fn in_chat_find_next(&mut self, cx: &mut Context<Self>) {
        let len = self.state.in_chat_find_matches.len();
        if len == 0 {
            return;
        }
        self.state.in_chat_find_current = (self.state.in_chat_find_current + 1) % len;
        let expanded_changed = self.sync_highlighted_in_chat_match();
        if expanded_changed && let Some(m) = self.state.current_in_chat_find_match() {
            self.scroller
                .update(cx, |s, cx| s.remeasure_items(m.row_ix..m.row_ix + 1, cx));
        }
        self.state.announce_in_chat_find_counter();
        self.scroll_to_current_in_chat_match(cx);
        cx.notify();
    }

    /// Steps In-Chat Find to the previous occurrence and scrolls `MessageScroller` directly to it.
    pub fn in_chat_find_prev(&mut self, cx: &mut Context<Self>) {
        let len = self.state.in_chat_find_matches.len();
        if len == 0 {
            return;
        }
        self.state.in_chat_find_current = (self.state.in_chat_find_current + len - 1) % len;
        let expanded_changed = self.sync_highlighted_in_chat_match();
        if expanded_changed && let Some(m) = self.state.current_in_chat_find_match() {
            self.scroller
                .update(cx, |s, cx| s.remeasure_items(m.row_ix..m.row_ix + 1, cx));
        }
        self.state.announce_in_chat_find_counter();
        self.scroll_to_current_in_chat_match(cx);
        cx.notify();
    }

    /// Syncs `highlighted_message_id` to the active occurrence and expands collapsible
    /// reasoning or tool-output sections when the active occurrence resides inside them.
    /// Returns `true` if a collapsed section was newly expanded.
    fn sync_highlighted_in_chat_match(&mut self) -> bool {
        let current = self.state.current_in_chat_find_match();
        self.state.highlighted_message_id = current.map(|m| m.message_id);
        if let Some(m) = current {
            match m.field {
                InChatFindField::Reasoning
                    if self.state.expanded_reasoning.insert(m.message_id) =>
                {
                    self.state
                        .in_chat_find_auto_expanded_reasoning
                        .insert(m.message_id);
                    return true;
                }
                InChatFindField::ToolOutput(tc_id)
                    if self.state.expanded_tool_outputs.insert(tc_id) =>
                {
                    self.state
                        .in_chat_find_auto_expanded_tool_outputs
                        .insert(tc_id);
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    fn scroll_to_current_in_chat_match(&mut self, cx: &mut Context<Self>) {
        let Some(m) = self.state.current_in_chat_find_match() else {
            return;
        };
        let offset_in_item = self
            .state
            .active_messages()
            .get(m.row_ix)
            .map(|msg| estimate_in_chat_match_offset_px(msg, m))
            .unwrap_or_else(|| px(0.));
        self.scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                ListOffset {
                    item_ix: m.row_ix,
                    offset_in_item,
                },
                cx,
            );
        });
    }
}

/// Estimates the vertical pixel offset within a rendered message row for an
/// In-Chat Find occurrence so long messages scroll down to the matching line.
///
/// Leaves a small top-margin lead-in (`64px`) so the matching line stays clear
/// of the floating In-Chat Find bar.
pub(crate) fn estimate_in_chat_match_offset_px(msg: &Message, m: InChatFindMatch) -> Pixels {
    const LINE_HEIGHT_PX: f32 = 20.0;
    const APPROX_CHARS_PER_LINE: usize = 88;
    const TOP_LEAD_IN_PX: f32 = 64.0;

    let text = match m.field {
        InChatFindField::Reasoning => msg.reasoning.as_deref().unwrap_or(""),
        InChatFindField::ToolOutput(tc_id) => msg
            .tool_calls
            .iter()
            .find(|tc| tc.id == tc_id)
            .and_then(|tc| tc.output.as_ref())
            .map_or("", |out| out.content.as_str()),
        InChatFindField::ToolName(_) | InChatFindField::ToolArguments(_) => return px(0.),
        InChatFindField::Content => msg.content.as_str(),
    };
    let prefix = text.get(..m.start).unwrap_or("");
    if prefix.is_empty() {
        return px(0.);
    }

    let mut visual_lines: usize = 0;
    for line in prefix.split('\n') {
        let chars = line.chars().count();
        visual_lines = visual_lines.saturating_add(chars.div_ceil(APPROX_CHARS_PER_LINE).max(1));
    }
    // Subtract 1 because `split('\n')` includes the partial line containing `m.start`.
    let lines_before = visual_lines.saturating_sub(1);
    let estimated_px = lines_before as f32 * LINE_HEIGHT_PX;
    if estimated_px <= TOP_LEAD_IN_PX {
        px(0.)
    } else {
        px(estimated_px - TOP_LEAD_IN_PX)
    }
}
