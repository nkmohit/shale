//! Cached catalogue and filtered rows behind the model picker overlay.
//!
//! [`ShaleUiState::model_picker_catalog`] builds the catalogue once and rebuilds it only when its
//! inputs change. Filtering yields indices into that catalogue, so neither a key press nor a
//! redraw copies a model.

use std::collections::HashMap;
use std::sync::Arc;

use shale_core::{ProviderId, ProviderKind};

use crate::state::{ModelPickerOption, ShaleUiState};

/// Every selectable model in display order, with its text prepared for filtering.
#[derive(Debug)]
pub struct ModelPickerCatalog {
    options: Vec<ModelPickerOption>,
    /// Lowercased searchable fields of `options`, index for index, one field per line. Query
    /// tokens never contain a line break, so a token cannot match across two fields.
    search_texts: Vec<String>,
}

impl ModelPickerCatalog {
    pub(crate) fn new(options: Vec<ModelPickerOption>) -> Self {
        let search_texts = options
            .iter()
            .map(|option| {
                [
                    option.display_name.as_str(),
                    option.model_id.as_str(),
                    option.provider_label.as_str(),
                    option.provider.display_name(),
                    option.status_label,
                ]
                .join("\n")
                .to_lowercase()
            })
            .collect();
        Self {
            options,
            search_texts,
        }
    }

    /// Returns every selectable model in display order.
    #[must_use]
    pub fn options(&self) -> &[ModelPickerOption] {
        &self.options
    }
}

/// One line of the model picker list. `option` is an index into [`ModelPickerCatalog::options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelPickerRow {
    /// Heading of the 0-based `group`, whose first model is `option`.
    Group { group: usize, option: usize },
    /// Model at 0-based `position` among the matching models.
    Option { position: usize, option: usize },
}

/// Models that match one query, laid out as list rows with a heading per provider.
#[derive(Debug)]
pub struct ModelPickerMatches {
    catalog: Arc<ModelPickerCatalog>,
    query: String,
    rows: Vec<ModelPickerRow>,
    /// Row index of each matching model.
    option_rows: Vec<usize>,
}

impl ModelPickerMatches {
    fn new(catalog: Arc<ModelPickerCatalog>, query: &str) -> Self {
        let lowercase_query = query.to_lowercase();
        let tokens: Vec<&str> = lowercase_query.split_whitespace().collect();
        let mut rows = Vec::new();
        let mut option_rows = Vec::new();
        let mut group_count = 0;
        let mut previous: Option<&ModelPickerOption> = None;
        for (index, (option, text)) in catalog
            .options
            .iter()
            .zip(&catalog.search_texts)
            .enumerate()
        {
            let is_match = |token: &&str| {
                text.contains(token) || (option.supports_image_output && "image".starts_with(token))
            };
            if !tokens.iter().all(is_match) {
                continue;
            }
            let continues_group = previous.is_some_and(|previous| {
                previous.provider_id == option.provider_id
                    && previous.provider == option.provider
                    && previous.provider_label == option.provider_label
            });
            if !continues_group {
                rows.push(ModelPickerRow::Group {
                    group: group_count,
                    option: index,
                });
                group_count += 1;
            }
            rows.push(ModelPickerRow::Option {
                position: option_rows.len(),
                option: index,
            });
            option_rows.push(rows.len() - 1);
            previous = Some(option);
        }
        Self {
            catalog,
            query: query.to_owned(),
            rows,
            option_rows,
        }
    }

    /// Number of matching models, without headings.
    #[must_use]
    pub fn len(&self) -> usize {
        self.option_rows.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.option_rows.is_empty()
    }

    /// Headings and models in display order.
    #[must_use]
    pub fn rows(&self) -> &[ModelPickerRow] {
        &self.rows
    }

    /// Returns the model that `row` shows or, for a heading, introduces.
    #[must_use]
    pub fn option_in(&self, row: ModelPickerRow) -> Option<&ModelPickerOption> {
        let (ModelPickerRow::Group { option, .. } | ModelPickerRow::Option { option, .. }) = row;
        self.catalog.options.get(option)
    }

