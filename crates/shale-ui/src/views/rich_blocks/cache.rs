//! Bounded caches of parsed formulas and diagrams.

use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use gpui_kit::SharedString;
use shale_core::math::{
    ParsedMath, find_math_spans, parse_latex_detailed, render_inline_math_unicode,
};
use shale_core::mermaid::{LayoutGraph, MermaidError, parse_and_layout_mermaid};

/// Entries per generation in the LaTeX AST cache (total max entries = `2 * 64 = 128`).
const MATH_PARSE_CACHE_GEN_CAP: usize = 64;
/// Maximum input byte length eligible for memoization in the LaTeX AST cache.
const MAX_CACHED_MATH_BYTES: usize = 16 * 1024;

/// Entries per generation in the Mermaid layout cache (total max entries = `2 * 32 = 64`).
const MERMAID_LAYOUT_CACHE_GEN_CAP: usize = 32;
/// Maximum input byte length eligible for memoization in the Mermaid layout cache.
const MAX_CACHED_MERMAID_BYTES: usize = 32 * 1024;

/// Entries per generation in the inline math cache (total max entries = `2 * 128 = 256`).
const INLINE_MATH_CACHE_GEN_CAP: usize = 128;
/// Maximum input byte length eligible for memoization in the inline math cache.
const MAX_CACHED_INLINE_MATH_BYTES: usize = 16 * 1024;

/// Strictly bounded two-generation cache with `O(1)` average lookup and insertion.
///
/// Entries live in `current` until it reaches `gen_cap` or `gen_weight_cap`, at which
/// point `current` rotates into `previous` (dropping the older `previous` generation).
/// Hits in `previous` promote back into `current`, retaining hot working sets while
/// keeping total entry count strictly `<= 2 * gen_cap` and total retained weight
/// strictly `<= 2 * gen_weight_cap`.
#[derive(Debug)]
pub(crate) struct BoundedGenCache<K, V> {
    gen_cap: usize,
    gen_weight_cap: usize,
    current_weight: usize,
    previous_weight: usize,
    current: HashMap<K, (V, usize)>,
    previous: HashMap<K, (V, usize)>,
}

impl<K, V> BoundedGenCache<K, V> {
    /// Creates a new cache storing at most `2 * gen_cap` entries across two generations.
    #[must_use]
    pub(crate) fn new(gen_cap: usize) -> Self {
        Self::with_weight_cap(gen_cap, usize::MAX)
    }

    /// Creates a new cache bounded by both entry count (`<= 2 * gen_cap`) and retained
    /// weight (`<= 2 * gen_weight_cap`) across two generations.
    #[must_use]
    pub(crate) fn with_weight_cap(gen_cap: usize, gen_weight_cap: usize) -> Self {
        assert!(gen_cap > 0, "BoundedGenCache gen_cap must be non-zero");
        assert!(
            gen_weight_cap > 0,
            "BoundedGenCache gen_weight_cap must be non-zero"
        );
        Self {
            gen_cap,
            gen_weight_cap,
            current_weight: 0,
            previous_weight: 0,
            current: HashMap::new(),
            previous: HashMap::new(),
        }
    }

    /// Maximum retained weight permitted within a single generation.
    #[must_use]
    pub(crate) const fn gen_weight_cap(&self) -> usize {
        self.gen_weight_cap
    }

    /// Maximum number of entries retained across both generations.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn max_entries(&self) -> usize {
        self.gen_cap.saturating_mul(2)
    }

    /// Maximum total weight retained across both generations.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn max_weight(&self) -> usize {
        self.gen_weight_cap.saturating_mul(2)
    }

    /// Current number of cached entries across both generations.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.current.len() + self.previous.len()
    }

    /// Current retained weight across both generations.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn retained_weight(&self) -> usize {
        self.current_weight.saturating_add(self.previous_weight)
    }

    /// Drops all cached entries across both generations and releases table capacity.
    pub(crate) fn clear(&mut self) {
        self.current = HashMap::new();
        self.previous = HashMap::new();
        self.current_weight = 0;
        self.previous_weight = 0;
    }

    fn rotate(&mut self) {
        self.previous = std::mem::take(&mut self.current);
        self.previous_weight = std::mem::take(&mut self.current_weight);
    }
}

