//! Gate 10: the shareable HTML export of a long chat.

use std::time::Instant;

use shale_core::{
    Conversation, ConversationTree, HtmlExportOptions, Message, MessageStatus, ProviderKind,
};
use shale_store::export_conversation_html;

use crate::budgets::{GateMeasurement, GateStatus};
use crate::runner::CiRunConfig;
use crate::stats::SummaryStats;

/// Measured exports of the whole chat, after one that is not measured.
const RUNS: usize = if cfg!(debug_assertions) { 3 } else { 15 };
/// Measured exports of a chat that is twice as long.
const LONGER_RUNS: usize = if cfg!(debug_assertions) { 2 } else { 5 };

/// Measures the export with every option on, and checks that a chat of twice the length
/// does not take much more than twice as long. The second check finds work that grows with the
/// square of the length, also on a slow computer where the time alone says little.
#[must_use]
pub fn bench_html_export(config: &CiRunConfig) -> GateMeasurement {
    let messages = config.html_export_messages;
    let limit = config.budgets.html_export_1k_p50_ms;
    let growth_limit = config.budgets.html_export_growth_max;
    let goal = config.desktop_budgets.html_export_1k_p50_ms;
    let chat = build_chat(messages);
    let longer_chat = build_chat(2 * messages);

    let _ = export_times_ms(&chat, 1);
    let mut stats = SummaryStats::from_samples(&export_times_ms(&chat, RUNS));
    // Other programs can only make a run slower, so the fastest runs compare best.
    let growth = |fastest: f64| {
        SummaryStats::from_samples(&export_times_ms(&longer_chat, LONGER_RUNS)).min / fastest
    };
    let mut factor = growth(stats.min);
    if factor > growth_limit || stats.p50 > limit {
        // Once more, because a busy computer can slow down one of the two.
        stats = SummaryStats::from_samples(&export_times_ms(&chat, RUNS));
        factor = growth(stats.min);
    }

    let time_status = GateMeasurement::evaluate_upper_bound(stats.p50, limit);
    let growth_status = GateMeasurement::evaluate_upper_bound(factor, growth_limit);
    GateMeasurement {
        gate_id: "gate10_html_export".to_owned(),
        title: "Shareable HTML Export".to_owned(),
        workload: format!(
            "{messages} messages with lists, code and links, but no tool calls, reasoning or \
             attachments; redaction on"
        ),
        unit: "ms".to_owned(),
        budget_label: format!("p50 < {limit:.0} ms & < {growth_limit:.1}x for twice the messages"),
        budget_limit: limit,
        stats: Some(stats),
        status: if growth_status.is_failure() {
            GateStatus::Fail
        } else {
            time_status
        },
        notes: format!(
            "{}; {} messages take {factor:.2}x as long",
            // The goal is for one length only.
            if messages == 1_000 {
                let verdict = if stats.p50 < goal { "meets" } else { "misses" };
                format!("{verdict} the goal of p50 < {goal:.0} ms for 1000 messages")
            } else {
                format!("the goal of p50 < {goal:.0} ms is for 1000 messages, not for {messages}")
            },
            2 * messages
        ),
    }
}

fn build_chat(messages: usize) -> ConversationTree {
    let conversation = Conversation::new("Long chat");
    let id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let mut parent = None;
    for index in 0..messages {
        let message = if index % 2 == 0 {
            Message::user(
                id,
                parent,
                "How do I read `config.toml` in /Users/jane/app?",
            )
        } else {
            Message::assistant(
                id,
                parent,
                ProviderKind::OpenAi,
                "gpt-4.1",
                "Use **serde**:\n\n- add the crate\n- derive `Deserialize`\n\n```rust\nlet c: Config = toml::from_str(&text)?;\n```\n\nSee https://example.com/docs?page=2.",
                MessageStatus::Complete,
            )
        };
        parent = tree.insert_message(message).ok();
    }
    tree
}

fn export_times_ms(tree: &ConversationTree, runs: usize) -> Vec<f64> {
    let options = HtmlExportOptions {
        all_branches: true,
        tool_calls: true,
        reasoning: true,
        system_prompt: true,
        attachments: true,
        model_and_cost: true,
        redact: true,
    };
    (0..runs)
        .map(|_| {
            let started = Instant::now();
            let export = export_conversation_html(tree, None, &options, &|_| Ok(None));
            let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
            std::hint::black_box(export.html.len());
            elapsed_ms
        })
        .collect()
}
