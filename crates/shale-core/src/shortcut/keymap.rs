//! Zed-compatible in-app keymap override blocks stored in [`AppPreferences`](crate::AppPreferences)
//! or loaded from an optional `keymap.json` file.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Default GPUI context predicate applied when a keymap block omits `context`.
pub const DEFAULT_KEYMAP_CONTEXT: &str = "Shale";

/// Maximum number of keymap override blocks retained during sanitization.
pub const MAX_KEYMAP_BLOCKS: usize = 64;

/// Maximum number of bindings retained in a single keymap override block during sanitization.
pub const MAX_KEYMAP_BINDINGS_PER_BLOCK: usize = 256;

/// One block in a keymap override list:
///
/// ```json
/// [{ "context": "Shale", "bindings": { "cmd-shift-f": "shale::OpenGlobalSearch" } }]
/// ```
///
/// Mapping a keystroke to `null` (`None`) explicitly unbinds that keystroke in the block's context.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeymapOverrideBlock {
    /// Optional GPUI context predicate. When omitted (`None`), actions known to Shale use their
    /// default contexts and unknown actions fall back to [`DEFAULT_KEYMAP_CONTEXT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Map from GPUI keystroke string (for example `"cmd-alt-b"`) to a fully qualified action
    /// name (for example `"shale::ToggleSidebar"`), or `None` to unbind the keystroke.
    #[serde(default)]
    pub bindings: BTreeMap<String, Option<String>>,
}

impl KeymapOverrideBlock {
    /// Returns the explicit context string, or [`DEFAULT_KEYMAP_CONTEXT`] when omitted.
    #[must_use]
    pub fn effective_context(&self) -> &str {
        self.context.as_deref().unwrap_or(DEFAULT_KEYMAP_CONTEXT)
    }

    /// Trims whitespace and removes ASCII control characters from this block's strings,
    /// dropping blank keystrokes and capping entry count.
    pub fn sanitize(&mut self) {
        self.context = self
            .context
            .take()
            .map(|ctx| clean_token(&ctx))
            .filter(|ctx| !ctx.is_empty());

        let mut cleaned = BTreeMap::new();
        for (raw_key, raw_action) in std::mem::take(&mut self.bindings) {
            if cleaned.len() >= MAX_KEYMAP_BINDINGS_PER_BLOCK {
                break;
            }
            let key = clean_token(&raw_key);
            if key.is_empty() {
                continue;
            }
            let action = match raw_action {
                Some(name) => {
                    let trimmed = clean_token(&name);
                    if trimmed.is_empty() {
                        continue;
                    }
                    Some(trimmed)
                }
                None => None,
            };
            cleaned.insert(key, action);
        }
        self.bindings = cleaned;
    }
}

fn clean_token(raw: &str) -> String {
    raw.trim().chars().filter(|c| !c.is_control()).collect()
}

/// Sanitizes a list of keymap override blocks in place: trims tokens, strips control characters,
/// removes blank entries and empty blocks, and enforces [`MAX_KEYMAP_BLOCKS`] and
/// [`MAX_KEYMAP_BINDINGS_PER_BLOCK`].
pub fn sanitize_keymap_overrides(blocks: &mut Vec<KeymapOverrideBlock>) {
    let mut sanitized = Vec::with_capacity(blocks.len().min(MAX_KEYMAP_BLOCKS));
    for mut block in std::mem::take(blocks) {
        if sanitized.len() >= MAX_KEYMAP_BLOCKS {
            break;
        }
        block.sanitize();
        if !block.bindings.is_empty() {
            sanitized.push(block);
        }
    }
    *blocks = sanitized;
}

fn is_unbind_action_name(name: &str) -> bool {
    matches!(name, "NoAction" | "gpui::NoAction" | "shale::NoAction")
}

