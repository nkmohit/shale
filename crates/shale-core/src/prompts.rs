//! Slash-command prompt library and safe single-pass template variable engine.
//!
//! Provides curated developer prompt templates (`/explain`, `/refactor`, `/review`,
//! `/test`, `/summarize`, `/fix`, `/sql`, `/commit`), zero-dependency single-pass
//! `{{variable}}` / `{{variable|default}}` substitution with escaped delimiter handling,
//! variable discovery, fuzzy prefix search, and versioned JSON import/export.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Current schema version for [`PromptLibraryExport`] JSON payloads.
pub const PROMPT_LIBRARY_SCHEMA_VERSION: u32 = 1;

/// Built-in variable names automatically populated from host/UI context when available.
pub const BUILTIN_PROMPT_VARIABLES: &[&str] = &["clipboard", "date", "model", "selection"];

/// Errors returned by prompt library CRUD and JSON import/export operations.
#[derive(Debug, Error)]
pub enum PromptError {
    /// Command identifier is empty or contains invalid characters.
    #[error("invalid slash command '{0}': must contain ASCII alphanumeric, '-', or '_' characters")]
    InvalidCommand(String),

    /// Template title is empty.
    #[error("prompt template title must not be empty")]
    EmptyTitle,

    /// Template body is empty.
    #[error("prompt template body must not be empty")]
    EmptyBody,

    /// One or more required variables had no value and no default during strict rendering.
    #[error("missing required template variables: {}", .0.join(", "))]
    MissingVariables(Vec<String>),

    /// Imported JSON schema version is newer than supported.
    #[error("unsupported prompt library schema version {found} (max supported {supported})")]
    UnsupportedSchemaVersion { found: u32, supported: u32 },

    /// Another template with a different ID already uses this slash command.
    #[error("slash command '{0}' is already in use by another template")]
    DuplicateCommand(String),

    /// JSON serialization or deserialization failure.
    #[error("prompt library json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// High-level grouping for organizing prompt templates in pickers and settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PromptCategory {
    Coding,
    Review,
    Debugging,
    Testing,
    Writing,
    Data,
    Git,
    #[default]
    Custom,
}

impl PromptCategory {
    /// All prompt categories in display order.
    pub const ALL: &'static [Self] = &[
        Self::Coding,
        Self::Review,
        Self::Debugging,
        Self::Testing,
        Self::Writing,
        Self::Data,
        Self::Git,
        Self::Custom,
    ];

    /// Parses a stored category string case-insensitively, defaulting to [`Self::Custom`].
    #[must_use]
    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "coding" => Self::Coding,
            "review" => Self::Review,
            "debugging" => Self::Debugging,
            "testing" => Self::Testing,
            "writing" => Self::Writing,
            "data" => Self::Data,
            "git" => Self::Git,
            _ => Self::Custom,
        }
    }

    /// Human-readable title-cased label for UI chips and selectors.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Coding => "Coding",
            Self::Review => "Review",
            Self::Debugging => "Debugging",
            Self::Testing => "Testing",
            Self::Writing => "Writing",
            Self::Data => "Data",
            Self::Git => "Git",
            Self::Custom => "Custom",
        }
    }
}

impl fmt::Display for PromptCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Coding => "coding",
            Self::Review => "review",
            Self::Debugging => "debugging",
            Self::Testing => "testing",
            Self::Writing => "writing",
            Self::Data => "data",
            Self::Git => "git",
            Self::Custom => "custom",
        };
        f.write_str(label)
    }
}

/// Descriptor for a `{{variable}}` discovered inside a prompt template body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptVariable {
    /// Canonical variable name (trimmed).
    pub name: String,
    /// Optional fallback value from `{{name|fallback}}` or `{{name|default=fallback}}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    /// `true` if `name` is a known runtime built-in (`clipboard`, `date`, `model`, `selection`).
    pub is_builtin: bool,
    /// Number of times this variable appears in the template body.
    pub occurrences: usize,
}

/// Runtime built-in variable values supplied by the host application when expanding a template.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptBuiltinContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<String>,
}

impl PromptBuiltinContext {
    /// Looks up a built-in variable value by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        match name {
            "clipboard" => self.clipboard.as_deref(),
            "date" => self.date.as_deref(),
            "model" => self.model.as_deref(),
            "selection" => self.selection.as_deref(),
            _ => None,
        }
    }
}

/// Output of a single-pass template rendering operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedPrompt {
    /// Final rendered prompt text.
    pub text: String,
    /// Variable names substituted from caller-supplied values (unique, encounter order).
    pub resolved_variables: Vec<String>,
    /// Variable names filled via their inline default value (unique, encounter order).
    pub used_defaults: Vec<String>,
    /// Variable names with neither a supplied value nor a default (left intact in `text`).
    pub unresolved_variables: Vec<String>,
}

