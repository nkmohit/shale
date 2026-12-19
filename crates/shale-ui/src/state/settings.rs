//! Provider readiness, MCP tool count, appearance/zoom, presets, cost dashboard, and preferences helpers.

use shale_core::mcp::parse_scoped_tool_key;
use shale_core::{
    AppPreferences, AssistantPreset, BudgetStatus, CostPeriod, CostSummary, ExportFormat,
    McpServerStatus, ModelInfo, PresetId, ProviderConfig, ProviderId, ProviderKind, SpendGuardrail,
    SpendScope, SpendStatus, estimate_turn_cost_usd,
};

use super::ShaleUiState;

impl ShaleUiState {
    /// Looks up the active [`ModelInfo`] from the loaded catalog.
    #[must_use]
    pub fn active_model_info(&self) -> Option<&ModelInfo> {
        self.models
            .iter()
            .find(|m| m.id == self.active_model_id && m.provider_kind == self.active_provider)
            .or_else(|| self.models.iter().find(|m| m.id == self.active_model_id))
    }

    /// Returns a compact display label for the currently selected model.
    #[must_use]
    pub fn active_model_short_name(&self) -> String {
        self.active_model_info().map_or_else(
            || short_model_label(&self.active_model_id),
            |m| m.display_name.clone(),
        )
    }

    /// Returns the currently selected assistant preset, if any.
    #[must_use]
    pub fn active_preset(&self) -> Option<&AssistantPreset> {
        let id = self.active_preset_id?;
        self.presets.iter().find(|p| p.id == id)
    }

    /// Counts total tools exposed across enabled and connected MCP servers.
    #[must_use]
    pub fn connected_mcp_tool_count(&self) -> usize {
        self.mcp_servers
            .iter()
            .filter(|(cfg, _)| cfg.enabled)
            .map(|(_, status)| match status {
                McpServerStatus::Connected { tool_count } => *tool_count,
                _ => 0,
            })
            .sum()
    }

    /// Cycles to the next available model in the catalog.
    pub fn cycle_model(&mut self) {
        if self.models.is_empty() {
            return;
        }
        let idx = self
            .models
            .iter()
            .position(|m| m.id == self.active_model_id && m.provider_kind == self.active_provider)
            .unwrap_or(0);
        let next = &self.models[(idx + 1) % self.models.len()];
        self.active_provider = next.provider_kind;
        self.active_model_id = next.id.clone();
        self.sync_quick_ask_model();
    }

    /// Selects a specific model by provider and model ID.
    pub fn select_model(&mut self, provider: ProviderKind, model_id: impl Into<String>) {
        let provider_id = self
            .providers
            .iter()
            .find(|c| c.kind == provider)
            .map(|c| c.id);
        self.select_model_with_provider(provider_id, provider, model_id);
    }

    /// Selects a specific model by provider instance ID, provider kind, and model ID.
    pub fn select_model_with_provider(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: impl Into<String>,
    ) {
        self.active_provider_id = provider_id;
        self.active_provider = provider;
        self.active_model_id = model_id.into();
        self.sync_quick_ask_model();
    }

    /// Activates a preset by 1-based hotkey slot (`1..=9`), returning its [`PresetId`].
    pub fn select_preset_slot(&mut self, slot: u8) -> Option<PresetId> {
        let preset = self
            .presets
            .iter()
            .find(|p| p.hotkey_slot == Some(slot))
            .cloned()?;
        self.apply_preset(&preset);
        Some(preset.id)
    }

    /// Applies an [`AssistantPreset`]'s model and parameters to active UI state.
    pub fn apply_preset(&mut self, preset: &AssistantPreset) {
        self.active_preset_id = Some(preset.id);
        if let Some(provider) = preset.default_provider {
            self.active_provider = provider;
        }
        if let Some(model) = &preset.default_model {
            self.active_model_id = model.clone();
        }
        self.model_params = preset.default_params.clone();
        if self.model_params.system_prompt.is_none() && !preset.system_prompt.is_empty() {
            self.model_params.system_prompt = Some(preset.system_prompt.clone());
        }
        self.sync_quick_ask_model();
    }