impl<K, V> BoundedGenCache<K, V>
where
    K: Eq + Hash,
{
    /// Looks up `key` without allocating an owned key, promoting hits from `previous`
    /// into `current` and cloning the cached value (`Arc`/handle refcount bump).
    pub(crate) fn get_cloned<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: ?Sized + Eq + Hash,
        V: Clone,
    {
        if let Some((value, _)) = self.current.get(key) {
            return Some(value.clone());
        }
        if let Some((owned_key, (value, weight))) = self.previous.remove_entry(key) {
            self.previous_weight = self.previous_weight.saturating_sub(weight);
            let out = value.clone();
            if self.current.len() >= self.gen_cap
                || self.current_weight.saturating_add(weight) > self.gen_weight_cap
            {
                self.rotate();
            }
            self.current.insert(owned_key, (value, weight));
            self.current_weight = self.current_weight.saturating_add(weight);
            return Some(out);
        }
        None
    }

    /// Inserts `(key, value)` into `current`, rotating generations when `current` is full.
    pub(crate) fn insert(&mut self, key: K, value: V) {
        self.insert_weighted(key, value, 0);
    }

    /// Inserts `(key, value)` with an associated `weight`, rotating generations whenever
    /// adding the entry would exceed either `gen_cap` or `gen_weight_cap`.
    ///
    /// Entries whose individual `weight` exceeds `gen_weight_cap` are not admitted.
    pub(crate) fn insert_weighted(&mut self, key: K, value: V, weight: usize) {
        if let Some((_, old_weight)) = self.previous.remove(&key) {
            self.previous_weight = self.previous_weight.saturating_sub(old_weight);
        }
        if let Some((_, old_weight)) = self.current.remove(&key) {
            self.current_weight = self.current_weight.saturating_sub(old_weight);
        }
        if weight > self.gen_weight_cap {
            return;
        }
        if self.current.len() >= self.gen_cap
            || self.current_weight.saturating_add(weight) > self.gen_weight_cap
        {
            self.rotate();
        }
        self.current.insert(key, (value, weight));
        self.current_weight = self.current_weight.saturating_add(weight);
    }
}

/// Cached output of [`parse_latex_detailed`] plus its precomputed Unicode label.
#[derive(Debug, Clone)]
pub(super) struct CachedParsedMath {
    pub(super) parsed: Arc<ParsedMath>,
    pub(super) unicode_label: SharedString,
}

#[derive(Debug)]
pub(super) struct MathParseCache {
    pub(super) inner: BoundedGenCache<Box<str>, CachedParsedMath>,
}

impl Default for MathParseCache {
    fn default() -> Self {
        Self {
            inner: BoundedGenCache::new(MATH_PARSE_CACHE_GEN_CAP),
        }
    }
}

impl MathParseCache {
    #[cfg(test)]
    pub(super) fn with_gen_cap(gen_cap: usize) -> Self {
        Self {
            inner: BoundedGenCache::new(gen_cap),
        }
    }

    pub(super) fn get_or_parse_with(
        &mut self,
        trimmed: &str,
        parse: impl FnOnce(&str) -> ParsedMath,
    ) -> CachedParsedMath {
        if trimmed.len() > MAX_CACHED_MATH_BYTES {
            let parsed = parse(trimmed);
            let unicode_label = SharedString::from(parsed.ast.render_unicode());
            return CachedParsedMath {
                parsed: Arc::new(parsed),
                unicode_label,
            };
        }
        if let Some(hit) = self.inner.get_cloned(trimmed) {
            return hit;
        }
        let parsed = parse(trimmed);
        let unicode_label = SharedString::from(parsed.ast.render_unicode());
        let entry = CachedParsedMath {
            parsed: Arc::new(parsed),
            unicode_label,
        };
        self.inner.insert(trimmed.into(), entry.clone());
        entry
    }
}

#[derive(Debug)]
pub(super) struct MermaidLayoutCache {
    pub(super) inner: BoundedGenCache<Box<str>, Option<Arc<LayoutGraph>>>,
}

impl Default for MermaidLayoutCache {
    fn default() -> Self {
        Self {
            inner: BoundedGenCache::new(MERMAID_LAYOUT_CACHE_GEN_CAP),
        }
    }
}