impl RenderedPrompt {
    /// Returns `true` when every variable in the template was resolved via input or default.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.unresolved_variables.is_empty()
    }
}

/// Reusable slash-command prompt template with parameterized `{{variable}}` placeholders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptTemplate {
    /// Stable identifier (e.g. `"builtin:explain"` or a custom UUID/slug).
    pub id: String,
    /// Normalized slash command including leading `/` (e.g. `"/explain"`).
    pub command: String,
    /// Human-readable display title.
    pub title: String,
    /// Concise summary shown in slash-command pickers.
    #[serde(default)]
    pub description: String,
    /// Logical category for grouping and filtering.
    #[serde(default)]
    pub category: PromptCategory,
    /// Template body containing optional `{{variable}}` or `{{variable|default}}` placeholders.
    pub body: String,
    /// Searchable keyword tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Kept only so that stored libraries and JSON exports keep their value.
    ///
    /// Templates are offered under every preset; nothing filters by this flag.
    #[serde(default = "default_true")]
    pub is_global: bool,
    /// Whether this template ships as a curated built-in default.
    #[serde(default)]
    pub is_builtin: bool,
    /// Monotonic invocation counter used to boost frequently used prompts in search.
    #[serde(default)]
    pub use_count: u64,
    /// Last modification timestamp in Unix milliseconds.
    #[serde(default)]
    pub updated_at: i64,
}

const fn default_true() -> bool {
    true
}

impl PromptTemplate {
    /// Creates a new custom prompt template, normalizing `command` to lowercase with a leading `/`.
    #[must_use]
    pub fn new(
        command: impl Into<String>,
        title: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        let normalized = normalize_command(&command.into());
        let slug = normalized.trim_start_matches('/').to_owned();
        Self {
            id: format!("custom:{slug}"),
            command: normalized,
            title: title.into(),
            description: String::new(),
            category: PromptCategory::Custom,
            body: body.into(),
            tags: Vec::new(),
            is_global: true,
            is_builtin: false,
            use_count: 0,
            updated_at: 0,
        }
    }

    /// Returns the command slug without its leading `/`.
    #[must_use]
    pub fn slug(&self) -> &str {
        self.command.trim_start_matches('/')
    }

    /// Validates that the template has a well-formed command slug, title, and body.
    pub fn validate(&self) -> Result<(), PromptError> {
        let slug = self.slug();
        if !is_valid_slug(slug) {
            return Err(PromptError::InvalidCommand(self.command.clone()));
        }
        if self.title.trim().is_empty() {
            return Err(PromptError::EmptyTitle);
        }
        if self.body.trim().is_empty() {
            return Err(PromptError::EmptyBody);
        }
        Ok(())
    }

    /// Discovers all distinct `{{variable}}` placeholders in order of first appearance.
    ///
    /// Repeated variables are deduplicated while retaining the first declared default
    /// value and counting total occurrences.
    #[must_use]
    pub fn variables(&self) -> Vec<PromptVariable> {
        discover_template_variables(&self.body)
    }

    /// Returns only non-builtin variables that can be prompted from the user.
    #[must_use]
    pub fn user_variables(&self) -> Vec<PromptVariable> {
        self.variables()
            .into_iter()
            .filter(|v| !v.is_builtin)
            .collect()
    }

    /// Returns the variables the user has to be asked for, in template order: every
    /// non-builtin variable, and each built-in with neither a value in `builtins` nor a default.
    #[must_use]
    pub fn variables_to_ask(&self, builtins: &PromptBuiltinContext) -> Vec<PromptVariable> {
        self.variables()
            .into_iter()
            .filter(|v| {
                !v.is_builtin || (v.default_value.is_none() && builtins.get(&v.name).is_none())
            })
            .collect()
    }

    /// Renders the template in a single non-recursive pass using caller-provided `values`.
    ///
    /// Values inserted for one placeholder are copied verbatim and are never re-parsed
    /// for nested `{{...}}` sequences.
    #[must_use]
    pub fn render(&self, values: &BTreeMap<String, String>) -> RenderedPrompt {
        render_template_with(&self.body, |name| values.get(name).map(String::as_str))
    }

    /// Renders the template using user `values` first, falling back to `builtins`
    /// (`clipboard`, `date`, `model`, `selection`), and finally inline defaults.
    #[must_use]
    pub fn render_with_context(
        &self,
        values: &BTreeMap<String, String>,
        builtins: &PromptBuiltinContext,
    ) -> RenderedPrompt {
        render_template_with(&self.body, |name| {
            values
                .get(name)
                .map(String::as_str)
                .or_else(|| builtins.get(name))
        })
    }

    /// Renders the template strictly, returning [`PromptError::MissingVariables`] if any
    /// placeholder has neither a supplied value nor an inline default.
    pub fn render_strict(&self, values: &BTreeMap<String, String>) -> Result<String, PromptError> {
        let rendered = self.render(values);
        if rendered.unresolved_variables.is_empty() {
            Ok(rendered.text)
        } else {
            Err(PromptError::MissingVariables(rendered.unresolved_variables))
        }
    }
}

