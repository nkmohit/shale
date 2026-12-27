//! Tests of the sidebar, its days and the times of messages.

use std::collections::HashSet;

use chrono::{DateTime, Duration, FixedOffset, Local, NaiveDate, NaiveTime, TimeZone, Utc};
use shale_core::{
    AppCommand, Conversation, ConversationId, ConversationSummary, ConversationTree, CoreEvent,
    DEFAULT_MODEL_ID, Folder, FolderId, Message, MessageStatus, ProviderKind,
};

use super::super::ShaleUiState;
use super::super::message_text::{format_message_timestamp_in, format_message_timestamp_local};
use super::super::sidebar::{
    SidebarDisplayRow, SidebarFocusTarget, SidebarSection, next_local_day_start,
};

#[test]
fn conversation_summary_updated_upserts_and_preserves_sidebar_sort_order() {
    let mut state = ShaleUiState::default();
    let now = Utc::now();

    let id_old = ConversationId::new();
    let id_mid = ConversationId::new();
    let id_new = ConversationId::new();

    // Insert out of order via incremental ConversationSummaryUpdated events.
    state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: ConversationSummary {
            id: id_old,
            title: "Older".into(),
            folder_id: None,
            pinned: false,
            archived: false,
            tags: Vec::new(),
            preset_id: None,
            created_at: now - Duration::minutes(30),
            updated_at: now - Duration::minutes(30),
            message_count: 1,
            preview: Some("old preview".into()),
        },
    });
    state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: ConversationSummary {
            id: id_new,
            title: "Newest".into(),
            folder_id: None,
            pinned: false,
            archived: false,
            tags: Vec::new(),
            preset_id: None,
            created_at: now - Duration::minutes(5),
            updated_at: now - Duration::minutes(5),
            message_count: 2,
            preview: Some("new preview".into()),
        },
    });
    state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: ConversationSummary {
            id: id_mid,
            title: "Middle".into(),
            folder_id: None,
            pinned: false,
            archived: false,
            tags: Vec::new(),
            preset_id: None,
            created_at: now - Duration::minutes(15),
            updated_at: now - Duration::minutes(15),
            message_count: 3,
            preview: Some("mid preview".into()),
        },
    });

    let ids: Vec<ConversationId> = state.conversations.iter().map(|c| c.id).collect();
    assert_eq!(ids, vec![id_new, id_mid, id_old]);

    // Pinning the oldest conversation moves it to index 0 and updates preview/count.
    state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: ConversationSummary {
            id: id_old,
            title: "Older (Pinned)".into(),
            folder_id: None,
            pinned: true,
            archived: false,
            tags: Vec::new(),
            preset_id: None,
            created_at: now - Duration::minutes(30),
            updated_at: now - Duration::minutes(30),
            message_count: 4,
            preview: Some("updated pinned preview".into()),
        },
    });
    assert_eq!(state.conversations.len(), 3);
    assert_eq!(state.conversations[0].id, id_old);
    assert_eq!(state.conversations[0].title, "Older (Pinned)");
    assert_eq!(state.conversations[0].message_count, 4);
    assert_eq!(
        state.conversations[0].preview.as_deref(),
        Some("updated pinned preview")
    );

    // ConversationDeleted removes it cleanly without needing ConversationsLoaded.
    state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: id_mid,
    });
    let remaining: Vec<ConversationId> = state.conversations.iter().map(|c| c.id).collect();
    assert_eq!(remaining, vec![id_old, id_new]);
}