    /// Returns the matching model at 0-based `position`.
    #[must_use]
    pub fn option_at(&self, position: usize) -> Option<&ModelPickerOption> {
        self.option_in(*self.rows.get(self.row_of(position)?)?)
    }

    /// Returns the index in [`Self::rows`] of the matching model at `position`.
    #[must_use]
    pub fn row_of(&self, position: usize) -> Option<usize> {
        self.option_rows.get(position).copied()
    }

    /// Finds the model at `position`, or the nearest one that is still there, in a `newer` result.
    ///
    /// Models are the same if provider and model ID are, whatever their labels are now. Of two
    /// equally near ones the lower wins. Returns the position here and the one in `newer`.
    #[must_use]
    pub fn nearest_in(&self, position: usize, newer: &Self) -> Option<(usize, usize)> {
        let mut newer_positions = HashMap::with_capacity(newer.len());
        for (newer_position, option) in newer.iter().enumerate() {
            newer_positions
                .entry(model_identity(option))
                .or_insert(newer_position);
        }
        (0..self.len())
            .flat_map(|distance| {
                [
                    position.checked_add(distance),
                    position.checked_sub(distance),
                ]
            })
            .flatten()
            .find_map(|near| {
                let identity = model_identity(self.option_at(near)?);
                Some((near, *newer_positions.get(&identity)?))
            })
    }

    /// Iterates over the matching models in display order.
    pub fn iter(&self) -> impl Iterator<Item = &ModelPickerOption> {
        (0..self.len()).filter_map(|position| self.option_at(position))
    }
}

fn model_identity(option: &ModelPickerOption) -> (Option<ProviderId>, ProviderKind, &str) {
    (option.provider_id, option.provider, &option.model_id)
}

/// What the catalogue was built from. The generation covers every change that arrives as a
/// `CoreEvent`. The cheap structural guards also catch direct writes to the public state fields.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogInputs {
    generation: u64,
    providers: usize,
    configured_keys: usize,
    configured_provider_ids: usize,
    models: usize,
    provider_lists: usize,
    provider_models: usize,
    runtimes: usize,
    local_ollama_detected: bool,
}

impl CatalogInputs {
    fn of(state: &ShaleUiState, generation: u64) -> Self {
        Self {
            generation,
            providers: state.providers.len(),
            configured_keys: state.configured_keys.len(),
            configured_provider_ids: state.configured_provider_ids.len(),
            models: state.models.len(),
            provider_lists: state.models_by_provider_id.len(),
            provider_models: state.models_by_provider_id.values().map(Vec::len).sum(),
            runtimes: state.discovered_runtimes.len(),
            local_ollama_detected: state.local_ollama_detected,
        }
    }
}

/// Latest catalogue and latest filter result.
#[derive(Debug, Clone, Default)]
pub(crate) struct ModelPickerCache {
    generation: u64,
    catalog: Option<(CatalogInputs, Arc<ModelPickerCatalog>)>,
    matches: Option<Arc<ModelPickerMatches>>,
    catalog_builds: u64,
    filter_runs: u64,
}

impl ShaleUiState {
    /// Marks the model picker catalogue stale.
    ///
    /// Call it after changing providers, keys, model lists or discovered runtimes, before anything
    /// reads [`Self::model_picker_catalog`].
    pub fn invalidate_model_picker_catalog(&mut self) {
        let cache = self.model_picker_cache.get_mut();
        cache.generation = cache.generation.wrapping_add(1);
    }

    /// Returns the catalogue of selectable models, built only when its inputs have changed.
    #[must_use]
    pub fn model_picker_catalog(&self) -> Arc<ModelPickerCatalog> {
        let inputs = CatalogInputs::of(self, self.model_picker_cache.borrow().generation);
        if let Some((built_from, catalog)) = &self.model_picker_cache.borrow().catalog
            && *built_from == inputs
        {
            return Arc::clone(catalog);
        }
        let catalog = Arc::new(ModelPickerCatalog::new(self.model_picker_options()));
        let mut cache = self.model_picker_cache.borrow_mut();
        cache.catalog = Some((inputs, Arc::clone(&catalog)));
        cache.catalog_builds += 1;
        catalog
    }