/// Result entry returned by [`PromptLibrary::search`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptSearchMatch<'a> {
    /// Matched prompt template.
    pub template: &'a PromptTemplate,
    /// Deterministic relevance score (higher is a stronger match).
    pub score: u32,
}

/// Conflict resolution strategy for [`PromptLibrary::import_json`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptImportMode {
    /// Insert new commands and overwrite existing entries with the same normalized command.
    #[default]
    Merge,
    /// Insert only commands that do not already exist in the library.
    SkipExisting,
    /// Replace all existing templates in the library with the imported set.
    Replace,
}

/// Summary counters returned by [`PromptLibrary::import_json`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PromptImportReport {
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
}

/// Versioned JSON container produced by [`PromptLibrary::export_json`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptLibraryExport {
    pub schema_version: u32,
    pub templates: Vec<PromptTemplate>,
}

/// In-memory slash-command prompt library supporting CRUD, fuzzy prefix search,
/// usage frequency tracking, and portable JSON import/export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptLibrary {
    templates: Vec<PromptTemplate>,
}

impl Default for PromptLibrary {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl PromptLibrary {
    /// Creates an empty prompt library with no built-in templates.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            templates: Vec::new(),
        }
    }

    /// Creates a prompt library from an explicit list of templates.
    #[must_use]
    pub fn from_templates(templates: Vec<PromptTemplate>) -> Self {
        Self { templates }
    }

    /// Creates a prompt library pre-populated with curated developer defaults
    /// (`/explain`, `/refactor`, `/review`, `/test`, `/summarize`, `/fix`, `/sql`, `/commit`).
    #[must_use]
    pub fn with_defaults() -> Self {
        Self {
            templates: builtin_prompt_templates(),
        }
    }

    /// Returns the number of templates in the library.
    #[must_use]
    pub fn len(&self) -> usize {
        self.templates.len()
    }

    /// Returns `true` if the library contains no templates.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.templates.is_empty()
    }

    /// Returns all templates in deterministic storage order.
    #[must_use]
    pub fn all(&self) -> &[PromptTemplate] {
        &self.templates
    }

    /// Looks up a template by command (accepts both `"/review"` and `"review"`, case-insensitive).
    #[must_use]
    pub fn get(&self, command_or_slug: &str) -> Option<&PromptTemplate> {
        let normalized = normalize_command(command_or_slug);
        self.templates.iter().find(|t| t.command == normalized)
    }

    /// Inserts a new template or updates an existing one matching `template.id`.
    ///
    /// Mirrors SQLite's `PRIMARY KEY(id)` + `UNIQUE(slug)` invariants: returns
    /// [`PromptError::DuplicateCommand`] if a different template ID already owns
    /// the normalized command slug.
    pub fn upsert(&mut self, mut template: PromptTemplate) -> Result<(), PromptError> {
        template.command = normalize_command(&template.command);
        if template.id.trim().is_empty() {
            template.id = format!("custom:{}", template.slug());
        }
        template.validate()?;

        if self
            .templates
            .iter()
            .any(|t| t.command == template.command && t.id != template.id)
        {
            return Err(PromptError::DuplicateCommand(template.command));
        }

        if let Some(existing) = self.templates.iter_mut().find(|t| t.id == template.id) {
            *existing = template;
        } else {
            self.templates.push(template);
        }
        Ok(())
    }

    /// Removes a template by command or slug, returning it if found.
    pub fn remove(&mut self, command_or_slug: &str) -> Option<PromptTemplate> {
        let normalized = normalize_command(command_or_slug);
        let idx = self
            .templates
            .iter()
            .position(|t| t.command == normalized)?;
        Some(self.templates.remove(idx))
    }

    /// Increments the usage counter of the matching template, returning `true` if found.
    pub fn record_use(&mut self, command_or_slug: &str) -> bool {
        let normalized = normalize_command(command_or_slug);
        if let Some(tpl) = self.templates.iter_mut().find(|t| t.command == normalized) {
            tpl.use_count = tpl.use_count.saturating_add(1);
            true
        } else {
            false
        }
    }

    /// Fuzzy-prefix searches templates across command slug, title, tags, and description.
    ///
    /// An empty or `/` query returns every template ranked by `use_count` descending,
    /// then command name ascending.
    #[must_use]
    pub fn search(&self, query: &str) -> Vec<PromptSearchMatch<'_>> {
        let needle = query.trim().trim_start_matches('/').to_ascii_lowercase();
        let mut matches: Vec<PromptSearchMatch<'_>> = if needle.is_empty() {
            self.templates
                .iter()
                .map(|template| PromptSearchMatch {
                    template,
                    score: u32::try_from(template.use_count.min(u64::from(u32::MAX)))
                        .unwrap_or(u32::MAX),
                })
                .collect()
        } else {
            self.templates
                .iter()
                .filter_map(|template| {
                    score_template(template, &needle)
                        .map(|score| PromptSearchMatch { template, score })
                })
                .collect()
        };

        matches.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.template.use_count.cmp(&a.template.use_count))
                .then_with(|| a.template.command.cmp(&b.template.command))
        });
        matches
    }

    /// Serializes the library as a pretty-printed versioned JSON document.
    pub fn export_json(&self) -> Result<String, PromptError> {
        let payload = PromptLibraryExport {
            schema_version: PROMPT_LIBRARY_SCHEMA_VERSION,
            templates: self.templates.clone(),
        };
        Ok(serde_json::to_string_pretty(&payload)?)
    }

    /// Imports templates from either a versioned [`PromptLibraryExport`] object or a raw
    /// JSON array of [`PromptTemplate`] entries.
    ///
    /// Validation runs atomically across all incoming templates before mutating `self`,
    /// so a malformed entry leaves the existing library untouched.
    pub fn import_json(
        &mut self,
        json: &str,
        mode: PromptImportMode,
    ) -> Result<PromptImportReport, PromptError> {
        let parsed_templates = parse_import_payload(json)?;

        let mut normalized_batch = Vec::with_capacity(parsed_templates.len());
        let mut seen_commands = HashSet::new();
        for mut tpl in parsed_templates {
            tpl.command = normalize_command(&tpl.command);
            if tpl.id.trim().is_empty() {
                tpl.id = format!("imported:{}", tpl.slug());
            }
            tpl.validate()?;
            // If the payload itself duplicates a command, keep the latest definition.
            if seen_commands.contains(&tpl.command) {
                if let Some(prev) = normalized_batch
                    .iter_mut()
                    .find(|existing: &&mut PromptTemplate| existing.command == tpl.command)
                {
                    *prev = tpl;
                }
            } else {
                seen_commands.insert(tpl.command.clone());
                normalized_batch.push(tpl);
            }
        }

        let mut report = PromptImportReport::default();
        if mode == PromptImportMode::Replace {
            self.templates.clear();
        }

        for mut tpl in normalized_batch {
            if let Some(idx) = self.templates.iter().position(|t| t.command == tpl.command) {
                match mode {
                    PromptImportMode::Merge | PromptImportMode::Replace => {
                        if self.has_id_collision(&tpl.id, Some(idx)) {
                            tpl.id = self.allocate_unique_id("imported", tpl.slug(), Some(idx));
                        }
                        self.templates[idx] = tpl;
                        report.updated += 1;
                    }
                    PromptImportMode::SkipExisting => {
                        report.skipped += 1;
                    }
                }
            } else {
                if self.has_id_collision(&tpl.id, None) {
                    tpl.id = self.allocate_unique_id("imported", tpl.slug(), None);
                }
                self.templates.push(tpl);
                report.added += 1;
            }
        }

        Ok(report)
    }

    /// Returns `true` if another template (excluding `ignore_idx`) already owns `id`.
    fn has_id_collision(&self, id: &str, ignore_idx: Option<usize>) -> bool {
        self.templates
            .iter()
            .enumerate()
            .any(|(i, t)| Some(i) != ignore_idx && t.id == id)
    }

    /// Generates a deterministic unique template ID (`{prefix}:{slug}`, `{prefix}:{slug}-2`, ...)
    /// that does not collide with any existing template (excluding `ignore_idx`).
    #[must_use]
    pub fn allocate_unique_id(
        &self,
        prefix: &str,
        slug: &str,
        ignore_idx: Option<usize>,
    ) -> String {
        let base = format!("{prefix}:{slug}");
        if !self.has_id_collision(&base, ignore_idx) {
            return base;
        }
        let mut suffix = 2usize;
        loop {
            let candidate = format!("{base}-{suffix}");
            if !self.has_id_collision(&candidate, ignore_idx) {
                return candidate;
            }
            suffix = suffix.saturating_add(1);
        }
    }
}

