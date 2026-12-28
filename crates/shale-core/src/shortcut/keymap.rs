//! Zed-compatible in-app keymap override blocks stored in [`AppPreferences`](crate::AppPreferences)
//! or loaded from an optional `keymap.json` file.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, SeqAccess, Visitor};
use serde::ser::SerializeSeq as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Default GPUI context predicate applied when a keymap block omits `context`.
pub const DEFAULT_KEYMAP_CONTEXT: &str = "Shale";

/// Action name serialized in Zed-compatible JSON for targeted per-action unbinds
/// (`["zed::Unbind", "shale::ToggleSidebar"]`).
pub const UNBIND_ACTION_NAME: &str = "zed::Unbind";

/// Maximum number of keymap override blocks retained during sanitization.
pub const MAX_KEYMAP_BLOCKS: usize = 64;

/// Maximum number of bindings retained in a single keymap override block during sanitization.
pub const MAX_KEYMAP_BINDINGS_PER_BLOCK: usize = 256;

/// Target of a keystroke inside a [`KeymapOverrideBlock`].
///
/// Serializes in Zed-compatible `keymap.json` format:
/// - [`Self::Action`] — `"shale::ToggleSidebar"`
/// - [`Self::NoAction`] — `null`
/// - [`Self::Unbind`] — `["zed::Unbind", "shale::ToggleSidebar"]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeymapBindingTarget {
    /// Bind the keystroke to a fully qualified action name (for example `"shale::ToggleSidebar"`).
    Action(String),
    /// Disable the keystroke for all actions in this block's context (`null` or `"NoAction"`).
    NoAction,
    /// Disable only the named action on this keystroke in this block's context
    /// (`["zed::Unbind", "shale::ToggleSidebar"]`).
    Unbind(String),
}

impl KeymapBindingTarget {
    /// Constructs a binding target for an action name.
    #[must_use]
    pub fn action(name: impl Into<String>) -> Self {
        Self::Action(name.into())
    }

    /// Constructs a targeted unbind for an action name.
    #[must_use]
    pub fn unbind(action: impl Into<String>) -> Self {
        Self::Unbind(action.into())
    }

    /// Returns the bound action name when this target is [`Self::Action`].
    #[must_use]
    pub fn as_action(&self) -> Option<&str> {
        match self {
            Self::Action(name) => Some(name.as_str()),
            Self::NoAction | Self::Unbind(_) => None,
        }
    }

    /// Returns the targeted unbound action name when this target is [`Self::Unbind`].
    #[must_use]
    pub fn as_unbind(&self) -> Option<&str> {
        match self {
            Self::Unbind(name) => Some(name.as_str()),
            Self::Action(_) | Self::NoAction => None,
        }
    }

    /// Returns `true` when this target is a blanket [`Self::NoAction`] (`null`) unbind.
    #[must_use]
    pub const fn is_no_action(&self) -> bool {
        matches!(self, Self::NoAction)
    }

    /// Returns `true` when this target disables a binding (`NoAction` or targeted `Unbind`).
    #[must_use]
    pub const fn is_unbind(&self) -> bool {
        matches!(self, Self::NoAction | Self::Unbind(_))
    }
}