/// Merges two override lists so entries from `top` take precedence over entries from `base`.
///
/// Any binding in `base` targeting an action that is reassigned in `top` is dropped so rebinding
/// an action in user preferences replaces its `keymap.json` chord rather than keeping both.
/// Any non-unbind binding in `base` whose `(effective_context, keystroke)` is reassigned to a
/// different action in `top` is also dropped so its built-in default is not erroneously suppressed.
/// Explicit unbinds (`null` / `NoAction`) are preserved in application order (`base`, then `top`).
/// When the combined block count exceeds [`MAX_KEYMAP_BLOCKS`], earlier `base` blocks are dropped
/// so `top` (user preferences) is never truncated.
#[must_use]
pub fn merge_keymap_overrides(
    base: &[KeymapOverrideBlock],
    top: &[KeymapOverrideBlock],
) -> Vec<KeymapOverrideBlock> {
    let mut base_clean = base.to_vec();
    sanitize_keymap_overrides(&mut base_clean);
    let mut top_clean = top.to_vec();
    sanitize_keymap_overrides(&mut top_clean);

    let top_actions: std::collections::BTreeSet<&str> = top_clean
        .iter()
        .flat_map(|block| block.bindings.values())
        .filter_map(Option::as_deref)
        .filter(|action| !is_unbind_action_name(action))
        .collect();

    let top_rebound_keys: std::collections::BTreeSet<(&str, &str)> = top_clean
        .iter()
        .flat_map(|block| {
            let ctx = block.effective_context();
            block.bindings.iter().filter_map(move |(key, value)| {
                let action = value.as_deref()?;
                if is_unbind_action_name(action) {
                    None
                } else {
                    Some((ctx, key.as_str()))
                }
            })
        })
        .collect();

    let mut base_filtered = Vec::with_capacity(base_clean.len());
    for mut block in base_clean {
        let ctx = block.effective_context().to_owned();
        block.bindings.retain(|key, value| match value.as_deref() {
            Some(action) => {
                !top_actions.contains(action)
                    && !top_rebound_keys.contains(&(ctx.as_str(), key.as_str()))
            }
            None => true,
        });
        if !block.bindings.is_empty() {
            base_filtered.push(block);
        }
    }

    let base_budget = MAX_KEYMAP_BLOCKS.saturating_sub(top_clean.len());
    let base_skip = base_filtered.len().saturating_sub(base_budget);
    let mut merged =
        Vec::with_capacity(base_filtered.len().saturating_sub(base_skip) + top_clean.len());
    merged.extend(base_filtered.into_iter().skip(base_skip));
    merged.extend(top_clean);
    merged
}

/// Sets a single binding override for `action` to `keystroke` in `blocks`.
///
/// Removes any previous override pointing to `action` and any explicit entry for `keystroke`
/// sharing the same effective context (so `None` and `Some("Shale")` do not leave stale unbinds
/// behind), then records `keystroke -> Some(action)`.
pub fn set_action_keybinding(
    blocks: &mut Vec<KeymapOverrideBlock>,
    context: Option<&str>,
    action: &str,
    keystroke: &str,
) {
    let target_ctx = context.map(clean_token).filter(|ctx| !ctx.is_empty());
    let target_effective_ctx = target_ctx.as_deref().unwrap_or(DEFAULT_KEYMAP_CONTEXT);
    let target_action = clean_token(action);
    let target_key = clean_token(keystroke);
    if target_action.is_empty() || target_key.is_empty() {
        return;
    }

    for block in blocks.iter_mut() {
        let same_ctx = block.effective_context() == target_effective_ctx;
        block.bindings.retain(|k, v| {
            v.as_deref() != Some(target_action.as_str()) && !(same_ctx && k == &target_key)
        });
    }

    if let Some(block) = blocks.iter_mut().find(|block| block.context == target_ctx) {
        block.bindings.insert(target_key, Some(target_action));
    } else {
        let mut bindings = BTreeMap::new();
        bindings.insert(target_key, Some(target_action));
        blocks.push(KeymapOverrideBlock {
            context: target_ctx,
            bindings,
        });
    }
    sanitize_keymap_overrides(blocks);
}

/// Removes all binding overrides targeting `action` from `blocks` so it reverts to its
/// underlying `keymap.json` or built-in default binding.
pub fn reset_action_keybinding(blocks: &mut Vec<KeymapOverrideBlock>, action: &str) {
    let target_action = clean_token(action);
    if target_action.is_empty() {
        return;
    }
    for block in blocks.iter_mut() {
        block
            .bindings
            .retain(|_, v| v.as_deref() != Some(target_action.as_str()));
    }
    sanitize_keymap_overrides(blocks);
}