/// Parses a composer slash-command invocation like `"/review focus on async"` into
/// `(normalized_command, trailing_argument)`.
///
/// An argument that starts on its own line keeps the indentation of its first line, because it
/// is often pasted code.
#[must_use]
pub fn parse_slash_invocation(input: &str) -> Option<(String, &str)> {
    let trimmed = input.trim_start();
    let rest = trimmed.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    let split_idx = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
    let slug = rest.get(..split_idx)?;
    if !is_valid_slug(slug) {
        return None;
    }
    let tail = rest.get(split_idx..).unwrap_or("").trim_end();
    let blank_len = tail.len() - tail.trim_start().len();
    let argument_start = tail
        .get(..blank_len)
        .and_then(|blank| blank.rfind('\n'))
        .map_or(blank_len, |newline| newline + 1);
    Some((
        normalize_command(slug),
        tail.get(argument_start..).unwrap_or(""),
    ))
}

/// Returns the curated built-in developer prompt templates.
#[must_use]
pub fn builtin_prompt_templates() -> Vec<PromptTemplate> {
    vec![
        PromptTemplate {
            id: "builtin:explain".into(),
            command: "/explain".into(),
            title: "Explain Code or Concept".into(),
            description: "Break down how code works, invariants, complexity, and gotchas.".into(),
            category: PromptCategory::Coding,
            body: "Explain the following {{language|Rust}} code for a {{audience|senior engineer}}. Cover control flow, key invariants, time/space complexity, and subtle edge cases:\n\n```{{language|Rust}}\n{{code}}\n```".into(),
            tags: vec!["code".into(), "architecture".into(), "learn".into()],
            is_global: true,
            is_builtin: true,
            use_count: 0,
            updated_at: 0,
        },
        PromptTemplate {
            id: "builtin:refactor".into(),
            command: "/refactor".into(),
            title: "Refactor Code".into(),
            description: "Improve clarity, modularity, and performance without changing behavior.".into(),
            category: PromptCategory::Coding,
            body: "Refactor the following {{language|Rust}} code to optimize for {{goal|clarity, safety, and maintainability}} while preserving external behavior. Concisely explain each structural change:\n\n```{{language|Rust}}\n{{code}}\n```".into(),
            tags: vec!["clean".into(), "idiomatic".into(), "optimize".into()],
            is_global: true,
            is_builtin: true,
            use_count: 0,
            updated_at: 0,
        },
        PromptTemplate {
            id: "builtin:review".into(),
            command: "/review".into(),
            title: "Deep Code Review".into(),
            description: "Audit for correctness bugs, security flaws, concurrency races, and edge cases.".into(),
            category: PromptCategory::Review,
            body: "Perform a rigorous code review focused on {{focus|correctness, security, concurrency, and error handling}}. Group findings by severity (Critical, High, Medium, Nit) and propose minimal fixes:\n\n{{code}}".into(),
            tags: vec!["audit".into(), "security".into(), "pr".into()],
            is_global: true,
            is_builtin: true,
            use_count: 0,
            updated_at: 0,
        },
        PromptTemplate {
            id: "builtin:test".into(),
            command: "/test".into(),
            title: "Generate Unit & Edge-Case Tests".into(),
            description: "Write thorough tests covering happy paths, boundaries, and failure modes.".into(),
            category: PromptCategory::Testing,
            body: "Write comprehensive {{framework|unit}} tests in {{language|Rust}} for the code below. Cover happy paths, empty/boundary inputs, Unicode/malformed inputs, and error conditions:\n\n```{{language|Rust}}\n{{code}}\n```".into(),
            tags: vec!["qa".into(), "unit".into(), "coverage".into()],
            is_global: true,
            is_builtin: true,
            use_count: 0,
            updated_at: 0,
        },
        PromptTemplate {
            id: "builtin:summarize".into(),
            command: "/summarize".into(),
            title: "Summarize Concisely".into(),
            description: "Distill long notes, transcripts, or specs into structured takeaways.".into(),
            category: PromptCategory::Writing,
            body: "Summarize the content below as {{format|concise bullet points}} ({{length|5 bullets max}}). Highlight key decisions, risks, and open action items:\n\n{{text}}".into(),
            tags: vec!["tldr".into(), "notes".into(), "digest".into()],
            is_global: true,
            is_builtin: true,
            use_count: 0,
            updated_at: 0,
        },
        PromptTemplate {
            id: "builtin:fix".into(),
            command: "/fix".into(),
            title: "Diagnose & Fix Bug".into(),
            description: "Identify root cause from an error message and produce a minimal patch.".into(),
            category: PromptCategory::Debugging,
            body: "Diagnose the root cause of the error below and provide the minimal, safest fix.\n\nError:\n```\n{{error}}\n```\n\nRelevant code:\n```{{language|Rust}}\n{{code}}\n```".into(),
            tags: vec!["debug".into(), "bug".into(), "error".into(), "patch".into()],
            is_global: true,
            is_builtin: true,
            use_count: 0,
            updated_at: 0,
        },
        PromptTemplate {
            id: "builtin:sql".into(),
            command: "/sql".into(),
            title: "Write or Optimize SQL".into(),
            description: "Generate safe parameterized SQL with index recommendations.".into(),
            category: PromptCategory::Data,
            body: "Write an efficient {{dialect|PostgreSQL}} query for the task below. Avoid N+1 patterns, prefer parameterized predicates, and suggest supporting indexes if helpful.\n\nSchema:\n{{schema|infer reasonable tables}}\n\nTask:\n{{task}}".into(),
            tags: vec!["database".into(), "query".into(), "sqlite".into(), "postgres".into()],
            is_global: true,
            is_builtin: true,
            use_count: 0,
            updated_at: 0,
        },
        PromptTemplate {
            id: "builtin:commit".into(),
            command: "/commit".into(),
            title: "Draft Commit Message".into(),
            description: "Craft a crisp Conventional Commit subject and body from a diff.".into(),
            category: PromptCategory::Git,
            body: "Write a {{style|Conventional Commit}} message (imperative subject <= 72 chars + concise bullet body explaining why) for the following diff:\n\n```diff\n{{diff}}\n```".into(),
            tags: vec!["git".into(), "conventional".into(), "changelog".into()],
            is_global: true,
            is_builtin: true,
            use_count: 0,
            updated_at: 0,
        },
    ]
}

