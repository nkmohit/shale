use super::*;

#[test]
fn parses_standard_aliases_and_round_trips_canonically() {
    let default_qa = parse_shortcut("CmdOrCtrl+Shift+Space").expect("valid default shortcut");
    assert_eq!(default_qa, GlobalShortcut::default_quick_ask());
    assert_eq!(default_qa.canonical_string(), "CmdOrCtrl+Shift+Space");
    assert_eq!(default_qa.to_string(), "CmdOrCtrl+Shift+Space");
    assert_eq!(
        parse_shortcut(&default_qa.to_string()).expect("round trip"),
        default_qa
    );

    let alias = parse_shortcut("  commandorcontrol + SHIFT + spacebar ").expect("alias parse");
    assert_eq!(alias, default_qa);

    let gpui_mac = parse_shortcut("cmd-shift-space").expect("gpui mac format");
    assert_eq!(
        gpui_mac,
        GlobalShortcut::new(Modifiers::SUPER | Modifiers::SHIFT, KeyCode::Space)
    );

    let gpui_linux = parse_shortcut("ctrl-shift-space").expect("gpui linux format");
    assert_eq!(
        gpui_linux,
        GlobalShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, KeyCode::Space)
    );

    let minus_key = parse_shortcut("Ctrl+-").expect("ctrl minus");
    assert_eq!(
        minus_key,
        GlobalShortcut::new(Modifiers::CTRL, KeyCode::Minus)
    );
    assert_eq!(minus_key.canonical_string(), "Ctrl+-");
    assert_eq!(
        parse_shortcut("Ctrl+-").expect("round trip minus"),
        minus_key
    );
}

#[test]
fn parses_and_round_trips_broad_key_and_json_matrix() {
    let cases = [
        "Ctrl+A",
        "Alt+9",
        "Super+F12",
        "CmdOrCtrl+Enter",
        "Ctrl+Alt+Tab",
        "Ctrl+Shift+Escape",
        "Alt+Backspace",
        "Super+PageUp",
        "Ctrl+Down",
        "CmdOrCtrl+,",
        "Ctrl+Shift+/",
        "Alt+`",
    ];

    for raw in cases {
        let parsed = parse_shortcut(raw).expect("valid shortcut");
        let canonical = parsed.canonical_string();
        assert_eq!(
            parse_shortcut(&canonical).expect("canonical round trip"),
            parsed,
            "failed round trip for {raw}"
        );

        let json_val = parsed.to_json_value();
        assert_eq!(
            GlobalShortcut::from_json_value(&json_val).expect("json object round trip"),
            parsed
        );
        assert_eq!(
            GlobalShortcut::from_json_value(&serde_json::Value::String(canonical))
                .expect("json string round trip"),
            parsed
        );
    }
}

#[test]
fn rejects_invalid_accelerator_and_xdg_inputs() {
    assert_eq!(parse_shortcut(""), Err(ShortcutParseError::Empty));
    assert_eq!(parse_shortcut("   "), Err(ShortcutParseError::Empty));
    assert_eq!(
        parse_shortcut("Ctrl++Space"),
        Err(ShortcutParseError::EmptyToken)
    );
    assert_eq!(parse_shortcut("Ctrl+"), Err(ShortcutParseError::EmptyToken));
    assert_eq!(
        parse_shortcut("Ctrl+Control+Space"),
        Err(ShortcutParseError::DuplicateModifier("Control".to_owned()))
    );
    assert_eq!(
        parse_shortcut("Ctrl+A+B"),
        Err(ShortcutParseError::MultipleKeys("B".to_owned()))
    );
    assert_eq!(
        parse_shortcut("Ctrl+Shift"),
        Err(ShortcutParseError::MissingKey)
    );
    assert_eq!(
        parse_shortcut("Space"),
        Err(ShortcutParseError::MissingModifier)
    );
    assert_eq!(
        parse_shortcut("Ctrl+HyperSpace"),
        Err(ShortcutParseError::UnknownToken("HyperSpace".to_owned()))
    );
    assert!(matches!(
        parse_xdg_trigger("<ControlSpace"),
        Err(ShortcutParseError::MalformedXdgTrigger(_))
    ));
    assert!(matches!(
        parse_xdg_trigger("<>space"),
        Err(ShortcutParseError::MalformedXdgTrigger(_))
    ));
    assert_eq!(
        parse_xdg_trigger("<Control>"),
        Err(ShortcutParseError::MissingKey)
    );
    assert!(matches!(
        parse_xdg_trigger("<Control>space>"),
        Err(ShortcutParseError::MalformedXdgTrigger(_))
    ));
}

#[test]
fn formats_platform_display_labels_and_gpui_keystrokes() {
    let quick_ask = parse_shortcut("CmdOrCtrl+Shift+Space").expect("quick ask");

    assert_eq!(quick_ask.format_for_platform(Platform::MacOs), "⌘⇧Space");
    assert_eq!(
        quick_ask.format_for_platform(Platform::Linux),
        "Ctrl+Shift+Space"
    );
    assert_eq!(
        quick_ask.format_for_platform(Platform::Windows),
        "Ctrl+Shift+Space"
    );

    assert_eq!(
        quick_ask.format_gpui_keystroke(Platform::MacOs),
        "cmd-shift-space"
    );
    assert_eq!(
        quick_ask.format_gpui_keystroke(Platform::Linux),
        "ctrl-shift-space"
    );
    assert_eq!(
        quick_ask.format_gpui_keystroke(Platform::Windows),
        "ctrl-shift-space"
    );

    let super_alt_enter = parse_shortcut("Super+Alt+Enter").expect("super alt enter");
    assert_eq!(super_alt_enter.format_for_platform(Platform::MacOs), "⌘⌥↵");
    assert_eq!(
        super_alt_enter.format_for_platform(Platform::Windows),
        "Alt+Win+Enter"
    );
    assert_eq!(
        super_alt_enter.format_for_platform(Platform::Linux),
        "Alt+Super+Enter"
    );
}

