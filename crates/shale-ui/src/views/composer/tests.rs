use std::cell::RefCell;

use gpui_kit::px;

use shale_core::{Attachment, AttachmentId, AttachmentKind};

use super::attachment_preview::{ComposerAttachmentPreviewCache, cached_attachment_preview_body};
use super::{
    ComposerFit, ComposerSizes, composer_model_pill_width, composer_preset_pill_max_width,
};

#[test]
fn composer_fit_gives_the_field_the_rows_that_are_left() {
    let sizes = ComposerSizes {
        column: px(566.),
        max_share: 0.75,
        solid: px(165.),
        extras_min: px(46.),
        field_padding: px(44.),
        field_line: px(35.),
        ..ComposerSizes::default()
    };
    // 424.5 - 165 - 46 - 44 = 169.5, which is less than five rows of 35.
    assert_eq!(
        sizes.fit(),
        ComposerFit {
            field_rows: 4,
            ..ComposerFit::default()
        }
    );
    let roomy = ComposerSizes {
        column: px(1_000.),
        ..sizes
    };
    assert_eq!(roomy.fit(), ComposerFit::default());
    // Fixed parts that need more than the share raise the limit, but never past the column.
    let crowded = ComposerSizes {
        solid: px(400.),
        ..sizes
    };
    assert_eq!(
        crowded.fit(),
        ComposerFit {
            field_rows: 1,
            raised_max_height: Some(px(525.)),
            keeps_chips: true,
        }
    );
    let overfull = ComposerSizes {
        solid: px(600.),
        ..sizes
    };
    assert_eq!(overfull.fit().raised_max_height, Some(px(566.)));
    assert_eq!(overfull.fit().field_rows, 1);
    assert!(!overfull.fit().keeps_chips);
}

#[test]
fn composer_model_pill_width_steps_monotonically_with_center_width() {
    let ultra = composer_model_pill_width(480.0);
    let compact = composer_model_pill_width(600.0);
    let standard = composer_model_pill_width(760.0);

    assert!(ultra < compact);
    assert!(compact < standard);
    assert!(ultra >= 120.0);
    assert!(standard <= 220.0);
}

#[test]
fn composer_preset_pill_max_width_is_bounded() {
    let ultra = composer_preset_pill_max_width(480.0);
    let standard = composer_preset_pill_max_width(760.0);

    assert!(ultra < standard);
    assert!(ultra >= 72.0);
    assert!(standard <= 140.0);
}

fn make_text_attachment(id: AttachmentId, name: &str, text: &str) -> Attachment {
    Attachment {
        id,
        name: name.to_owned(),
        mime_type: "text/plain".to_owned(),
        kind: AttachmentKind::TextSnippet,
        size_bytes: text.len() as u64,
        path: None,
        data_base64: Some(shale_core::encode_base64(text.as_bytes())),
        blob_sha256: None,
    }
}

#[test]
fn attachment_preview_cache_hits_on_repeated_renders_including_large_payloads() {
    let cache = RefCell::new(ComposerAttachmentPreviewCache::default());
    // Multi-megabyte text attachment (>2 MiB raw, >2.6 MiB base64).
    let mut big_text = String::from("line 1\nline 2\nline 3\nline 4\nline 5\n");
    big_text.push_str(&"payload line for stress test\n".repeat(80_000));
    let att = make_text_attachment(AttachmentId::new(), "huge.log", &big_text);

    let first = cached_attachment_preview_body(&cache, &att);
    let second = cached_attachment_preview_body(&cache, &att);
    let third = cached_attachment_preview_body(&cache, &att);

    assert_eq!(first.as_ref(), "line 1\nline 2\nline 3\nline 4");
    // Identical Arc<str> pointer proves O(1) reuse without re-decoding base64.
    assert_eq!(first.as_ptr(), second.as_ptr());
    assert_eq!(first.as_ptr(), third.as_ptr());
    assert_eq!(cache.borrow().computations(), 1);
    assert_eq!(cache.borrow().len(), 1);
}