    /// Returns the active base prose font size in pixels (`12.0..=18.0`).
    #[must_use]
    pub fn ui_font_size_px(&self) -> f32 {
        (14.0 * self.ui_font_scale).clamp(12.0, 18.0)
    }

    /// Sets the UI font size in pixels (`12.0..=18.0`) and updates `ui_font_scale`.
    pub fn set_ui_font_px(&mut self, px_size: f32) {
        self.ui_font_scale = px_size.clamp(12.0, 18.0) / 14.0;
    }

    /// Sets the global UI zoom factor (`0.85..=1.40`, i.e. `85%`–`140%`).
    pub fn set_ui_font_scale(&mut self, scale: f32) {
        self.ui_font_scale = if scale.is_finite() {
            scale.clamp(0.85, 1.40)
        } else {
            1.0
        };
    }

    /// Steps the global UI zoom factor by `delta` (typically `±0.05`), snapping to the
    /// nearest `5%` increment and clamping to `0.85..=1.40`.
    pub fn step_ui_font_scale(&mut self, delta: f32) {
        let stepped = ((self.ui_font_scale + delta) * 20.0).round() / 20.0;
        self.set_ui_font_scale(stepped);
    }

    /// Selects a Usage & Cost reporting period and switches `cost_summary` to
    /// the latest real database summary cached for that period (or empty until
    /// the backend responds).
    pub fn select_cost_period(&mut self, period: CostPeriod) {
        self.cost_period = period;
        self.cost_summary = self
            .cost_summaries
            .get(&period)
            .cloned()
            .unwrap_or_default();
    }

    /// Returns the real database cost summary for the currently selected period
    /// (`7d`, `30d`, or `All`), with zero fabricated scaling.
    #[must_use]
    pub fn displayed_cost_summary(&self) -> CostSummary {
        self.cost_summaries
            .get(&self.cost_period)
            .cloned()
            .unwrap_or_else(|| self.cost_summary.clone())
    }

    /// Returns the rolling 30-day ("This month") spend summary for the sidebar
    /// meter, independent of the Settings period selector.
    #[must_use]
    pub fn monthly_cost_summary(&self) -> &CostSummary {
        &self.monthly_cost_summary
    }

    /// Snapshots current workspace settings into a sanitized [`AppPreferences`] ready for persistence.
    #[must_use]
    pub fn to_preferences(&self) -> AppPreferences {
        let mut always_allow: Vec<String> = self
            .always_allow_tools
            .iter()
            .filter(|k| parse_scoped_tool_key(k).is_some())
            .cloned()
            .collect();
        always_allow.sort();

        let mut prefs = AppPreferences {
            send_mode: self.send_mode,
            active_theme_name: self.active_theme_name.clone(),
            is_dark: self.is_dark,
            ui_font_scale: self.ui_font_scale,
            prose_size_px: self.prose_size_px,
            code_size_px: self.code_size_px,
            line_height: self.line_height,
            compact_density: self.compact_density,
            show_perf_chip: self.show_perf_chip,
            sidebar_collapsed: self.sidebar_collapsed,
            inspector_collapsed: self.inspector_collapsed,
            reduced_motion: self.reduced_motion,
            always_visible_focus_rings: self.always_visible_focus_rings,
            monthly_budget_usd: self.monthly_budget_usd,
            budget_warning_pct: self.budget_warning_pct,
            confirm_over_budget_send: self.confirm_over_budget_send,
            auto_title_mode: self.auto_title_mode,
            knowledge_rag_enabled: self.knowledge_rag_enabled,
            global_quick_ask_shortcut: self.global_quick_ask_shortcut.clone(),
            keep_in_tray: self.keep_in_tray,
            knowledge_embeddings: self.knowledge_embeddings.clone(),
            always_allow_tools: always_allow,
            active_provider_id: self.active_provider_id,
            active_provider: self.active_provider,
            active_model_id: self.active_model_id.clone(),
            model_params: self.model_params.clone(),
        };
        prefs.sanitize();
        prefs
    }