#[test]
fn sidebar_cache_memoizes_grouping_across_stream_deltas_and_invalidates_on_updates() {
    let mut state = ShaleUiState::default();
    let now = Utc::now();
    // Noon in the state's time zone, so the ages below fall on the same days at any hour.
    let seconds_to_noon = 12 * 3600
        - now
            .time()
            .signed_duration_since(NaiveTime::MIN)
            .num_seconds();
    state.timestamp_offset = FixedOffset::east_opt(seconds_to_noon as i32);
    let folder = Folder::new("Projects", 0);
    let folder_id = folder.id;

    let mut convs = Vec::with_capacity(500);
    for i in 0..500usize {
        let (pinned, fid, updated_at) = match i {
            0 => (true, None, now - Duration::minutes(1)),
            1 => (false, Some(folder_id), now - Duration::minutes(2)),
            2 => (false, None, now - Duration::hours(30)),
            3 => (false, None, now - Duration::days(5)),
            _ => (false, None, now - Duration::minutes(10 + i as i64)),
        };
        convs.push(ConversationSummary {
            id: ConversationId::new(),
            title: format!("Conversation {i:04}"),
            folder_id: fid,
            pinned,
            archived: false,
            tags: Vec::new(),
            preset_id: None,
            created_at: updated_at,
            updated_at,
            message_count: 2,
            preview: None,
        });
    }

    let active_conv = Conversation::new("Active");
    let active_conv_id = active_conv.id;
    let mut tree = ConversationTree::new(active_conv);
    let u1 = Message::user(active_conv_id, None, "Hello");
    let u1_id = u1.id;
    tree.insert_message(u1).expect("insert user");
    let a1 = Message::assistant(
        active_conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        DEFAULT_MODEL_ID,
        "",
        MessageStatus::Streaming,
    );
    let a1_id = a1.id;
    tree.insert_message(a1).expect("insert assistant");

    state.apply_core_event(CoreEvent::ConversationsLoaded {
        conversations: convs,
        folders: vec![folder],
    });
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });

    let rows = state.sidebar_display_rows();
    let rebuilds_after_load = state.sidebar_cache_rebuilds();
    assert_eq!(rebuilds_after_load, 1);
    assert!(
        rows.iter()
            .any(|r| matches!(r, SidebarDisplayRow::SectionHeader(SidebarSection::Pinned)))
    );
    assert!(
        rows.iter()
            .any(|r| matches!(r, SidebarDisplayRow::FoldersHeader))
    );
    assert!(
        rows.iter()
            .any(|r| matches!(r, SidebarDisplayRow::SectionHeader(SidebarSection::Today)))
    );
    assert!(rows.iter().any(|r| matches!(
        r,
        SidebarDisplayRow::SectionHeader(SidebarSection::Yesterday)
    )));
    assert!(rows.iter().any(|r| matches!(
        r,
        SidebarDisplayRow::SectionHeader(SidebarSection::Previous7Days)
    )));
    assert_eq!(state.visible_sidebar_conversation_ids().len(), 500);
    assert_eq!(state.sidebar_cache_rebuilds(), rebuilds_after_load);

    // 50 streaming token deltas must never rebuild the grouped sidebar cache.
    for i in 0..50 {
        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id: active_conv_id,
            message_id: a1_id,
            text_delta: format!("tok{i} "),
            reasoning_delta: None,
        });
        let _ = state.sidebar_display_rows();
        let _ = state.visible_sidebar_conversation_ids();
    }
    assert_eq!(
        state.sidebar_cache_rebuilds(),
        rebuilds_after_load,
        "StreamDelta must not recompute grouped sidebar rows"
    );

    // Collapsing a folder invalidates the cache and hides foldered threads.
    state.collapsed_folders.insert(folder_id);
    state.bump_sidebar_generation();
    assert_eq!(state.visible_sidebar_conversation_ids().len(), 499);
    assert_eq!(state.sidebar_cache_rebuilds(), rebuilds_after_load + 1);

    // Filtering via sidebar_search_query rebuilds once and narrows results.
    state.sidebar_search_query = "0499".into();
    state.bump_sidebar_generation();
    let filtered = state.visible_sidebar_conversation_ids();
    assert_eq!(filtered.len(), 1);
    assert_eq!(state.sidebar_cache_rebuilds(), rebuilds_after_load + 2);
}

