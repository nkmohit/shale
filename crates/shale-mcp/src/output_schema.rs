//! Bounded validation of `structuredContent` against a tool's `outputSchema`.
//!
//! Both the schema and the value come from the server, so evaluation has a
//! fixed step budget and depth limit, never fetches a `$ref`, and uses a
//! linear-time regex engine. Composition keywords and recursive references
//! therefore cannot stall the client.
//!
//! Covers the assertion and applicator keywords of JSON Schema 2020-12 except
//! `unevaluated*` and `$dynamicRef`. Evaluation is three-valued: whatever cannot
//! be decided (an unsupported or malformed keyword, an external reference, an
//! exhausted budget) is [`Verdict::Unknown`]. A mismatch is only reported when
//! it holds no matter how the undecided parts would have turned out, so a schema
//! Shale does not fully understand never turns a good result into an error.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use regex::{Regex, RegexBuilder};
use serde_json::{Map, Number, Value};

/// Evaluation steps allowed per result. One step is roughly one schema node
/// applied to one value, 64 bytes of string work, or one byte of pattern matching.
const MAX_STEPS: usize = 250_000;
/// Nested schema applications allowed, including those through `$ref`.
const MAX_EVAL_DEPTH: usize = 128;
/// Compiled size limit for one `pattern`.
const MAX_REGEX_BYTES: usize = 256 * 1024;
/// Steps charged for compiling one `pattern`.
const REGEX_COMPILE_STEPS: usize = 2_000;
/// Longest rendering of the location of a mismatch, in characters.
const MAX_PATH_CHARS: usize = 120;

/// Outcome of checking a tool result against its declared schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SchemaCheck {
    Conforms,
    /// Not decidable within the supported keywords and limits.
    Unverified,
    /// Definitely does not conform. The text says where and why, and never
    /// repeats a returned value.
    Mismatch(String),
}

/// Checks a successful result's raw `structuredContent` against `schema`.
///
/// Missing content is [`SchemaCheck::Unverified`], not a mismatch: Shale
/// negotiates protocol revisions older than structured output, and a server may
/// then list the schema but leave the content out.
pub(crate) fn check_structured_content(schema: &Value, content: Option<&Value>) -> SchemaCheck {
    let Some(content) = content else {
        return SchemaCheck::Unverified;
    };
    let evaluator = Evaluator {
        root: schema,
        steps_left: Cell::new(MAX_STEPS),
        patterns: RefCell::new(HashMap::new()),
    };
    match evaluator.evaluate(schema, content, &Path::Root, 0) {
        Verdict::Valid => SchemaCheck::Conforms,
        Verdict::Unknown => SchemaCheck::Unverified,
        Verdict::Invalid(reason) => SchemaCheck::Mismatch(reason),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Valid,
    Unknown,
    Invalid(String),
}

impl Verdict {
    /// Folds a conjunct into `self`. Returns `true` once the conjunction is
    /// settled as invalid and the remaining conjuncts cannot matter.
    fn and(&mut self, other: Self) -> bool {
        match other {
            Self::Valid => {}
            Self::Unknown => *self = Self::Unknown,
            Self::Invalid(_) => {
                *self = other;
                return true;
            }
        }
        false
    }
}

/// Location inside the checked value. Rendered only when a mismatch is found.
enum Path<'a> {
    Root,
    Key(&'a Path<'a>, &'a str),
    Index(&'a Path<'a>, usize),
}

impl Path<'_> {
    fn render(&self) -> String {
        let mut segments = Vec::new();
        let mut node = self;
        loop {
            match node {
                Path::Root => break,
                Path::Key(parent, key) => {
                    // Keys can be chosen by the server and are shown to the
                    // user and the model, so keep them short and printable.
                    segments.push(
                        key.chars()
                            .take(40)
                            .map(|ch| if ch.is_control() { ' ' } else { ch })
                            .collect::<String>(),
                    );
                    node = parent;
                }
                Path::Index(parent, index) => {
                    segments.push(index.to_string());
                    node = parent;
                }
            }
        }
        if segments.is_empty() {
            return "the result".to_owned();
        }
        segments.reverse();
        let path = format!("/{}", segments.join("/"));
        if path.chars().count() > MAX_PATH_CHARS {
            path.chars().take(MAX_PATH_CHARS).chain(['…']).collect()
        } else {
            path
        }
    }

    fn invalid(&self, reason: impl std::fmt::Display) -> Verdict {
        Verdict::Invalid(format!("{} {reason}", self.render()))
    }
}

