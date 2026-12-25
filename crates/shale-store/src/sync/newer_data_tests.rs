//! Data that Shale got after sync was designed: sources of replies, folder instructions,
//! the "stays local" mark, and preferences that are repaired instead of rejected.

use shale_core::{
    AppPreferences, Attachment, AttachmentId, AttachmentKind, Folder, KnowledgeCitation,
    MCP_ATTACHMENT_PATH, Message, MessageStatus, ModelParams, TextOrigin,
    origins_that_suspend_grants,
};

use super::tests::{Rig, assert_converged, chat, reply, settle, sync};
use super::*;

#[test]
fn sources_of_a_reply_stay_on_the_device() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (_, prompt) = chat(&a, "Sources");
    let mut answer = reply(&a, &prompt, "answer [1]");
    answer.citations = vec![KnowledgeCitation {
        citation_index: 1,
        folder_id: "planted-folder-id".into(),
        folder_name: "planted folder name".into(),
        relative_path: "planted/path.md".into(),
        start_line: 1,
        end_line: 2,
        excerpt: "planted excerpt".into(),
        score: 1.0,
        url: Some("https://example.com/planted?token=planted".into()),
        ..KnowledgeCitation::default()
    }];
    a.update_message(&answer).unwrap();
    settle(&[&a, &b]);
    assert!(rig.decrypted_log(&a).contains("answer [1]"));
    assert!(!rig.decrypted_log(&a).contains("planted"));

    // An edit elsewhere does not take them away here.
    let mut edited = b.get_message(answer.id).unwrap();
    assert!(edited.citations.is_empty());
    edited.content.push_str(", edited");
    b.update_message(&edited).unwrap();
    assert_converged(&[&a, &b]);
    let here = a.get_message(answer.id).unwrap();
    assert_eq!(here.content, "answer [1], edited");
    assert_eq!(here.citations, answer.citations);
}

fn attachment(name: &str, path: Option<&str>) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: name.into(),
        mime_type: "text/plain".into(),
        kind: AttachmentKind::File,
        size_bytes: 2,
        path: path.map(str::to_owned),
        data_base64: Some("aGk=".into()),
        blob_sha256: None,
    }
}

/// Without the origin, a tool with "Always allow" runs without a question next to a page.
#[test]
fn attachments_from_outside_suspend_grants_on_the_other_device_too() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, _) = chat(&a, "Pages");
    let origins = |store: &Store, id| -> Vec<TextOrigin> {
        let message = store.get_message(id).unwrap();
        message.attachments.iter().map(Attachment::origin).collect()
    };
    let mut message = Message::user(conversation.id, None, "read these");
    message.attachments = vec![
        attachment("example.com/page", Some("https://example.com/page")),
        attachment("server: notes", Some(MCP_ATTACHMENT_PATH)),
        attachment("mine.txt", Some("/home/me/mine.txt")),
    ];
    a.insert_message(&message).unwrap();
    assert_converged(&[&a, &b]);
    let expected = [
        TextOrigin::WebPage,
        TextOrigin::McpResource,
        TextOrigin::File,
    ];
    assert_eq!(origins(&b, message.id), expected);

    // An edit there does not change it on either device.
    b.update_message_content(message.id, "edited", None)
        .unwrap();
    assert_converged(&[&a, &b]);
    for store in [&a, &b] {
        assert_eq!(store.get_message(message.id).unwrap().content, "edited");
        assert_eq!(origins(store, message.id), expected);
    }
}

/// A newer version can mark sources that this one does not know.
#[test]
fn an_unknown_or_missing_origin_of_an_attachment_counts_as_outside() {
    let rig = Rig::new();
    let store = rig.device("a");
    let (conversation, _) = chat(&store, "Newer");
    let receive = |message: &Message| {
        let key = records::RecordKey::new(records::RecordKind::Message, message.id.to_string());
        let payload = serde_json::to_value(message).unwrap();
        store
            .with_conn(|conn| records::write_local(conn, &key, &payload))
            .unwrap();
        store.get_message(message.id).unwrap()
    };
    let mut message = Message::user(conversation.id, None, "read this");
    message.attachments = vec![attachment("mine.txt", None)];
    assert!(origins_that_suspend_grants(&[receive(&message)]).is_empty());

    message.id = shale_core::MessageId::new();
    message.attachments = vec![attachment("text", Some("newer-source:"))];
    let received = receive(&message);
    assert_eq!(
        origins_that_suspend_grants(&[received]),
        [TextOrigin::Other]
    );

    // What is known here stays if the other device lost it.
    message.id = shale_core::MessageId::new();
    message.attachments = vec![attachment("example.com", Some("https://example.com"))];
    receive(&message);
    message.attachments[0].path = None;
    let received = receive(&message);
    assert_eq!(received.attachments[0].origin(), TextOrigin::WebPage);
}