/// Discovers all unique `{{variable}}` / `{{variable|default}}` placeholders in `template`.
#[must_use]
pub fn discover_template_variables(template: &str) -> Vec<PromptVariable> {
    let mut vars: Vec<PromptVariable> = Vec::new();
    let mut index_by_name: BTreeMap<String, usize> = BTreeMap::new();

    for token in scan_template_tokens(template) {
        if let TemplateToken::Placeholder {
            name,
            default_value,
            ..
        } = token
        {
            if let Some(&idx) = index_by_name.get(name) {
                if let Some(entry) = vars.get_mut(idx) {
                    entry.occurrences = entry.occurrences.saturating_add(1);
                    if entry.default_value.is_none()
                        && let Some(def) = default_value
                    {
                        entry.default_value = Some(def.to_owned());
                    }
                }
            } else {
                let idx = vars.len();
                index_by_name.insert(name.to_owned(), idx);
                vars.push(PromptVariable {
                    name: name.to_owned(),
                    default_value: default_value.map(str::to_owned),
                    is_builtin: is_builtin_variable(name),
                    occurrences: 1,
                });
            }
        }
    }

    vars
}

/// Renders `template` in a single non-recursive pass using `resolver` to supply variable values.
///
/// Escaped `\{{...}}` sequences render as literal `{{...}}`. Unclosed or malformed `{{`
/// sequences are preserved verbatim without panicking. A default declared on one occurrence of a
/// variable applies to its other occurrences too, as in [`discover_template_variables`].
#[must_use]
pub fn render_template_with<'a, F>(template: &str, resolver: F) -> RenderedPrompt
where
    F: Fn(&str) -> Option<&'a str>,
{
    let mut out = String::with_capacity(template.len());
    let mut resolved = Vec::new();
    let mut resolved_seen = HashSet::new();
    let mut defaults = Vec::new();
    let mut defaults_seen = HashSet::new();
    let mut unresolved = Vec::new();
    let mut unresolved_seen = HashSet::new();

    let tokens = scan_template_tokens(template);
    let mut declared_defaults: BTreeMap<&str, &str> = BTreeMap::new();
    for token in &tokens {
        if let TemplateToken::Placeholder {
            name,
            default_value: Some(default_value),
            ..
        } = token
        {
            declared_defaults.entry(name).or_insert(default_value);
        }
    }

    for token in tokens {
        match token {
            TemplateToken::Literal(text) => out.push_str(text),
            TemplateToken::Placeholder {
                raw,
                name,
                default_value,
            } => {
                if let Some(val) = resolver(name) {
                    out.push_str(val);
                    if resolved_seen.insert(name) {
                        resolved.push(name.to_owned());
                    }
                } else if let Some(def) =
                    default_value.or_else(|| declared_defaults.get(name).copied())
                {
                    out.push_str(def);
                    if defaults_seen.insert(name) {
                        defaults.push(name.to_owned());
                    }
                } else {
                    out.push_str(raw);
                    if unresolved_seen.insert(name) {
                        unresolved.push(name.to_owned());
                    }
                }
            }
        }
    }

    RenderedPrompt {
        text: out,
        resolved_variables: resolved,
        used_defaults: defaults,
        unresolved_variables: unresolved,
    }
}