    /// Returns the models matching `query`, filtered only when the query or catalogue has changed.
    ///
    /// Every whitespace-separated token must occur, in any case, in the display name, model ID,
    /// provider name or readiness status. The word "image" finds the image models.
    #[must_use]
    pub fn model_picker_matches(&self, query: &str) -> Arc<ModelPickerMatches> {
        let catalog = self.model_picker_catalog();
        if let Some(matches) = &self.model_picker_cache.borrow().matches
            && matches.query == query
            && Arc::ptr_eq(&matches.catalog, &catalog)
        {
            return Arc::clone(matches);
        }
        let matches = Arc::new(ModelPickerMatches::new(catalog, query));
        let mut cache = self.model_picker_cache.borrow_mut();
        cache.matches = Some(Arc::clone(&matches));
        cache.filter_runs += 1;
        matches
    }

    /// Returns how often the catalogue was built and how often it was filtered (test metric).
    #[must_use]
    pub fn model_picker_work(&self) -> (u64, u64) {
        let cache = self.model_picker_cache.borrow();
        (cache.catalog_builds, cache.filter_runs)
    }
}

#[cfg(test)]
mod tests {
    use shale_core::{CoreEvent, ModelInfo};

    use super::*;

    fn model(id: String, provider_kind: ProviderKind) -> ModelInfo {
        let template = shale_core::builtin_model_catalog().swap_remove(0);
        ModelInfo {
            display_name: format!("Name of {id}"),
            id,
            provider_kind,
            ..template
        }
    }

    fn models(prefix: &str, count: usize) -> Vec<ModelInfo> {
        (0..count)
            .map(|index| model(format!("{prefix}-{index:04}"), ProviderKind::OpenRouter))
            .collect()
    }