#[test]
fn message_timestamp_converts_fractional_hour_and_midnight_offsets() {
    let ist = FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("UTC+05:30");
    let npt = FixedOffset::east_opt(5 * 3600 + 45 * 60).expect("UTC+05:45");
    let nst = FixedOffset::west_opt(3 * 3600 + 30 * 60).expect("UTC-03:30");
    let pst = FixedOffset::west_opt(8 * 3600).expect("UTC-08:00");
    let utc_zero = FixedOffset::east_opt(0).expect("UTC+00:00");

    // Exact issue #363 scenario: 17:46 UTC in Asia/Kolkata (+05:30) displays 23:16.
    let ts_evening = Utc.with_ymd_and_hms(2026, 12, 19, 17, 46, 0).unwrap();
    assert_eq!(format_message_timestamp_in(ts_evening, &ist), "23:16");
    assert_eq!(format_message_timestamp_in(ts_evening, &utc_zero), "17:46");

    // Forward midnight rollover across a fractional-hour offset (+05:30 and +05:45).
    let ts_late_utc = Utc.with_ymd_and_hms(2026, 12, 19, 20, 45, 0).unwrap();
    assert_eq!(format_message_timestamp_in(ts_late_utc, &ist), "02:15");
    let ts_midnight_boundary = Utc.with_ymd_and_hms(2026, 12, 19, 18, 30, 0).unwrap();
    assert_eq!(
        format_message_timestamp_in(ts_midnight_boundary, &ist),
        "00:00"
    );
    assert_eq!(
        format_message_timestamp_in(ts_midnight_boundary, &npt),
        "00:15"
    );

    // Backward midnight rollover across negative fractional and whole-hour offsets.
    let ts_early_utc = Utc.with_ymd_and_hms(2026, 12, 19, 2, 15, 0).unwrap();
    assert_eq!(format_message_timestamp_in(ts_early_utc, &nst), "22:45");
    let ts_early_pst = Utc.with_ymd_and_hms(2026, 12, 19, 3, 5, 0).unwrap();
    assert_eq!(format_message_timestamp_in(ts_early_pst, &pst), "19:05");

    // Local helper matches chrono::Local directly.
    assert_eq!(
        format_message_timestamp_local(ts_evening),
        ts_evening.with_timezone(&Local).format("%H:%M").to_string()
    );

    // ShaleUiState honors explicit timestamp_offset and falls back to Local without
    // altering the stored UTC timestamp on Message.
    let mut msg = Message::user(ConversationId::new(), None, "Check timestamp");
    msg.created_at = ts_evening;

    let mut state = ShaleUiState::default();
    assert_eq!(
        state.format_message_timestamp(msg.created_at),
        format_message_timestamp_local(ts_evening)
    );
    state.timestamp_offset = Some(ist);
    assert_eq!(state.format_message_timestamp(msg.created_at), "23:16");

    // {{date}} is the user's calendar day: 19:30 UTC is already the next day in India.
    let late_utc = Utc.with_ymd_and_hms(2026, 12, 19, 19, 30, 0).unwrap();
    assert_eq!(state.format_prompt_date(late_utc), "2026-12-20");
    assert_eq!(msg.created_at, ts_evening);
}

/// Time zone with clock changes, given as `(UTC instant, new offset in hours)`.
#[derive(Debug, Clone)]
struct ZoneWithTransitions {
    initial_hours: i32,
    transitions: Vec<(chrono::NaiveDateTime, i32)>,
}

#[derive(Debug, Clone)]
struct OffsetInZone {
    zone: ZoneWithTransitions,
    fixed: FixedOffset,
}

impl chrono::Offset for OffsetInZone {
    fn fix(&self) -> FixedOffset {
        self.fixed
    }
}

impl std::fmt::Display for OffsetInZone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.fixed, f)
    }
}

impl TimeZone for ZoneWithTransitions {
    type Offset = OffsetInZone;

    fn from_offset(offset: &OffsetInZone) -> Self {
        offset.zone.clone()
    }

    fn offset_from_local_date(&self, local: &NaiveDate) -> chrono::MappedLocalTime<OffsetInZone> {
        self.offset_from_local_datetime(&local.and_time(NaiveTime::MIN))
    }

    fn offset_from_local_datetime(
        &self,
        local: &chrono::NaiveDateTime,
    ) -> chrono::MappedLocalTime<OffsetInZone> {
        let mut hours: Vec<i32> = self.transitions.iter().map(|(_, h)| *h).collect();
        hours.push(self.initial_hours);
        // The larger offset is the earlier instant.
        hours.sort_unstable_by(|a, b| b.cmp(a));
        hours.dedup();
        let valid: Vec<OffsetInZone> = hours
            .into_iter()
            .filter_map(|h| {
                let offset = self.offset_from_utc_datetime(&(*local - Duration::hours(h.into())));
                (offset.fixed.local_minus_utc() == h * 3600).then_some(offset)
            })
            .collect();
        match valid.as_slice() {
            [] => chrono::MappedLocalTime::None,
            [only] => chrono::MappedLocalTime::Single(only.clone()),
            [first, .., last] => chrono::MappedLocalTime::Ambiguous(first.clone(), last.clone()),
        }
    }