#[test]
fn attachment_preview_cache_truncates_over_280_chars_and_invalidates_on_change() {
    let cache = RefCell::new(ComposerAttachmentPreviewCache::default());
    let id = AttachmentId::new();
    let long_line = "a".repeat(320);
    let mut att = make_text_attachment(id, "long.txt", &long_line);

    let first = cached_attachment_preview_body(&cache, &att);
    assert_eq!(first.chars().count(), 280);
    assert!(first.ends_with('…'));
    assert_eq!(cache.borrow().computations(), 1);

    // Mutating attachment payload with the same id invalidates and recomputes.
    let updated_text = "updated first line\nsecond line";
    att.data_base64 = Some(shale_core::encode_base64(updated_text.as_bytes()));
    att.size_bytes = updated_text.len() as u64;
    let second = cached_attachment_preview_body(&cache, &att);
    assert_eq!(second.as_ref(), updated_text);
    assert_ne!(first.as_ptr(), second.as_ptr());
    assert_eq!(cache.borrow().computations(), 2);
    assert_eq!(cache.borrow().len(), 1);

    // Explicit removal evicts the cached entry so a subsequent lookup recomputes.
    cache.borrow_mut().remove(id);
    assert_eq!(cache.borrow().len(), 0);
    let third = cached_attachment_preview_body(&cache, &att);
    assert_eq!(third.as_ref(), updated_text);
    assert_eq!(cache.borrow().computations(), 3);
}

#[test]
fn attachment_preview_cache_handles_images_invalid_base64_and_enforces_cap() {
    let cache = RefCell::new(ComposerAttachmentPreviewCache::default());

    let image = Attachment {
        id: AttachmentId::new(),
        name: "shot.png".to_owned(),
        mime_type: "image/png".to_owned(),
        kind: AttachmentKind::Image,
        size_bytes: 2048,
        path: None,
        data_base64: None,
        blob_sha256: None,
    };
    let img_a = cached_attachment_preview_body(&cache, &image);
    let img_b = cached_attachment_preview_body(&cache, &image);
    assert!(img_a.starts_with("Image attachment (image/png)"));
    assert_eq!(img_a, img_b);
    assert_eq!(cache.borrow().computations(), 1);

    let invalid = Attachment {
        id: AttachmentId::new(),
        name: "broken.bin".to_owned(),
        mime_type: "application/octet-stream".to_owned(),
        kind: AttachmentKind::File,
        size_bytes: 512,
        path: None,
        data_base64: Some("!!!not-valid-base64!!!".to_owned()),
        blob_sha256: None,
    };
    let fallback_a = cached_attachment_preview_body(&cache, &invalid);
    let fallback_b = cached_attachment_preview_body(&cache, &invalid);
    assert_eq!(fallback_a.as_ref(), "broken.bin (512 B)");
    assert_eq!(fallback_a, fallback_b);
    assert_eq!(cache.borrow().computations(), 2);

    for i in 0..(ComposerAttachmentPreviewCache::CAP + 12) {
        let att = make_text_attachment(
            AttachmentId::new(),
            &format!("file-{i}.txt"),
            &format!("content {i}"),
        );
        let _ = cached_attachment_preview_body(&cache, &att);
    }
    assert_eq!(cache.borrow().len(), ComposerAttachmentPreviewCache::CAP);

    cache.borrow_mut().clear();
    assert_eq!(cache.borrow().len(), 0);
}

#[test]
fn attachment_preview_cache_formats_pdf_without_dumping_raw_header() {
    let cache = RefCell::new(ComposerAttachmentPreviewCache::default());
    let pdf_bytes = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
    let pdf = Attachment {
        id: AttachmentId::new(),
        name: "paper.pdf".to_owned(),
        mime_type: shale_core::PDF_MIME_TYPE.to_owned(),
        kind: AttachmentKind::File,
        size_bytes: pdf_bytes.len() as u64,
        path: None,
        data_base64: Some(shale_core::encode_base64(pdf_bytes)),
        blob_sha256: None,
    };
    let body = cached_attachment_preview_body(&cache, &pdf);
    assert!(body.starts_with("PDF document (application/pdf)"));
    assert!(!body.contains("%PDF-"));
}