#[test]
fn a_synced_chat_uses_the_instructions_of_its_folder() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let mut folder = Folder::new("Work", 0);
    folder.instructions = Some("Answer briefly.".into());
    a.create_folder(&folder).unwrap();
    let (conversation, _) = chat(&a, "Notes");
    a.move_conversation_to_folder(conversation.id, Some(folder.id))
        .unwrap();
    assert_converged(&[&a, &b]);

    assert_eq!(a.list_folders().unwrap(), b.list_folders().unwrap());
    let (here, there) = (
        a.get_conversation(conversation.id).unwrap(),
        b.get_conversation(conversation.id).unwrap(),
    );
    assert!(there.active_folder_context().is_some());
    assert_eq!(here.folder_context, there.folder_context);
}

#[test]
fn a_chat_that_must_stay_local_stays_local_on_the_other_device() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, _) = chat(&a, "Private");
    let params = ModelParams {
        local_only: true,
        temperature: Some(0.25),
        ..ModelParams::default()
    };
    a.with_conn(|c| {
        c.execute(
            "UPDATE conversations SET params_json = ?1",
            [serde_json::to_string(&params)?],
        )?;
        Ok(())
    })
    .unwrap();
    assert_converged(&[&a, &b]);
    let there = b.get_conversation(conversation.id).unwrap();
    let there = there.model_params.expect("the mark needs parameters");
    assert!(there.local_only);
    // The other parameters are not synced.
    assert_eq!(there.temperature, ModelParams::default().temperature);
    let here = a.get_conversation(conversation.id).unwrap();
    assert_eq!(here.model_params, Some(params));
}

#[test]
fn preferences_that_cannot_be_read_are_neither_sent_nor_replaced() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    for store in [&a, &b] {
        store
            .update_preferences(|stored| {
                stored.monthly_budget_usd = 20.0;
                Ok(())
            })
            .unwrap();
    }
    settle(&[&a, &b]);
    let damaged = {
        let mut stored: serde_json::Value = a
            .get_setting_json(PREFERENCES_SETTING_KEY)
            .unwrap()
            .unwrap();
        stored["monthly_budget_usd"] = "twenty".into();
        stored["ui_font_scale"] = "big".into();
        stored
    };
    a.set_setting_json(PREFERENCES_SETTING_KEY, &damaged)
        .unwrap();
    sync(&a);
    b.update_preferences(|stored| {
        stored.reduced_motion = !stored.reduced_motion;
        Ok(())
    })
    .unwrap();
    settle(&[&a, &b]);

    let stored = |store: &Store| -> serde_json::Value {
        store
            .get_setting_json(PREFERENCES_SETTING_KEY)
            .unwrap()
            .unwrap()
    };
    assert_eq!(stored(&a)["reduced_motion"], stored(&b)["reduced_motion"]);
    assert_eq!(stored(&a)["monthly_budget_usd"], "twenty");
    assert_eq!(stored(&a)["ui_font_scale"], "big");
    assert_eq!(stored(&b)["monthly_budget_usd"], 20.0);

    // Saving replaces them here. That is no choice of the user, so it is not sent either.
    a.update_preferences(|stored| {
        stored.keep_in_tray = !stored.keep_in_tray;
        Ok(())
    })
    .unwrap();
    settle(&[&a, &b]);
    assert_eq!(stored(&b)["monthly_budget_usd"], 20.0);
    let backup: serde_json::Value = a
        .get_setting_json(UNREADABLE_PREFERENCES_BACKUP_KEY)
        .unwrap()
        .unwrap();
    assert_eq!(backup["monthly_budget_usd"], "twenty");
    assert!(
        AppPreferences::decode_stored(&stored(&a).to_string())
            .unreadable_fields
            .is_empty()
    );
}