    fn offset_from_utc_date(&self, utc: &NaiveDate) -> OffsetInZone {
        self.offset_from_utc_datetime(&utc.and_time(NaiveTime::MIN))
    }

    fn offset_from_utc_datetime(&self, utc: &chrono::NaiveDateTime) -> OffsetInZone {
        let hours = self
            .transitions
            .iter()
            .rev()
            .find(|(at, _)| at <= utc)
            .map_or(self.initial_hours, |(_, hours)| *hours);
        OffsetInZone {
            zone: self.clone(),
            fixed: FixedOffset::east_opt(hours * 3600).expect("valid offset"),
        }
    }
}

fn utc(text: &str) -> DateTime<Utc> {
    text.parse().expect("valid UTC timestamp")
}

/// Central European Time in 2026: 29 March has 23 hours and 25 October has 25.
fn central_europe_2026() -> ZoneWithTransitions {
    ZoneWithTransitions {
        initial_hours: 1,
        transitions: vec![
            (utc("2026-03-29T01:00:00Z").naive_utc(), 2),
            (utc("2026-10-25T01:00:00Z").naive_utc(), 1),
        ],
    }
}

fn sidebar_summary(title: &str, updated_at: DateTime<Utc>) -> ConversationSummary {
    ConversationSummary {
        id: ConversationId::new(),
        title: title.into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: updated_at,
        updated_at,
        message_count: 1,
        preview: None,
    }
}

/// Heading above each conversation when the sidebar is built at `now`.
fn sidebar_sections_at<Tz: TimeZone>(
    state: &ShaleUiState,
    now: &DateTime<Tz>,
) -> Vec<(String, String)> {
    state.ensure_sidebar_cache_at(now);
    let mut heading = String::new();
    let mut sections = Vec::new();
    for row in state.sidebar_cache.borrow().rows.iter() {
        match row {
            SidebarDisplayRow::SectionHeader(section) => heading = section.label(),
            SidebarDisplayRow::Conversation {
                conversation_index, ..
            } => sections.push((
                heading.clone(),
                state.conversations[*conversation_index].title.clone(),
            )),
            _ => {}
        }
    }
    sections
}