    /// Estimates the USD cost for the next turn given `estimated_input_tokens` and the
    /// active model's configured `max_tokens` (falling back to 1024 output tokens).
    #[must_use]
    pub fn estimated_next_turn_cost_usd(&self, estimated_input_tokens: usize) -> Option<f64> {
        let max_out = self.model_params.max_tokens.unwrap_or(1024);
        estimate_turn_cost_usd(
            self.active_provider,
            &self.active_model_id,
            estimated_input_tokens,
            max_out,
        )
    }

    /// Evaluates the current rolling-30-day monthly spend against `monthly_budget_usd`
    /// and `budget_warning_pct`.
    #[must_use]
    pub fn monthly_spend_status(&self) -> SpendStatus {
        if self.monthly_budget_usd <= 0.0 || !self.monthly_budget_usd.is_finite() {
            return SpendStatus::Ok;
        }
        let warning_ratio = (self.budget_warning_pct / 100.0).clamp(0.01, 1.0);
        let guardrail = SpendGuardrail::from_budget_ratio(self.monthly_budget_usd, warning_ratio);
        guardrail
            .evaluate(
                SpendScope::Monthly,
                self.monthly_cost_summary().total_cost_usd,
                0.0,
            )
            .status
    }

    /// Returns a human-readable budget health label (`"healthy"`, `"warning"`, or `"critical"`).
    #[must_use]
    pub const fn budget_status_label(status: BudgetStatus) -> &'static str {
        match status {
            BudgetStatus::Healthy => "healthy",
            BudgetStatus::Warning => "warning",
            BudgetStatus::Critical => "critical",
        }
    }

    /// Returns `true` when `cfg` is ready for requests (local or has an API key configured).
    ///
    /// Multiple `OpenAiCompatible` provider instances track key configuration independently
    /// by [`ProviderId`] via `configured_provider_ids`.
    #[must_use]
    pub fn is_provider_configured(&self, cfg: &ProviderConfig) -> bool {
        if cfg.kind.is_local() {
            return true;
        }
        if self.configured_provider_ids.contains(&cfg.id) {
            return true;
        }
        cfg.kind != ProviderKind::OpenAiCompatible && self.configured_keys.contains(&cfg.kind)
    }

    /// Returns `true` when an `OpenAiCompatible` provider has a non-empty endpoint `base_url`
    /// and can therefore be called without an API key (matching `shale-providers` where
    /// `needs_key = false` for `OpenAiCompatible`, e.g., mock-server, vLLM, llama-server, LocalAI).
    #[must_use]
    fn is_openai_compatible_endpoint_ready(cfg: &ProviderConfig) -> bool {
        cfg.kind == ProviderKind::OpenAiCompatible && !cfg.base_url.trim().is_empty()
    }

    /// Returns `true` when `(provider_id, provider)` is configured and reachable for requests.
    ///
    /// Local providers require an online runtime probe; `OpenAiCompatible` endpoints are ready
    /// with either a stored API key or a configured non-empty `base_url`; cloud providers
    /// require a configured API key.
    #[must_use]
    pub fn is_provider_ready(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
    ) -> bool {
        if provider.is_local() {
            return self.is_local_provider_online(provider);
        }
        if let Some(pid) = provider_id {
            if let Some(cfg) = self.providers.iter().find(|c| c.id == pid) {
                return self.is_provider_configured(cfg)
                    || Self::is_openai_compatible_endpoint_ready(cfg);
            }
            return self.configured_provider_ids.contains(&pid)
                || (provider != ProviderKind::OpenAiCompatible
                    && self.configured_keys.contains(&provider));
        }
        if provider == ProviderKind::OpenAiCompatible {
            return self.providers.iter().any(|c| {
                c.kind == provider
                    && (self.is_provider_configured(c)
                        || Self::is_openai_compatible_endpoint_ready(c))
            }) || self
                .discovered_runtimes
                .iter()
                .any(|r| r.online && r.kind == ProviderKind::OpenAiCompatible);
        }
        self.configured_keys.contains(&provider)
            || self
                .providers
                .iter()
                .any(|c| c.kind == provider && self.is_provider_configured(c))
    }

    /// Returns `active_provider_id` only when its configured [`ProviderKind`] matches `active_provider`.
    #[must_use]
    pub(super) fn matching_active_provider_id(&self) -> Option<ProviderId> {
        let pid = self.active_provider_id?;
        match self.providers.iter().find(|c| c.id == pid) {
            Some(cfg) if cfg.kind == self.active_provider => Some(pid),
            Some(_) => None,
            None => Some(pid),
        }
    }

    /// Returns the first configured/reachable `(provider_id, provider, model_id)` in the workspace.
    #[must_use]
    pub fn first_configured_model_selection(
        &self,
    ) -> Option<(Option<ProviderId>, ProviderKind, String)> {
        for cfg in &self.providers {
            if !self.is_provider_ready(Some(cfg.id), cfg.kind) {
                continue;
            }
            if let Some(model) = self
                .models_by_provider_id
                .get(&cfg.id)
                .and_then(|list| list.first())
            {
                return Some((Some(cfg.id), cfg.kind, model.id.clone()));
            }
            if cfg.kind.is_local()
                && let Some(model) = self
                    .discovered_runtimes
                    .iter()
                    .find(|r| r.online && r.kind == cfg.kind)
                    .and_then(|r| r.models.first())
            {
                return Some((Some(cfg.id), cfg.kind, model.id.clone()));
            }
            if cfg.kind != ProviderKind::OpenAiCompatible
                && let Some(model) = self.models.iter().find(|m| m.provider_kind == cfg.kind)
            {
                return Some((Some(cfg.id), cfg.kind, model.id.clone()));
            }
        }
        for &kind in &self.configured_keys {
            if let Some(model) = self.models.iter().find(|m| m.provider_kind == kind) {
                let pid = self.providers.iter().find(|c| c.kind == kind).map(|c| c.id);
                return Some((pid, kind, model.id.clone()));
            }
        }
        None
    }

    /// Returns a human-readable readiness status label for a provider in the model picker.
    #[must_use]
    pub fn provider_readiness_label(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
    ) -> &'static str {
        let is_ready = self.is_provider_ready(provider_id, provider);
        if provider.is_local() {
            if is_ready {
                "Local · Online"
            } else {
                "Local · Offline"
            }
        } else if provider == ProviderKind::OpenAiCompatible
            && provider_id.is_none()
            && self
                .discovered_runtimes
                .iter()
                .any(|r| r.online && r.kind == ProviderKind::OpenAiCompatible)
        {
            "Local · Online"
        } else if is_ready {
            "Configured"
        } else {
            "No key"
        }
    }

    /// Returns the number of catalog models associated with a specific provider instance.
    #[must_use]
    pub fn provider_model_count(&self, cfg: &ProviderConfig) -> usize {
        if let Some(list) = self.models_by_provider_id.get(&cfg.id) {
            return list.len();
        }
        self.models
            .iter()
            .filter(|m| m.provider_kind == cfg.kind)
            .count()
    }

    /// Returns `true` when a local inference runtime of `kind` was confirmed online by a real probe.
    #[must_use]
    pub fn is_local_provider_online(&self, kind: ProviderKind) -> bool {
        if !kind.is_local() {
            return false;
        }
        if self
            .discovered_runtimes
            .iter()
            .any(|r| r.online && r.kind == kind)
        {
            return true;
        }
        kind == ProviderKind::Ollama && self.local_ollama_detected
    }

    /// Returns the number of live-probed models for a local provider, or `0` when offline
    /// (never counting static fallback catalog entries as detected local models).
    #[must_use]
    pub fn local_provider_model_count(&self, cfg: &ProviderConfig) -> usize {
        if !self.is_local_provider_online(cfg.kind) {
            return 0;
        }
        if let Some(rt) = self
            .discovered_runtimes
            .iter()
            .find(|r| r.online && r.kind == cfg.kind)
        {
            return rt.models.len();
        }
        self.provider_model_count(cfg)
    }

    /// Formats the status badge text shown on a provider card in Settings → Providers.
    #[must_use]
    pub fn provider_status_badge(&self, cfg: &ProviderConfig) -> String {
        if cfg.kind.is_local() {
            if self.is_local_provider_online(cfg.kind) {
                let live_count = self.local_provider_model_count(cfg);
                format!("Local · {}", format_model_count(live_count))
            } else {
                "Local · Not detected".to_owned()
            }
        } else if self.is_provider_configured(cfg) {
            let storage_label = if self.secret_store_volatile {
                "Session only"
            } else {
                "Keychain"
            };
            format!(
                "{storage_label} · {}",
                format_model_count(self.provider_model_count(cfg))
            )
        } else {
            "Not configured".to_owned()
        }
    }
}