impl Serialize for KeymapBindingTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Action(name) => serializer.serialize_str(name),
            Self::NoAction => serializer.serialize_none(),
            Self::Unbind(action) => {
                let mut seq = serializer.serialize_seq(Some(2))?;
                seq.serialize_element(UNBIND_ACTION_NAME)?;
                seq.serialize_element(action)?;
                seq.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for KeymapBindingTarget {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TargetVisitor;

        impl<'de> Visitor<'de> for TargetVisitor {
            type Value = KeymapBindingTarget;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    r#"an action name string, null, or ["zed::Unbind", "<action_name>"]"#,
                )
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(KeymapBindingTarget::NoAction)
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(KeymapBindingTarget::NoAction)
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if is_no_action_name(v.trim()) {
                    Ok(KeymapBindingTarget::NoAction)
                } else {
                    Ok(KeymapBindingTarget::Action(v.to_owned()))
                }
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                if is_no_action_name(v.trim()) {
                    Ok(KeymapBindingTarget::NoAction)
                } else {
                    Ok(KeymapBindingTarget::Action(v))
                }
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let Some(op) = seq.next_element::<String>()? else {
                    return Err(de::Error::invalid_length(0, &self));
                };
                let Some(action) = seq.next_element::<String>()? else {
                    return Err(de::Error::invalid_length(1, &self));
                };
                if seq.next_element::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::invalid_length(3, &self));
                }
                if is_targeted_unbind_name(op.trim()) {
                    Ok(KeymapBindingTarget::Unbind(action))
                } else {
                    Err(de::Error::custom(format!(
                        "unsupported parameterized keymap action '{op}'"
                    )))
                }
            }
        }

        deserializer.deserialize_any(TargetVisitor)
    }
}

/// One block in a keymap override list:
///
/// ```json
/// [{
///   "context": "Shale",
///   "bindings": {
///     "cmd-shift-f": "shale::OpenGlobalSearch",
///     "cmd-b": ["zed::Unbind", "shale::ToggleSidebar"],
///     "cmd-n": null
///   }
/// }]
/// ```
///
/// Mapping a keystroke to `null` ([`KeymapBindingTarget::NoAction`]) explicitly unbinds that
/// keystroke for all actions in the block's context. Mapping it to
/// `["zed::Unbind", "<action>"]` ([`KeymapBindingTarget::Unbind`]) unbinds only that named action
/// without affecting co-bound or newly rebound actions sharing the same keystroke.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeymapOverrideBlock {
    /// Optional GPUI context predicate. When omitted (`None`), actions known to Shale use their
    /// default contexts and unknown actions fall back to [`DEFAULT_KEYMAP_CONTEXT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Map from GPUI keystroke string (for example `"cmd-alt-b"`) to a [`KeymapBindingTarget`].
    #[serde(default)]
    pub bindings: BTreeMap<String, KeymapBindingTarget>,
}

impl KeymapOverrideBlock {
    /// Returns the explicit context string, or [`DEFAULT_KEYMAP_CONTEXT`] when omitted.
    #[must_use]
    pub fn effective_context(&self) -> &str {
        self.context.as_deref().unwrap_or(DEFAULT_KEYMAP_CONTEXT)
    }

    /// Trims whitespace and removes ASCII control characters from this block's strings,
    /// dropping blank keystrokes and targets and capping entry count.
    pub fn sanitize(&mut self) {
        self.context = self
            .context
            .take()
            .map(|ctx| clean_token(&ctx))
            .filter(|ctx| !ctx.is_empty());

        let mut cleaned = BTreeMap::new();
        for (raw_key, raw_target) in std::mem::take(&mut self.bindings) {
            if cleaned.len() >= MAX_KEYMAP_BINDINGS_PER_BLOCK {
                break;
            }
            let key = clean_token(&raw_key);
            if key.is_empty() {
                continue;
            }
            let target = match raw_target {
                KeymapBindingTarget::Action(name) => {
                    let trimmed = clean_token(&name);
                    if trimmed.is_empty() {
                        continue;
                    }
                    if is_no_action_name(&trimmed) {
                        KeymapBindingTarget::NoAction
                    } else {
                        KeymapBindingTarget::Action(trimmed)
                    }
                }
                KeymapBindingTarget::NoAction => KeymapBindingTarget::NoAction,
                KeymapBindingTarget::Unbind(name) => {
                    let trimmed = clean_token(&name);
                    if trimmed.is_empty() {
                        continue;
                    }
                    KeymapBindingTarget::Unbind(trimmed)
                }
            };
            cleaned.insert(key, target);
        }
        self.bindings = cleaned;
    }
}