fn assert_sections(actual: &[(String, String)], expected: &[(&str, &str)]) {
    let actual: Vec<(&str, &str)> = actual
        .iter()
        .map(|(section, title)| (section.as_str(), title.as_str()))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn sidebar_groups_by_local_calendar_day() {
    let kolkata = FixedOffset::east_opt(5 * 3600 + 1800).expect("valid offset");
    let local = |day: u32, month: u32, hour: u32, minute: u32| {
        kolkata
            .with_ymd_and_hms(2026, month, day, hour, minute, 0)
            .unwrap()
            .with_timezone(&Utc)
    };
    // Monday 21 December 2026, 09:00.
    let now = local(21, 12, 9, 0).with_timezone(&kolkata);
    let state = ShaleUiState {
        conversations: vec![
            sidebar_summary("clock was ahead", local(22, 12, 10, 0)),
            sidebar_summary("this morning", local(21, 12, 0, 5)),
            sidebar_summary("23:30 last night", local(20, 12, 23, 30)),
            sidebar_summary("Saturday", local(19, 12, 9, 30)),
            sidebar_summary("7 days ago", local(14, 12, 0, 0)),
            sidebar_summary("8 days ago", local(13, 12, 23, 59)),
            sidebar_summary("30 days ago", local(21, 11, 0, 0)),
            sidebar_summary("31 days ago", local(20, 11, 23, 59)),
            sidebar_summary("early November", local(1, 11, 0, 0)),
            sidebar_summary("end of October", local(31, 10, 23, 59)),
        ],
        ..ShaleUiState::default()
    };
    assert_sections(
        &sidebar_sections_at(&state, &now),
        &[
            ("TODAY", "clock was ahead"),
            ("TODAY", "this morning"),
            ("YESTERDAY", "23:30 last night"),
            ("PREVIOUS 7 DAYS", "Saturday"),
            ("PREVIOUS 7 DAYS", "7 days ago"),
            ("PREVIOUS 30 DAYS", "8 days ago"),
            ("PREVIOUS 30 DAYS", "30 days ago"),
            ("NOVEMBER 2026", "31 days ago"),
            ("NOVEMBER 2026", "early November"),
            ("OCTOBER 2026", "end of October"),
        ],
    );
}

#[test]
fn sidebar_days_follow_clock_changes() {
    let zone = central_europe_2026();
    // 00:30 after the 23-hour day: 23 h 45 min ago was already the day before yesterday.
    let state = ShaleUiState {
        conversations: vec![
            sidebar_summary("29 March 00:10", utc("2026-03-28T23:10:00Z")),
            sidebar_summary("28 March 23:45", utc("2026-03-28T22:45:00Z")),
        ],
        ..ShaleUiState::default()
    };
    assert_sections(
        &sidebar_sections_at(&state, &utc("2026-03-29T22:30:00Z").with_timezone(&zone)),
        &[
            ("YESTERDAY", "29 March 00:10"),
            ("PREVIOUS 7 DAYS", "28 March 23:45"),
        ],
    );
    // 23:50 on the 25-hour day: 24 h 45 min ago is still today.
    let state = ShaleUiState {
        conversations: vec![
            sidebar_summary("25 October 00:05", utc("2026-10-24T22:05:00Z")),
            sidebar_summary("24 October 23:55", utc("2026-10-24T21:55:00Z")),
        ],
        ..ShaleUiState::default()
    };
    assert_sections(
        &sidebar_sections_at(&state, &utc("2026-10-25T22:50:00Z").with_timezone(&zone)),
        &[
            ("TODAY", "25 October 00:05"),
            ("YESTERDAY", "24 October 23:55"),
        ],
    );
}

#[test]
fn next_local_day_start_handles_short_long_and_missing_midnights() {
    let zone = central_europe_2026();
    let next = |now: &str| next_local_day_start(&utc(now).with_timezone(&zone));
    assert_eq!(next("2026-03-28T23:00:00Z"), utc("2026-03-29T22:00:00Z"));
    assert_eq!(next("2026-10-24T22:00:00Z"), utc("2026-10-25T23:00:00Z"));
    assert_eq!(next("2026-12-21T22:59:59Z"), utc("2026-12-21T23:00:00Z"));

    // Clocks go from 00:00 to 01:00, so the day starts at 01:00.
    let skips_midnight = ZoneWithTransitions {
        initial_hours: 2,
        transitions: vec![(utc("2026-04-23T22:00:00Z").naive_utc(), 3)],
    };
    assert_eq!(
        next_local_day_start(&utc("2026-04-23T12:00:00Z").with_timezone(&skips_midnight)),
        utc("2026-04-23T22:00:00Z")
    );
}

#[test]
fn cached_sidebar_regroups_at_midnight_and_after_a_time_zone_change() {
    let state = ShaleUiState {
        conversations: vec![sidebar_summary("chat", utc("2026-12-21T20:00:00Z"))],
        ..ShaleUiState::default()
    };
    let evening = utc("2026-12-21T23:00:00Z");
    assert_sections(&sidebar_sections_at(&state, &evening), &[("TODAY", "chat")]);
    let before_midnight = utc("2026-12-21T23:59:59Z");
    sidebar_sections_at(&state, &before_midnight);
    assert_eq!(state.sidebar_cache_rebuilds(), 1, "same day, same groups");

    let midnight = utc("2026-12-22T00:00:00Z");
    assert_sections(
        &sidebar_sections_at(&state, &midnight),
        &[("YESTERDAY", "chat")],
    );
    assert_eq!(state.sidebar_cache_rebuilds(), 2);

    // Five hours further east the chat is from 22 December, and so is `midnight`.
    let east = FixedOffset::east_opt(5 * 3600).expect("valid offset");
    assert_sections(
        &sidebar_sections_at(&state, &midnight.with_timezone(&east)),
        &[("TODAY", "chat")],
    );
}

#[test]
fn sidebar_search_opens_folders_with_matches_and_leaves_out_the_others() {
    let work = Folder::new("Work", 0);
    let empty = Folder::new("Empty", 1);
    let mut inside = sidebar_summary("needle chat", Utc::now());
    inside.folder_id = Some(work.id);
    let inside_id = inside.id;
    let mut state = ShaleUiState {
        conversations: vec![inside, sidebar_summary("other", Utc::now())],
        collapsed_folders: HashSet::from([work.id]),
        folders: vec![work.clone(), empty],
        ..ShaleUiState::default()
    };
    assert!(
        !state
            .visible_sidebar_conversation_ids()
            .contains(&inside_id)
    );

    state.set_sidebar_search_query("needle".into());
    assert_eq!(state.visible_sidebar_conversation_ids(), vec![inside_id]);
    let listed: Vec<(FolderId, usize, bool)> = state
        .sidebar_display_rows()
        .iter()
        .filter_map(|row| match row {
            SidebarDisplayRow::Folder {
                folder_id,
                item_count,
                collapsed,
                ..
            } => Some((*folder_id, *item_count, *collapsed)),
            _ => None,
        })
        .collect();
    assert_eq!(listed, vec![(work.id, 1, false)]);
    state.move_sidebar_focus(true);
    assert_eq!(
        state.sidebar_focus,
        Some(SidebarFocusTarget::Conversation(inside_id))
    );

    // A click on the folder during the search must not change it for later.
    state.toggle_sidebar_folder(work.id);
    state.set_sidebar_search_query("nothing like this".into());
    assert_eq!(state.sidebar_focus, None);
    assert!(state.sidebar_display_rows().is_empty());

    state.set_sidebar_search_query(String::new());
    assert_eq!(state.collapsed_folders, HashSet::from([work.id]));
    assert!(
        !state
            .visible_sidebar_conversation_ids()
            .contains(&inside_id)
    );
}

#[test]
fn sidebar_focus_stays_on_its_conversation_when_the_list_changes() {
    let now = Utc::now();
    let mut state = ShaleUiState::default();
    state.apply_core_event(CoreEvent::ConversationsLoaded {
        conversations: (0..5)
            .map(|i| sidebar_summary(&format!("chat {i}"), now - Duration::seconds(i)))
            .collect(),
        folders: Vec::new(),
    });
    let ids = state.visible_sidebar_conversation_ids();
    let focus = |ix: usize| Some(SidebarFocusTarget::Conversation(ids[ix]));
    for _ in 0..3 {
        state.move_sidebar_focus(true);
    }
    assert_eq!(state.sidebar_focus, focus(2));

    let mut summary = state.conversations[4].clone();
    summary.updated_at = now + Duration::seconds(1);
    state.apply_core_event(CoreEvent::ConversationSummaryUpdated { summary });
    assert_eq!(state.visible_sidebar_conversation_ids()[0], ids[4]);
    assert_eq!(state.visible_sidebar_focus(), focus(2));

    // Order is now 4, 0, 1, 2, 3. A deleted row is not replaced by its neighbor, but the
    // arrow keys go on from its place.
    state.move_sidebar_focus(false);
    assert_eq!(state.sidebar_focus, focus(1));
    state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: ids[1],
    });
    assert_eq!(state.visible_sidebar_focus(), None);
    let mut backward = state.clone();
    state.move_sidebar_focus(true);
    assert_eq!(state.sidebar_focus, focus(2));
    backward.move_sidebar_focus(false);
    assert_eq!(backward.sidebar_focus, focus(0));
}