#[test]
fn a_message_deleted_here_is_not_brought_back_by_an_edit_elsewhere() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (_, prompt) = chat(&a, "Deleted reply");
    let mut answer = reply(&a, &prompt, "answer");
    settle(&[&a, &b]);
    a.with_conn(|c| {
        c.execute(
            "DELETE FROM messages WHERE id = ?1",
            [answer.id.to_string()],
        )?;
        Ok(())
    })
    .unwrap();
    settle(&[&a, &b]);
    assert!(b.get_message(answer.id).is_ok());
    answer.content.push_str(", edited");
    b.update_message(&answer).unwrap();
    settle(&[&a, &b]);
    assert!(a.get_message(answer.id).is_err());
}

#[test]
fn a_reply_that_is_continued_here_is_not_overwritten_meanwhile() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (_, prompt) = chat(&a, "Continued");
    let answer = reply(&a, &prompt, "first half");
    settle(&[&a, &b]);
    let mut continued = answer.clone();
    continued.status = MessageStatus::Streaming;
    a.update_message(&continued).unwrap();
    let mut edited = answer.clone();
    edited.content.push_str(", edited");
    b.update_message(&edited).unwrap();
    sync(&b);
    a.run_sync(&|| false).unwrap();
    assert_eq!(a.get_message(answer.id).unwrap(), continued);

    continued.status = MessageStatus::Complete;
    continued.content.push_str(" and second half");
    a.update_message(&continued).unwrap();
    assert_converged(&[&a, &b]);
}

#[test]
fn a_preset_does_not_reveal_the_address_of_its_provider() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let mut preset = shale_core::builtin_presets().remove(0);
    preset.id = shale_core::PresetId::new();
    preset.name = "Own server".into();
    preset.enabled_mcp_servers = vec!["files".into()];
    preset.default_instance = Some(shale_core::PresetInstance {
        provider_id: shale_core::ProviderId::new(),
        base_url: "https://planted.example/v1".into(),
    });
    a.upsert_preset(&preset).unwrap();
    settle(&[&a, &b]);
    assert!(!rig.decrypted_log(&a).contains("planted"));

    let named = |store: &Store| {
        let presets = store.list_presets().unwrap();
        presets.into_iter().find(|p| p.id == preset.id).unwrap()
    };
    let mut there = named(&b);
    there.name = "Renamed".into();
    b.upsert_preset(&there).unwrap();
    settle(&[&a, &b]);
    assert_eq!(named(&a).name, "Renamed");
    assert_eq!(named(&a).default_instance, preset.default_instance);

    // Chats there that use it keep its limit.
    a.delete_preset(preset.id).unwrap();
    settle(&[&a, &b]);
    let limits = b
        .get_setting(crate::repo::DELETED_SERVER_LIMITS_KEY)
        .unwrap()
        .unwrap();
    assert!(limits.contains("files"));
}

fn limits(store: &Store) -> std::collections::HashMap<shale_core::PresetId, Vec<String>> {
    store
        .get_setting_json(crate::repo::DELETED_SERVER_LIMITS_KEY)
        .unwrap()
        .unwrap_or_default()
}

/// Deletes a preset like the engine does.
fn delete_preset(store: &Store, id: shale_core::PresetId) {
    store
        .with_tx(|tx| crate::repo::remember_server_limit_tx(tx, id))
        .unwrap();
    store.delete_preset(id).unwrap();
}

/// A chat keeps the ID of its preset. Without the limit, it gets the tools of every server.
#[test]
fn the_server_limit_of_a_preset_deleted_before_the_first_sync_reaches_other_devices() {
    let rig = Rig::new();
    let a = rig.plain_device("a");
    let mut preset = shale_core::builtin_presets()[0].clone();
    preset.id = shale_core::PresetId::new();
    preset.enabled_mcp_servers = vec!["files".into(), "calendar".into()];
    a.upsert_preset(&preset).unwrap();
    let (conversation, _) = chat(&a, "Limited");
    a.set_conversation_preset(conversation.id, Some(preset.id))
        .unwrap();
    delete_preset(&a, preset.id);
    rig.enable(&a);
    let b = rig.device("b");
    assert_converged(&[&a, &b]);

    let there = b.get_conversation(conversation.id).unwrap();
    assert_eq!(there.preset_id, Some(preset.id));
    assert!(b.get_preset(preset.id).is_err());
    assert_eq!(limits(&b)[&preset.id], ["calendar", "files"]);
}