/// Records an explicit unbind (`keystroke -> None`) in `blocks` for `context`, matching
/// `keymap.json`'s `"keystroke": null` unbind support.
///
/// Clears any existing entry for `keystroke` sharing the same effective context so `None` and
/// `Some("Shale")` do not keep duplicate entries, then inserts `keystroke -> None`.
pub fn set_keystroke_unbind(
    blocks: &mut Vec<KeymapOverrideBlock>,
    context: Option<&str>,
    keystroke: &str,
) {
    let target_ctx = context
        .map(clean_token)
        .filter(|ctx| !ctx.is_empty() && ctx != DEFAULT_KEYMAP_CONTEXT);
    let target_effective_ctx = target_ctx.as_deref().unwrap_or(DEFAULT_KEYMAP_CONTEXT);
    let target_key = clean_token(keystroke);
    if target_key.is_empty() {
        return;
    }

    for block in blocks.iter_mut() {
        if block.effective_context() == target_effective_ctx {
            block.bindings.remove(&target_key);
        }
    }

    if let Some(block) = blocks.iter_mut().find(|block| block.context == target_ctx) {
        block.bindings.insert(target_key, None);
    } else {
        let mut bindings = BTreeMap::new();
        bindings.insert(target_key, None);
        blocks.push(KeymapOverrideBlock {
            context: target_ctx,
            bindings,
        });
    }
    sanitize_keymap_overrides(blocks);
}