#[test]
fn left_and_right_walk_sidebar_folders_like_a_tree() {
    let folder = Folder::new("Work", 0);
    let mut child = sidebar_summary("child", Utc::now());
    child.folder_id = Some(folder.id);
    let child_target = SidebarFocusTarget::Conversation(child.id);
    let folder_target = SidebarFocusTarget::Folder(folder.id);
    let mut state = ShaleUiState {
        conversations: vec![child],
        folders: vec![folder.clone()],
        ..ShaleUiState::default()
    };
    state.move_sidebar_focus(true);
    assert_eq!(state.sidebar_focus, Some(folder_target));
    assert!(state.step_sidebar_tree(true));
    assert_eq!(state.sidebar_focus, Some(child_target));
    assert!(!state.step_sidebar_tree(true));
    assert!(state.step_sidebar_tree(false));
    assert_eq!(state.sidebar_focus, Some(folder_target));
    assert!(state.step_sidebar_tree(false));
    assert!(state.collapsed_folders.contains(&folder.id));
    assert!(!state.step_sidebar_tree(false));
    assert!(state.step_sidebar_tree(true));
    assert!(state.collapsed_folders.is_empty());
}

#[test]
fn archived_conversations_are_excluded_from_default_sidebar_and_search() {
    let now = Utc::now();
    let active = sidebar_summary("Active needle", now);
    let mut archived = sidebar_summary("Archived needle", now - Duration::minutes(1));
    archived.archived = true;
    let folder = Folder::new("Work", 0);
    archived.folder_id = Some(folder.id);
    let mut state = ShaleUiState {
        conversations: vec![active.clone(), archived.clone()],
        folders: vec![folder],
        ..ShaleUiState::default()
    };

    assert_eq!(state.archived_conversation_count(), 1);
    assert_eq!(state.visible_sidebar_conversation_ids(), vec![active.id]);

    // Sidebar search still hides archived conversations when show_archived is false.
    state.set_sidebar_search_query("needle".into());
    assert_eq!(state.visible_sidebar_conversation_ids(), vec![active.id]);

    // Turning show_archived on reveals archived rows under ARCHIVED (including in search).
    state.toggle_show_archived();
    let visible = state.visible_sidebar_conversation_ids();
    assert_eq!(visible, vec![active.id, archived.id]);
    assert!(state.sidebar_display_rows().iter().any(|r| matches!(
        r,
        SidebarDisplayRow::SectionHeader(SidebarSection::Archived)
    )));
    assert!(!state.is_listed_in_folder(archived.id, archived.folder_id.unwrap()));
}

