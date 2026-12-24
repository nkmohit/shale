//! Reduces tool schemas to the part of OpenAPI that Gemini accepts.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

/// Maximum nesting depth permitted when sanitizing a tool JSON Schema into the
/// OpenAPI 3.0 subset accepted by Gemini `parameters`.
///
/// Nodes nested beyond this depth are truncated to a leaf `{ "type": "string" }`
/// schema so pathological inputs cannot cause a stack overflow.
pub const MAX_SCHEMA_DEPTH: usize = 64;

/// Sanitizes an arbitrary JSON Schema into the OpenAPI 3.0 subset accepted by Gemini `parameters`.
///
/// Uses an iterative explicit-stack traversal with a strict depth cap
/// ([`MAX_SCHEMA_DEPTH`]) so pathological deeply nested schemas are truncated
/// cleanly to `{ "type": "string" }` with O(1) call-stack usage and zero risk
/// of stack overflow.
#[must_use]
pub fn sanitize_openapi_schema(schema: &Value) -> Value {
    let mut cleaned = sanitize_node(schema);
    if let Value::Object(ref mut map) = cleaned {
        if !map.contains_key("type") {
            map.insert("type".into(), Value::String("object".into()));
        }
        if map.get("type").and_then(Value::as_str) == Some("object")
            && !map.contains_key("properties")
        {
            map.insert("properties".into(), Value::Object(Map::new()));
        }
    } else {
        cleaned = json!({ "type": "object", "properties": {} });
    }
    cleaned
}

enum SanitizeSlot {
    Root,
    Property(String),
    Items,
}

struct SanitizeFrame<'a> {
    slot: SanitizeSlot,
    obj: &'a Map<String, Value>,
    out: Map<String, Value>,
    union_nullable: bool,
    union_desc: Option<&'a Value>,
    pending_props: Vec<(&'a String, &'a Value)>,
    pending_items: Option<&'a Value>,
    clean_props: Option<Map<String, Value>>,
    depth: usize,
}

enum StartOutcome<'a> {
    Leaf(Value),
    Push(SanitizeFrame<'a>),
}