/// Returns `true` if `name` is one of [`BUILTIN_PROMPT_VARIABLES`].
#[must_use]
pub fn is_builtin_variable(name: &str) -> bool {
    BUILTIN_PROMPT_VARIABLES.contains(&name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemplateToken<'a> {
    Literal(&'a str),
    Placeholder {
        raw: &'a str,
        name: &'a str,
        default_value: Option<&'a str>,
    },
}

/// Single-pass scanner that splits `template` into literal spans and valid placeholders.
///
/// Handles:
/// - `\{{...}}` escaped literal braces (`\` before `{{` emits literal `{{`).
/// - `\\{{var}}` escaped backslash followed by a real placeholder.
/// - `{{{var}}}` outer literal `{` followed by `{{var}}` and trailing literal `}`.
/// - `{{var}}`, `{{var|fallback}}`, and `{{var|default=fallback}}`.
/// - Unclosed or malformed `{{` preserved verbatim as literal slices.
fn scan_template_tokens(template: &str) -> Vec<TemplateToken<'_>> {
    let bytes = template.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut literal_start = 0usize;
    let mut i = 0usize;

    while i < len {
        // Handle escape sequences immediately preceding `{{`:
        // `\{{` -> literal `{{`; `\\{{` -> literal `\` then parse `{{`.
        if bytes[i] == b'\\' && i + 2 < len && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
            if literal_start < i
                && let Some(slice) = template.get(literal_start..i)
            {
                tokens.push(TemplateToken::Literal(slice));
            }
            if let Some(escaped) = template.get(i + 1..i + 3) {
                tokens.push(TemplateToken::Literal(escaped));
            }
            i += 3;
            literal_start = i;
            continue;
        }
        if bytes[i] == b'\\'
            && i + 3 < len
            && bytes[i + 1] == b'\\'
            && bytes[i + 2] == b'{'
            && bytes[i + 3] == b'{'
        {
            if literal_start < i
                && let Some(slice) = template.get(literal_start..i)
            {
                tokens.push(TemplateToken::Literal(slice));
            }
            if let Some(slash) = template.get(i..i + 1) {
                tokens.push(TemplateToken::Literal(slash));
            }
            i += 2;
            literal_start = i;
            continue;
        }

        if bytes[i] == b'{' && i + 1 < len && bytes[i + 1] == b'{' {
            // If we have `{{{...`, treat the leading `{` as literal so `{{{var}}}` yields `{val}`.
            if i + 2 < len && bytes[i + 2] == b'{' {
                i += 1;
                continue;
            }

            // Scan forward for the closing `}}` without crossing another `{{` or newline.
            let inner_start = i + 2;
            let mut j = inner_start;
            let mut closed_at = None;
            while j + 1 < len {
                if bytes[j] == b'}' && bytes[j + 1] == b'}' {
                    closed_at = Some(j);
                    break;
                }
                if bytes[j] == b'{' && bytes[j + 1] == b'{' {
                    break;
                }
                if bytes[j] == b'\n' || bytes[j] == b'\r' {
                    break;
                }
                j += 1;
            }

            if let Some(close_idx) = closed_at
                && let Some(inner) = template.get(inner_start..close_idx)
                && let Some((name, default_value)) = parse_placeholder_inner(inner)
                && let Some(raw) = template.get(i..close_idx + 2)
            {
                if literal_start < i
                    && let Some(slice) = template.get(literal_start..i)
                {
                    tokens.push(TemplateToken::Literal(slice));
                }
                tokens.push(TemplateToken::Placeholder {
                    raw,
                    name,
                    default_value,
                });
                i = close_idx + 2;
                literal_start = i;
                continue;
            }
        }

        i += 1;
    }

    if literal_start < len
        && let Some(tail) = template.get(literal_start..len)
    {
        tokens.push(TemplateToken::Literal(tail));
    }

    tokens
}