/// Formats a model count with grammatically exact singular/plural wording
/// (`"1 model"` vs `"0 models"`, `"2 models"`).
#[must_use]
pub fn format_model_count(count: usize) -> String {
    if count == 1 {
        "1 model".to_owned()
    } else {
        format!("{count} models")
    }
}

/// Derives a safe, path-traversal-free export filename from a conversation title.
///
/// Always produces a descriptive slug (never bare `"conversation.md"` / `"conversation.json"`).
#[must_use]
pub fn sanitized_export_filename(title: &str, format: ExportFormat) -> String {
    let ext = match format {
        ExportFormat::Markdown => "md",
        ExportFormat::Json => "json",
    };
    let mut slug = String::with_capacity(64);
    let mut last_dash = false;
    for ch in title.trim().chars() {
        if slug.len() >= 56 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if (ch == '-' || ch == '_' || ch.is_whitespace()) && !slug.is_empty() && !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let stem = if trimmed.is_empty() || trimmed == "conversation" {
        "shale-thread"
    } else {
        trimmed
    };
    format!("{stem}.{ext}")
}

/// Validates a global shortcut accelerator string in the UI before dispatching
/// [`AppCommand::RebindGlobalShortcut`], checking modifier safety, OS-reserved
/// combinations, and conflicts with built-in Shale keybindings.
pub fn validate_global_shortcut_input(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Shortcut cannot be empty.".to_owned());
    }

    let delimiter = if trimmed.contains('+') {
        '+'
    } else if trimmed.contains('-') && trimmed != "-" {
        '-'
    } else {
        '+'
    };

    let mut has_cmd_or_ctrl = false;
    let mut has_ctrl = false;
    let mut has_alt = false;
    let mut has_shift = false;
    let mut has_super = false;
    let mut key_name: Option<String> = None;

    for part in trimmed.split(delimiter) {
        let token = part.trim();
        if token.is_empty() {
            return Err("Shortcut contains an empty segment.".to_owned());
        }
        match token.to_ascii_lowercase().as_str() {
            "cmdorctrl" | "commandorcontrol" | "primary" => has_cmd_or_ctrl = true,
            "ctrl" | "control" => has_ctrl = true,
            "alt" | "option" | "opt" => has_alt = true,
            "shift" => has_shift = true,
            "super" | "meta" | "cmd" | "command" | "win" | "windows" | "logo" => has_super = true,
            other => {
                if key_name.is_some() {
                    return Err(format!(
                        "Shortcut cannot contain multiple keys ('{token}')."
                    ));
                }
                let canonical = match other {
                    "space" | "spacebar" => "Space".to_owned(),
                    "enter" | "return" => "Enter".to_owned(),
                    "tab" => "Tab".to_owned(),
                    "escape" | "esc" => "Escape".to_owned(),
                    "backspace" | "bksp" => "Backspace".to_owned(),
                    "delete" | "del" => "Delete".to_owned(),
                    "up" | "arrowup" => "Up".to_owned(),
                    "down" | "arrowdown" => "Down".to_owned(),
                    "left" | "arrowleft" => "Left".to_owned(),
                    "right" | "arrowright" => "Right".to_owned(),
                    "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10"
                    | "f11" | "f12" => other.to_ascii_uppercase(),
                    s if s.len() == 1
                        && s.as_bytes()
                            .first()
                            .is_some_and(|b| b.is_ascii_alphanumeric()) =>
                    {
                        s.to_ascii_uppercase()
                    }
                    _ => return Err(format!("Unsupported key token '{token}'.")),
                };
                key_name = Some(canonical);
            }
        }
    }

    let key = key_name.ok_or_else(|| "Shortcut must include a non-modifier key.".to_owned())?;
    let has_primary = has_cmd_or_ctrl || has_ctrl || has_alt || has_super;
    let is_fn_key = key.starts_with('F') && key.len() >= 2;

    if !has_primary && !is_fn_key {
        return Err(
            "Global shortcut requires a primary modifier (Ctrl, Alt, or Super/Cmd).".to_owned(),
        );
    }

    let mut parts: Vec<&str> = Vec::with_capacity(6);
    if has_cmd_or_ctrl {
        parts.push("CmdOrCtrl");
    }
    if has_ctrl {
        parts.push("Ctrl");
    }
    if has_alt {
        parts.push("Alt");
    }
    if has_shift {
        parts.push("Shift");
    }
    if has_super {
        parts.push("Super");
    }
    parts.push(&key);
    let canonical = parts.join("+");

    // Check OS-reserved shortcuts.
    let eff_ctrl = has_ctrl || (has_cmd_or_ctrl && !cfg!(target_os = "macos"));
    let eff_super = has_super || (has_cmd_or_ctrl && cfg!(target_os = "macos"));

    if eff_ctrl && has_alt && !has_shift && !eff_super && (key == "Delete" || key == "Backspace") {
        return Err(format!("{canonical} is reserved by the operating system."));
    }
    if has_alt && !eff_ctrl && !has_shift && !eff_super && (key == "F4" || key == "Tab") {
        return Err(format!("{canonical} is reserved by the operating system."));
    }
    if eff_super
        && !eff_ctrl
        && !has_alt
        && !has_shift
        && (key == "Q" || key == "Tab" || key == "L")
    {
        return Err(format!("{canonical} is reserved by the operating system."));
    }
    if eff_ctrl && has_shift && !has_alt && !eff_super && key == "Escape" {
        return Err(format!("{canonical} is reserved by the operating system."));
    }

    // Check conflicts with Shale's built-in in-app shortcuts.
    let single_primary = if cfg!(target_os = "macos") {
        eff_super && !eff_ctrl && !has_alt
    } else {
        eff_ctrl && !eff_super && !has_alt
    };
    if single_primary && !has_shift {
        let conflicting_action = match key.as_str() {
            "K" => Some("Command Palette"),
            "N" => Some("New Conversation"),
            "F" => Some("Find in Chat"),
            "E" => Some("Edit & Branch"),
            "B" => Some("Toggle Sidebar"),
            "I" => Some("Toggle Inspector"),
            _ => None,
        };
        if let Some(action) = conflicting_action {
            return Err(format!(
                "Conflicts with Shale's built-in '{action}' shortcut ({}).",
                format_global_shortcut_display(&canonical)
            ));
        }
    }
    if single_primary && has_shift {
        let conflicting_action = match key.as_str() {
            "A" => Some("Multi-Model Arena"),
            "T" => Some("Toggle Theme"),
            _ => None,
        };
        if let Some(action) = conflicting_action {
            return Err(format!(
                "Conflicts with Shale's built-in '{action}' shortcut ({}).",
                format_global_shortcut_display(&canonical)
            ));
        }
    }

    Ok(canonical)
}