fn start_sanitize_node<'a>(
    slot: SanitizeSlot,
    mut node: &'a Value,
    mut depth: usize,
) -> StartOutcome<'a> {
    let mut union_nullable = false;
    let mut union_desc: Option<&'a Value> = None;

    // Iteratively collapse nullable `anyOf`/`oneOf` wrappers like
    // `[{"type":"string"},{"type":"null"}]`, charging every hop against
    // `MAX_SCHEMA_DEPTH` so pathological union chains cannot spin unboundedly.
    while depth < MAX_SCHEMA_DEPTH {
        let Value::Object(obj) = node else {
            break;
        };
        let mut unwrapped: Option<(&'a Value, bool)> = None;
        for union_key in ["anyOf", "oneOf"] {
            if let Some(Value::Array(variants)) = obj.get(union_key) {
                let mut nullable = false;
                let mut chosen: Option<&'a Value> = None;
                for v in variants {
                    let is_null = v.get("type").and_then(Value::as_str) == Some("null");
                    if is_null {
                        nullable = true;
                    } else if chosen.is_none() {
                        chosen = Some(v);
                    }
                }
                if let Some(primary) = chosen {
                    unwrapped = Some((primary, nullable));
                    break;
                }
            }
        }
        if let Some((primary, nullable)) = unwrapped {
            if nullable {
                union_nullable = true;
            }
            if let Some(desc) = obj.get("description") {
                union_desc = Some(desc);
            }
            node = primary;
            depth += 1;
        } else {
            break;
        }
    }

    let obj = if depth >= MAX_SCHEMA_DEPTH {
        None
    } else if let Value::Object(map) = node {
        Some(map)
    } else {
        None
    };

    let Some(obj) = obj else {
        let mut m = Map::new();
        m.insert("type".into(), Value::String("string".into()));
        if union_nullable {
            m.insert("nullable".into(), Value::Bool(true));
        }
        if let Some(desc) = union_desc {
            m.insert("description".into(), desc.clone());
        }
        return StartOutcome::Leaf(Value::Object(m));
    };

    let mut out = Map::new();
    let mut nullable = false;

    if let Some(ty) = obj.get("type") {
        match ty {
            Value::String(s) if s != "null" => {
                out.insert("type".into(), Value::String(s.to_ascii_lowercase()));
            }
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        if s == "null" {
                            nullable = true;
                        } else if !out.contains_key("type") {
                            out.insert("type".into(), Value::String(s.to_ascii_lowercase()));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(desc) = obj.get("description").and_then(Value::as_str) {
        out.insert("description".into(), Value::String(desc.to_owned()));
    }
    if let Some(fmt) = obj.get("format").and_then(Value::as_str)
        && matches!(fmt, "enum" | "date-time")
    {
        out.insert("format".into(), Value::String(fmt.to_owned()));
    }
    if let Some(Value::Array(vals)) = obj.get("enum") {
        let strings: Vec<Value> = vals
            .iter()
            .filter_map(|v| v.as_str().map(|s| Value::String(s.to_owned())))
            .collect();
        if !strings.is_empty() {
            out.insert("enum".into(), Value::Array(strings));
        }
    }
    if nullable || obj.get("nullable").and_then(Value::as_bool) == Some(true) {
        out.insert("nullable".into(), Value::Bool(true));
    }
    if let Some(min) = obj.get("minimum").and_then(Value::as_f64) {
        out.insert("minimum".into(), json!(min));
    }
    if let Some(max) = obj.get("maximum").and_then(Value::as_f64) {
        out.insert("maximum".into(), json!(max));
    }

    let (pending_props, clean_props) = if let Some(Value::Object(props)) = obj.get("properties") {
        (props.iter().rev().collect(), Some(Map::new()))
    } else {
        (Vec::new(), None)
    };

    let mut pending_items = None;
    if let Some(items) = obj.get("items") {
        match items {
            Value::Array(arr) => {
                if let Some(first) = arr.first() {
                    pending_items = Some(first);
                } else {
                    out.insert("items".into(), json!({ "type": "string" }));
                }
            }
            other => {
                pending_items = Some(other);
            }
        }
    }

    StartOutcome::Push(SanitizeFrame {
        slot,
        obj,
        out,
        union_nullable,
        union_desc,
        pending_props,
        pending_items,
        clean_props,
        depth,
    })
}

fn finalize_sanitize_frame(mut frame: SanitizeFrame<'_>) -> (SanitizeSlot, Value) {
    if let Some(clean_props) = frame.clean_props {
        frame
            .out
            .insert("properties".into(), Value::Object(clean_props));
        if !frame.out.contains_key("type") {
            frame
                .out
                .insert("type".into(), Value::String("object".into()));
        }
    }
    if frame.out.contains_key("items") && !frame.out.contains_key("type") {
        frame
            .out
            .insert("type".into(), Value::String("array".into()));
    }
    if !frame.out.contains_key("type") {
        frame
            .out
            .insert("type".into(), Value::String("string".into()));
    }

    // Enforce Gemini OpenAPI 3.0 structural requirements at every nesting level.
    match frame.out.get("type").and_then(Value::as_str) {
        Some("array") if !frame.out.contains_key("items") => {
            frame
                .out
                .insert("items".into(), json!({ "type": "string" }));
        }
        Some("object") if !frame.out.contains_key("properties") => {
            frame
                .out
                .insert("properties".into(), Value::Object(Map::new()));
        }
        _ => {}
    }

    if let Some(Value::Array(req_fields)) = frame.obj.get("required")
        && let Some(Value::Object(clean_props)) = frame.out.get("properties")
    {
        let mut seen_req = HashSet::new();
        let valid: Vec<Value> = req_fields
            .iter()
            .filter_map(|v| {
                let key = v.as_str()?;
                (clean_props.contains_key(key) && seen_req.insert(key))
                    .then(|| Value::String(key.to_owned()))
            })
            .collect();
        if !valid.is_empty() {
            frame.out.insert("required".into(), Value::Array(valid));
        }
    }

    if frame.union_nullable {
        frame.out.insert("nullable".into(), Value::Bool(true));
    }
    if let Some(desc) = frame.union_desc
        && !frame.out.contains_key("description")
    {
        frame.out.insert("description".into(), desc.clone());
    }

    (frame.slot, Value::Object(frame.out))
}

fn attach_to_parent(parent: &mut SanitizeFrame<'_>, slot: SanitizeSlot, value: Value) {
    match slot {
        SanitizeSlot::Property(key) => {
            if let Some(clean_props) = parent.clean_props.as_mut() {
                clean_props.insert(key, value);
            }
        }
        SanitizeSlot::Items => {
            parent.out.insert("items".into(), value);
        }
        SanitizeSlot::Root => {}
    }
}

fn sanitize_node(root: &Value) -> Value {
    let mut stack: Vec<SanitizeFrame<'_>> = Vec::new();
    match start_sanitize_node(SanitizeSlot::Root, root, 0) {
        StartOutcome::Leaf(v) => return v,
        StartOutcome::Push(frame) => stack.push(frame),
    }

    while let Some(top) = stack.last_mut() {
        let next_depth = top.depth + 1;
        if let Some((key, child)) = top.pending_props.pop() {
            let slot = SanitizeSlot::Property(key.clone());
            match start_sanitize_node(slot, child, next_depth) {
                StartOutcome::Leaf(val) => {
                    if let Some(clean_props) = top.clean_props.as_mut() {
                        clean_props.insert(key.clone(), val);
                    }
                }
                StartOutcome::Push(frame) => stack.push(frame),
            }
            continue;
        }
        if let Some(items_child) = top.pending_items.take() {
            match start_sanitize_node(SanitizeSlot::Items, items_child, next_depth) {
                StartOutcome::Leaf(val) => {
                    top.out.insert("items".into(), val);
                }
                StartOutcome::Push(frame) => stack.push(frame),
            }
            continue;
        }

        if let Some(done) = stack.pop() {
            let (slot, value) = finalize_sanitize_frame(done);
            if let Some(parent) = stack.last_mut() {
                attach_to_parent(parent, slot, value);
            } else {
                return value;
            }
        }
    }

    json!({ "type": "string" })
}