struct Evaluator<'s> {
    root: &'s Value,
    steps_left: Cell<usize>,
    /// `None` marks a pattern the regex engine does not accept.
    patterns: RefCell<HashMap<&'s str, Option<Rc<Regex>>>>,
}

impl<'s> Evaluator<'s> {
    /// Spends `steps`. Returns `false` once the budget is gone, and from then on.
    fn charge(&self, steps: usize) -> bool {
        match self.steps_left.get().checked_sub(steps) {
            Some(left) if left > 0 => {
                self.steps_left.set(left);
                true
            }
            _ => {
                self.steps_left.set(0);
                false
            }
        }
    }

    fn evaluate(&self, schema: &'s Value, value: &Value, path: &Path<'_>, depth: usize) -> Verdict {
        if depth > MAX_EVAL_DEPTH || !self.charge(1) {
            return Verdict::Unknown;
        }
        let schema_map = match schema {
            Value::Bool(true) => return Verdict::Valid,
            Value::Bool(false) => return path.invalid("is not allowed"),
            Value::Object(map) => map,
            _ => return Verdict::Unknown,
        };
        // An embedded `$id` changes what `#/...` references resolve against.
        if schema_map.contains_key("$id") && !std::ptr::eq(schema, self.root) {
            return Verdict::Unknown;
        }
        let mut verdict = Verdict::Valid;
        for (keyword, operand) in schema_map {
            if !self.charge(1) {
                return Verdict::Unknown;
            }
            let outcome = self.keyword(schema_map, keyword, operand, value, path, depth);
            if verdict.and(outcome) {
                break;
            }
        }
        verdict
    }