fn parse_placeholder_inner(inner: &str) -> Option<(&str, Option<&str>)> {
    let (raw_name, raw_default) = match inner.split_once('|') {
        Some((lhs, rhs)) => {
            let def = rhs.strip_prefix("default=").unwrap_or(rhs);
            (lhs, Some(def))
        }
        None => (inner, None),
    };
    let name = raw_name.trim();
    if !is_valid_variable_name(name) {
        return None;
    }
    Some((name, raw_default))
}

fn is_valid_variable_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

fn normalize_command(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('/').to_ascii_lowercase();
    format!("/{trimmed}")
}

fn is_valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn parse_import_payload(json: &str) -> Result<Vec<PromptTemplate>, PromptError> {
    let value: serde_json::Value = serde_json::from_str(json)?;
    if value.is_array() {
        let templates: Vec<PromptTemplate> = serde_json::from_value(value)?;
        return Ok(templates);
    }
    let export: PromptLibraryExport = serde_json::from_value(value)?;
    if export.schema_version == 0 || export.schema_version > PROMPT_LIBRARY_SCHEMA_VERSION {
        return Err(PromptError::UnsupportedSchemaVersion {
            found: export.schema_version,
            supported: PROMPT_LIBRARY_SCHEMA_VERSION,
        });
    }
    Ok(export.templates)
}