#[test]
fn platform_normalization_resolves_and_deduplicates_cmd_or_ctrl() {
    let portable = parse_shortcut("CmdOrCtrl+Shift+K").expect("portable");

    let mac = portable.normalize_for_platform(Platform::MacOs);
    assert_eq!(mac.modifiers, Modifiers::SUPER | Modifiers::SHIFT);
    assert_eq!(mac.normalize_for_platform(Platform::MacOs), mac);

    let linux = portable.normalize_for_platform(Platform::Linux);
    assert_eq!(linux.modifiers, Modifiers::CTRL | Modifiers::SHIFT);

    let combined = GlobalShortcut::new(Modifiers::CMD_OR_CTRL | Modifiers::CTRL, KeyCode::K);
    assert_eq!(
        combined.normalize_for_platform(Platform::Linux).modifiers,
        Modifiers::CTRL
    );
    assert_eq!(
        combined.normalize_for_platform(Platform::MacOs).modifiers,
        Modifiers::SUPER | Modifiers::CTRL
    );
}

#[test]
fn encodes_and_parses_xdg_portal_trigger_strings() {
    let quick_ask = parse_shortcut("CmdOrCtrl+Shift+Space").expect("quick ask");
    let trigger = quick_ask.format_xdg_trigger();
    assert_eq!(trigger, "<Control><Shift>space");
    assert_eq!(
        parse_xdg_trigger(&trigger).expect("parse xdg trigger"),
        quick_ask.normalize_for_platform(Platform::Linux)
    );
    assert_eq!(
        parse_shortcut("<Control><Shift>space").expect("parse_shortcut delegates xdg"),
        quick_ask.normalize_for_platform(Platform::Linux)
    );

    let combos = [
        ("Ctrl+Alt+Enter", "<Control><Alt>Return"),
        ("Super+F12", "<Super>F12"),
        ("Alt+Shift+PageUp", "<Alt><Shift>Page_Up"),
        ("Ctrl+Backspace", "<Control>BackSpace"),
        ("Ctrl+-", "<Control>minus"),
        ("Ctrl+`", "<Control>grave"),
        ("Ctrl+Shift+A", "<Control><Shift>a"),
    ];
    for (input, expected_xdg) in combos {
        let sc = parse_shortcut(input).expect("valid combo");
        assert_eq!(sc.format_xdg_trigger(), expected_xdg);
        assert_eq!(
            parse_xdg_trigger(expected_xdg).expect("round-trip xdg"),
            sc.normalize_for_platform(Platform::Linux)
        );
    }
}

#[test]
fn validates_unsafe_and_os_reserved_global_shortcuts() {
    let bare_space = GlobalShortcut::new(Modifiers::NONE, KeyCode::Space);
    assert!(matches!(
        ShortcutRules::for_platform(Platform::Linux).check(bare_space),
        Err(ShortcutRejection::Unsafe { .. })
    ));

    let shift_a = parse_shortcut("Shift+A").expect("shift a");
    assert!(matches!(
        ShortcutRules::for_platform(Platform::Linux).check(shift_a),
        Err(ShortcutRejection::Unsafe { .. })
    ));

    // Unmodified function keys are permitted if constructed programmatically.
    let f12 = GlobalShortcut::new(Modifiers::NONE, KeyCode::F12);
    assert!(
        ShortcutRules::for_platform(Platform::Linux)
            .check(f12)
            .is_ok()
    );

    let cad = parse_shortcut("Ctrl+Alt+Delete").expect("cad");
    assert!(matches!(
        ShortcutRules::for_platform(Platform::Linux).check(cad),
        Err(ShortcutRejection::Reserved { .. })
    ));

    let cmd_q = parse_shortcut("Cmd+Q").expect("cmd q");
    assert!(matches!(
        ShortcutRules::for_platform(Platform::MacOs).check(cmd_q),
        Err(ShortcutRejection::Reserved { .. })
    ));
    assert!(
        ShortcutRules::for_platform(Platform::Linux)
            .check(cmd_q)
            .is_ok()
    );

    let alt_f4 = parse_shortcut("Alt+F4").expect("alt f4");
    assert!(matches!(
        ShortcutRules::for_platform(Platform::Windows).check(alt_f4),
        Err(ShortcutRejection::Reserved { .. })
    ));

    let vt_switch = parse_shortcut("Ctrl+Alt+F2").expect("vt switch");
    assert!(matches!(
        ShortcutRules::for_platform(Platform::Linux).check(vt_switch),
        Err(ShortcutRejection::Reserved { .. })
    ));
}

#[test]
fn modifiers_bitwise_and_helper_operations() {
    let mut mods = Modifiers::empty();
    assert!(mods.is_empty());
    assert!(!mods.has_primary_modifier());

    mods |= Modifiers::SHIFT;
    assert!(!mods.has_primary_modifier());

    mods.insert(Modifiers::CMD_OR_CTRL);
    assert!(mods.has_primary_modifier());
    assert!(mods.contains(Modifiers::SHIFT));
    assert_eq!(mods & Modifiers::SHIFT, Modifiers::SHIFT);

    let combined = mods.union(Modifiers::ALT);
    assert!(combined.contains(Modifiers::ALT | Modifiers::SHIFT | Modifiers::CMD_OR_CTRL));

    mods.remove(Modifiers::SHIFT);
    assert!(!mods.contains(Modifiers::SHIFT));
    assert_eq!(mods.bits(), Modifiers::CMD_OR_CTRL.bits());
}