    fn keyword(
        &self,
        schema: &'s Map<String, Value>,
        keyword: &str,
        operand: &'s Value,
        value: &Value,
        path: &Path<'_>,
        depth: usize,
    ) -> Verdict {
        match keyword {
            "type" => check_type(operand, value, path),
            "enum" => match operand {
                Value::Array(options) => {
                    self.one_of_values(options, value, path, "is not one of the allowed values")
                }
                _ => Verdict::Unknown,
            },
            "const" => self.one_of_values(
                std::slice::from_ref(operand),
                value,
                path,
                "is not the required constant",
            ),
            "$ref" => self.reference(operand, value, path, depth),
            "allOf" | "anyOf" | "oneOf" | "not" | "if" => {
                self.composition(schema, keyword, operand, value, path, depth)
            }
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf" => {
                check_number(keyword, operand, value, path)
            }
            "minLength" | "maxLength" | "pattern" => {
                self.check_string(keyword, operand, value, path)
            }
            "items" | "prefixItems" | "contains" | "minItems" | "maxItems" | "uniqueItems" => {
                match value {
                    Value::Array(items) => {
                        self.check_array(schema, keyword, operand, items, path, depth)
                    }
                    _ => Verdict::Valid,
                }
            }
            "properties"
            | "patternProperties"
            | "additionalProperties"
            | "propertyNames"
            | "required"
            | "minProperties"
            | "maxProperties"
            | "dependentRequired"
            | "dependentSchemas" => match value {
                Value::Object(members) => {
                    self.check_object(schema, keyword, operand, members, value, path, depth)
                }
                _ => Verdict::Valid,
            },
            // Assertions that are not implemented, or that belong to older
            // dialects with a different meaning.
            "$dynamicRef"
            | "$recursiveRef"
            | "unevaluatedProperties"
            | "unevaluatedItems"
            | "dependencies"
            | "additionalItems" => Verdict::Unknown,
            // Annotations, definitions and unknown keywords assert nothing.
            // `then`, `else`, `minContains` and `maxContains` are read by `if`
            // and `contains`.
            _ => Verdict::Valid,
        }
    }

    fn one_of_values(
        &self,
        options: &[Value],
        value: &Value,
        path: &Path<'_>,
        reason: &str,
    ) -> Verdict {
        for option in options {
            match self.equal(option, value) {
                Some(true) => return Verdict::Valid,
                Some(false) => {}
                None => return Verdict::Unknown,
            }
        }
        path.invalid(reason)
    }

    /// JSON equality with numbers compared by value, or `None` when the budget
    /// ran out. Recursion is bounded by the nesting cap on every message.
    fn equal(&self, left: &Value, right: &Value) -> Option<bool> {
        if !self.charge(1) {
            return None;
        }
        Some(match (left, right) {
            (Value::Number(a), Value::Number(b)) => compare_numbers(a, b) == Some(Ordering::Equal),
            (Value::String(a), Value::String(b)) => {
                if a.len() == b.len() && !self.charge(a.len() / 64) {
                    return None;
                }
                a == b
            }
            (Value::Array(a), Value::Array(b)) => {
                if a.len() != b.len() {
                    return Some(false);
                }
                for (x, y) in a.iter().zip(b) {
                    if !self.equal(x, y)? {
                        return Some(false);
                    }
                }
                true
            }
            (Value::Object(a), Value::Object(b)) => {
                if a.len() != b.len() {
                    return Some(false);
                }
                for (key, x) in a {
                    let Some(y) = b.get(key) else {
                        return Some(false);
                    };
                    if !self.equal(x, y)? {
                        return Some(false);
                    }
                }
                true
            }
            _ => left == right,
        })
    }

    /// Resolves `#` and `#/json/pointer` within the same schema. Everything
    /// else (other documents, anchors) stays undecided and is never fetched.
    fn reference(&self, operand: &Value, value: &Value, path: &Path<'_>, depth: usize) -> Verdict {
        let Some(fragment) = operand.as_str().and_then(|r| r.strip_prefix('#')) else {
            return Verdict::Unknown;
        };
        if !(fragment.is_empty() || fragment.starts_with('/'))
            // Percent-encoded pointers are rare enough not to decode.
            || fragment.contains('%')
            || !self.charge(1 + fragment.len() / 64)
        {
            return Verdict::Unknown;
        }
        match self.root.pointer(fragment) {
            Some(target) => self.evaluate(target, value, path, depth + 1),
            None => Verdict::Unknown,
        }
    }

    fn composition(
        &self,
        schema: &'s Map<String, Value>,
        keyword: &str,
        operand: &'s Value,
        value: &Value,
        path: &Path<'_>,
        depth: usize,
    ) -> Verdict {
        let apply = |subschema| self.evaluate(subschema, value, path, depth + 1);
        match keyword {
            "not" => {
                return match apply(operand) {
                    Verdict::Valid => path.invalid("matches a schema it must not match"),
                    Verdict::Invalid(_) => Verdict::Valid,
                    Verdict::Unknown => Verdict::Unknown,
                };
            }
            "if" => {
                let branch = match apply(operand) {
                    Verdict::Valid => "then",
                    Verdict::Invalid(_) => "else",
                    Verdict::Unknown => {
                        return if schema.contains_key("then") || schema.contains_key("else") {
                            Verdict::Unknown
                        } else {
                            Verdict::Valid
                        };
                    }
                };
                return schema.get(branch).map_or(Verdict::Valid, apply);
            }
            _ => {}
        }
        let Value::Array(branches) = operand else {
            return Verdict::Unknown;
        };
        if keyword == "allOf" {
            let mut verdict = Verdict::Valid;
            for branch in branches {
                if verdict.and(apply(branch)) {
                    break;
                }
            }
            return verdict;
        }
        let (mut valid, mut unknown) = (0usize, 0usize);
        for branch in branches {
            match apply(branch) {
                Verdict::Valid => valid += 1,
                Verdict::Unknown => unknown += 1,
                Verdict::Invalid(_) => {}
            }
            if keyword == "anyOf" && valid > 0 {
                return Verdict::Valid;
            }
            if valid > 1 {
                return path.invalid("matches more than one `oneOf` alternative");
            }
        }
        match (valid, unknown) {
            (0, 0) => path.invalid(format_args!("matches no `{keyword}` alternative")),
            (_, 0) => Verdict::Valid,
            _ => Verdict::Unknown,
        }
    }

    fn check_string(
        &self,
        keyword: &str,
        operand: &'s Value,
        value: &Value,
        path: &Path<'_>,
    ) -> Verdict {
        let Value::String(text) = value else {
            return Verdict::Valid;
        };
        if keyword == "pattern" {
            return match operand.as_str().map(|p| self.matches(p, text)) {
                Some(Some(true)) => Verdict::Valid,
                Some(Some(false)) => path.invalid("does not match the required pattern"),
                _ => Verdict::Unknown,
            };
        }
        let Some(limit) = operand.as_u64() else {
            return Verdict::Unknown;
        };
        if !self.charge(1 + text.len() / 64) {
            return Verdict::Unknown;
        }
        let length = text.chars().count() as u64;
        match keyword {
            "minLength" if length < limit => {
                path.invalid(format_args!("is shorter than {limit} characters"))
            }
            "maxLength" if length > limit => {
                path.invalid(format_args!("is longer than {limit} characters"))
            }
            _ => Verdict::Valid,
        }
    }

    /// Whether `text` contains a match, or `None` if that cannot be decided.
    fn matches(&self, pattern: &'s str, text: &str) -> Option<bool> {
        let cached = self.patterns.borrow().get(pattern).cloned();
        let regex = match cached {
            Some(regex) => regex,
            None => {
                if !self.charge(REGEX_COMPILE_STEPS) {
                    return None;
                }
                let regex = RegexBuilder::new(pattern)
                    .size_limit(MAX_REGEX_BYTES)
                    .dfa_size_limit(MAX_REGEX_BYTES)
                    .build()
                    .ok()
                    .map(Rc::new);
                self.patterns.borrow_mut().insert(pattern, regex.clone());
                regex
            }
        }?;
        // Matching is linear in the text but with a factor that the pattern
        // controls, so every byte costs a step.
        self.charge(1 + text.len()).then(|| regex.is_match(text))
    }

    fn check_array(
        &self,
        schema: &'s Map<String, Value>,
        keyword: &str,
        operand: &'s Value,
        items: &[Value],
        path: &Path<'_>,
        depth: usize,
    ) -> Verdict {
        let mut verdict = Verdict::Valid;
        match keyword {
            "items" => {
                // The array form belongs to older dialects; `evaluate` leaves
                // it undecided because it is not a schema.
                let prefix = match schema.get("prefixItems") {
                    None => 0,
                    Some(Value::Array(prefix)) => prefix.len(),
                    Some(_) => return Verdict::Unknown,
                };
                for (index, item) in items.iter().enumerate().skip(prefix) {
                    let at = Path::Index(path, index);
                    if verdict.and(self.evaluate(operand, item, &at, depth + 1)) {
                        break;
                    }
                }
            }
            "prefixItems" => {
                let Value::Array(schemas) = operand else {
                    return Verdict::Unknown;
                };
                for (index, (subschema, item)) in schemas.iter().zip(items).enumerate() {
                    let at = Path::Index(path, index);
                    if verdict.and(self.evaluate(subschema, item, &at, depth + 1)) {
                        break;
                    }
                }
            }
            "contains" => {
                let limit = |key: &str, default: u64| match schema.get(key) {
                    None => Some(default),
                    Some(limit) => limit.as_u64(),
                };
                let (Some(min), Some(max)) =
                    (limit("minContains", 1), limit("maxContains", u64::MAX))
                else {
                    return Verdict::Unknown;
                };
                let (mut matching, mut undecided) = (0u64, 0u64);
                for item in items {
                    match self.evaluate(operand, item, path, depth + 1) {
                        Verdict::Valid => matching += 1,
                        Verdict::Unknown => undecided += 1,
                        Verdict::Invalid(_) => {}
                    }
                }
                if matching + undecided < min {
                    return path.invalid("contains too few matching items");
                }
                if matching > max {
                    return path.invalid("contains too many matching items");
                }
                if matching < min || matching + undecided > max {
                    return Verdict::Unknown;
                }
            }
            "uniqueItems" => match operand {
                Value::Bool(false) => {}
                Value::Bool(true) => {
                    for (index, item) in items.iter().enumerate() {
                        for earlier in &items[..index] {
                            match self.equal(earlier, item) {
                                Some(true) => return path.invalid("contains duplicate items"),
                                Some(false) => {}
                                None => return Verdict::Unknown,
                            }
                        }
                    }
                }
                _ => return Verdict::Unknown,
            },
            _ => return check_count(keyword == "minItems", operand, items.len(), "items", path),
        }
        verdict
    }

    #[allow(clippy::too_many_arguments)]
    fn check_object(
        &self,
        schema: &'s Map<String, Value>,
        keyword: &str,
        operand: &'s Value,
        members: &Map<String, Value>,
        value: &Value,
        path: &Path<'_>,
        depth: usize,
    ) -> Verdict {
        match keyword {
            "minProperties" | "maxProperties" => {
                return check_count(
                    keyword == "minProperties",
                    operand,
                    members.len(),
                    "properties",
                    path,
                );
            }
            "required" => return self.check_required(operand, members, path),
            "additionalProperties" => {
                return self.additional_properties(schema, operand, members, path, depth);
            }
            "propertyNames" => {
                let mut verdict = Verdict::Valid;
                for key in members.keys() {
                    if !self.charge(1 + key.len() / 64) {
                        return Verdict::Unknown;
                    }
                    let name = Value::String(key.clone());
                    let at = Path::Key(path, key);
                    if verdict.and(self.evaluate(operand, &name, &at, depth + 1)) {
                        break;
                    }
                }
                return verdict;
            }
            _ => {}
        }
        // The remaining keywords map a property name or pattern to a schema.
        let Value::Object(entries) = operand else {
            return Verdict::Unknown;
        };
        let mut verdict = Verdict::Valid;
        for (name, subschema) in entries {
            if !self.charge(1) {
                return Verdict::Unknown;
            }
            let settled = match keyword {
                "patternProperties" => {
                    let mut settled = false;
                    for (key, member) in members {
                        let outcome = match self.matches(name, key) {
                            Some(true) => {
                                let at = Path::Key(path, key);
                                self.evaluate(subschema, member, &at, depth + 1)
                            }
                            Some(false) => continue,
                            None => Verdict::Unknown,
                        };
                        settled = verdict.and(outcome);
                        if settled {
                            break;
                        }
                    }
                    settled
                }
                _ => match members.get(name) {
                    None => false,
                    Some(member) => verdict.and(match keyword {
                        "properties" => {
                            let at = Path::Key(path, name);
                            self.evaluate(subschema, member, &at, depth + 1)
                        }
                        "dependentRequired" => self.check_required(subschema, members, path),
                        // `dependentSchemas` applies to the whole object.
                        _ => self.evaluate(subschema, value, path, depth + 1),
                    }),
                },
            };
            if settled {
                break;
            }
        }
        verdict
    }

    fn check_required(
        &self,
        operand: &Value,
        members: &Map<String, Value>,
        path: &Path<'_>,
    ) -> Verdict {
        let Value::Array(names) = operand else {
            return Verdict::Unknown;
        };
        let mut verdict = Verdict::Valid;
        for name in names {
            if !self.charge(1) {
                return Verdict::Unknown;
            }
            let outcome = match name.as_str() {
                None => Verdict::Unknown,
                Some(name) if members.contains_key(name) => Verdict::Valid,
                Some(name) => Path::Key(path, name).invalid("is required but missing"),
            };
            if verdict.and(outcome) {
                break;
            }
        }
        verdict
    }

    fn additional_properties(
        &self,
        schema: &'s Map<String, Value>,
        operand: &'s Value,
        members: &Map<String, Value>,
        path: &Path<'_>,
        depth: usize,
    ) -> Verdict {
        let named = schema.get("properties").and_then(Value::as_object);
        let patterns = schema.get("patternProperties").and_then(Value::as_object);
        let mut verdict = Verdict::Valid;
        'members: for (key, member) in members {
            if !self.charge(1) {
                return Verdict::Unknown;
            }
            if named.is_some_and(|named| named.contains_key(key)) {
                continue;
            }
            let mut maybe_covered = false;
            for pattern in patterns.into_iter().flat_map(Map::keys) {
                match self.matches(pattern, key) {
                    Some(true) => continue 'members,
                    Some(false) => {}
                    None => maybe_covered = true,
                }
            }
            let at = Path::Key(path, key);
            let outcome = match self.evaluate(operand, member, &at, depth + 1) {
                Verdict::Invalid(_) if maybe_covered => Verdict::Unknown,
                outcome => outcome,
            };
            if verdict.and(outcome) {
                break;
            }
        }
        verdict
    }
}