fn clean_token(raw: &str) -> String {
    raw.trim().chars().filter(|c| !c.is_control()).collect()
}

fn is_no_action_name(name: &str) -> bool {
    matches!(
        name,
        "NoAction" | "gpui::NoAction" | "shale::NoAction" | "zed::NoAction"
    )
}

fn is_targeted_unbind_name(name: &str) -> bool {
    matches!(
        name,
        "zed::Unbind" | "Unbind" | "gpui::Unbind" | "shale::Unbind"
    )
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

/// Merges two override lists so entries from `top` take precedence over entries from `base`.
///
/// Any binding in `base` targeting an action that is reassigned in `top` is dropped so rebinding
/// an action in user preferences replaces its `keymap.json` chord rather than keeping both.
/// Any non-unbind binding in `base` whose `(effective_context, keystroke)` is reassigned to a
/// different action in `top` is dropped only when `top` did not explicitly unbind that `base`
/// action (so an unbind + reuse of a `keymap.json` chord keeps the unbound action suppressed
/// rather than resurrecting its built-in default).
/// Explicit unbinds (`NoAction` and targeted `Unbind`) are preserved in application order (`base`,
/// then `top`). When the combined block count exceeds [`MAX_KEYMAP_BLOCKS`], earlier `base` blocks
/// are dropped so `top` (user preferences) is never truncated.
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
        .filter_map(KeymapBindingTarget::as_action)
        .collect();

    let top_unbound_actions: std::collections::BTreeSet<&str> = top_clean
        .iter()
        .flat_map(|block| block.bindings.values())
        .filter_map(KeymapBindingTarget::as_unbind)
        .collect();

    let top_rebound_keys: std::collections::BTreeSet<(&str, &str)> = top_clean
        .iter()
        .flat_map(|block| {
            let ctx = block.effective_context();
            block.bindings.iter().filter_map(move |(key, value)| {
                value.as_action()?;
                Some((ctx, key.as_str()))
            })
        })
        .collect();

    let mut base_filtered = Vec::with_capacity(base_clean.len());
    for mut block in base_clean {
        let ctx = block.effective_context().to_owned();
        block.bindings.retain(|key, value| match value {
            KeymapBindingTarget::Action(action) => {
                !top_actions.contains(action.as_str())
                    && (!top_rebound_keys.contains(&(ctx.as_str(), key.as_str()))
                        || top_unbound_actions.contains(action.as_str()))
            }
            KeymapBindingTarget::NoAction | KeymapBindingTarget::Unbind(_) => true,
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
/// Removes any previous binding or targeted unbind for `action`, any other binding on `keystroke`
/// in the same effective context, and any blanket `NoAction` on `keystroke` in the same effective
/// context. Targeted [`KeymapBindingTarget::Unbind`] entries for **other** actions on the same
/// keystroke are preserved so binding `action` to a freed chord never resurrects an unbound
/// action.
pub fn set_action_keybinding(
    blocks: &mut Vec<KeymapOverrideBlock>,
    context: Option<&str>,
    action: &str,
    keystroke: &str,
) {
    let target_ctx = context
        .map(clean_token)
        .filter(|ctx| !ctx.is_empty() && ctx != DEFAULT_KEYMAP_CONTEXT);
    let target_effective_ctx = target_ctx.as_deref().unwrap_or(DEFAULT_KEYMAP_CONTEXT);
    let target_action = clean_token(action);
    let target_key = clean_token(keystroke);
    if target_action.is_empty() || target_key.is_empty() {
        return;
    }

    for block in blocks.iter_mut() {
        let same_ctx = block.effective_context() == target_effective_ctx;
        block.bindings.retain(|k, v| match v {
            KeymapBindingTarget::Action(existing) => {
                existing != &target_action && !(same_ctx && k == &target_key)
            }
            KeymapBindingTarget::NoAction => !(same_ctx && k == &target_key),
            KeymapBindingTarget::Unbind(existing) => existing != &target_action,
        });
    }

    if let Some(block) = blocks
        .iter_mut()
        .rev()
        .find(|block| block.context == target_ctx && !block.bindings.contains_key(&target_key))
    {
        block
            .bindings
            .insert(target_key, KeymapBindingTarget::Action(target_action));
    } else {
        let mut bindings = BTreeMap::new();
        bindings.insert(target_key, KeymapBindingTarget::Action(target_action));
        blocks.push(KeymapOverrideBlock {
            context: target_ctx,
            bindings,
        });
    }
    sanitize_keymap_overrides(blocks);
}

/// Records an action-targeted unbind (`["zed::Unbind", action]`) on `keystroke` in `context`.
///
/// Deduplicates any existing binding or targeted unbind for `action` on `(context, keystroke)`
/// without disturbing bindings or unbinds belonging to other actions on the same keystroke.
pub fn set_action_unbind(
    blocks: &mut Vec<KeymapOverrideBlock>,
    context: Option<&str>,
    action: &str,
    keystroke: &str,
) {
    let target_ctx = context
        .map(clean_token)
        .filter(|ctx| !ctx.is_empty() && ctx != DEFAULT_KEYMAP_CONTEXT);
    let target_effective_ctx = target_ctx.as_deref().unwrap_or(DEFAULT_KEYMAP_CONTEXT);
    let target_action = clean_token(action);
    let target_key = clean_token(keystroke);
    if target_action.is_empty() || target_key.is_empty() {
        return;
    }

    for block in blocks.iter_mut() {
        if block.effective_context() == target_effective_ctx {
            block.bindings.retain(|k, v| {
                !(k == &target_key
                    && matches!(
                        v,
                        KeymapBindingTarget::Action(a) | KeymapBindingTarget::Unbind(a)
                            if a == &target_action
                    ))
            });
        }
    }

    if let Some(block) = blocks
        .iter_mut()
        .rev()
        .find(|block| block.context == target_ctx && !block.bindings.contains_key(&target_key))
    {
        block
            .bindings
            .insert(target_key, KeymapBindingTarget::Unbind(target_action));
    } else {
        let mut bindings = BTreeMap::new();
        bindings.insert(target_key, KeymapBindingTarget::Unbind(target_action));
        blocks.push(KeymapOverrideBlock {
            context: target_ctx,
            bindings,
        });
    }
    sanitize_keymap_overrides(blocks);
}

/// Removes all binding overrides and targeted unbinds for `action` from `blocks` so it reverts to
/// its underlying `keymap.json` or built-in default binding.
pub fn reset_action_keybinding(blocks: &mut Vec<KeymapOverrideBlock>, action: &str) {
    let target_action = clean_token(action);
    if target_action.is_empty() {
        return;
    }
    for block in blocks.iter_mut() {
        block.bindings.retain(|_, v| {
            !matches!(
                v,
                KeymapBindingTarget::Action(a) | KeymapBindingTarget::Unbind(a)
                    if a == &target_action
            )
        });
    }
    sanitize_keymap_overrides(blocks);
}

/// Records an explicit blanket unbind (`keystroke -> null` / [`KeymapBindingTarget::NoAction`])
/// in `blocks` for `context`, matching `keymap.json`'s `"keystroke": null` unbind support.
///
/// Clears any existing entry for `keystroke` sharing the same effective context so `None` and
/// `Some("Shale")` do not keep duplicate entries, then inserts `keystroke -> NoAction`.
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
        block
            .bindings
            .insert(target_key, KeymapBindingTarget::NoAction);
    } else {
        let mut bindings = BTreeMap::new();
        bindings.insert(target_key, KeymapBindingTarget::NoAction);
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
            .any(|v| v.as_action() == Some(action))
    })
}

/// Returns `true` when `blocks` contains an explicit targeted unbind for `action`.
#[must_use]
pub fn keymap_unbinds_action(blocks: &[KeymapOverrideBlock], action: &str) -> bool {
    blocks.iter().any(|block| {
        block
            .bindings
            .values()
            .any(|v| v.as_unbind() == Some(action))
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
                    "cmd-b": null,
                    "cmd-i": ["zed::Unbind", "shale::ToggleInspector"],
                    "cmd-n": "NoAction"
                }
            }
        ]"#;
        let blocks: Vec<KeymapOverrideBlock> = serde_json::from_str(raw).expect("parse blocks");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].effective_context(), "Shale");
        assert_eq!(
            blocks[0].bindings.get("cmd-shift-f"),
            Some(&KeymapBindingTarget::action("shale::OpenGlobalSearch"))
        );
        assert_eq!(
            blocks[0].bindings.get("cmd-b"),
            Some(&KeymapBindingTarget::NoAction)
        );
        assert_eq!(
            blocks[0].bindings.get("cmd-i"),
            Some(&KeymapBindingTarget::unbind("shale::ToggleInspector"))
        );
        assert_eq!(
            blocks[0].bindings.get("cmd-n"),
            Some(&KeymapBindingTarget::NoAction)
        );

        let serialized = serde_json::to_string(&blocks).expect("serialize");
        assert!(
            serialized.contains(r#"["zed::Unbind","shale::ToggleInspector"]"#),
            "targeted unbind must serialize in Zed JSON format: {serialized}"
        );
        let roundtripped: Vec<KeymapOverrideBlock> =
            serde_json::from_str(&serialized).expect("deserialize");
        assert_eq!(roundtripped, blocks);

        // Aliases for targeted unbind in user-authored keymap.json parse cleanly.
        let alias_json = r#"[{ "bindings": {
            "ctrl-a": ["Unbind", "shale::NewChat"],
            "ctrl-b": ["gpui::Unbind", "shale::ToggleSidebar"],
            "ctrl-i": ["shale::Unbind", "shale::ToggleInspector"]
        }}]"#;
        let parsed: Vec<KeymapOverrideBlock> = serde_json::from_str(alias_json).expect("aliases");
        assert_eq!(
            parsed[0].bindings.get("ctrl-a"),
            Some(&KeymapBindingTarget::unbind("shale::NewChat"))
        );
        assert_eq!(
            parsed[0].bindings.get("ctrl-b"),
            Some(&KeymapBindingTarget::unbind("shale::ToggleSidebar"))
        );
        assert_eq!(
            parsed[0].bindings.get("ctrl-i"),
            Some(&KeymapBindingTarget::unbind("shale::ToggleInspector"))
        );
    }

    #[test]
    fn sanitize_trims_strips_controls_drops_blanks_and_caps_counts() {
        let mut bindings = BTreeMap::new();
        bindings.insert(
            "  cmd-alt-b\n ".to_owned(),
            KeymapBindingTarget::action(" shale::ToggleSidebar\t"),
        );
        bindings.insert(
            "   ".to_owned(),
            KeymapBindingTarget::action("shale::NewChat"),
        );
        bindings.insert("ctrl-x".to_owned(), KeymapBindingTarget::action(" \x07 "));
        bindings.insert("ctrl-b".to_owned(), KeymapBindingTarget::NoAction);
        bindings.insert(
            "ctrl-i".to_owned(),
            KeymapBindingTarget::unbind(" shale::ToggleInspector\n"),
        );
        bindings.insert("ctrl-j".to_owned(), KeymapBindingTarget::unbind(" \t "));
        bindings.insert("ctrl-m".to_owned(), KeymapBindingTarget::action("NoAction"));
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
            Some(&KeymapBindingTarget::action("shale::ToggleSidebar"))
        );
        assert_eq!(
            blocks[0].bindings.get("ctrl-b"),
            Some(&KeymapBindingTarget::NoAction)
        );
        assert_eq!(
            blocks[0].bindings.get("ctrl-i"),
            Some(&KeymapBindingTarget::unbind("shale::ToggleInspector"))
        );
        assert_eq!(
            blocks[0].bindings.get("ctrl-m"),
            Some(&KeymapBindingTarget::NoAction)
        );
        assert!(!blocks[0].bindings.contains_key("ctrl-x"));
        assert!(!blocks[0].bindings.contains_key("ctrl-j"));
        assert_eq!(blocks[0].bindings.len(), 4);

        let mut many_bindings = BTreeMap::new();
        for i in 0..(MAX_KEYMAP_BINDINGS_PER_BLOCK + 20) {
            many_bindings.insert(
                format!("ctrl-alt-{i}"),
                KeymapBindingTarget::action("shale::NewChat"),
            );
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
            Some(&KeymapBindingTarget::action("shale::ToggleSidebar"))
        );

        // Rebinding replaces the previous override for the same action.
        set_action_keybinding(&mut blocks, None, "shale::ToggleSidebar", "ctrl-shift-y");
        assert_eq!(blocks[0].bindings.len(), 1);
        assert!(!blocks[0].bindings.contains_key("ctrl-alt-b"));
        assert_eq!(
            blocks[0].bindings.get("ctrl-shift-y"),
            Some(&KeymapBindingTarget::action("shale::ToggleSidebar"))
        );

        reset_action_keybinding(&mut blocks, "shale::ToggleSidebar");
        assert!(blocks.is_empty());
        assert!(!keymap_overrides_action(&blocks, "shale::ToggleSidebar"));
    }

    #[test]
    fn set_action_keybinding_clears_matching_unbind_entry() {
        let mut bindings = BTreeMap::new();
        bindings.insert("ctrl-alt-b".to_owned(), KeymapBindingTarget::NoAction);
        let mut blocks = vec![KeymapOverrideBlock {
            context: None,
            bindings,
        }];
        set_action_keybinding(&mut blocks, None, "shale::ToggleSidebar", "ctrl-alt-b");
        assert_eq!(
            blocks[0].bindings.get("ctrl-alt-b"),
            Some(&KeymapBindingTarget::action("shale::ToggleSidebar"))
        );
    }

    #[test]
    fn targeted_unbind_and_rebind_on_freed_chord_stay_independent() {
        let mut blocks = Vec::new();
        set_action_unbind(&mut blocks, None, "shale::ToggleInspector", "ctrl-i");
        assert!(keymap_unbinds_action(&blocks, "shale::ToggleInspector"));
        assert!(!keymap_overrides_action(&blocks, "shale::ToggleInspector"));

        // Binding another action to the freed chord preserves ToggleInspector's targeted unbind.
        set_action_keybinding(
            &mut blocks,
            None,
            "shale::OpenInspectorRequestTab",
            "ctrl-i",
        );
        assert_eq!(blocks.len(), 2);
        assert!(keymap_unbinds_action(&blocks, "shale::ToggleInspector"));
        assert!(keymap_overrides_action(
            &blocks,
            "shale::OpenInspectorRequestTab"
        ));
        assert_eq!(
            blocks[0].bindings.get("ctrl-i"),
            Some(&KeymapBindingTarget::unbind("shale::ToggleInspector"))
        );
        assert_eq!(
            blocks[1].bindings.get("ctrl-i"),
            Some(&KeymapBindingTarget::action(
                "shale::OpenInspectorRequestTab"
            ))
        );

        // Resetting the newly bound action keeps ToggleInspector's unbind intact.
        reset_action_keybinding(&mut blocks, "shale::OpenInspectorRequestTab");
        assert_eq!(blocks.len(), 1);
        assert!(keymap_unbinds_action(&blocks, "shale::ToggleInspector"));
        assert!(!keymap_overrides_action(
            &blocks,
            "shale::OpenInspectorRequestTab"
        ));

        // Resetting ToggleInspector clears its targeted unbind completely.
        reset_action_keybinding(&mut blocks, "shale::ToggleInspector");
        assert!(blocks.is_empty());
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
        set_action_unbind(
            &mut custom.keybindings,
            None,
            "shale::ToggleInspector",
            "ctrl-i",
        );
        set_action_keybinding(
            &mut custom.keybindings,
            None,
            "shale::OpenInspectorRequestTab",
            "ctrl-i",
        );
        let saved = serde_json::to_string(&custom).expect("serialize custom");
        let decoded = crate::AppPreferences::decode_stored(&saved);
        assert!(decoded.unreadable_fields.is_empty());
        assert_eq!(decoded.preferences.keybindings, custom.keybindings);

        // Legacy null-unbind preference JSON continues to decode cleanly.
        let legacy = r#"{"keybindings":[{"context":"Shale","bindings":{"ctrl-b":null}}]}"#;
        let legacy_decoded = crate::AppPreferences::decode_stored(legacy);
        assert!(legacy_decoded.unreadable_fields.is_empty());
        assert_eq!(
            legacy_decoded.preferences.keybindings[0]
                .bindings
                .get("ctrl-b"),
            Some(&KeymapBindingTarget::NoAction)
        );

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
                    KeymapBindingTarget::action("shale::OpenGlobalSearch"),
                ),
                (
                    "ctrl-alt-s".to_owned(),
                    KeymapBindingTarget::action("shale::ToggleSidebar"),
                ),
                ("ctrl-m".to_owned(), KeymapBindingTarget::NoAction),
            ]),
        }];
        let top = vec![KeymapOverrideBlock {
            context: None,
            bindings: BTreeMap::from([
                (
                    " alt-shift-g ".to_owned(),
                    KeymapBindingTarget::action(" shale::OpenGlobalSearch "),
                ),
                (
                    "ctrl-alt-s".to_owned(),
                    KeymapBindingTarget::action("NoAction"),
                ),
            ]),
        }];

        let merged = merge_keymap_overrides(&base, &top);
        assert_eq!(merged.len(), 2);
        assert!(!merged[0].bindings.contains_key("alt-shift-f"));
        assert_eq!(
            merged[0].bindings.get("ctrl-alt-s"),
            Some(&KeymapBindingTarget::action("shale::ToggleSidebar"))
        );
        assert_eq!(
            merged[0].bindings.get("ctrl-m"),
            Some(&KeymapBindingTarget::NoAction)
        );
        assert_eq!(
            merged[1].bindings.get("alt-shift-g"),
            Some(&KeymapBindingTarget::action("shale::OpenGlobalSearch"))
        );
        assert_eq!(
            merged[1].bindings.get("ctrl-alt-s"),
            Some(&KeymapBindingTarget::NoAction)
        );
    }

    #[test]
    fn merge_keymap_overrides_keeps_base_action_when_top_unbinds_and_reuses_its_chord() {
        let base = vec![KeymapOverrideBlock {
            context: Some("Shale".to_owned()),
            bindings: BTreeMap::from([(
                "alt-shift-f".to_owned(),
                KeymapBindingTarget::action("shale::OpenGlobalSearch"),
            )]),
        }];
        let mut top = Vec::new();
        set_action_unbind(&mut top, None, "shale::OpenGlobalSearch", "alt-shift-f");
        set_action_keybinding(&mut top, None, "shale::ToggleArenaBlindMode", "alt-shift-f");

        let merged = merge_keymap_overrides(&base, &top);
        assert_eq!(merged.len(), 3);
        assert_eq!(
            merged[0].bindings.get("alt-shift-f"),
            Some(&KeymapBindingTarget::action("shale::OpenGlobalSearch")),
            "base override must remain so build_keybindings does not resurrect OpenGlobalSearch's default"
        );
        assert_eq!(
            merged[1].bindings.get("alt-shift-f"),
            Some(&KeymapBindingTarget::unbind("shale::OpenGlobalSearch"))
        );
        assert_eq!(
            merged[2].bindings.get("alt-shift-f"),
            Some(&KeymapBindingTarget::action("shale::ToggleArenaBlindMode"))
        );
    }

    #[test]
    fn merge_keymap_overrides_preserves_top_blocks_when_over_limit() {
        let base: Vec<KeymapOverrideBlock> = (0..60)
            .map(|i| KeymapOverrideBlock {
                context: Some(format!("Ctx{i}")),
                bindings: BTreeMap::from([(
                    format!("ctrl-alt-{i}"),
                    KeymapBindingTarget::action("shale::NewChat"),
                )]),
            })
            .collect();
        let top: Vec<KeymapOverrideBlock> = (0..10)
            .map(|i| KeymapOverrideBlock {
                context: Some(format!("Top{i}")),
                bindings: BTreeMap::from([(
                    format!("alt-shift-{i}"),
                    KeymapBindingTarget::action("shale::ToggleSidebar"),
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
                KeymapBindingTarget::action("shale::ToggleSidebar"),
            )]),
        }];
        let top = vec![KeymapOverrideBlock {
            context: None,
            bindings: BTreeMap::from([(
                "alt-shift-b".to_owned(),
                KeymapBindingTarget::action("shale::NewChat"),
            )]),
        }];

        let merged = merge_keymap_overrides(&base, &top);
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].bindings.get("alt-shift-b"),
            Some(&KeymapBindingTarget::action("shale::NewChat"))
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
                    KeymapBindingTarget::action("shale::NewChat"),
                )]),
            },
            KeymapOverrideBlock {
                context: Some("Shale".to_owned()),
                bindings: BTreeMap::from([(
                    "ctrl-alt-b".to_owned(),
                    KeymapBindingTarget::NoAction,
                )]),
            },
            KeymapOverrideBlock {
                context: Some("OtherCtx".to_owned()),
                bindings: BTreeMap::from([(
                    "ctrl-alt-b".to_owned(),
                    KeymapBindingTarget::NoAction,
                )]),
            },
        ];
        set_action_keybinding(&mut blocks, None, "shale::ToggleSidebar", "ctrl-alt-b");
        assert!(
            blocks
                .iter()
                .filter(|b| b.effective_context() == "Shale")
                .all(|b| b.bindings.get("ctrl-alt-b") != Some(&KeymapBindingTarget::NoAction)),
            "stale unbind in Some(\"Shale\") must be removed when binding in None"
        );
        assert!(
            blocks
                .iter()
                .any(|b| b.context.as_deref() == Some("OtherCtx")
                    && b.bindings.get("ctrl-alt-b") == Some(&KeymapBindingTarget::NoAction)),
            "unrelated context unbind must be preserved"
        );
    }

    #[test]
    fn set_keystroke_unbind_scopes_contexts_and_deduplicates_default_context() {
        let mut blocks = vec![KeymapOverrideBlock {
            context: Some("Shale".to_owned()),
            bindings: BTreeMap::from([(
                "ctrl-b".to_owned(),
                KeymapBindingTarget::action("shale::ToggleSidebar"),
            )]),
        }];
        set_keystroke_unbind(&mut blocks, Some("Shale"), "ctrl-b");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].context, None);
        assert_eq!(
            blocks[0].bindings.get("ctrl-b"),
            Some(&KeymapBindingTarget::NoAction)
        );

        set_keystroke_unbind(&mut blocks, Some("Shale > ShaleSidebarList"), "alt-up");
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[1].context.as_deref(),
            Some("Shale > ShaleSidebarList")
        );
        assert_eq!(
            blocks[1].bindings.get("alt-up"),
            Some(&KeymapBindingTarget::NoAction)
        );
    }
}
