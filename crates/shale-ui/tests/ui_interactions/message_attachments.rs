use super::helpers::*;
use super::*;
use gpui_kit::SharedString;
use shale_core::{Attachment, AttachmentId, AttachmentKind, encode_base64};

fn attachment(name: &str, kind: AttachmentKind, data: &[u8]) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: name.into(),
        mime_type: if kind == AttachmentKind::Image {
            "image/png".into()
        } else {
            "text/markdown".into()
        },
        kind,
        size_bytes: data.len() as u64,
        path: None,
        data_base64: Some(encode_base64(data)),
        blob_sha256: None,
    }
}

fn png() -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(600, 400, image::Rgba([200, 30, 30, 255]))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("encode PNG");
    bytes.into_inner()
}

/// State with one sent message that has no text, only `attachments`.
fn sent_message_state(attachments: Vec<Attachment>) -> shale_ui::ShaleUiState {
    let mut tree = ConversationTree::new(Conversation::new("Attachments"));
    let conversation_id = tree.conversation().id;
    let mut message = Message::user(conversation_id, None, "");
    message.attachments = attachments;
    tree.insert_message(message).expect("insert message");
    let mut state = shale_ui::ShaleUiState::default();
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    state
}

#[gpui_kit::test]
fn sent_message_shows_attachment_names_thumbnail_and_previews(cx: &mut TestAppContext) {
    let state = sent_message_state(vec![
        attachment("shot.png", AttachmentKind::Image, &png()),
        attachment("notes.md", AttachmentKind::File, b"# Notes\nline two"),
        attachment("broken.png", AttachmentKind::Image, b"no picture"),
    ]);
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        for (index, name) in ["shot.png", "notes.md", "broken.png"].iter().enumerate() {
            let chip = window.find(SharedString::from(format!("msg-att-0-{index}")));
            let label = chip.label().expect("chip has a label").to_owned();
            assert!(label.starts_with(&format!("{name}, ")), "{label}");
            assert!(label.contains(" tok"), "{label}");
            assert_eq!(chip.role(), Some(gpui_kit::Role::Button));
            // Only images have a picture.
            let picture = window.try_find(SharedString::from(format!("msg-att-picture-0-{index}")));
            assert_eq!(picture.is_some(), *name != "notes.md");
            if let Some(picture) = picture {
                assert_eq!(picture.role(), Some(gpui_kit::Role::Image));
                assert!(
                    picture
                        .label()
                        .is_some_and(|label| label.starts_with(&format!("Picture of {name}")))
                );
            }
        }
        assert_eq!(
            view.read(cx).decoded_attachment_picture_count(),
            0,
            "rendering a frame must not decode"
        );
    })
    .unwrap();

    // Each finished decode renders again, which starts the next one.
    for _ in 0..4 {
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| window.render_frame(cx))
            .unwrap();
    }

    let row_height = cx
        .update_window(handle.into(), |_, window, cx| {
            assert_eq!(view.read(cx).decoded_attachment_picture_count(), 1);
            let closed = window.find(("msg-row", 0usize)).bounds().size.height;
            window.click(SharedString::from("msg-att-0-1"), cx);
            window.render_frame(cx);
            let preview = window.find(SharedString::from("msg-att-preview-0"));
            assert_eq!(preview.label(), Some("Preview of notes.md"));
            assert_eq!(preview.role(), Some(gpui_kit::Role::Group));
            closed
        })
        .unwrap();

    cx.update_window(handle.into(), |_, window, cx| {
        window.click(SharedString::from("msg-att-0-0"), cx);
        window.render_frame(cx);
        let preview = window.find(SharedString::from("msg-att-preview-0"));
        assert_eq!(preview.label(), Some("Preview of shot.png"));
        assert!(window.find(("msg-row", 0usize)).bounds().size.height > row_height);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).decoded_attachment_picture_count(), 2);
        window.click(SharedString::from("msg-att-0-0"), cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find(SharedString::from("msg-att-preview-0"))
                .is_none()
        );
        assert_eq!(
            window.find(("msg-row", 0usize)).bounds().size.height,
            row_height
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn composer_image_chip_shows_a_thumbnail_and_a_larger_preview(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.composer_attachments = vec![attachment("shot.png", AttachmentKind::Image, &png())];
    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        assert_eq!(view.read(cx).decoded_attachment_picture_count(), 1);
        assert_eq!(
            window.find("composer-att-0").role(),
            Some(gpui_kit::Role::Button)
        );
        let picture = window.find(SharedString::from("composer-att-picture-0"));
        assert_eq!(picture.role(), Some(gpui_kit::Role::Image));
        assert_eq!(picture.label(), Some("Picture of shot.png"));
        window.click("composer-att-0", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-att-preview").is_some());
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, _, cx| {
        assert_eq!(view.read(cx).decoded_attachment_picture_count(), 2);
    })
    .unwrap();
}
