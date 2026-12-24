//! Data that Shale got after sync was designed: sources of replies, folder instructions,
//! the "stays local" mark, and preferences that are repaired instead of rejected.

use shale_core::{AppPreferences, Folder, KnowledgeCitation, MessageStatus, ModelParams};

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