    fn update_models(state: &mut ShaleUiState, models: Vec<ModelInfo>) {
        let provider_id = state
            .providers
            .iter()
            .find(|config| config.kind == ProviderKind::OpenRouter)
            .map(|config| config.id);
        let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
            provider_id,
            provider: ProviderKind::OpenRouter,
            models,
        });
    }

    #[test]
    fn catalog_is_built_once_per_change_and_filtered_once_per_query() {
        let mut state = ShaleUiState::default();
        update_models(&mut state, models("Vendor", 5_000));
        let all = state.model_picker_matches("");
        assert!(all.len() >= 5_000);
        let (builds, filters) = state.model_picker_work();

        for _ in 0..10 {
            assert!(Arc::ptr_eq(&all, &state.model_picker_matches("")));
        }
        assert_eq!(state.model_picker_work(), (builds, filters));

        // A query filters the catalogue that is there. The results share its entries.
        let one = state.model_picker_matches("VENDOR  0042 openrouter");
        assert_eq!(one.len(), 1);
        assert!(std::ptr::eq(
            one.option_at(0).expect("the match"),
            all.iter()
                .find(|option| option.model_id == "Vendor-0042")
                .expect("the same model in the full list"),
        ));
        // Neither do default Arena slots build it again.
        let _ = state.default_arena_targets();
        let _ = state.next_arena_model_target();
        assert_eq!(state.model_picker_work(), (builds, filters + 1));

        // The same number of models under other names is still a change.
        update_models(&mut state, models("Renamed", 5_000));
        assert!(state.model_picker_matches("vendor-").is_empty());
        assert_eq!(state.model_picker_matches("renamed-").len(), 5_000);
        assert_eq!(state.model_picker_work().0, builds + 1);
    }

    #[test]
    fn provider_key_and_runtime_events_refresh_the_catalog() {
        let mut state = ShaleUiState::default();
        let anthropic = |state: &ShaleUiState| {
            state
                .model_picker_matches("")
                .iter()
                .find(|option| option.provider == ProviderKind::Anthropic)
                .cloned()
                .expect("an Anthropic model")
        };
        let providers_updated = |state: &ShaleUiState, name: &str, key: ProviderKind| {
            let mut providers = state.providers.clone();
            for config in &mut providers {
                if config.kind == ProviderKind::Anthropic {
                    config.display_name = name.into();
                }
            }
            CoreEvent::ProvidersUpdated {
                providers,
                configured_keys: vec![key],
                configured_provider_ids: Vec::new(),
                session_only_provider_ids: Vec::new(),
            }
        };

        let event = providers_updated(&state, "Work account", ProviderKind::OpenAi);
        let _ = state.apply_core_event(event);
        assert_eq!(anthropic(&state).provider_label, "Work account");
        assert_eq!(anthropic(&state).status_label, "No key");

        // Same number of providers and keys, but another key.
        let event = providers_updated(&state, "Work account", ProviderKind::Anthropic);
        let _ = state.apply_core_event(event);
        assert_eq!(anthropic(&state).status_label, "Configured");

        let runtime = |online| {
            vec![shale_core::DiscoveredRuntimeSummary {
                preset_id: "ollama".into(),
                display_name: "Ollama".into(),
                kind: ProviderKind::Ollama,
                base_url: "http://127.0.0.1:11434".into(),
                online,
                models: vec![model("local-only".into(), ProviderKind::Ollama)],
                detected_server: None,
            }]
        };
        for online in [true, false] {
            let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
                runtimes: runtime(online),
            });
            assert_eq!(
                state.model_picker_matches("local-only").len(),
                usize::from(online)
            );
        }
    }

    #[test]
    fn rows_have_one_heading_per_group_and_tokens_stay_inside_a_field() {
        let state = ShaleUiState::default();
        let matches = state.model_picker_matches("");
        let mut groups = 0;
        let mut positions = 0;
        for (index, row) in matches.rows().iter().enumerate() {
            match *row {
                ModelPickerRow::Group { group, option } => {
                    assert_eq!(group, groups);
                    groups += 1;
                    assert_eq!(
                        matches.rows()[index + 1],
                        ModelPickerRow::Option {
                            position: positions,
                            option
                        }
                    );
                }
                ModelPickerRow::Option { position, .. } => {
                    assert_eq!(position, positions);
                    assert_eq!(matches.row_of(position), Some(index));
                    positions += 1;
                }
            }
        }
        assert!(groups > 1);
        assert_eq!(positions, matches.len());

        let first = matches.option_at(0).expect("a model");
        let across_fields = format!("{}{}", first.display_name, first.model_id).replace(' ', "");
        assert!(state.model_picker_matches(&across_fields).is_empty());
    }

    #[test]
    fn nearest_in_finds_the_same_model_or_the_closest_one_left() {
        let mut state = ShaleUiState::default();
        let nearest_to_third = |state: &mut ShaleUiState, removed: &[usize]| {
            update_models(state, models("Vendor", 6));
            let old = state.model_picker_matches("vendor-");
            let mut left = models("Vendor", 6);
            left.retain(|model| {
                !removed
                    .iter()
                    .any(|index| model.id.ends_with(&index.to_string()))
            });
            update_models(state, left);
            old.nearest_in(2, &state.model_picker_matches("vendor-"))
        };
        assert_eq!(nearest_to_third(&mut state, &[0]), Some((2, 1)));
        assert_eq!(nearest_to_third(&mut state, &[2]), Some((3, 2)));
        assert_eq!(nearest_to_third(&mut state, &[2, 3]), Some((1, 1)));
        assert_eq!(nearest_to_third(&mut state, &[2, 3, 4, 5]), Some((1, 1)));
        assert_eq!(nearest_to_third(&mut state, &[0, 1, 2, 3, 4, 5]), None);
    }
}