fn check_type(operand: &Value, value: &Value, path: &Path<'_>) -> Verdict {
    let matches_name = |name: &str| {
        Some(match name {
            "null" => value.is_null(),
            "boolean" => value.is_boolean(),
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            // `1.0` is an integer in JSON Schema.
            "integer" => value.as_number().is_some_and(|n| {
                n.is_i64() || n.is_u64() || n.as_f64().is_some_and(|f| f.fract() == 0.0)
            }),
            _ => return None,
        })
    };
    let names: Option<Vec<&str>> = match operand {
        Value::String(name) => Some(vec![name]),
        Value::Array(names) => names.iter().map(Value::as_str).collect(),
        _ => None,
    };
    let Some(names) = names else {
        return Verdict::Unknown;
    };
    let mut undecided = false;
    for name in &names {
        match matches_name(name) {
            Some(true) => return Verdict::Valid,
            Some(false) => {}
            None => undecided = true,
        }
    }
    if undecided {
        return Verdict::Unknown;
    }
    // Every name is one of the seven known types here, but may be repeated.
    let mut expected = names;
    expected.sort_unstable();
    expected.dedup();
    path.invalid(format_args!("is not of type {}", expected.join(" or ")))
}

fn check_count(
    is_minimum: bool,
    operand: &Value,
    count: usize,
    noun: &str,
    path: &Path<'_>,
) -> Verdict {
    let Some(limit) = operand.as_u64() else {
        return Verdict::Unknown;
    };
    let count = count as u64;
    if is_minimum && count < limit {
        path.invalid(format_args!("has fewer than {limit} {noun}"))
    } else if !is_minimum && count > limit {
        path.invalid(format_args!("has more than {limit} {noun}"))
    } else {
        Verdict::Valid
    }
}

