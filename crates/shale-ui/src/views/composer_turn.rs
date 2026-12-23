//! What the next send would cost in tokens, worked out once per render of the root view.
//!
//! The composer and the Inspector both show these numbers. Sharing one [`ComposerTurn`] keeps
//! them equal and avoids copying and counting the draft for each of them.

use gpui_kit::SharedString;
use gpui_kit::component::input::Rope;
use shale_core::ContextWindowBudget;

use crate::state::{ShaleUiState, estimate_tokens};

/// Snapshot of the composer draft and its token estimates for the current render.
#[derive(Debug)]
pub(crate) struct ComposerTurn {
    /// The draft text. Kept between renders, so it is copied out of the input only on an edit.
    pub(crate) draft: SharedString,
    /// Tokens of the draft as the composer's own label counts them.
    draft_label_tokens: usize,
    /// Tokens of the draft as the context budget counts them.
    draft_budget_tokens: usize,
    /// Draft plus staged attachments, as shown in the composer's `~N tok` label.
    pub(crate) token_estimate: usize,
    /// Context window use if the draft were sent now.
    pub(crate) budget: ContextWindowBudget,
    draft_scans: u64,
}

impl Default for ComposerTurn {
    fn default() -> Self {
        Self {
            draft: SharedString::default(),
            draft_label_tokens: 0,
            draft_budget_tokens: 0,
            token_estimate: 0,
            budget: ContextWindowBudget::from_counts(0, 0),
            draft_scans: 0,
        }
    }
}

impl ComposerTurn {
    /// Brings the snapshot up to date with the composer `text` and `state`.
    pub(crate) fn sync(&mut self, text: &Rope, state: &ShaleUiState) {
        // Compares the text itself, so the counts can never belong to an older draft.
        if !rope_equals(text, &self.draft) {
            self.draft = SharedString::from(text.to_string());
            self.draft_label_tokens = estimate_tokens(&self.draft);
            self.draft_budget_tokens = shale_core::estimate_tokens(&self.draft);
            self.draft_scans = self.draft_scans.saturating_add(1);
        }
        self.token_estimate = self
            .draft_label_tokens
            .saturating_add(state.composer_attachment_tokens());
        self.budget = state
            .next_turn_context_budget_for_tokens(self.draft.is_empty(), self.draft_budget_tokens);
    }

    /// Number of times the draft was copied and counted.
    #[cfg(test)]
    pub(crate) fn draft_scans(&self) -> u64 {
        self.draft_scans
    }
}

/// Compares `rope` with `text` without allocating.
fn rope_equals(rope: &Rope, text: &str) -> bool {
    if rope.len() != text.len() {
        return false;
    }
    let mut rest = text.as_bytes();
    rope.chunks().all(|chunk| {
        rest.strip_prefix(chunk.as_bytes())
            .map(|tail| rest = tail)
            .is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rope_equality_covers_every_chunk() {
        let text = "héllo wörld\n".repeat(2_000);
        let rope = Rope::from(text.as_str());
        assert!(rope.chunks().count() > 1);
        assert!(rope_equals(&rope, &text));

        // Same length, different last character.
        let mut changed = text.clone();
        changed.pop();
        changed.push(' ');
        assert!(!rope_equals(&rope, &changed));
        assert!(!rope_equals(&rope, ""));
        assert!(rope_equals(&Rope::from(""), ""));
    }

    #[test]
    fn draft_is_counted_only_when_its_text_changes() {
        let state = ShaleUiState::default();
        let mut turn = ComposerTurn::default();
        for _frame in 0..10 {
            turn.sync(&Rope::from("first draft"), &state);
        }
        assert_eq!(turn.draft_scans(), 1);
        assert_eq!(
            turn.token_estimate,
            state.composer_token_estimate("first draft")
        );
        assert_eq!(turn.budget, state.next_turn_context_budget("first draft"));

        // Same length, different text.
        turn.sync(&Rope::from("f,i,r,s,t,."), &state);
        assert_eq!(turn.draft_scans(), 2);
        assert_eq!(turn.budget, state.next_turn_context_budget("f,i,r,s,t,."));

        turn.sync(&Rope::from(""), &state);
        assert_eq!(turn.budget, state.next_turn_context_budget(""));
        assert_eq!(turn.token_estimate, 0);
    }
}