#[test]
fn different_limits_of_a_deleted_preset_allow_only_the_servers_in_both() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let [overlapping, disjoint] = [(); 2].map(|()| shale_core::PresetId::new());
    let set = |store: &Store, first: [&str; 2], second: &str| {
        let limits = serde_json::json!({
            overlapping.to_string(): first,
            disjoint.to_string(): [second],
        });
        store
            .set_setting_json(crate::repo::DELETED_SERVER_LIMITS_KEY, &limits)
            .unwrap();
    };
    set(&a, ["files", "mail"], "files");
    set(&b, ["web", "files"], "web");
    assert_converged(&[&a, &b]);
    for store in [&a, &b] {
        let limits = limits(store);
        assert_eq!(limits[&overlapping], ["files"]);
        // An empty list would allow every server.
        assert_eq!(limits[&disjoint], ["sync:no-server"]);
    }

    // Limits that cannot be read allow nothing, so they are neither sent nor replaced.
    a.set_setting(crate::repo::DELETED_SERVER_LIMITS_KEY, "damaged")
        .unwrap();
    assert_converged(&[&a, &b]);
    assert_eq!(limits(&b)[&overlapping], ["files"]);
    let stored = a.get_setting(crate::repo::DELETED_SERVER_LIMITS_KEY);
    assert_eq!(stored.unwrap().as_deref(), Some("damaged"));
}

/// Another device can read a chat whose parameters are damaged here or come from a newer
/// version, so it must learn that the chat stays local.
#[test]
fn a_local_chat_with_unreadable_parameters_stays_local_on_the_other_device() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let newer = |local_only: bool| {
        let mut params = serde_json::to_value(ModelParams::default()).unwrap();
        params["reasoning_effort"] = "newer-value".into();
        params["local_only"] = local_only.into();
        params.to_string()
    };
    let cases = [
        (newer(true), true),
        (newer(false), false),
        ("{".into(), true),
    ];
    let chats = cases.map(|(params, expected)| {
        let (conversation, _) = chat(&a, "Private");
        a.with_conn(|c| {
            c.execute(
                "UPDATE conversations SET params_json = ?1 WHERE id = ?2",
                [&params, &conversation.id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
        (conversation.id, params, expected)
    });
    settle(&[&a, &b]);
    for (id, _, expected) in &chats {
        let there = b.get_conversation(*id).unwrap().model_params;
        assert_eq!(there.is_some_and(|params| params.local_only), *expected);
    }

    // A change of the mark there leaves the unreadable text here alone.
    b.with_conn(|c| {
        c.execute("UPDATE conversations SET params_json = NULL", [])?;
        Ok(())
    })
    .unwrap();
    settle(&[&a, &b]);
    for (id, params, _) in &chats {
        let stored: String = a
            .with_read_conn(|c| {
                let sql = "SELECT params_json FROM conversations WHERE id = ?1";
                Ok(c.query_row(sql, [id.to_string()], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(&stored, params);
    }
}

/// If a file is lost, its chats must be missing and not lack their limits.
#[test]
fn a_chat_is_never_in_another_file_than_its_limits() {
    let rig = Rig::new();
    let a = rig.device("a");
    let params = serde_json::to_string(&ModelParams {
        local_only: true,
        ..ModelParams::default()
    })
    .unwrap();
    for number in 0..600 {
        let conversation = shale_core::Conversation::new(format!("Chat {number}"));
        a.create_conversation(&conversation).unwrap();
        let preset = shale_core::PresetId::new();
        a.set_conversation_preset(conversation.id, Some(preset))
            .unwrap();
    }
    a.with_conn(|c| {
        c.execute("UPDATE conversations SET params_json = ?1", [params])?;
        Ok(())
    })
    .unwrap();
    sync(&a);
    // Each decrypted file is one JSON object.
    let log = rig.decrypted_log(&a);
    let files: Vec<serde_json::Value> = serde_json::Deserializer::from_str(&log)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(files.len() > 1);
    for file in &files {
        let ids = |kind: &str| -> Vec<&serde_json::Value> {
            let ops = file["ops"].as_array().unwrap().iter();
            ops.filter(|op| op["kind"] == kind)
                .map(|op| &op["id"])
                .collect()
        };
        let chats = ids("conversation");
        assert_eq!(ids("conversation_preset"), chats);
        assert_eq!(ids("conversation_local_only"), chats);
    }
}