fn check_number(keyword: &str, operand: &Value, value: &Value, path: &Path<'_>) -> Verdict {
    let Value::Number(number) = value else {
        return Verdict::Valid;
    };
    // Also covers the boolean `exclusiveMinimum` of draft 4.
    let Value::Number(limit) = operand else {
        return Verdict::Unknown;
    };
    if keyword == "multipleOf" {
        return match is_multiple_of(number, limit) {
            Some(true) => Verdict::Valid,
            Some(false) => path.invalid(format_args!("is not a multiple of {limit}")),
            None => Verdict::Unknown,
        };
    }
    let Some(ordering) = compare_numbers(number, limit) else {
        return Verdict::Unknown;
    };
    let (holds, relation) = match keyword {
        "minimum" => (ordering.is_ge(), "at least"),
        "maximum" => (ordering.is_le(), "at most"),
        "exclusiveMinimum" => (ordering.is_gt(), "greater than"),
        _ => (ordering.is_lt(), "less than"),
    };
    if holds {
        Verdict::Valid
    } else {
        path.invalid(format_args!("is not {relation} {limit}"))
    }
}

fn as_integer(number: &Number) -> Option<i128> {
    number
        .as_i64()
        .map(i128::from)
        .or_else(|| number.as_u64().map(i128::from))
}