/// Formats a canonical global shortcut (e.g. `"CmdOrCtrl+Shift+Space"`) for display
/// on the current platform (`"⌘⇧Space"` on macOS, `"Ctrl+Shift+Space"` elsewhere).
#[must_use]
pub fn format_global_shortcut_display(canonical: &str) -> String {
    let trimmed = canonical.trim();
    if trimmed.is_empty() {
        return if cfg!(target_os = "macos") {
            "⌘⇧Space".to_owned()
        } else {
            "Ctrl+Shift+Space".to_owned()
        };
    }
    if cfg!(target_os = "macos") {
        let mut out = String::with_capacity(trimmed.len());
        for part in trimmed.split('+') {
            match part.trim().to_ascii_lowercase().as_str() {
                "cmdorctrl" | "super" | "cmd" | "command" | "meta" => out.push('⌘'),
                "ctrl" | "control" => out.push('⌃'),
                "alt" | "option" | "opt" => out.push('⌥'),
                "shift" => out.push('⇧'),
                other => out.push_str(part.trim().if_empty(other)),
            }
        }
        out
    } else {
        trimmed
            .split('+')
            .map(|part| match part.trim().to_ascii_lowercase().as_str() {
                "cmdorctrl" | "commandorcontrol" | "primary" | "ctrl" | "control" => "Ctrl",
                "alt" | "option" | "opt" => "Alt",
                "shift" => "Shift",
                "super" | "meta" | "cmd" | "command" | "win" | "windows" => {
                    if cfg!(target_os = "windows") {
                        "Win"
                    } else {
                        "Super"
                    }
                }
                _ => part.trim(),
            })
            .collect::<Vec<_>>()
            .join("+")
    }
}