fn score_template(template: &PromptTemplate, needle: &str) -> Option<u32> {
    let slug = template.slug();
    let title_lower = template.title.to_ascii_lowercase();
    let desc_lower = template.description.to_ascii_lowercase();

    let mut best: Option<u32> = None;
    let mut consider = |candidate: u32| {
        best = Some(best.map_or(candidate, |prev| prev.max(candidate)));
    };

    if slug == needle {
        consider(10_000);
    } else if slug.starts_with(needle) {
        let extra = u32::try_from(slug.len().saturating_sub(needle.len())).unwrap_or(500);
        consider(8_500u32.saturating_sub(extra.saturating_mul(20)));
    } else if let Some(pos) = slug.find(needle) {
        let penalty = u32::try_from(pos).unwrap_or(100).saturating_mul(25);
        consider(6_000u32.saturating_sub(penalty));
    } else if let Some(fuzzy) = fuzzy_subsequence_score(slug, needle) {
        consider(4_000u32.saturating_add(fuzzy));
    }

    if title_lower.starts_with(needle) {
        consider(5_500);
    } else if title_lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.starts_with(needle))
    {
        consider(4_800);
    } else if title_lower.contains(needle) {
        consider(3_200);
    } else if let Some(fuzzy) = fuzzy_subsequence_score(&title_lower, needle) {
        consider(1_800u32.saturating_add(fuzzy));
    }

    for tag in &template.tags {
        let tag_lower = tag.to_ascii_lowercase();
        if tag_lower == needle {
            consider(4_500);
        } else if tag_lower.starts_with(needle) {
            consider(3_600);
        } else if tag_lower.contains(needle) {
            consider(2_400);
        }
    }

    if desc_lower.contains(needle) {
        consider(1_200);
    }

    best.map(|base| {
        let usage_bonus = u32::try_from(template.use_count.min(250)).unwrap_or(250);
        base.saturating_add(usage_bonus)
    })
}

/// Ordered character subsequence matcher scoring consecutive runs and word-boundary hits.
fn fuzzy_subsequence_score(haystack: &str, needle: &str) -> Option<u32> {
    let mut needle_chars = needle.chars();
    let mut target = needle_chars.next()?;
    let mut score = 0u32;
    let mut consecutive = 0u32;
    let mut prev_sep = true;
    let mut matched = 0u32;

    for (idx, ch) in haystack.chars().enumerate() {
        if ch == target {
            matched += 1;
            score = score.saturating_add(40);
            if consecutive > 0 {
                score = score.saturating_add(30u32.saturating_mul(consecutive.min(6)));
            }
            if prev_sep || idx == 0 {
                score = score.saturating_add(50);
            }
            consecutive = consecutive.saturating_add(1);
            match needle_chars.next() {
                Some(next) => target = next,
                None => {
                    // Reward compact matches over sparse matches across long strings.
                    let span_penalty = u32::try_from(idx.saturating_sub(matched as usize))
                        .unwrap_or(200)
                        .min(200);
                    return Some(score.saturating_sub(span_penalty));
                }
            }
        } else {
            consecutive = 0;
        }
        prev_sep = !ch.is_alphanumeric();
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_rejects_duplicate_command_owned_by_different_id() {
        let mut lib = PromptLibrary::with_defaults();
        let original = lib.get("/review").expect("builtin /review").clone();
        let conflicting = PromptTemplate::new("/review", "My Review", "Custom body");
        assert_ne!(conflicting.id, original.id);

        let err = lib
            .upsert(conflicting)
            .expect_err("different ID claiming existing slug must fail");
        assert!(matches!(err, PromptError::DuplicateCommand(cmd) if cmd == "/review"));
        assert_eq!(lib.get("/review"), Some(&original));
    }

    #[test]
    fn upsert_updates_in_place_on_slug_rename_by_id() {
        let mut lib = PromptLibrary::new();
        let mut tpl = PromptTemplate::new("/alpha", "Alpha", "Body A");
        let id = tpl.id.clone();
        lib.upsert(tpl.clone()).expect("initial insert");
        assert_eq!(lib.len(), 1);

        tpl.command = "/beta".into();
        tpl.title = "Beta".into();
        lib.upsert(tpl).expect("rename by id should succeed");

        assert_eq!(
            lib.len(),
            1,
            "rename must update in place without duplicating"
        );
        assert!(lib.get("/alpha").is_none());
        let renamed = lib.get("/beta").expect("renamed template");
        assert_eq!(renamed.id, id);
        assert_eq!(renamed.title, "Beta");
    }

    #[test]
    fn import_json_deduplicates_colliding_ids_across_distinct_commands() {
        let mut lib = PromptLibrary::new();
        let existing = PromptTemplate::new("/existing", "Existing", "Existing body");
        let existing_id = existing.id.clone();
        lib.upsert(existing).expect("insert existing");

        let payload = serde_json::json!([
            {
                "id": "shared-id",
                "command": "/alpha",
                "title": "Alpha",
                "body": "Body alpha"
            },
            {
                "id": "shared-id",
                "command": "/beta",
                "title": "Beta",
                "body": "Body beta"
            },
            {
                "id": existing_id,
                "command": "/gamma",
                "title": "Gamma",
                "body": "Body gamma"
            }
        ])
        .to_string();

        let report = lib
            .import_json(&payload, PromptImportMode::Merge)
            .expect("import should succeed");
        assert_eq!(report.added, 3);
        assert_eq!(lib.len(), 4);

        let unique_ids: HashSet<&str> = lib.all().iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            unique_ids.len(),
            lib.len(),
            "every imported template must have a distinct ID"
        );
    }
}