/// Compares integers exactly and everything else as `f64`.
fn compare_numbers(left: &Number, right: &Number) -> Option<Ordering> {
    if let (Some(a), Some(b)) = (as_integer(left), as_integer(right)) {
        return Some(a.cmp(&b));
    }
    left.as_f64()?.partial_cmp(&right.as_f64()?)
}

fn is_multiple_of(number: &Number, divisor: &Number) -> Option<bool> {
    if let (Some(a), Some(b)) = (as_integer(number), as_integer(divisor)) {
        return (b > 0).then(|| a % b == 0);
    }
    let (number, divisor) = (number.as_f64()?, divisor.as_f64()?);
    if divisor <= 0.0 {
        return None;
    }
    let quotient = number / divisor;
    if !quotient.is_finite() {
        return None;
    }
    // Decimal steps such as 0.1 have no exact binary form, so allow for the
    // rounding error of the division.
    let error = (quotient - quotient.round()).abs();
    Some(error <= quotient.abs().max(1.0) * 1e-9)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, Instant};

    fn check(schema: Value, value: Value) -> SchemaCheck {
        check_structured_content(&schema, Some(&value))
    }

    #[track_caller]
    fn assert_mismatch(schema: Value, value: Value, expected: &str) {
        match check(schema, value) {
            SchemaCheck::Mismatch(reason) => {
                assert!(reason.contains(expected), "got {reason:?}");
            }
            other => panic!("expected a mismatch, got {other:?}"),
        }
    }

    #[test]
    fn typical_tool_schema() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "count": {"type": "integer", "minimum": 0},
                "items": {"type": "array", "items": {"$ref": "#/$defs/item"}}
            },
            "required": ["count", "items"],
            "additionalProperties": false,
            "$defs": {
                "item": {
                    "type": "object",
                    "properties": {"id": {"type": "string", "pattern": "^[a-z]+$"}},
                    "required": ["id"]
                }
            }
        });
        let ok = json!({"count": 1.0, "items": [{"id": "abc"}]});
        assert_eq!(check(schema.clone(), ok), SchemaCheck::Conforms);
        for (value, expected) in [
            (json!([]), "the result is not of type object"),
            (json!({"items": []}), "/count is required"),
            (
                json!({"count": "secret", "items": []}),
                "/count is not of type integer",
            ),
            (
                json!({"count": -1, "items": []}),
                "/count is not at least 0",
            ),
            (
                json!({"count": 1, "items": [{"id": "a"}, {"id": "B"}]}),
                "/items/1/id does not match",
            ),
            (
                json!({"count": 1, "items": [], "x": 1}),
                "/x is not allowed",
            ),
        ] {
            assert_mismatch(schema.clone(), value, expected);
        }
    }

    #[test]
    fn each_keyword_accepts_and_rejects() {
        let cases = [
            (json!({"type": ["string", "null"]}), json!(null), json!(1)),
            (json!({"enum": [1, "a"]}), json!(1.0), json!("b")),
            (
                json!({"const": {"a": [1]}}),
                json!({"a": [1]}),
                json!({"a": [2]}),
            ),
            (
                json!({"allOf": [{"minimum": 1}, {"maximum": 3}]}),
                json!(2),
                json!(4),
            ),
            (
                json!({"anyOf": [{"type": "string"}, {"minimum": 5}]}),
                json!("a"),
                json!(4),
            ),
            (
                json!({"oneOf": [{"minimum": 1}, {"minimum": 5}]}),
                json!(2),
                json!(6),
            ),
            (json!({"not": {"type": "string"}}), json!(1), json!("a")),
            (
                json!({"if": {"type": "string"}, "then": {"minLength": 2}, "else": {"minimum": 2}}),
                json!("ab"),
                json!(1),
            ),
            (json!({"exclusiveMinimum": 1}), json!(1.5), json!(1)),
            (json!({"exclusiveMaximum": 1}), json!(0), json!(1)),
            (json!({"multipleOf": 0.1}), json!(0.3), json!(0.35)),
            (json!({"multipleOf": 3}), json!(9), json!(10)),
            (json!({"maxLength": 2}), json!("éé"), json!("ééé")),
            (
                json!({"prefixItems": [{"type": "string"}], "items": false}),
                json!(["a"]),
                json!(["a", 1]),
            ),
            (
                json!({"contains": {"type": "string"}}),
                json!([1, "a"]),
                json!([1]),
            ),
            (
                json!({"contains": {"type": "string"}, "maxContains": 1}),
                json!(["a"]),
                json!(["a", "b"]),
            ),
            (
                json!({"uniqueItems": true}),
                json!([1, "1"]),
                json!([1, 1.0]),
            ),
            (json!({"minItems": 1}), json!([1]), json!([])),
            (json!({"maxItems": 1}), json!([1]), json!([1, 2])),
            (json!({"minProperties": 1}), json!({"a": 1}), json!({})),
            (
                json!({"maxProperties": 1}),
                json!({"a": 1}),
                json!({"a": 1, "b": 1}),
            ),
            (
                json!({"propertyNames": {"maxLength": 1}}),
                json!({"a": 1}),
                json!({"ab": 1}),
            ),
            (
                json!({"patternProperties": {"^n": {"type": "integer"}}, "additionalProperties": false}),
                json!({"n1": 1}),
                json!({"n1": "x"}),
            ),
            (
                json!({"dependentRequired": {"a": ["b"]}}),
                json!({"b": 1}),
                json!({"a": 1}),
            ),
            (
                json!({"dependentSchemas": {"a": {"required": ["b"]}}}),
                json!({"a": 1, "b": 1}),
                json!({"a": 1}),
            ),
        ];
        for (schema, good, bad) in cases {
            assert_eq!(
                check(schema.clone(), good),
                SchemaCheck::Conforms,
                "{schema}"
            );
            assert_mismatch(schema, bad, "");
        }
    }

    #[test]
    fn undecidable_parts_never_produce_a_mismatch() {
        for schema in [
            json!({"$ref": "https://example.com/schema.json"}),
            json!({"$ref": "#/$defs/missing"}),
            json!({"unevaluatedProperties": false}),
            json!({"not": {"$ref": "other.json"}}),
            json!({"not": {"not": {"$ref": "other.json"}}}),
            json!({"oneOf": [{"type": "object"}, {"$ref": "other.json"}]}),
            json!({"type": "record"}),
            json!({"required": "a"}),
            // Look-around is valid ECMAScript but not supported here.
            json!({"patternProperties": {"(?=a)": {}}, "additionalProperties": false}),
        ] {
            assert_eq!(
                check(schema.clone(), json!({"a": 1})),
                SchemaCheck::Unverified,
                "{schema}"
            );
        }
        // A definite failure still wins over an undecidable sibling.
        assert_mismatch(
            json!({"$ref": "other.json", "type": "string"}),
            json!(1),
            "is not of type string",
        );
        assert_eq!(
            check_structured_content(&json!({"type": "object"}), None),
            SchemaCheck::Unverified
        );
    }

    #[test]
    fn hostile_schemas_stop_at_the_limits() {
        let started = Instant::now();
        assert_eq!(
            check(json!({"$ref": "#"}), json!(1)),
            SchemaCheck::Unverified
        );
        // 2^n branches through mutually referencing definitions.
        let mut defs = Map::new();
        for level in 0..60 {
            let next = json!({"$ref": format!("#/$defs/d{}", level + 1)});
            defs.insert(format!("d{level}"), json!({"allOf": [next.clone(), next]}));
        }
        defs.insert("d60".into(), json!(true));
        assert_eq!(
            check(json!({"$ref": "#/$defs/d0", "$defs": defs}), json!(1)),
            SchemaCheck::Unverified
        );
        // Quadratic comparison, and a pattern that compiles to a huge program.
        let many: Vec<u32> = (0..100_000).collect();
        assert_eq!(
            check(json!({"uniqueItems": true}), json!(many)),
            SchemaCheck::Unverified
        );
        assert_eq!(
            check(json!({"pattern": "((a{99}){99}){99}"}), json!("a")),
            SchemaCheck::Unverified
        );
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn mismatch_text_is_bounded_and_omits_values() {
        let key = format!("k\n{}", "x".repeat(10_000));
        let SchemaCheck::Mismatch(reason) = check(
            json!({"additionalProperties": {"type": "string"}}),
            json!({key: {"token": "returned-value"}}),
        ) else {
            panic!("expected a mismatch");
        };
        assert!(reason.len() < 400, "{}", reason.len());
        assert!(!reason.contains('\n'));
        assert!(!reason.contains("returned-value"));
    }
}