/// Returns `true` when `blocks` contains an explicit binding override targeting `action`.
#[must_use]
pub fn keymap_overrides_action(blocks: &[KeymapOverrideBlock], action: &str) -> bool {
    blocks.iter().any(|block| {
        block
            .bindings
            .values()
            .any(|value| value.as_deref() == Some(action))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serde_roundtrip_matches_zed_block_shape() {
        let raw = r#"[
            {
                "context": "Shale",
                "bindings": {
                    "cmd-shift-f": "shale::OpenGlobalSearch",
                    "cmd-b": null
                }
            }
        ]"#;
        let blocks: Vec<KeymapOverrideBlock> = serde_json::from_str(raw).expect("parse blocks");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].effective_context(), "Shale");
        assert_eq!(
            blocks[0].bindings.get("cmd-shift-f"),
            Some(&Some("shale::OpenGlobalSearch".to_owned()))
        );
        assert_eq!(blocks[0].bindings.get("cmd-b"), Some(&None));

        let roundtripped: Vec<KeymapOverrideBlock> =
            serde_json::from_str(&serde_json::to_string(&blocks).expect("serialize"))
                .expect("deserialize");
        assert_eq!(roundtripped, blocks);
    }

    #[test]
    fn sanitize_trims_strips_controls_drops_blanks_and_caps_counts() {
        let mut bindings = BTreeMap::new();
        bindings.insert(
            "  cmd-alt-b\n ".to_owned(),
            Some(" shale::ToggleSidebar\t".to_owned()),
        );
        bindings.insert("   ".to_owned(), Some("shale::NewChat".to_owned()));
        bindings.insert("ctrl-x".to_owned(), Some(" \x07 ".to_owned()));
        bindings.insert("ctrl-b".to_owned(), None);
        let mut blocks = vec![
            KeymapOverrideBlock {
                context: Some("  \t  ".to_owned()),
                bindings,
            },
            KeymapOverrideBlock {
                context: Some("Shale".to_owned()),
                bindings: BTreeMap::new(),
            },
        ];
        sanitize_keymap_overrides(&mut blocks);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].context, None);
        assert_eq!(blocks[0].effective_context(), DEFAULT_KEYMAP_CONTEXT);
        assert_eq!(
            blocks[0].bindings.get("cmd-alt-b"),
            Some(&Some("shale::ToggleSidebar".to_owned()))
        );
        assert_eq!(blocks[0].bindings.get("ctrl-b"), Some(&None));
        assert!(!blocks[0].bindings.contains_key("ctrl-x"));
        assert_eq!(blocks[0].bindings.len(), 2);

        let mut many_bindings = BTreeMap::new();
        for i in 0..(MAX_KEYMAP_BINDINGS_PER_BLOCK + 20) {
            many_bindings.insert(format!("ctrl-alt-{i}"), Some("shale::NewChat".to_owned()));
        }
        let mut capped: Vec<KeymapOverrideBlock> = (0..(MAX_KEYMAP_BLOCKS + 10))
            .map(|_| KeymapOverrideBlock {
                context: Some("Shale".to_owned()),
                bindings: many_bindings.clone(),
            })
            .collect();
        sanitize_keymap_overrides(&mut capped);
        assert_eq!(capped.len(), MAX_KEYMAP_BLOCKS);
        assert_eq!(capped[0].bindings.len(), MAX_KEYMAP_BINDINGS_PER_BLOCK);
    }

    #[test]
    fn set_and_reset_action_keybinding_keep_blocks_minimal() {
        let mut blocks = Vec::new();
        set_action_keybinding(&mut blocks, None, "shale::ToggleSidebar", "ctrl-alt-b");
        assert!(keymap_overrides_action(&blocks, "shale::ToggleSidebar"));
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].bindings.get("ctrl-alt-b"),
            Some(&Some("shale::ToggleSidebar".to_owned()))
        );

        // Rebinding replaces the previous override for the same action.
        set_action_keybinding(&mut blocks, None, "shale::ToggleSidebar", "ctrl-shift-y");
        assert_eq!(blocks[0].bindings.len(), 1);
        assert!(!blocks[0].bindings.contains_key("ctrl-alt-b"));
        assert_eq!(
            blocks[0].bindings.get("ctrl-shift-y"),
            Some(&Some("shale::ToggleSidebar".to_owned()))
        );

        reset_action_keybinding(&mut blocks, "shale::ToggleSidebar");
        assert!(blocks.is_empty());
        assert!(!keymap_overrides_action(&blocks, "shale::ToggleSidebar"));
    }

    #[test]
    fn set_action_keybinding_clears_matching_unbind_entry() {
        let mut bindings = BTreeMap::new();
        bindings.insert("ctrl-alt-b".to_owned(), None);
        let mut blocks = vec![KeymapOverrideBlock {
            context: None,
            bindings,
        }];
        set_action_keybinding(&mut blocks, None, "shale::ToggleSidebar", "ctrl-alt-b");
        assert_eq!(
            blocks[0].bindings.get("ctrl-alt-b"),
            Some(&Some("shale::ToggleSidebar".to_owned()))
        );
    }

    #[test]
    fn app_preferences_persist_recover_and_reset_keybindings() {
        let defaults = crate::AppPreferences::default();
        let json = serde_json::to_string(&defaults).expect("serialize defaults");
        assert!(
            !json.contains("keybindings"),
            "empty keybindings should be omitted from serialized preferences"
        );

        let mut custom = defaults.clone();
        set_action_keybinding(
            &mut custom.keybindings,
            None,
            "shale::ToggleSidebar",
            "ctrl-alt-b",
        );
        let saved = serde_json::to_string(&custom).expect("serialize custom");
        let decoded = crate::AppPreferences::decode_stored(&saved);
        assert!(decoded.unreadable_fields.is_empty());
        assert_eq!(decoded.preferences.keybindings, custom.keybindings);

        // Wrong JSON type for `keybindings` recovers cleanly instead of discarding all preferences.
        let damaged = r#"{"compact_density":true,"keybindings":123}"#;
        let recovered = crate::AppPreferences::decode_stored(damaged);
        assert!(recovered.preferences.compact_density);
        assert!(recovered.preferences.keybindings.is_empty());
        assert_eq!(recovered.unreadable_fields, vec!["keybindings".to_owned()]);

        // `apply_changes` handles setting and clearing `keybindings`.
        let mut merged = defaults.clone();
        merged.apply_changes(&defaults, &custom);
        assert_eq!(merged.keybindings, custom.keybindings);
        merged.apply_changes(&custom, &defaults);
        assert!(merged.keybindings.is_empty());
    }

    #[test]
    fn merge_keymap_overrides_replaces_reassigned_actions_and_keeps_unrelated_entries() {
        let base = vec![KeymapOverrideBlock {
            context: Some("Shale".to_owned()),
            bindings: BTreeMap::from([
                (
                    "alt-shift-f".to_owned(),
                    Some("shale::OpenGlobalSearch".to_owned()),
                ),
                (
                    "ctrl-alt-s".to_owned(),
                    Some("shale::ToggleSidebar".to_owned()),
                ),
                ("ctrl-m".to_owned(), None),
            ]),
        }];
        let top = vec![KeymapOverrideBlock {
            context: None,
            bindings: BTreeMap::from([
                (
                    " alt-shift-g ".to_owned(),
                    Some(" shale::OpenGlobalSearch ".to_owned()),
                ),
                ("ctrl-alt-s".to_owned(), Some("NoAction".to_owned())),
            ]),
        }];

        let merged = merge_keymap_overrides(&base, &top);
        assert_eq!(merged.len(), 2);
        assert!(!merged[0].bindings.contains_key("alt-shift-f"));
        assert_eq!(
            merged[0].bindings.get("ctrl-alt-s"),
            Some(&Some("shale::ToggleSidebar".to_owned()))
        );
        assert_eq!(merged[0].bindings.get("ctrl-m"), Some(&None));
        assert_eq!(
            merged[1].bindings.get("alt-shift-g"),
            Some(&Some("shale::OpenGlobalSearch".to_owned()))
        );
        assert_eq!(
            merged[1].bindings.get("ctrl-alt-s"),
            Some(&Some("NoAction".to_owned()))
        );
    }

    #[test]
    fn merge_keymap_overrides_preserves_top_blocks_when_over_limit() {
        let base: Vec<KeymapOverrideBlock> = (0..60)
            .map(|i| KeymapOverrideBlock {
                context: Some(format!("Ctx{i}")),
                bindings: BTreeMap::from([(
                    format!("ctrl-alt-{i}"),
                    Some("shale::NewChat".to_owned()),
                )]),
            })
            .collect();
        let top: Vec<KeymapOverrideBlock> = (0..10)
            .map(|i| KeymapOverrideBlock {
                context: Some(format!("Top{i}")),
                bindings: BTreeMap::from([(
                    format!("alt-shift-{i}"),
                    Some("shale::ToggleSidebar".to_owned()),
                )]),
            })
            .collect();

        let merged = merge_keymap_overrides(&base, &top);
        assert_eq!(merged.len(), MAX_KEYMAP_BLOCKS);
        assert_eq!(
            merged[MAX_KEYMAP_BLOCKS - 10..],
            top[..],
            "user preference blocks must never be dropped in favor of keymap.json"
        );
        assert_eq!(merged[0].context.as_deref(), Some("Ctx6"));
    }

    #[test]
    fn merge_keymap_overrides_drops_shadowed_base_chord_and_keeps_action_default() {
        let base = vec![KeymapOverrideBlock {
            context: Some("Shale".to_owned()),
            bindings: BTreeMap::from([(
                "alt-shift-b".to_owned(),
                Some("shale::ToggleSidebar".to_owned()),
            )]),
        }];
        let top = vec![KeymapOverrideBlock {
            context: None,
            bindings: BTreeMap::from([(
                "alt-shift-b".to_owned(),
                Some("shale::NewChat".to_owned()),
            )]),
        }];

        let merged = merge_keymap_overrides(&base, &top);
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].bindings.get("alt-shift-b"),
            Some(&Some("shale::NewChat".to_owned()))
        );
        assert!(!keymap_overrides_action(&merged, "shale::ToggleSidebar"));
    }

    #[test]
    fn set_action_keybinding_clears_unbind_across_none_and_shale_blocks() {
        let mut blocks = vec![
            KeymapOverrideBlock {
                context: None,
                bindings: BTreeMap::from([(
                    "ctrl-alt-n".to_owned(),
                    Some("shale::NewChat".to_owned()),
                )]),
            },
            KeymapOverrideBlock {
                context: Some("Shale".to_owned()),
                bindings: BTreeMap::from([("ctrl-alt-b".to_owned(), None)]),
            },
            KeymapOverrideBlock {
                context: Some("OtherCtx".to_owned()),
                bindings: BTreeMap::from([("ctrl-alt-b".to_owned(), None)]),
            },
        ];
        set_action_keybinding(&mut blocks, None, "shale::ToggleSidebar", "ctrl-alt-b");
        assert!(
            blocks
                .iter()
                .filter(|b| b.effective_context() == "Shale")
                .all(|b| b.bindings.get("ctrl-alt-b") != Some(&None)),
            "stale unbind in Some(\"Shale\") must be removed when binding in None"
        );
        assert!(
            blocks
                .iter()
                .any(|b| b.context.as_deref() == Some("OtherCtx")
                    && b.bindings.get("ctrl-alt-b") == Some(&None)),
            "unrelated context unbind must be preserved"
        );
    }

    #[test]
    fn set_keystroke_unbind_scopes_contexts_and_deduplicates_default_context() {
        let mut blocks = vec![KeymapOverrideBlock {
            context: Some("Shale".to_owned()),
            bindings: BTreeMap::from([(
                "ctrl-b".to_owned(),
                Some("shale::ToggleSidebar".to_owned()),
            )]),
        }];
        set_keystroke_unbind(&mut blocks, Some("Shale"), "ctrl-b");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].context, None);
        assert_eq!(blocks[0].bindings.get("ctrl-b"), Some(&None));

        set_keystroke_unbind(&mut blocks, Some("Shale > ShaleSidebarList"), "alt-up");
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[1].context.as_deref(),
            Some("Shale > ShaleSidebarList")
        );
        assert_eq!(blocks[1].bindings.get("alt-up"), Some(&None));
    }
}
