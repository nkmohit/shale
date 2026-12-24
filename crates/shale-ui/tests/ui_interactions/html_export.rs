use super::helpers::*;
use super::*;
use shale_core::{ExportFormat, HtmlExportOptions, HtmlExportReport, RedactionCounts};

#[gpui_kit::test]
fn html_export_sends_the_chosen_content_and_shows_the_count(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let conversation_id = state.active_conversation_id().unwrap();
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(1440.), px(1600.)));
    let chosen = HtmlExportOptions {
        tool_calls: true,
        ..HtmlExportOptions::default()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("html-export-count").is_none());
        window.click("html-export-tools", cx);
        window.render_frame(cx);
        let report = HtmlExportReport {
            conversation_id,
            options: chosen,
            redactions: RedactionCounts {
                keys: 2,
                ..RedactionCounts::default()
            },
            saved_path: Some("/tmp/chat.html".into()),
        };
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::HtmlExportReported {
                    report: report.clone(),
                },
                window,
                cx,
            );
            // Counting the same export again keeps the saved file.
            view.apply_core_event(
                CoreEvent::HtmlExportReported {
                    report: HtmlExportReport {
                        saved_path: None,
                        ..report.clone()
                    },
                },
                window,
                cx,
            );
            // An older count, for options that are no longer chosen, can end last.
            view.apply_core_event(
                CoreEvent::HtmlExportReported {
                    report: HtmlExportReport {
                        options: HtmlExportOptions::default(),
                        redactions: RedactionCounts::default(),
                        saved_path: None,
                        ..report
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("html-export-count").label(),
            Some("At the last check: 2 keys or tokens. Other private details can remain.")
        );
        window.click("html-export-copy-path-btn", cx);
        // A second export would leave a numbered copy.
        window.double_click("export-html-btn", cx);

        // The count belongs to one choice of content.
        window.click("html-export-redact", cx);
        window.render_frame(cx);
        assert!(window.try_find("html-export-count").is_none());
    })
    .unwrap();
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("/tmp/chat.html".to_owned())
    );

    let commands = commands.lock().unwrap();
    let counted: Vec<_> = commands
        .iter()
        .filter_map(|command| match command {
            AppCommand::CountHtmlExportRedactions { options, .. } => Some(*options),
            _ => None,
        })
        .collect();
    assert_eq!(counted, [chosen], "nothing to count without redaction");
    let exports: Vec<_> = commands
        .iter()
        .filter_map(|command| match command {
            AppCommand::ExportConversation {
                format,
                destination_path,
                overwrite_existing,
                ..
            } => Some((*format, destination_path.as_str(), *overwrite_existing)),
            _ => None,
        })
        .collect();
    assert_eq!(exports, [(ExportFormat::Html(chosen), "", false)]);
}