trait StrIfEmptyExt {
    fn if_empty<'a>(&'a self, fallback: &'a str) -> &'a str;
}

impl StrIfEmptyExt for str {
    fn if_empty<'a>(&'a self, fallback: &'a str) -> &'a str {
        if self.is_empty() { fallback } else { self }
    }
}

/// Shortens verbose preset titles into crisp, un-truncated labels for the sticky composer pill.
#[must_use]
pub fn short_preset_label(name: &str) -> String {
    let trimmed = name.trim();
    match trimmed {
        "General Assistant" | "General" => "General".into(),
        "Rust & Systems Engineer" => "Systems".into(),
        "Code Reviewer" => "Reviewer".into(),
        "Technical Writer" => "Writer".into(),
        "Research Analyst" => "Research".into(),
        other if other.chars().count() <= 14 => other.to_owned(),
        other => {
            if let Some(first_word) = other.split_whitespace().next()
                && first_word.chars().count() >= 4
                && first_word.chars().count() <= 14
            {
                first_word.to_owned()
            } else {
                let prefix: String = other.chars().take(12).collect();
                format!("{prefix}…")
            }
        }
    }
}

/// Normalizes an HTTP endpoint URL for case-insensitive, trailing-slash-agnostic comparison.
pub(super) fn normalize_endpoint_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// Shortens long model identifiers into compact pill labels.
#[must_use]
pub fn short_model_label(model_id: &str) -> String {
    let stripped = model_id
        .strip_prefix("anthropic/")
        .or_else(|| model_id.strip_prefix("openai/"))
        .or_else(|| model_id.strip_prefix("google/"))
        .unwrap_or(model_id);
    if stripped.chars().count() > 26 {
        let prefix: String = stripped.chars().take(23).collect();
        format!("{prefix}...")
    } else {
        stripped.to_owned()
    }
}