#[test]
fn nested_folders_group_indent_count_and_guard_cycles_and_depth() {
    let root = Folder::new("Engineering", 0);
    let mut child = Folder::new("Rust", 1);
    child.parent_id = Some(root.id);
    let mut grandchild = Folder::new("GPUI", 2);
    grandchild.parent_id = Some(child.id);
    let mut deep_chat = sidebar_summary("Layout tree", Utc::now());
    deep_chat.folder_id = Some(grandchild.id);

    let mut state = ShaleUiState {
        conversations: vec![deep_chat],
        folders: vec![root.clone(), child, grandchild.clone()],
        ..ShaleUiState::default()
    };

    let rows = state.sidebar_display_rows();
    let depths: Vec<_> = rows
        .iter()
        .filter_map(|r| match r {
            SidebarDisplayRow::Folder {
                name,
                depth,
                item_count,
                ..
            } => Some((name.clone(), *depth, *item_count)),
            _ => None,
        })
        .collect();
    assert_eq!(
        depths,
        vec![
            ("Engineering".to_owned(), 0, 1),
            ("Rust".to_owned(), 1, 1),
            ("GPUI".to_owned(), 2, 1),
        ]
    );

    // Cycle check refuses placing root under its grandchild.
    assert!(!state.can_nest_folder(root.id, Some(root.id)));
    assert!(!state.can_nest_folder(root.id, Some(grandchild.id)));

    // Depth check refuses adding a 2-level subtree under a depth-3 folder (total 5 > 4).
    let mut l4 = Folder::new("L4", 3);
    l4.parent_id = Some(grandchild.id);
    state.folders.push(l4.clone());
    assert!(!state.can_nest_folder(root.id, Some(l4.id)));

    // Keyboard outdent / reorder emit expected AppCommands.
    assert!(matches!(
        state.move_folder_keyboard(grandchild.id, crate::state::FolderKeyboardMove::Outdent),
        Some(AppCommand::MoveFolder { folder_id, parent_id })
            if folder_id == grandchild.id && parent_id == Some(root.id)
    ));
    assert!(matches!(
        state.move_folder_keyboard(grandchild.id, crate::state::FolderKeyboardMove::Up),
        Some(AppCommand::ReorderFolders { .. })
    ));
}