impl MermaidLayoutCache {
    #[cfg(test)]
    pub(super) fn with_gen_cap(gen_cap: usize) -> Self {
        Self {
            inner: BoundedGenCache::new(gen_cap),
        }
    }

    pub(super) fn get_or_layout_with(
        &mut self,
        trimmed: &str,
        layout: impl FnOnce(&str) -> Result<LayoutGraph, MermaidError>,
    ) -> Option<Arc<LayoutGraph>> {
        if trimmed.len() > MAX_CACHED_MERMAID_BYTES {
            return layout(trimmed).ok().map(Arc::new);
        }
        if let Some(hit) = self.inner.get_cloned(trimmed) {
            return hit;
        }
        let entry = layout(trimmed).ok().map(Arc::new);
        self.inner.insert(trimmed.into(), entry.clone());
        entry
    }
}

#[derive(Debug)]
pub(super) struct InlineMathCache {
    pub(super) inner: BoundedGenCache<Box<str>, Option<SharedString>>,
}

impl Default for InlineMathCache {
    fn default() -> Self {
        Self {
            inner: BoundedGenCache::new(INLINE_MATH_CACHE_GEN_CAP),
        }
    }
}

impl InlineMathCache {
    #[cfg(test)]
    pub(super) fn with_gen_cap(gen_cap: usize) -> Self {
        Self {
            inner: BoundedGenCache::new(gen_cap),
        }
    }

    pub(super) fn get_or_render_with(
        &mut self,
        raw: &str,
        render: impl FnOnce(&str) -> Option<SharedString>,
    ) -> Option<SharedString> {
        if !may_contain_inline_math(raw) {
            return None;
        }
        if raw.len() > MAX_CACHED_INLINE_MATH_BYTES {
            return render(raw);
        }
        if let Some(hit) = self.inner.get_cloned(raw) {
            return hit;
        }
        let entry = render(raw);
        self.inner.insert(raw.into(), entry.clone());
        entry
    }
}

thread_local! {
    static MATH_PARSE_CACHE: RefCell<MathParseCache> = RefCell::new(MathParseCache::default());
    static MERMAID_LAYOUT_CACHE: RefCell<MermaidLayoutCache> =
        RefCell::new(MermaidLayoutCache::default());
    static INLINE_MATH_CACHE: RefCell<InlineMathCache> =
        RefCell::new(InlineMathCache::default());
}

/// Drops memoized LaTeX ASTs, Mermaid layouts, and inline-math blocks when switching
/// or closing a conversation so switched-away rich blocks do not stay resident in RAM.
pub(crate) fn clear_rich_block_caches() {
    MATH_PARSE_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.inner.clear();
        }
    });
    MERMAID_LAYOUT_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.inner.clear();
        }
    });
    INLINE_MATH_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.inner.clear();
        }
    });
}

fn may_contain_inline_math(text: &str) -> bool {
    text.contains('$') || text.contains(r"\[") || text.contains(r"\(")
}

pub(super) fn render_inline_math_block(raw: &str) -> Option<SharedString> {
    if find_math_spans(raw).is_empty() {
        None
    } else {
        Some(SharedString::from(render_inline_math_unicode(raw)))
    }
}

pub(super) fn cached_parse_latex_detailed(trimmed: &str) -> CachedParsedMath {
    MATH_PARSE_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.get_or_parse_with(trimmed, parse_latex_detailed)
        } else {
            let parsed = parse_latex_detailed(trimmed);
            let unicode_label = SharedString::from(parsed.ast.render_unicode());
            CachedParsedMath {
                parsed: Arc::new(parsed),
                unicode_label,
            }
        }
    })
}

pub(super) fn cached_parse_and_layout_mermaid(trimmed: &str) -> Option<Arc<LayoutGraph>> {
    MERMAID_LAYOUT_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.get_or_layout_with(trimmed, parse_and_layout_mermaid)
        } else {
            parse_and_layout_mermaid(trimmed).ok().map(Arc::new)
        }
    })
}

pub(super) fn cached_inline_math_block(raw: &str) -> Option<SharedString> {
    if !may_contain_inline_math(raw) {
        return None;
    }
    INLINE_MATH_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.get_or_render_with(raw, render_inline_math_block)
        } else {
            render_inline_math_block(raw)
        }
    })
}