#[test]
fn tag_filter_and_multi_select_helpers_work() {
    let now = Utc::now();
    let mut c1 = sidebar_summary("First", now);
    c1.tags = vec!["rust".into(), "ui".into()];
    let mut c2 = sidebar_summary("Second", now - Duration::minutes(1));
    c2.tags = vec!["rust".into()];
    let c3 = sidebar_summary("Third", now - Duration::minutes(2));

    let mut state = ShaleUiState {
        conversations: vec![c1.clone(), c2.clone(), c3.clone()],
        ..ShaleUiState::default()
    };

    assert_eq!(
        state.available_sidebar_tags(),
        vec![("rust".to_owned(), 2), ("ui".to_owned(), 1)]
    );

    state.set_active_tag_filter(Some(" #UI ".into()));
    assert_eq!(state.visible_sidebar_conversation_ids(), vec![c1.id]);

    state.set_active_tag_filter(None);
    state.toggle_select_conversation(c1.id);
    state.select_conversation_range(c3.id);
    assert_eq!(state.selected_conversation_ids.len(), 3);

    state.toggle_select_conversation(c2.id);
    assert_eq!(state.selected_conversation_ids.len(), 2);
    assert!(state.selected_conversation_ids.contains(&c1.id));
    assert!(state.selected_conversation_ids.contains(&c3.id));

    state.clear_conversation_selection();
    assert!(state.selected_conversation_ids.is_empty());
}

#[test]
fn extend_sidebar_selection_steps_across_visible_conversations_and_skips_folders() {
    let now = Utc::now();
    let folder = Folder::new("Projects", 0);
    let mut c1 = sidebar_summary("Pinned", now);
    c1.pinned = true;
    let mut c2 = sidebar_summary("In folder", now - Duration::minutes(1));
    c2.folder_id = Some(folder.id);
    let c3 = sidebar_summary("Today", now - Duration::minutes(2));

    let mut state = ShaleUiState {
        folders: vec![folder.clone()],
        conversations: vec![c1.clone(), c2.clone(), c3.clone()],
        ..ShaleUiState::default()
    };

    // Starting from the pinned chat, Shift+Down skips the folder row and selects both c1 and c2.
    state.focus_sidebar_row(SidebarFocusTarget::Conversation(c1.id));
    assert!(state.extend_sidebar_selection(true));
    assert_eq!(
        state.sidebar_focus,
        Some(SidebarFocusTarget::Conversation(c2.id))
    );
    assert_eq!(state.last_selected_conversation_id, Some(c2.id));
    assert!(state.selected_conversation_ids.contains(&c1.id));
    assert!(state.selected_conversation_ids.contains(&c2.id));
    assert_eq!(state.selected_conversation_ids.len(), 2);

    // Extending again reaches c3; extending past the end clamps rather than wrapping.
    assert!(state.extend_sidebar_selection(true));
    assert_eq!(
        state.sidebar_focus,
        Some(SidebarFocusTarget::Conversation(c3.id))
    );
    assert_eq!(state.selected_conversation_ids.len(), 3);
    assert!(state.extend_sidebar_selection(true));
    assert_eq!(
        state.sidebar_focus,
        Some(SidebarFocusTarget::Conversation(c3.id))
    );

    // Clear and extend upward from c3 -> selects c3 and c2; clamps at c1.
    state.clear_conversation_selection();
    assert!(state.extend_sidebar_selection(false));
    assert_eq!(
        state.sidebar_focus,
        Some(SidebarFocusTarget::Conversation(c2.id))
    );
    assert_eq!(state.selected_conversation_ids.len(), 2);
    assert!(state.selected_conversation_ids.contains(&c2.id));
    assert!(state.selected_conversation_ids.contains(&c3.id));

    // Starting from a folder row moves into the nearest conversation in that direction.
    state.clear_conversation_selection();
    state.focus_sidebar_row(SidebarFocusTarget::Folder(folder.id));
    assert!(state.extend_sidebar_selection(true));
    assert_eq!(
        state.sidebar_focus,
        Some(SidebarFocusTarget::Conversation(c2.id))
    );
    assert_eq!(state.selected_conversation_ids.len(), 1);
    assert!(state.selected_conversation_ids.contains(&c2.id));

    // Starting with no sidebar_focus selects the first (forward) or last (backward) conversation.
    state.clear_conversation_selection();
    state.sidebar_focus = None;
    assert!(state.extend_sidebar_selection(true));
    assert_eq!(
        state.sidebar_focus,
        Some(SidebarFocusTarget::Conversation(c1.id))
    );
    assert!(state.selected_conversation_ids.contains(&c1.id));
}
