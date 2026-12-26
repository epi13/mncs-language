//! Generic bounded structured-artifact effects (Phase IV).
//!
//! The language value model is the schema authority.  This module only
//! supplies the external transport: a bounded canonical JSON envelope is
//! decoded against the nominal [`BodyType`] already present in the linked
//! [`Program`], or encoded from a value that has already passed that type
//! boundary.  Applications do not receive a dynamic JSON tree and no
//! application-specific decoder belongs here.

mod toml_input;

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Number, Value as JsonValue};

use crate::canonical::sha256_hex;
use crate::execution::{ExecutionValue, HostGrant};
use crate::{BodyType, FiniteType, Program, RecordType, SemanticId, SequenceBound};

/// External artifact schema for the generic structured transport.
pub const STRUCTURED_ARTIFACT_SCHEMA_VERSION: &str = "mncs.structured-artifact/1";
/// Maximum size of a structured_project field policy, independent of path widths.
pub const STRUCTURED_PROJECTION_MAX_BYTES: usize = 4096;
/// Maximum bytes read or published for one structured artifact.
pub const STRUCTURED_ARTIFACT_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Maximum decoded JSON nesting depth.
pub const STRUCTURED_MAX_DEPTH: usize = 64;
/// Maximum decoded JSON values in one artifact.
pub const STRUCTURED_MAX_NODES: usize = 32 * 1024;
/// Captured process documents can contain large opaque subtrees (e.g. VM
/// artifacts). Only decode/publish accept this budget, never typed file reads.
const CAPTURE_MAX_NODES: usize = 128 * 1024;
/// Maximum members in one decoded object or array.
pub const STRUCTURED_MAX_COLLECTION: usize = 8192;
/// Maximum bytes in one decoded JSON string.
pub const STRUCTURED_MAX_STRING_BYTES: usize = 1024 * 1024;
/// Maximum relative artifact path carried by a source value.
pub const STRUCTURED_PATH_MAX_BYTES: usize = 1024;
/// Maximum schema/interface label carried by a source value.
pub const STRUCTURED_SCHEMA_MAX_BYTES: usize = 64;

/// Provenance of one structured artifact effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredEffect {
    pub kind: String,
    pub target: String,
    pub provenance: String,
}

/// Structured effects have only two boundary meanings.  Malformed input is
/// an invalid request; an unavailable or failed host resource is a runtime
/// failure.  Neither case is coerced into an empty record or successful
/// publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StructuredFail {
    InvalidRequest(String),
    RuntimeFailure(String),
}

impl StructuredFail {
    fn invalid(message: impl Into<String>) -> Self {
        Self::InvalidRequest(message.into())
    }

    fn runtime(message: impl Into<String>) -> Self {
        Self::RuntimeFailure(message.into())
    }
}

#[derive(Debug, Clone)]
struct ArtifactPath {
    root: PathBuf,
    target: PathBuf,
    display: String,
}

/// Read and decode one external artifact from an explicit relative path
/// under the granted root.  `expected` is the nominal source-level result
/// type; `schema` is the contract's external schema revision.  Both are
/// checked before the typed value is returned.
pub fn structured_read_value(
    program: &Program,
    expected: &BodyType,
    grant: &HostGrant,
    path: &[u8],
    schema: &[u8],
) -> Result<(ExecutionValue, StructuredEffect), StructuredFail> {
    structured_read_value_with_policy(program, expected, grant, path, schema, None, None)
}

/// Read an identity-bearing external contract.  The ordinary structured
/// reader intentionally remains a projection decoder: it may accept a richer
/// wire document when a consumer only needs the fields declared by its
/// nominal type.  Canonical identity establishment must use this entrypoint.
/// It accepts only fields declared non-semantic by the contract owner and
/// refuses every other extension before a typed value can be used to derive
/// identity.
pub fn structured_read_identity_value(
    program: &Program,
    expected: &BodyType,
    grant: &HostGrant,
    path: &[u8],
    schema: &[u8],
    extension_policy: &[u8],
) -> Result<(ExecutionValue, StructuredEffect), StructuredFail> {
    let policy = parse_identity_extension_policy(extension_policy)?;
    structured_read_value_with_policy(program, expected, grant, path, schema, Some(&policy), None)
}

pub(crate) fn structured_project_value(
    program: &Program,
    expected: &BodyType,
    grant: &HostGrant,
    path: &[u8],
    schema: &[u8],
    policy: &[u8],
) -> Result<(ExecutionValue, StructuredEffect), StructuredFail> {
    structured_read_value_with_policy(program, expected, grant, path, schema, None, Some(policy))
}

// Inspection retains type information for heterogeneous configuration data.
// Unlike scalar projection this is total for JSON values. It never converts
// a boolean, a floating-point number or an oversized integer to an i64.
fn inspected_kind(value: Option<&JsonValue>) -> &'static str {
    match value {
        None => "missing",
        Some(JsonValue::Null) => "null",
        Some(JsonValue::Bool(_)) => "boolean",
        Some(JsonValue::Number(n)) if n.is_i64() => "integer",
        Some(JsonValue::Number(n)) if n.is_u64() => "unsigned",
        Some(JsonValue::Number(_)) => "float",
        Some(JsonValue::String(_)) => "string",
        Some(JsonValue::Array(_)) => "array",
        Some(JsonValue::Object(_)) => "object",
    }
}

fn inspect_value(value: Option<&JsonValue>, spec: &Inspection<'_>) -> JsonValue {
    let rendered = match value {
        Some(v @ (JsonValue::Bool(_) | JsonValue::Number(_))) if spec.scalar_text => {
            Some(v.to_string())
        }
        _ => None,
    };
    let text = value.and_then(JsonValue::as_str).or(rendered.as_deref());
    let text_limit = spec.text_limit;
    let overflow = text_limit.is_some_and(|limit| text.is_some_and(|s| s.len() > limit));
    let mut inspected = serde_json::json!({
        "kind": inspected_kind(value),
        "text": if overflow { "" } else { text.unwrap_or_default() },
        "blank": text.is_some_and(|s| s.trim().is_empty()),
        "integer": value.and_then(JsonValue::as_i64).unwrap_or_default(),
    });
    if text_limit.is_some() {
        inspected["overflow"] = JsonValue::Bool(overflow);
    }
    inspected
}

struct Inspection<'a> {
    mode: &'a str,
    limit: usize,
    text_limit: Option<usize>,
    scalar_text: bool,
}

fn inspection_rule(rule: &JsonValue) -> Option<Inspection<'_>> {
    let object = rule.as_object()?;
    let mode = object.get("inspect")?.as_str()?;
    let mut spec = Inspection {
        mode,
        limit: STRUCTURED_MAX_COLLECTION,
        text_limit: None,
        scalar_text: false,
    };
    for (name, value) in object {
        match (mode, name.as_str()) {
            ("value" | "values" | "rows", "inspect") => {}
            ("value" | "values", "scalar_text") => spec.scalar_text = value.as_bool()?,
            ("values", "limit") => {
                let limit = usize::try_from(value.as_u64()?).ok()?;
                if !(1..=STRUCTURED_MAX_COLLECTION).contains(&limit) {
                    return None;
                }
                spec.limit = limit;
            }
            ("value" | "values", "text_limit") => {
                let limit = usize::try_from(value.as_u64()?).ok()?;
                if !(1..=STRUCTURED_MAX_STRING_BYTES).contains(&limit) {
                    return None;
                }
                spec.text_limit = Some(limit);
            }
            _ => return None,
        }
    }
    Some(spec)
}

fn inspect_field(value: Option<JsonValue>, spec: Inspection<'_>) -> JsonValue {
    let Inspection { mode, limit, .. } = spec;
    if mode == "value" {
        return inspect_value(value.as_ref(), &spec);
    }
    let kind = inspected_kind(value.as_ref());
    let items = match value {
        Some(JsonValue::Array(items)) => items,
        _ => Vec::new(),
    };
    let count = items.len();
    // Never present a truncated prefix as a complete array.
    let items = if count > limit { Vec::new() } else { items };
    let items = items
        .into_iter()
        .map(|item| {
            if mode == "values" {
                return inspect_value(Some(&item), &spec);
            }
            let mut row = Map::new();
            let is_object = item.is_object();
            let value = match item {
                JsonValue::Object(fields) => fields,
                _ => Map::new(),
            };
            let keys = value.keys().cloned().map(JsonValue::String).collect();
            row.insert("is_object".into(), JsonValue::Bool(is_object));
            row.insert("keys".into(), JsonValue::Array(keys));
            row.insert("value".into(), JsonValue::Object(value));
            JsonValue::Object(row)
        })
        .collect();
    let mut result = Map::new();
    result.insert("kind".into(), JsonValue::String(kind.to_owned()));
    result.insert("count".into(), JsonValue::from(count));
    result.insert("items".into(), JsonValue::Array(items));
    JsonValue::Object(result)
}

// Preserve the distinction between absent, null, string, boolean and number.
// Consumers decide which representations are admissible. Integer-valued
// floats need their exact base-ten integer, not a rounded display prefix.
fn scalar_projection(value: Option<&JsonValue>) -> Result<JsonValue, StructuredFail> {
    let (kind, text) = match value {
        None => ("missing", String::new()),
        Some(JsonValue::Null) => ("null", String::new()),
        Some(JsonValue::String(value)) => ("string", value.clone()),
        Some(JsonValue::Bool(flag)) => ("boolean", flag.to_string()),
        Some(JsonValue::Number(number)) => {
            let text = if number.is_f64() {
                let float = number
                    .as_f64()
                    .ok_or_else(|| StructuredFail::invalid("invalid projection number"))?;
                if float.fract() == 0.0 {
                    format!("{float:.0}")
                } else {
                    float.to_string()
                }
            } else {
                number.to_string()
            };
            ("number", text)
        }
        _ => return Err(StructuredFail::invalid("projection expected a scalar")),
    };
    Ok(serde_json::json!({"kind":kind,"text":text}))
}

// Page boundaries must not split UTF-8 scalars because each page travels
// through the external byte-view representation as one JSON string.
fn compact_json_pages(value: &JsonValue) -> Result<JsonValue, StructuredFail> {
    let text = serde_json::to_string(value)
        .map_err(|e| StructuredFail::invalid(format!("cannot project JSON: {e}")))?;
    utf8_pages(&text)
}

// Escape after serialization so existing JSON escapes remain untouched.
fn ascii_json_pages(value: &JsonValue) -> Result<JsonValue, StructuredFail> {
    use std::fmt::Write;
    let json = serde_json::to_string(value)
        .map_err(|e| StructuredFail::invalid(format!("cannot project JSON: {e}")))?;
    let mut out = String::new();
    for c in json.chars() {
        if c < '\u{7f}' {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                write!(out, "\\u{unit:04x}").expect("writing to a string");
            }
        }
        if out.len() > STRUCTURED_ARTIFACT_MAX_BYTES {
            return Err(StructuredFail::invalid("ASCII JSON exceeds page capacity"));
        }
    }
    utf8_pages(&out)
}

fn utf8_pages(text: &str) -> Result<JsonValue, StructuredFail> {
    split_text(text, 4096, false)
}

fn text_width(rule: &JsonValue, name: &str, minimum: u64) -> Option<usize> {
    let fields = rule.as_object()?;
    let width = fields.get(name)?.as_u64()?;
    (fields.len() == 1 && (minimum..=4096).contains(&width)).then_some(width as usize)
}

fn prefix_end(text: &str, width: usize) -> usize {
    let mut end = text.len().min(width);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn split_text(mut rest: &str, width: usize, measured: bool) -> Result<JsonValue, StructuredFail> {
    let byte_length = rest.len();
    let mut pages = Vec::new();
    while !rest.is_empty() {
        if pages.len() == 1024 {
            return Err(StructuredFail::invalid(
                "JSON projection exceeds page limit",
            ));
        }
        let end = prefix_end(rest, width);
        pages.push(if measured {
            serde_json::json!({"bytes": &rest[..end], "length": end})
        } else {
            JsonValue::String(rest[..end].to_owned())
        });
        rest = &rest[end..];
    }
    if measured {
        Ok(serde_json::json!({"chunks": pages, "byte_length": byte_length}))
    } else {
        Ok(JsonValue::Array(pages))
    }
}

fn projection_flag(rule: &JsonValue, name: &str) -> bool {
    rule.as_object().is_some_and(|fields| {
        fields.len() == 1 && fields.get(name).and_then(JsonValue::as_bool) == Some(true)
    })
}

// Filter only immediate members, before applying the ordinary JSON page
// encoder. Nested objects and unrecognized extension keys remain intact.
fn object_pages_rule(rule: &JsonValue) -> Option<(Vec<&str>, Vec<&str>)> {
    let outer = rule.as_object()?;
    let spec = outer.get("object_pages")?.as_object()?;
    if outer.len() != 1
        || spec.is_empty()
        || spec
            .keys()
            .any(|key| !matches!(key.as_str(), "omit" | "omit_prefixes"))
    {
        return None;
    }
    fn names<'a>(spec: &'a Map<String, JsonValue>, key: &str) -> Option<Vec<&'a str>> {
        let Some(items) = spec.get(key) else {
            return Some(Vec::new());
        };
        items
            .as_array()?
            .iter()
            .map(|item| item.as_str().filter(|s| !s.is_empty()))
            .collect()
    }
    Some((names(spec, "omit")?, names(spec, "omit_prefixes")?))
}

// Restrict defaults to the same shapes as null-coalescing rules.
fn missing_default(rule: &JsonValue) -> Option<&JsonValue> {
    let fields = rule.as_object()?;
    let value = fields.get("if_missing")?;
    (fields.len() == 1
        && (value.is_number()
            || value.is_boolean()
            || value.as_object().is_some_and(Map::is_empty)
            || value.as_array().is_some_and(Vec::is_empty)))
    .then_some(value)
}

// Only the application supplies these paths. A star iterates existing array
// elements. Defaults are applied top-down and never coerce present scalars.
fn project_at(
    value: &mut JsonValue,
    path: &[&str],
    rule: &JsonValue,
) -> Result<(), StructuredFail> {
    let key = path[0];
    if key == "*" {
        for item in value
            .as_array_mut()
            .ok_or_else(|| StructuredFail::invalid("projection expected an array"))?
        {
            project_at(item, &path[1..], rule)?;
        }
    } else {
        let fields = value
            .as_object_mut()
            .ok_or_else(|| StructuredFail::invalid("projection expected an object"))?;
        if path.len() > 1 {
            if let Some(child) = fields.get_mut(key) {
                project_at(child, &path[1..], rule)?;
            }
        } else if let Some(source) = rule.as_str() {
            if fields.contains_key(source) && fields.contains_key(key) {
                return Err(StructuredFail::invalid("ambiguous projection alias"));
            }
            if let Some(original) = fields.remove(source) {
                fields.insert(key.to_owned(), original);
            }
        } else if let Some(default) = missing_default(rule) {
            if !fields.contains_key(key) {
                fields.insert(key.to_owned(), default.clone());
            }
        } else if let Some(spec) = inspection_rule(rule) {
            let view = inspect_field(fields.remove(key), spec);
            fields.insert(key.to_owned(), view);
        } else if projection_flag(rule, "object_items") {
            let items = fields
                .entry(key.to_owned())
                .or_insert_with(|| JsonValue::Array(Vec::new()))
                .as_array_mut()
                .ok_or_else(|| StructuredFail::invalid("object_items requires an array"))?;
            items.retain(JsonValue::is_object);
        } else if let Some(width) = text_width(rule, "text_prefix", 1) {
            let Some(JsonValue::String(text)) = fields.get_mut(key) else {
                return Err(StructuredFail::invalid(
                    "text_prefix requires a present string",
                ));
            };
            text.truncate(prefix_end(text, width));
        } else if let Some(width) = text_width(rule, "text_chunks", 4) {
            let text = fields
                .get(key)
                .and_then(JsonValue::as_str)
                .ok_or_else(|| StructuredFail::invalid("text_chunks requires a present string"))?;
            let document = split_text(text, width, true)?;
            fields.insert(key.to_owned(), document);
        } else if projection_flag(rule, "text_pages") {
            let text = fields
                .get(key)
                .and_then(JsonValue::as_str)
                .ok_or_else(|| StructuredFail::invalid("text_pages requires a present string"))?;
            let pages = utf8_pages(text)?;
            fields.insert(key.to_owned(), pages);
        } else if let Some((omit, prefixes)) = object_pages_rule(rule) {
            let Some(JsonValue::Object(mut object)) = fields.remove(key) else {
                return Err(StructuredFail::invalid(
                    "object_pages requires a present object",
                ));
            };
            object.retain(|name, _| {
                !omit.contains(&name.as_str())
                    && !prefixes.iter().any(|prefix| name.starts_with(prefix))
            });
            let pages = compact_json_pages(&JsonValue::Object(object))?;
            fields.insert(key.to_owned(), pages);
        } else if projection_flag(rule, "json_pages")
            || projection_flag(rule, "ascii_json_pages")
            || projection_flag(rule, "nullable_ascii_json_pages")
            || projection_flag(rule, "nullable_json_pages")
            || projection_flag(rule, "optional_json_pages")
        {
            let item = match fields.get(key) {
                Some(item) => item,
                None if projection_flag(rule, "nullable_json_pages")
                    || projection_flag(rule, "nullable_ascii_json_pages") =>
                {
                    &JsonValue::Null
                }
                None if projection_flag(rule, "optional_json_pages") => {
                    fields.insert(key.to_owned(), JsonValue::Array(Vec::new()));
                    return Ok(());
                }
                None => {
                    return Err(StructuredFail::invalid(
                        "required JSON projection is missing",
                    ))
                }
            };
            let pages = if projection_flag(rule, "ascii_json_pages")
                || projection_flag(rule, "nullable_ascii_json_pages")
            {
                ascii_json_pages(item)?
            } else {
                compact_json_pages(item)?
            };
            fields.insert(key.to_owned(), pages);
        } else if projection_flag(rule, "scalar") {
            let scalar = scalar_projection(fields.get(key))?;
            fields.insert(key.to_owned(), scalar);
        } else if projection_flag(rule, "json_document") {
            let Some(JsonValue::String(text)) = fields.get(key) else {
                return Err(StructuredFail::invalid(
                    "json_document requires a present string",
                ));
            };
            let parsed = serde_json::from_str(text)
                .map_err(|_| StructuredFail::invalid("invalid embedded JSON document"))?;
            fields.insert(key.to_owned(), parsed);
        } else if projection_flag(rule, "object_view") {
            let original = fields.remove(key);
            let (present, value) = match original {
                Some(JsonValue::Object(value)) => (true, value),
                _ => (false, Map::new()),
            };
            fields.insert(
                key.to_owned(),
                serde_json::json!({"present":present,"nonempty":!value.is_empty(),"value":value}),
            );
        } else if projection_flag(rule, "object") {
            if !fields.get(key).is_some_and(JsonValue::is_object) {
                fields.insert(key.to_owned(), JsonValue::Object(Map::new()));
            }
        } else if fields.get(key).is_none_or(JsonValue::is_null) {
            fields.insert(key.to_owned(), rule.clone());
        }
    }
    Ok(())
}

fn apply_projection(document: &mut JsonValue, policy: &[u8]) -> Result<(), StructuredFail> {
    project_with_limit(document, policy, STRUCTURED_MAX_NODES)
}

fn project_with_limit(
    document: &mut JsonValue,
    policy: &[u8],
    node_limit: usize,
) -> Result<(), StructuredFail> {
    if policy.len() > STRUCTURED_PROJECTION_MAX_BYTES {
        return Err(StructuredFail::invalid("projection policy too large"));
    }
    let rules: std::collections::BTreeMap<String, JsonValue> = serde_json::from_slice(policy)
        .map_err(|_| StructuredFail::invalid("projection requires a JSON object"))?;
    for (name, rule) in rules {
        let path: Vec<_> = name.split('.').collect();
        let valid_name = |part: &str| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        };
        if path.first() == Some(&"schema_version")
            || (path.len() == 1 && rule.as_str() == Some("schema_version"))
            || path.len() > STRUCTURED_MAX_DEPTH
            || path.last() == Some(&"*")
            || path.iter().any(|k| *k != "*" && !valid_name(k))
            || !(rule.as_str().is_some_and(valid_name)
                || rule.is_number()
                || rule.is_boolean()
                || rule.as_object().is_some_and(Map::is_empty)
                || text_width(&rule, "text_chunks", 4).is_some()
                || text_width(&rule, "text_prefix", 1).is_some()
                || projection_flag(&rule, "text_pages")
                || object_pages_rule(&rule).is_some()
                || projection_flag(&rule, "json_pages")
                || projection_flag(&rule, "ascii_json_pages")
                || projection_flag(&rule, "nullable_ascii_json_pages")
                || projection_flag(&rule, "nullable_json_pages")
                || projection_flag(&rule, "optional_json_pages")
                || projection_flag(&rule, "scalar")
                || rule.as_array().is_some_and(Vec::is_empty)
                || projection_flag(&rule, "json_document")
                || missing_default(&rule).is_some()
                || inspection_rule(&rule).is_some()
                || projection_flag(&rule, "object_items")
                || projection_flag(&rule, "object_view")
                || projection_flag(&rule, "object"))
        {
            return Err(StructuredFail::invalid("unsupported projection rule"));
        }
        project_at(document, &path, &rule)?;
        check_json_bounds(document, node_limit)?;
    }
    Ok(())
}

pub(crate) fn encode_pages(
    program: &Program,
    ty: &BodyType,
    value: &ExecutionValue,
) -> Result<ExecutionValue, String> {
    let json = encode_typed_value(program, ty, value, 0, true).map_err(|e| format!("{e:?}"))?;
    enforce_json_bounds(&json).map_err(|e| format!("{e:?}"))?;
    let mut bytes = serde_json::to_vec(&json).map_err(|e| e.to_string())?;
    bytes.push(10);
    if bytes.len() > STRUCTURED_ARTIFACT_MAX_BYTES {
        return Err("encoded JSON exceeds output limit".into());
    }
    Ok(crate::execution::process_capture_pages(&bytes))
}

fn structured_read_value_with_policy(
    program: &Program,
    expected: &BodyType,
    grant: &HostGrant,
    path: &[u8],
    schema: &[u8],
    extension_policy: Option<&BTreeSet<String>>,
    projection: Option<&[u8]>,
) -> Result<(ExecutionValue, StructuredEffect), StructuredFail> {
    let schema = schema_label(schema)?;
    let artifact_path = resolve_artifact_path(grant, path, false)?;
    let mut file = open_nofollow(&artifact_path.target, false, false).map_err(|error| {
        if is_symlink_refusal(&error) {
            StructuredFail::invalid(format!(
                "structured_read artifact {:?} is a symlink; refusing",
                artifact_path.display
            ))
        } else {
            StructuredFail::runtime(format!(
                "structured_read artifact {:?} could not be opened: {error}",
                artifact_path.display
            ))
        }
    })?;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take((STRUCTURED_ARTIFACT_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            StructuredFail::runtime(format!(
                "structured_read artifact {:?} could not be read: {error}",
                artifact_path.display
            ))
        })?;
    if bytes.len() > STRUCTURED_ARTIFACT_MAX_BYTES {
        return Err(StructuredFail::invalid(format!(
            "structured_read artifact {:?} exceeds the {STRUCTURED_ARTIFACT_MAX_BYTES}-byte bound",
            artifact_path.display
        )));
    }

    let value = decode_document(
        program,
        expected,
        &bytes,
        &schema,
        extension_policy,
        projection,
    )?;
    let digest = sha256_hex(&bytes);
    Ok((
        value,
        StructuredEffect {
            kind: "structured_read".to_owned(),
            target: artifact_path.display.clone(),
            provenance: format!(
                "grant:{} path:{} schema:{} sha256:{}",
                grant.locator, artifact_path.display, schema, digest
            ),
        },
    ))
}

/// The policy is deliberately a small, deterministic transport value rather
/// than a runtime-owned schema registry.  Commons (or another contract
/// owner) supplies a comma-separated list of field names that it has
/// explicitly classified as non-semantic.  An empty view means no extension
/// fields are admitted.  Names are validated here so malformed policy data
/// cannot widen the admission boundary.
fn parse_identity_extension_policy(policy: &[u8]) -> Result<BTreeSet<String>, StructuredFail> {
    if policy.len() > 256 {
        return Err(StructuredFail::invalid(
            "identity extension policy exceeds the 256-byte bound",
        ));
    }
    if policy.is_empty() {
        return Ok(BTreeSet::new());
    }
    let text = String::from_utf8(policy.to_vec())
        .map_err(|_| StructuredFail::invalid("identity extension policy is not UTF-8"))?;
    let mut names = BTreeSet::new();
    for name in text.split(',') {
        if name.is_empty()
            || name.len() > 64
            || name
                .bytes()
                .any(|byte| byte == 0 || byte.is_ascii_whitespace())
        {
            return Err(StructuredFail::invalid(
                "identity extension policy contains an invalid field name",
            ));
        }
        if !names.insert(name.to_owned()) {
            return Err(StructuredFail::invalid(
                "identity extension policy contains a duplicate field name",
            ));
        }
    }
    Ok(names)
}

/// Encode one already-typed value into the generic external artifact
/// envelope.  With `realize == false` the document is fully validated and
/// its byte count is returned, but no filesystem mutation occurs; this is
/// the record-only observation mode used by layered execution.
pub fn structured_write_value(
    program: &Program,
    expected: &BodyType,
    value: &ExecutionValue,
    grant: &HostGrant,
    path: &[u8],
    schema: &[u8],
    realize: bool,
) -> Result<(ExecutionValue, StructuredEffect), StructuredFail> {
    let schema = schema_label(schema)?;
    let artifact_path = resolve_artifact_path(grant, path, true)?;
    // Contract-shaped schema versions use the family-facing JSON projection
    // (for example, finite variants are strings and exact digests are hex).
    // The generic envelope deliberately retains the typed representation so
    // its interface/value digest can be checked before nominal decoding.
    let json_value = encode_typed_value(
        program,
        expected,
        value,
        0,
        schema != STRUCTURED_ARTIFACT_SCHEMA_VERSION,
    )?;
    let envelope = if schema == STRUCTURED_ARTIFACT_SCHEMA_VERSION {
        let value_digest = sha256_hex(&serde_json::to_vec(&json_value).map_err(|error| {
            StructuredFail::invalid(format!(
                "structured_write value digest encoding failed: {error}"
            ))
        })?);
        structured_envelope(expected, &schema, json_value, &value_digest)?
    } else {
        structured_external_document(&schema, json_value)?
    };
    publish_document(grant, artifact_path, schema, &envelope, realize)
}

/// Publish only an existing schema-labelled external document. A captured
/// value cannot supply the type witness for a nominal artifact.
pub(crate) fn publish_pages(
    grant: &HostGrant,
    path: &[u8],
    schema: &[u8],
    pages: &ExecutionValue,
    pointer: Result<Vec<u8>, String>,
    realize: bool,
) -> Result<(ExecutionValue, StructuredEffect), StructuredFail> {
    let schema = schema_label(schema)?;
    if schema == STRUCTURED_ARTIFACT_SCHEMA_VERSION {
        return Err(StructuredFail::invalid(
            "structured_publish requires an external schema".to_owned(),
        ));
    }
    let artifact_path = resolve_artifact_path(grant, path, true)?;
    let document = capture_json(Some(pages)).map_err(StructuredFail::invalid)?;
    let pointer = String::from_utf8(pointer.map_err(StructuredFail::invalid)?)
        .map_err(|_| StructuredFail::invalid("invalid UTF-8 JSON pointer".to_owned()))?;
    let selected = document
        .pointer(&pointer)
        .ok_or_else(|| StructuredFail::invalid("unresolved JSON pointer".to_owned()))?;
    if selected.get("schema_version").and_then(JsonValue::as_str) != Some(schema.as_str()) {
        return Err(StructuredFail::invalid(
            "structured_publish schema mismatch".to_owned(),
        ));
    }
    publish_document(grant, artifact_path, schema, selected, realize)
}

fn publish_document(
    grant: &HostGrant,
    artifact_path: ArtifactPath,
    schema: String,
    envelope: &JsonValue,
    realize: bool,
) -> Result<(ExecutionValue, StructuredEffect), StructuredFail> {
    let bytes = serde_json::to_vec(envelope).map_err(|error| {
        StructuredFail::invalid(format!(
            "structured_write could not encode the typed value: {error}"
        ))
    })?;
    if bytes.len() > STRUCTURED_ARTIFACT_MAX_BYTES {
        return Err(StructuredFail::invalid(format!(
            "structured_write artifact {:?} exceeds the {STRUCTURED_ARTIFACT_MAX_BYTES}-byte bound",
            artifact_path.display
        )));
    }

    if realize {
        atomic_write(&artifact_path, &bytes)?;
    }

    let digest = sha256_hex(&bytes);
    Ok((
        ExecutionValue::Integer {
            value: bytes.len() as i128,
            ty: crate::IntegerType {
                bits: 64,
                signed: false,
            },
        },
        StructuredEffect {
            kind: "structured_write".to_owned(),
            target: artifact_path.display.clone(),
            provenance: format!(
                "grant:{} path:{} schema:{} bytes:{} sha256:{}",
                grant.locator,
                artifact_path.display,
                schema,
                bytes.len(),
                digest
            ),
        },
    ))
}

fn schema_label(schema: &[u8]) -> Result<String, StructuredFail> {
    if schema.is_empty() || schema.len() > STRUCTURED_SCHEMA_MAX_BYTES {
        return Err(StructuredFail::invalid(format!(
            "structured schema label must be 1..={STRUCTURED_SCHEMA_MAX_BYTES} bytes"
        )));
    }
    let label = String::from_utf8(schema.to_vec())
        .map_err(|_| StructuredFail::invalid("structured schema label is not UTF-8"))?;
    if label.bytes().any(|byte| byte == 0) {
        return Err(StructuredFail::invalid(
            "structured schema label contains NUL",
        ));
    }
    Ok(label)
}

fn resolve_artifact_path(
    grant: &HostGrant,
    path: &[u8],
    write: bool,
) -> Result<ArtifactPath, StructuredFail> {
    if grant.locator.is_empty() {
        return Err(StructuredFail::invalid(
            "structured artifact effect requires a non-empty granted root locator",
        ));
    }
    if path.is_empty() || path.len() > STRUCTURED_PATH_MAX_BYTES {
        return Err(StructuredFail::invalid(format!(
            "structured artifact path must be 1..={STRUCTURED_PATH_MAX_BYTES} bytes"
        )));
    }
    let display = String::from_utf8(path.to_vec())
        .map_err(|_| StructuredFail::invalid("structured artifact path is not UTF-8"))?;
    if display.bytes().any(|byte| byte == 0 || byte == b'\\') {
        return Err(StructuredFail::invalid(
            "structured artifact path contains NUL or a backslash",
        ));
    }
    let relative = Path::new(&display);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(StructuredFail::invalid(
            "structured artifact path must be a relative path of normal components; traversal is refused",
        ));
    }
    let root = std::fs::canonicalize(&grant.locator).map_err(|error| {
        StructuredFail::invalid(format!(
            "structured grant root {:?} is not readable: {error}",
            grant.locator
        ))
    })?;
    if !root.is_dir() {
        return Err(StructuredFail::invalid(format!(
            "structured grant root {:?} is not a directory",
            grant.locator
        )));
    }
    // Canonicalizing the parent alone would follow an intermediate symlink
    // that points back inside the root. Walk every existing component first:
    // the structured effect has no-follow semantics for the complete
    // relative path, not only for its final file.
    let components = relative.components().collect::<Vec<_>>();
    let mut cursor = root.clone();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            return Err(StructuredFail::invalid(
                "structured artifact path contains a non-normal component",
            ));
        };
        cursor.push(name);
        match std::fs::symlink_metadata(&cursor) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(StructuredFail::invalid(format!(
                    "structured artifact path component {:?} is a symlink; refusing",
                    display
                )))
            }
            Ok(metadata) if index + 1 < components.len() && !metadata.is_dir() => {
                return Err(StructuredFail::invalid(format!(
                    "structured artifact path component {:?} is not a directory",
                    display
                )))
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(StructuredFail::runtime(format!(
                    "structured artifact path component {:?} could not be inspected: {error}",
                    display
                )))
            }
        }
    }
    let candidate = root.join(relative);
    let parent = candidate.parent().ok_or_else(|| {
        StructuredFail::invalid("structured artifact path has no containing directory")
    })?;
    let parent = std::fs::canonicalize(parent).map_err(|error| {
        let kind = if write {
            "structured_write artifact parent"
        } else {
            "structured_read artifact parent"
        };
        StructuredFail::runtime(format!("{kind} {:?} is unavailable: {error}", display))
    })?;
    if !parent.starts_with(&root) {
        return Err(StructuredFail::invalid(
            "structured artifact parent resolves outside the granted root",
        ));
    }
    let file_name = relative.file_name().ok_or_else(|| {
        StructuredFail::invalid("structured artifact path has no final file component")
    })?;
    let target = parent.join(file_name);
    if let Ok(metadata) = std::fs::symlink_metadata(&target) {
        if metadata.file_type().is_symlink() {
            return Err(StructuredFail::invalid(format!(
                "structured artifact {:?} is a symlink; refusing",
                display
            )));
        }
        if metadata.is_dir() {
            return Err(StructuredFail::invalid(format!(
                "structured artifact {:?} names a directory; refusing",
                display
            )));
        }
    }
    Ok(ArtifactPath {
        root,
        target,
        display,
    })
}

/// Typed in-memory projection. No artifact lookup or schema inference.
fn capture_json(pages: Option<&ExecutionValue>) -> Result<JsonValue, String> {
    let Some(ExecutionValue::Sequence { values }) = pages else {
        return Err("structured_decode requires byte pages".into());
    };
    if values.len() > 1024 {
        return Err("structured_decode exceeds page count".into());
    }
    let mut bytes = Vec::new();
    for page in values.iter() {
        let ExecutionValue::Sequence { values: items } = page else {
            return Err("structured_decode requires a byte page".into());
        };
        if items.len() > 4096 {
            return Err("structured_decode exceeds page size".into());
        }
        for item in items.iter() {
            let ExecutionValue::Byte { value } = item else {
                return Err("structured_decode requires bytes".into());
            };
            bytes.push(u8::try_from(*value).map_err(|_| "invalid byte")?);
        }
    }
    let json: JsonValue =
        serde_json::from_slice(&bytes).map_err(|err| format!("invalid captured JSON: {err}"))?;
    check_json_bounds(&json, CAPTURE_MAX_NODES).map_err(|err| format!("{err:?}"))?;
    Ok(json)
}

pub(crate) fn decode_pages(
    program: &Program,
    expected: &BodyType,
    pages: Option<&ExecutionValue>,
    pointer: Result<Vec<u8>, String>,
    policy: Option<Result<Vec<u8>, String>>,
) -> Result<ExecutionValue, String> {
    let pointer = String::from_utf8(pointer?).map_err(|_| "invalid UTF-8 JSON pointer")?;
    let mut json = capture_json(pages)?;
    let value = json
        .pointer_mut(&pointer)
        .ok_or("unresolved JSON pointer")?;
    if let Some(policy) = policy {
        project_with_limit(value, &policy?, CAPTURE_MAX_NODES)
            .map_err(|err| format!("invalid capture policy: {err:?}"))?;
        check_json_bounds(value, CAPTURE_MAX_NODES).map_err(|err| format!("{err:?}"))?;
    }
    decode_typed_value(program, expected, value, 0, true, None)
        .map_err(|err| format!("invalid JSON projection: {err:?}"))
}

fn decode_document(
    program: &Program,
    expected: &BodyType,
    bytes: &[u8],
    schema: &str,
    extension_policy: Option<&BTreeSet<String>>,
    projection: Option<&[u8]>,
) -> Result<ExecutionValue, StructuredFail> {
    let json: JsonValue = if schema == toml_input::SCHEMA && projection.is_some() {
        toml_input::decode(bytes)?
    } else {
        serde_json::from_slice(bytes).map_err(|error| {
            StructuredFail::invalid(format!("structured artifact is not valid JSON: {error}"))
        })?
    };
    enforce_json_bounds(&json)?;
    let JsonValue::Object(mut envelope) = json else {
        return Err(StructuredFail::invalid(
            "structured artifact must be a JSON object",
        ));
    };
    if projection.is_some() && schema == STRUCTURED_ARTIFACT_SCHEMA_VERSION {
        return Err(StructuredFail::invalid(
            "cannot project an identity envelope",
        ));
    }
    let expected_envelope_fields = [
        "interface_identity",
        "schema_version",
        "value",
        "value_digest",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<BTreeSet<_>>();
    let actual_envelope_fields = envelope.keys().cloned().collect::<BTreeSet<_>>();
    if projection.is_some() && actual_envelope_fields == expected_envelope_fields {
        return Err(StructuredFail::invalid("cannot project a generic envelope"));
    }
    if actual_envelope_fields != expected_envelope_fields {
        let actual_schema = envelope
            .remove("schema_version")
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or_else(|| {
                StructuredFail::invalid(
                    "structured artifact is neither a generic envelope nor a schema-versioned document",
                )
            })?;
        if actual_schema != schema {
            return Err(StructuredFail::invalid(format!(
                "structured artifact schema_version {actual_schema:?} does not match requested {schema:?}"
            )));
        }
        // Some owner-defined external contracts (including the Commons
        // VerificationPlan) make the boundary schema label part of the
        // nominal record as well.  It is still the single top-level wire
        // field; retain it for those records instead of making ingress lose
        // a declared semantic field before identity-safe validation.
        if let BodyType::Record { identity, .. } = expected {
            if find_record(program, identity)
                .map(|record| {
                    record
                        .fields
                        .iter()
                        .any(|field| field.name == "schema_version")
                })
                .unwrap_or(false)
            {
                envelope.insert(
                    "schema_version".to_owned(),
                    JsonValue::String(actual_schema),
                );
            }
        }
        let mut document = JsonValue::Object(envelope);
        if let Some(policy) = projection {
            apply_projection(&mut document, policy)?;
        }
        return decode_typed_value(program, expected, &document, 0, true, extension_policy);
    }
    let actual_schema = envelope
        .get("schema_version")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| StructuredFail::invalid("structured artifact is missing schema_version"))?;
    if actual_schema != schema {
        return Err(StructuredFail::invalid(format!(
            "structured artifact schema_version {actual_schema:?} does not match requested {schema:?}"
        )));
    }
    let actual_interface = envelope
        .get("interface_identity")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            StructuredFail::invalid("structured artifact is missing interface_identity")
        })?;
    let expected_interface = expected.canonical_identity();
    if actual_interface != expected_interface {
        return Err(StructuredFail::invalid(format!(
            "structured artifact interface_identity {actual_interface:?} does not match expected {expected_interface:?}"
        )));
    }
    let value = envelope
        .get("value")
        .ok_or_else(|| StructuredFail::invalid("structured artifact is missing value"))?;
    let expected_value_digest = envelope
        .get("value_digest")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| StructuredFail::invalid("structured artifact is missing value_digest"))?;
    let actual_value_digest = sha256_hex(&serde_json::to_vec(value).map_err(|error| {
        StructuredFail::invalid(format!(
            "structured artifact value digest encoding failed: {error}"
        ))
    })?);
    if expected_value_digest != actual_value_digest {
        return Err(StructuredFail::invalid(
            "structured artifact value_digest does not match the encoded value",
        ));
    }
    decode_typed_value(program, expected, value, 0, false, extension_policy)
}

fn enforce_json_bounds(value: &JsonValue) -> Result<(), StructuredFail> {
    check_json_bounds(value, STRUCTURED_MAX_NODES)
}

fn check_json_bounds(value: &JsonValue, limit: usize) -> Result<(), StructuredFail> {
    fn walk(
        value: &JsonValue,
        depth: usize,
        nodes: &mut usize,
        limit: usize,
    ) -> Result<(), StructuredFail> {
        *nodes = nodes.saturating_add(1);
        if *nodes > limit {
            return Err(StructuredFail::invalid(format!(
                "structured artifact exceeds the {limit}-node bound"
            )));
        }
        if depth > STRUCTURED_MAX_DEPTH {
            return Err(StructuredFail::invalid(format!(
                "structured artifact exceeds the {STRUCTURED_MAX_DEPTH}-level nesting bound"
            )));
        }
        match value {
            JsonValue::Array(items) => {
                if items.len() > STRUCTURED_MAX_COLLECTION {
                    return Err(StructuredFail::invalid(format!(
                        "structured artifact array exceeds the {STRUCTURED_MAX_COLLECTION}-item bound"
                    )));
                }
                for item in items {
                    walk(item, depth + 1, nodes, limit)?;
                }
            }
            JsonValue::Object(fields) => {
                if fields.len() > STRUCTURED_MAX_COLLECTION {
                    return Err(StructuredFail::invalid(format!(
                        "structured artifact object exceeds the {STRUCTURED_MAX_COLLECTION}-field bound"
                    )));
                }
                for (name, item) in fields {
                    if name.len() > STRUCTURED_MAX_STRING_BYTES {
                        return Err(StructuredFail::invalid(
                            "structured artifact object key exceeds the string bound",
                        ));
                    }
                    walk(item, depth + 1, nodes, limit)?;
                }
            }
            JsonValue::String(text) if text.len() > STRUCTURED_MAX_STRING_BYTES => {
                return Err(StructuredFail::invalid(
                    "structured artifact string exceeds the string bound",
                ));
            }
            _ => {}
        }
        Ok(())
    }
    walk(value, 0, &mut 0, limit)
}

fn decode_typed_value(
    program: &Program,
    expected: &BodyType,
    value: &JsonValue,
    depth: usize,
    external: bool,
    extension_policy: Option<&BTreeSet<String>>,
) -> Result<ExecutionValue, StructuredFail> {
    if depth > STRUCTURED_MAX_DEPTH {
        return Err(StructuredFail::invalid(
            "typed structured value exceeds the nesting bound",
        ));
    }
    match expected {
        BodyType::Bool => value
            .as_bool()
            .map(|value| ExecutionValue::Boolean { value })
            .ok_or_else(|| StructuredFail::invalid("typed bool value is not a JSON boolean")),
        BodyType::Integer(ty) => {
            let JsonValue::Number(number) = value else {
                return Err(StructuredFail::invalid(
                    "typed integer value is not a JSON number",
                ));
            };
            let integer = number.to_string().parse::<i128>().map_err(|_| {
                StructuredFail::invalid("typed integer value is not an integral i128")
            })?;
            if !ty.signed && integer < 0 {
                return Err(StructuredFail::invalid(
                    "unsigned typed integer is negative",
                ));
            }
            if !integer_fits(ty, integer) {
                return Err(StructuredFail::invalid(format!(
                    "typed integer value {integer} does not fit {}",
                    ty.bits
                )));
            }
            Ok(ExecutionValue::Integer {
                value: integer,
                ty: *ty,
            })
        }
        BodyType::Float(ty) => {
            let float = value
                .as_f64()
                .filter(|float| float.is_finite())
                .ok_or_else(|| {
                    StructuredFail::invalid("typed float is not a finite JSON number")
                })?;
            Ok(ExecutionValue::Float {
                bits: float.to_bits(),
                ty: *ty,
            })
        }
        BodyType::Byte => {
            let number = value.as_u64().ok_or_else(|| {
                StructuredFail::invalid("typed byte is not an unsigned JSON number")
            })?;
            if number > u64::from(u8::MAX) {
                return Err(StructuredFail::invalid("typed byte is outside 0..=255"));
            }
            Ok(ExecutionValue::Byte {
                value: i128::from(number),
            })
        }
        BodyType::Sequence { element, bound } => {
            let values = decode_sequence(
                program,
                element,
                bound,
                value,
                depth,
                external,
                extension_policy,
            )?;
            Ok(ExecutionValue::Sequence {
                values: values.into(),
            })
        }
        BodyType::Vector { element, lanes } => {
            let JsonValue::Array(items) = value else {
                return Err(StructuredFail::invalid("typed vector is not a JSON array"));
            };
            if items.len() != *lanes as usize {
                return Err(StructuredFail::invalid(
                    "typed vector lane count does not match",
                ));
            }
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(decode_typed_value(
                    program,
                    element,
                    item,
                    depth + 1,
                    external,
                    extension_policy,
                )?);
            }
            Ok(ExecutionValue::Vector {
                values: values.into(),
            })
        }
        BodyType::Mask { lanes } => {
            let JsonValue::Array(items) = value else {
                return Err(StructuredFail::invalid("typed mask is not a JSON array"));
            };
            if items.len() != *lanes as usize {
                return Err(StructuredFail::invalid(
                    "typed mask lane count does not match",
                ));
            }
            let mut lanes_value = Vec::with_capacity(items.len());
            for item in items {
                lanes_value.push(item.as_bool().ok_or_else(|| {
                    StructuredFail::invalid("typed mask lane is not a JSON boolean")
                })?);
            }
            Ok(ExecutionValue::Mask {
                lanes: lanes_value.into(),
            })
        }
        BodyType::Finite { identity, .. } => {
            decode_finite(program, identity, value, depth, external, extension_policy)
        }
        BodyType::Record { identity, .. } => {
            decode_record(program, identity, value, depth, external, extension_policy)
        }
        BodyType::Named(name) => Err(StructuredFail::invalid(format!(
            "structured decoder refuses unresolved named type {name:?}"
        ))),
        BodyType::GenericParam { name } => Err(StructuredFail::invalid(format!(
            "structured decoder refuses unspecialized generic type {name:?}"
        ))),
    }
}

fn decode_sequence(
    program: &Program,
    element: &BodyType,
    bound: &SequenceBound,
    value: &JsonValue,
    depth: usize,
    external: bool,
    extension_policy: Option<&BTreeSet<String>>,
) -> Result<Vec<ExecutionValue>, StructuredFail> {
    let mut byte_string = None;
    let items: Vec<JsonValue> = if *element == BodyType::Byte {
        match value {
            JsonValue::String(text) => {
                byte_string = Some(text.as_bytes().to_vec());
                Vec::new()
            }
            JsonValue::Array(items) => items.clone(),
            _ => {
                return Err(StructuredFail::invalid(
                    "typed byte sequence is neither a JSON string nor array",
                ));
            }
        }
    } else {
        value
            .as_array()
            .cloned()
            .ok_or_else(|| StructuredFail::invalid("typed sequence is not a JSON array"))?
    };
    let values = if let Some(bytes) = byte_string {
        decode_byte_string(bytes, bound)?
    } else {
        check_sequence_length(items.len(), bound)?;
        let mut values = Vec::with_capacity(items.len());
        for item in &items {
            values.push(decode_typed_value(
                program,
                element,
                item,
                depth + 1,
                external,
                extension_policy,
            )?);
        }
        values
    };
    Ok(values)
}

fn decode_byte_string(
    bytes: Vec<u8>,
    bound: &SequenceBound,
) -> Result<Vec<ExecutionValue>, StructuredFail> {
    let bytes = if matches!(bound, SequenceBound::Exact(32)) && bytes.len() == 64 {
        let text = String::from_utf8(bytes)
            .map_err(|_| StructuredFail::invalid("fixed digest string is not UTF-8"))?;
        if !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(StructuredFail::invalid(
                "fixed 32-byte identity must use a hexadecimal string or byte array",
            ));
        }
        (0..32)
            .map(|index| {
                u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
                    .map_err(|_| StructuredFail::invalid("fixed identity contains invalid hex"))
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        bytes
    };
    check_sequence_length(bytes.len(), bound)?;
    Ok(bytes
        .into_iter()
        .map(|value| ExecutionValue::Byte {
            value: i128::from(value),
        })
        .collect())
}

fn check_sequence_length(length: usize, bound: &SequenceBound) -> Result<(), StructuredFail> {
    match bound {
        SequenceBound::Exact(expected) if length != *expected as usize => {
            Err(StructuredFail::invalid(format!(
                "typed sequence length {length} does not match exact {expected}"
            )))
        }
        SequenceBound::UpTo(max) if length > *max as usize => Err(StructuredFail::invalid(
            format!("typed sequence length {length} exceeds up_to {max}"),
        )),
        SequenceBound::Param(name) | SequenceBound::UpToParam(name) => {
            Err(StructuredFail::invalid(format!(
                "structured decoder refuses unresolved sequence bound {name:?}"
            )))
        }
        _ => Ok(()),
    }
}

fn decode_record(
    program: &Program,
    identity: &SemanticId,
    value: &JsonValue,
    depth: usize,
    external: bool,
    extension_policy: Option<&BTreeSet<String>>,
) -> Result<ExecutionValue, StructuredFail> {
    let record = find_record(program, identity)?;
    let JsonValue::Object(fields) = value else {
        return Err(StructuredFail::invalid(format!(
            "typed record {} is not a JSON object",
            record.name
        )));
    };
    let expected_names = record
        .fields
        .iter()
        .map(|field| field.name.clone())
        .collect::<BTreeSet<_>>();
    let actual_names = fields.keys().cloned().collect::<BTreeSet<_>>();
    let unknown_names = actual_names
        .difference(&expected_names)
        .cloned()
        .collect::<BTreeSet<_>>();
    let unknown_allowed = extension_policy
        .map(|policy| unknown_names.is_subset(policy))
        .unwrap_or(false);
    if (!external && actual_names != expected_names)
        || (external && !actual_names.is_superset(&expected_names))
        || (external && extension_policy.is_some() && !unknown_allowed)
    {
        return Err(StructuredFail::invalid(format!(
            "typed record {} fields do not exactly match its contract (missing: {:?}; unknown: {:?})",
            record.name,
            expected_names.difference(&actual_names).collect::<Vec<_>>(),
            unknown_names.iter().collect::<Vec<_>>()
        )));
    }
    let mut decoded = Vec::with_capacity(record.fields.len());
    for field in &record.fields {
        let field_type = BodyType::from_program_in_module(
            program,
            &field.field_type,
            &record.identity.declaring_module().unwrap_or_default(),
        );
        let field_value = decode_typed_value(
            program,
            &field_type,
            fields.get(&field.name).expect("field set checked"),
            depth + 1,
            external,
            extension_policy,
        )?;
        decoded.push((field.name.clone(), field_value));
    }
    Ok(ExecutionValue::Record {
        type_identity: identity.clone(),
        name: record.name.clone(),
        fields: decoded.into(),
    })
}

fn decode_finite(
    program: &Program,
    identity: &SemanticId,
    value: &JsonValue,
    depth: usize,
    external: bool,
    extension_policy: Option<&BTreeSet<String>>,
) -> Result<ExecutionValue, StructuredFail> {
    let finite = find_finite(program, identity)?;
    if external {
        if let Some(variant_name) = value.as_str() {
            let variant = finite
                .variants
                .iter()
                .find(|variant| variant.name == variant_name)
                .ok_or_else(|| StructuredFail::invalid("typed finite names an unknown variant"))?;
            if !variant.payload.is_empty() {
                return Err(StructuredFail::invalid(
                    "external finite string cannot omit a non-empty payload",
                ));
            }
            return Ok(ExecutionValue::Finite {
                type_identity: identity.clone(),
                variant_identity: variant.identity.clone(),
                discriminant: variant.discriminant,
                payload: Vec::new().into(),
            });
        }
    }
    let JsonValue::Object(fields) = value else {
        return Err(StructuredFail::invalid(format!(
            "typed finite {} is not a JSON object",
            finite.name
        )));
    };
    let variant_name = fields
        .get("variant")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| StructuredFail::invalid("typed finite is missing variant"))?;
    let variant = finite
        .variants
        .iter()
        .find(|variant| variant.name == variant_name)
        .ok_or_else(|| StructuredFail::invalid("typed finite names an unknown variant"))?;
    let payload = fields
        .get("payload")
        .ok_or_else(|| StructuredFail::invalid("typed finite is missing payload"))?;
    let JsonValue::Object(payload_values) = payload else {
        return Err(StructuredFail::invalid(
            "typed finite payload is not an object",
        ));
    };
    let expected_names = variant
        .payload
        .iter()
        .map(|field| field.name.clone())
        .collect::<BTreeSet<_>>();
    let actual_names = payload_values.keys().cloned().collect::<BTreeSet<_>>();
    if actual_names != expected_names {
        return Err(StructuredFail::invalid(
            "typed finite payload fields do not exactly match its contract",
        ));
    }
    let mut decoded = Vec::with_capacity(variant.payload.len());
    for field in &variant.payload {
        let field_type = BodyType::from_program_in_module(
            program,
            &field.field_type,
            &finite.identity.declaring_module().unwrap_or_default(),
        );
        let field_value = decode_typed_value(
            program,
            &field_type,
            payload_values
                .get(&field.name)
                .expect("payload set checked"),
            depth + 1,
            external,
            extension_policy,
        )?;
        decoded.push((field.name.clone(), field_value));
    }
    Ok(ExecutionValue::Finite {
        type_identity: identity.clone(),
        variant_identity: variant.identity.clone(),
        discriminant: variant.discriminant,
        payload: decoded.into(),
    })
}

pub(crate) fn encode_typed_value(
    program: &Program,
    expected: &BodyType,
    value: &ExecutionValue,
    depth: usize,
    external: bool,
) -> Result<JsonValue, StructuredFail> {
    if depth > STRUCTURED_MAX_DEPTH {
        return Err(StructuredFail::invalid(
            "typed structured value exceeds the nesting bound",
        ));
    }
    match (expected, value) {
        (BodyType::Bool, ExecutionValue::Boolean { value }) => Ok(JsonValue::Bool(*value)),
        (BodyType::Integer(expected), ExecutionValue::Integer { value, ty })
            if expected == ty && integer_fits(expected, *value) =>
        {
            Number::from_i128(*value)
                .map(JsonValue::Number)
                .ok_or_else(|| {
                    StructuredFail::invalid("typed integer cannot be represented as JSON")
                })
        }
        (BodyType::Float(expected), ExecutionValue::Float { bits, ty }) if expected == ty => {
            let value = f64::from_bits(*bits);
            if value.is_finite() {
                Number::from_f64(value)
                    .map(JsonValue::Number)
                    .ok_or_else(|| StructuredFail::invalid("typed float is not JSON finite"))
            } else {
                Err(StructuredFail::invalid("typed float is non-finite"))
            }
        }
        (BodyType::Byte, ExecutionValue::Byte { value }) if (0..=255).contains(value) => {
            Ok(JsonValue::Number(Number::from(*value as u64)))
        }
        (BodyType::Sequence { element, bound }, ExecutionValue::Sequence { values }) => {
            check_sequence_length(values.len(), bound)?;
            if **element == BodyType::Byte {
                encode_byte_sequence(values, bound)
            } else {
                let mut items = Vec::with_capacity(values.len());
                for item in values.iter() {
                    items.push(encode_typed_value(
                        program,
                        element,
                        item,
                        depth + 1,
                        external,
                    )?);
                }
                Ok(JsonValue::Array(items))
            }
        }
        (BodyType::Vector { element, lanes }, ExecutionValue::Vector { values })
            if values.len() == *lanes as usize =>
        {
            let mut items = Vec::with_capacity(values.len());
            for item in values.iter() {
                items.push(encode_typed_value(
                    program,
                    element,
                    item,
                    depth + 1,
                    external,
                )?);
            }
            Ok(JsonValue::Array(items))
        }
        (BodyType::Mask { lanes }, ExecutionValue::Mask { lanes: values })
            if values.len() == *lanes as usize =>
        {
            Ok(JsonValue::Array(
                values.iter().copied().map(JsonValue::Bool).collect(),
            ))
        }
        (
            BodyType::Record { identity, .. },
            ExecutionValue::Record {
                type_identity,
                fields,
                ..
            },
        ) if identity == type_identity => {
            let record = find_record(program, identity)?;
            let actual = fields
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<BTreeSet<_>>();
            let expected = record
                .fields
                .iter()
                .map(|field| field.name.clone())
                .collect::<BTreeSet<_>>();
            if actual != expected {
                return Err(StructuredFail::invalid(format!(
                    "typed record {} fields do not exactly match its contract",
                    record.name
                )));
            }
            let mut object = Map::new();
            for field in &record.fields {
                let field_value = fields
                    .iter()
                    .find(|(name, _)| name == &field.name)
                    .map(|(_, value)| value)
                    .expect("field set checked");
                let field_type = BodyType::from_program_in_module(
                    program,
                    &field.field_type,
                    &record.identity.declaring_module().unwrap_or_default(),
                );
                object.insert(
                    field.name.clone(),
                    encode_typed_value(program, &field_type, field_value, depth + 1, external)?,
                );
            }
            Ok(JsonValue::Object(object))
        }
        (
            BodyType::Finite { identity, .. },
            ExecutionValue::Finite {
                type_identity,
                variant_identity,
                payload,
                ..
            },
        ) if identity == type_identity => {
            let finite = find_finite(program, identity)?;
            let variant = finite
                .variants
                .iter()
                .find(|variant| &variant.identity == variant_identity)
                .ok_or_else(|| {
                    StructuredFail::invalid("typed finite variant identity is unknown")
                })?;
            if external && variant.payload.is_empty() {
                return Ok(JsonValue::String(variant.name.clone()));
            }
            let mut payload_object = Map::new();
            let actual = payload
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<BTreeSet<_>>();
            let expected = variant
                .payload
                .iter()
                .map(|field| field.name.clone())
                .collect::<BTreeSet<_>>();
            if actual != expected {
                return Err(StructuredFail::invalid(
                    "typed finite payload fields do not exactly match its contract",
                ));
            }
            for field in &variant.payload {
                let field_value = payload
                    .iter()
                    .find(|(name, _)| name == &field.name)
                    .map(|(_, value)| value)
                    .expect("payload set checked");
                let field_type = BodyType::from_program_in_module(
                    program,
                    &field.field_type,
                    &finite.identity.declaring_module().unwrap_or_default(),
                );
                payload_object.insert(
                    field.name.clone(),
                    encode_typed_value(program, &field_type, field_value, depth + 1, external)?,
                );
            }
            let mut object = Map::new();
            object.insert(
                "variant".to_owned(),
                JsonValue::String(variant.name.clone()),
            );
            object.insert("payload".to_owned(), JsonValue::Object(payload_object));
            Ok(JsonValue::Object(object))
        }
        (BodyType::Named(name), _) => Err(StructuredFail::invalid(format!(
            "structured encoder refuses unresolved named type {name:?}"
        ))),
        (BodyType::GenericParam { name }, _) => Err(StructuredFail::invalid(format!(
            "structured encoder refuses unspecialized generic type {name:?}"
        ))),
        _ => Err(StructuredFail::invalid(format!(
            "typed value does not satisfy {}",
            expected.semantic_name()
        ))),
    }
}

/// Encode a resolved value using the family-facing canonical contract
/// projection. This is shared by structured publication and
/// `structured_digest`, so a typed artifact has one external representation
/// whether it is being written or identity-hashed.
pub(crate) fn canonical_external_value(
    program: &Program,
    expected: &BodyType,
    value: &ExecutionValue,
) -> Result<JsonValue, String> {
    encode_typed_value(program, expected, value, 0, true).map_err(|error| match error {
        StructuredFail::InvalidRequest(message) | StructuredFail::RuntimeFailure(message) => {
            message
        }
    })
}

fn encode_byte_sequence(
    values: &[ExecutionValue],
    bound: &SequenceBound,
) -> Result<JsonValue, StructuredFail> {
    let mut bytes = Vec::with_capacity(values.len());
    for value in values {
        let ExecutionValue::Byte { value } = value else {
            return Err(StructuredFail::invalid(
                "byte sequence contains a non-byte value",
            ));
        };
        bytes.push(
            u8::try_from(*value).map_err(|_| StructuredFail::invalid("byte is outside 0..=255"))?,
        );
    }
    if matches!(bound, SequenceBound::Exact(32)) {
        return Ok(JsonValue::String(
            bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
        ));
    }
    match String::from_utf8(bytes.clone()) {
        Ok(text) => Ok(JsonValue::String(text)),
        Err(_) => Ok(JsonValue::Array(
            bytes
                .into_iter()
                .map(|byte| JsonValue::Number(Number::from(byte)))
                .collect(),
        )),
    }
}

fn integer_fits(ty: &crate::IntegerType, value: i128) -> bool {
    if ty.bits == 0 || ty.bits > 128 {
        return false;
    }
    if ty.signed {
        let shift = u32::from(ty.bits - 1);
        let min = -(1i128 << shift);
        let max = (1i128 << shift) - 1;
        value >= min && value <= max
    } else if ty.bits == 128 {
        value >= 0
    } else {
        value >= 0 && (value as u128) < (1u128 << u32::from(ty.bits))
    }
}

fn structured_envelope(
    expected: &BodyType,
    schema: &str,
    value: JsonValue,
    value_digest: &str,
) -> Result<JsonValue, StructuredFail> {
    let mut envelope = Map::new();
    envelope.insert(
        "interface_identity".to_owned(),
        JsonValue::String(expected.canonical_identity()),
    );
    envelope.insert(
        "schema_version".to_owned(),
        JsonValue::String(schema.to_owned()),
    );
    envelope.insert(
        "value_digest".to_owned(),
        JsonValue::String(value_digest.to_owned()),
    );
    envelope.insert("value".to_owned(), value);
    Ok(JsonValue::Object(envelope))
}

/// Encode a contract-shaped external document.  Contract schemas carry their
/// own `schema_version` field at the document boundary; the nominal MNCS
/// interface remains the expected source type at the call site.  The generic
/// envelope remains available for callers that need an explicit interface
/// identity and value digest in the bytes themselves.
fn structured_external_document(
    schema: &str,
    value: JsonValue,
) -> Result<JsonValue, StructuredFail> {
    let JsonValue::Object(mut fields) = value else {
        return Err(StructuredFail::invalid(
            "schema-versioned structured documents require a typed record root",
        ));
    };
    fields.insert(
        "schema_version".to_owned(),
        JsonValue::String(schema.to_owned()),
    );
    Ok(JsonValue::Object(fields))
}

fn find_record<'a>(
    program: &'a Program,
    identity: &SemanticId,
) -> Result<&'a RecordType, StructuredFail> {
    program
        .record_types
        .iter()
        .find(|record| record.identity == *identity)
        .ok_or_else(|| {
            StructuredFail::invalid(format!("record identity {} is not linked", identity.0))
        })
}

fn find_finite<'a>(
    program: &'a Program,
    identity: &SemanticId,
) -> Result<&'a FiniteType, StructuredFail> {
    program
        .finite_types
        .iter()
        .find(|finite| finite.identity == *identity)
        .ok_or_else(|| {
            StructuredFail::invalid(format!("finite identity {} is not linked", identity.0))
        })
}

fn atomic_write(path: &ArtifactPath, bytes: &[u8]) -> Result<(), StructuredFail> {
    let parent = path
        .target
        .parent()
        .ok_or_else(|| StructuredFail::runtime("structured artifact has no parent"))?;
    let pid = std::process::id();
    let mut temporary = None;
    for index in 0..64u32 {
        let candidate = parent.join(format!(".mncs-structured-{pid}-{index}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                file.write_all(bytes).map_err(|error| {
                    StructuredFail::runtime(format!(
                        "structured_write temporary artifact {:?} failed: {error}",
                        path.display
                    ))
                })?;
                file.sync_all().map_err(|error| {
                    StructuredFail::runtime(format!(
                        "structured_write temporary artifact {:?} could not be synchronized: {error}",
                        path.display
                    ))
                })?;
                temporary = Some(candidate);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(StructuredFail::runtime(format!(
                    "structured_write temporary artifact {:?} could not be created: {error}",
                    path.display
                )))
            }
        }
    }
    let temporary = temporary.ok_or_else(|| {
        StructuredFail::runtime("structured_write exhausted its bounded temporary-name space")
    })?;
    if let Err(error) = std::fs::rename(&temporary, &path.target) {
        let _ = std::fs::remove_file(&temporary);
        return Err(StructuredFail::runtime(format!(
            "structured_write atomic replace of {:?} failed: {error}",
            path.display
        )));
    }
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| {
            StructuredFail::runtime(format!(
                "structured_write publication barrier for {:?} failed: {error}",
                path.display
            ))
        })?;
    std::fs::File::open(&path.root)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| {
            StructuredFail::runtime(format!(
                "structured_write root barrier for {:?} failed: {error}",
                path.display
            ))
        })?;
    Ok(())
}

#[cfg(unix)]
fn open_nofollow(path: &Path, write: bool, append: bool) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    if append {
        options.append(true);
    } else if write {
        options.write(true);
    } else {
        options.read(true);
    }
    options.custom_flags(libc::O_NOFOLLOW).open(path)
}

#[cfg(not(unix))]
fn open_nofollow(path: &Path, write: bool, append: bool) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    if append {
        options.append(true);
    } else if write {
        options.write(true);
    } else {
        options.read(true);
    }
    options.open(path)
}

#[cfg(unix)]
fn is_symlink_refusal(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ELOOP)
}

#[cfg(not(unix))]
fn is_symlink_refusal(_error: &std::io::Error) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{record_type_id, IntegerType, RecordField, RecordType};

    fn capture(bytes: &[u8]) -> ExecutionValue {
        ExecutionValue::Sequence {
            values: bytes
                .chunks(7)
                .map(|chunk| ExecutionValue::Sequence {
                    values: chunk
                        .iter()
                        .map(|byte| ExecutionValue::Byte {
                            value: i128::from(*byte),
                        })
                        .collect::<Vec<_>>()
                        .into(),
                })
                .collect::<Vec<_>>()
                .into(),
        }
    }

    #[test]
    fn scalar_text_preserves_kind_and_honors_byte_limits() {
        for raw in [
            include_str!("../../../examples/capability-gaps/structured-scalar-text.json"),
            include_str!("../../../examples/capability-gaps/structured-projection-width.json"),
        ] {
            let gap: crate::CapabilityGap = serde_json::from_str(raw).unwrap();
            gap.verify_identity().unwrap();
        }
        let mut data = serde_json::json!({"a":[true,42,-3.5,"abc",null,false],"b":true,"c":123});
        apply_projection(&mut data, br#"{"a":{"inspect":"values","scalar_text":true,"text_limit":4},"b":{"inspect":"value"},"c":{"inspect":"value","scalar_text":true}}"#).unwrap();
        let items = &data["a"]["items"];
        assert_eq!(items[0]["text"], "true");
        assert_eq!(items[0]["kind"], "boolean");
        assert_eq!(items[1]["integer"], 42);
        assert_eq!(items[1]["text"], "42");
        assert_eq!(items[2]["text"], "-3.5");
        assert_eq!(items[3]["text"], "abc");
        assert_eq!(items[4]["text"], "");
        assert_eq!(items[5]["overflow"], true);
        assert_eq!(items[5]["text"], "");
        assert_eq!(data["b"]["text"], "");
        assert_eq!(data["c"]["text"], "123");
        assert!(
            apply_projection(&mut data, br#"{"a":{"inspect":"rows","scalar_text":true}}"#).is_err()
        );
        assert!(
            apply_projection(&mut data, br#"{"a":{"inspect":"value","scalar_text":1}}"#).is_err()
        );
    }

    #[test]
    fn publish_external_capture_is_checked_before_replacement() {
        let root = tempfile_path("structured-publish");
        std::fs::create_dir_all(&root).unwrap();
        let grant = HostGrant {
            capability: "artifact".into(),
            locator: root.to_string_lossy().into_owned(),
            bytes: vec![],
        };
        let bytes = br#"{"nested":{"schema_version":"example.product/1","payload":[true,42]}}"#;
        let write = |path: &[u8], schema: &[u8], pointer: &[u8], realize: bool| {
            publish_pages(
                &grant,
                path,
                schema,
                &capture(bytes),
                Ok(pointer.to_vec()),
                realize,
            )
        };
        let path = b"output.json";
        let schema = b"example.product/1";
        let selected = b"/nested";
        let file = root.join("output.json");
        std::fs::write(&file, b"prior").unwrap();
        let observed = write(path, schema, selected, false).unwrap();
        assert!(write(path, b"other/1", selected, true).is_err());
        assert!(write(
            path,
            STRUCTURED_ARTIFACT_SCHEMA_VERSION.as_bytes(),
            selected,
            true
        )
        .is_err());
        assert!(write(path, schema, b"/missing", true).is_err());
        assert!(write(b"../output.json", schema, selected, true).is_err());
        assert!(publish_pages(&grant, path, schema, &capture(b"{"), Ok(vec![]), true).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"prior");
        let committed = write(path, schema, selected, true).unwrap();
        assert_eq!(observed.0, committed.0);
        assert_eq!(observed.1.provenance, committed.1.provenance);
        assert_eq!(
            serde_json::from_slice::<JsonValue>(&std::fs::read(file).unwrap()).unwrap(),
            serde_json::from_slice::<JsonValue>(bytes).unwrap()["nested"]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn projection_checks_intermediate_size_against_the_selected_budget() {
        let block = JsonValue::Array(vec![JsonValue::Null; 4095]);
        let mut rows = vec![block; 31];
        rows.push(JsonValue::Array(vec![JsonValue::Null; 4093]));
        let mut full = serde_json::json!({"rows":rows});
        check_json_bounds(&full, CAPTURE_MAX_NODES).unwrap();
        assert!(apply_projection(&mut full.clone(), br#"{"other":"rows"}"#).is_err());
        // Reject an oversized intermediate even if a later rule shrinks it.
        let err = project_with_limit(
            &mut full,
            br#"{"extra":1,"rows":{"inspect":"value"}}"#,
            CAPTURE_MAX_NODES,
        )
        .unwrap_err();
        assert!(format!("{err:?}").contains("131072-node"));
    }

    #[test]
    fn captured_documents_have_an_independent_node_limit() {
        // Each inner array consumes 4096 nodes including its container.
        let block = JsonValue::Array(vec![JsonValue::Null; 4095]);
        let mut groups = vec![block; 31];
        groups.push(JsonValue::Array(vec![JsonValue::Null; 4094]));
        let mut doc = JsonValue::Array(groups);
        assert!(enforce_json_bounds(&doc).is_err());
        let bytes = serde_json::to_vec(&doc).unwrap();
        let pages = crate::execution::process_capture_pages(&bytes);
        assert_eq!(capture_json(Some(&pages)).unwrap(), doc);
        doc.as_array_mut().unwrap().push(JsonValue::Null);
        let bytes = serde_json::to_vec(&doc).unwrap();
        let pages = crate::execution::process_capture_pages(&bytes);
        assert!(capture_json(Some(&pages))
            .unwrap_err()
            .contains("131072-node"));
        let wide = JsonValue::Array(vec![JsonValue::Null; STRUCTURED_MAX_COLLECTION + 1]);
        assert!(check_json_bounds(&wide, CAPTURE_MAX_NODES).is_err());
    }

    #[test]
    fn decode_pages_projects_across_chunks_and_refuses_bad_inputs() {
        let (program, ty) = program();
        let BodyType::Record { identity, .. } = &ty else {
            unreachable!()
        };
        let decode = |bytes: &[u8], pointer: &[u8]| {
            let pages = capture(bytes);
            decode_pages(&program, &ty, Some(&pages), Ok(pointer.to_vec()), None)
        };
        let doc = br#"{"a/b":[{"count":7,"name":"native","extra":true}]}"#;
        assert_eq!(decode(doc, b"/a~1b/0").unwrap(), value(identity.clone()));
        assert!(decode(doc, b"/a~1b/1").is_err());
        assert!(decode(doc, &[255]).is_err());
        assert!(decode(&doc[..doc.len() - 1], b"/a~1b/0").is_err());
        assert!(decode(br#"{"count":-1,"name":"native"}"#, b"").is_err());
        assert!(decode(br#"{"count":7}"#, b"").is_err());
    }

    fn program() -> (Program, BodyType) {
        let identity = record_type_id(
            "fixture",
            "Artifact",
            &[("count", "u64"), ("name", "[byte; up_to 64]")],
        );
        let record = RecordType {
            identity: identity.clone(),
            name: "Artifact".to_owned(),
            fields: vec![
                RecordField {
                    name: "count".to_owned(),
                    field_type: "u64".to_owned(),
                },
                RecordField {
                    name: "name".to_owned(),
                    field_type: "[byte; up_to 64]".to_owned(),
                },
            ],
        };
        (
            Program {
                schema_version: crate::SUPPORTED_SCHEMA_VERSION.to_owned(),
                module: "fixture".to_owned(),
                dependencies: Vec::new(),
                finite_types: Vec::new(),
                record_types: vec![record],
                assumptions: Vec::new(),
                binding_table: None,
                functions: Vec::new(),
                generic_specializations: Vec::new(),
            },
            BodyType::Record {
                identity,
                name: "Artifact".to_owned(),
            },
        )
    }

    fn value(identity: SemanticId) -> ExecutionValue {
        ExecutionValue::Record {
            type_identity: identity,
            name: "Artifact".to_owned(),
            fields: vec![
                (
                    "count".to_owned(),
                    ExecutionValue::Integer {
                        value: 7,
                        ty: IntegerType {
                            bits: 64,
                            signed: false,
                        },
                    },
                ),
                (
                    "name".to_owned(),
                    ExecutionValue::Sequence {
                        values: b"native"
                            .iter()
                            .map(|byte| ExecutionValue::Byte {
                                value: i128::from(*byte),
                            })
                            .collect::<Vec<_>>()
                            .into(),
                    },
                ),
            ]
            .into(),
        }
    }

    #[test]
    fn round_trip_is_nominal_and_deterministic() {
        let (program, expected) = program();
        let root = tempfile_path("structured-round-trip");
        std::fs::create_dir_all(&root).expect("root");
        let grant = HostGrant {
            capability: "artifact".to_owned(),
            locator: root.to_string_lossy().into_owned(),
            bytes: Vec::new(),
        };
        let original = value(match &expected {
            BodyType::Record { identity, .. } => identity.clone(),
            _ => unreachable!(),
        });
        let (written, _) = structured_write_value(
            &program,
            &expected,
            &original,
            &grant,
            b"artifact.json",
            STRUCTURED_ARTIFACT_SCHEMA_VERSION.as_bytes(),
            true,
        )
        .expect("write");
        assert!(matches!(written, ExecutionValue::Integer { .. }));
        let (decoded, _) = structured_read_value(
            &program,
            &expected,
            &grant,
            b"artifact.json",
            STRUCTURED_ARTIFACT_SCHEMA_VERSION.as_bytes(),
        )
        .expect("read");
        assert_eq!(decoded, original);
        let bytes = std::fs::read(root.join("artifact.json")).expect("artifact");
        assert_eq!(
            bytes,
            std::fs::read(root.join("artifact.json")).expect("stable")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn schema_identity_and_traversal_fail_closed() {
        let (program, expected) = program();
        let root = tempfile_path("structured-refuse");
        std::fs::create_dir_all(&root).expect("root");
        let grant = HostGrant {
            capability: "artifact".to_owned(),
            locator: root.to_string_lossy().into_owned(),
            bytes: Vec::new(),
        };
        let original = value(match &expected {
            BodyType::Record { identity, .. } => identity.clone(),
            _ => unreachable!(),
        });
        let error = structured_write_value(
            &program,
            &expected,
            &original,
            &grant,
            b"../escape.json",
            STRUCTURED_ARTIFACT_SCHEMA_VERSION.as_bytes(),
            true,
        )
        .expect_err("traversal must fail");
        assert!(matches!(error, StructuredFail::InvalidRequest(_)));
        structured_write_value(
            &program,
            &expected,
            &original,
            &grant,
            b"artifact.json",
            STRUCTURED_ARTIFACT_SCHEMA_VERSION.as_bytes(),
            true,
        )
        .expect("write fixture artifact");
        let error =
            structured_read_value(&program, &expected, &grant, b"artifact.json", b"wrong/1")
                .expect_err("schema mismatch must fail closed");
        assert!(matches!(error, StructuredFail::InvalidRequest(_)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn retained_value_identity_rejects_tampered_content() {
        let (program, expected) = program();
        let root = tempfile_path("structured-tamper");
        std::fs::create_dir_all(&root).expect("root");
        let grant = HostGrant {
            capability: "artifact".to_owned(),
            locator: root.to_string_lossy().into_owned(),
            bytes: Vec::new(),
        };
        let original = value(match &expected {
            BodyType::Record { identity, .. } => identity.clone(),
            _ => unreachable!(),
        });
        structured_write_value(
            &program,
            &expected,
            &original,
            &grant,
            b"artifact.json",
            STRUCTURED_ARTIFACT_SCHEMA_VERSION.as_bytes(),
            true,
        )
        .expect("write fixture artifact");
        let path = root.join("artifact.json");
        let mut document: JsonValue =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("parse artifact");
        document["value"]["count"] = JsonValue::Number(Number::from(8));
        std::fs::write(
            &path,
            serde_json::to_vec(&document).expect("tampered artifact"),
        )
        .expect("write tampered artifact");
        let error = structured_read_value(
            &program,
            &expected,
            &grant,
            b"artifact.json",
            STRUCTURED_ARTIFACT_SCHEMA_VERSION.as_bytes(),
        )
        .expect_err("tampered value must fail closed");
        assert!(matches!(error, StructuredFail::InvalidRequest(_)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn schema_versioned_external_document_is_type_directed() {
        let (program, expected) = program();
        let root = tempfile_path("structured-external");
        std::fs::create_dir_all(&root).expect("root");
        let grant = HostGrant {
            capability: "artifact".to_owned(),
            locator: root.to_string_lossy().into_owned(),
            bytes: Vec::new(),
        };
        let original = value(match &expected {
            BodyType::Record { identity, .. } => identity.clone(),
            _ => unreachable!(),
        });
        structured_write_value(
            &program,
            &expected,
            &original,
            &grant,
            b"artifact.json",
            b"fixture/1",
            true,
        )
        .expect("write external document");
        let bytes = std::fs::read(root.join("artifact.json")).expect("artifact");
        let document: JsonValue = serde_json::from_slice(&bytes).expect("external JSON");
        assert_eq!(
            document["schema_version"],
            JsonValue::String("fixture/1".to_owned())
        );
        assert!(document.get("interface_identity").is_none());
        assert!(document.get("value_digest").is_none());
        let (decoded, _) =
            structured_read_value(&program, &expected, &grant, b"artifact.json", b"fixture/1")
                .expect("read external document");
        assert_eq!(decoded, original);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn schema_version_field_is_preserved_for_owner_defined_external_record() {
        let (mut program, expected) = program();
        program.record_types[0].fields.insert(
            0,
            RecordField {
                name: "schema_version".to_owned(),
                field_type: "[byte; up_to 64]".to_owned(),
            },
        );
        let root = tempfile_path("structured-schema-field");
        std::fs::create_dir_all(&root).expect("root");
        let grant = HostGrant {
            capability: "artifact".to_owned(),
            locator: root.to_string_lossy().into_owned(),
            bytes: Vec::new(),
        };
        std::fs::write(
            root.join("artifact.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": "fixture/1",
                "count": 7,
                "name": "native"
            }))
            .expect("external record"),
        )
        .expect("write external record");
        let (decoded, _) =
            structured_read_value(&program, &expected, &grant, b"artifact.json", b"fixture/1")
                .expect("schema field must remain available to the nominal record");
        let ExecutionValue::Record { fields, .. } = decoded else {
            panic!("expected a record")
        };
        assert!(fields.iter().any(|(name, _)| name == "schema_version"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn identity_ingress_refuses_unknown_extensions_and_accepts_declared_nonsemantic() {
        let (program, expected) = program();
        let root = tempfile_path("structured-identity-extension");
        std::fs::create_dir_all(&root).expect("root");
        let grant = HostGrant {
            capability: "artifact".to_owned(),
            locator: root.to_string_lossy().into_owned(),
            bytes: Vec::new(),
        };
        let path = root.join("artifact.json");
        let mut document = serde_json::json!({
            "schema_version": "fixture/1",
            "count": 7,
            "name": "native"
        });
        document["unknown_semantic_extension"] = serde_json::json!({"meaning": "must-not-drop"});
        std::fs::write(
            &path,
            serde_json::to_vec(&document).expect("unknown extension"),
        )
        .expect("write unknown extension");
        let error = structured_read_identity_value(
            &program,
            &expected,
            &grant,
            b"artifact.json",
            b"fixture/1",
            b"presentation_extension,diagnostic_annotations",
        )
        .expect_err("identity-bearing ingress must refuse unknown fields");
        assert!(matches!(error, StructuredFail::InvalidRequest(_)));

        document["presentation_extension"] = serde_json::json!({"theme": "dark"});
        document
            .as_object_mut()
            .expect("object")
            .remove("unknown_semantic_extension");
        std::fs::write(
            &path,
            serde_json::to_vec(&document).expect("declared extension"),
        )
        .expect("write declared extension");
        let (decoded, _) = structured_read_identity_value(
            &program,
            &expected,
            &grant,
            b"artifact.json",
            b"fixture/1",
            b"presentation_extension,diagnostic_annotations",
        )
        .expect("declared non-semantic extension is accepted");
        assert_eq!(
            decoded,
            value(match &expected {
                BodyType::Record { identity, .. } => identity.clone(),
                _ => unreachable!(),
            })
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_intermediate_component_is_refused() {
        use std::os::unix::fs::symlink;

        let (program, expected) = program();
        let root = tempfile_path("structured-intermediate-symlink");
        let real = root.join("real");
        std::fs::create_dir_all(&real).expect("root");
        symlink("real", root.join("alias")).expect("alias");
        let grant = HostGrant {
            capability: "artifact".to_owned(),
            locator: root.to_string_lossy().into_owned(),
            bytes: Vec::new(),
        };
        let original = value(match &expected {
            BodyType::Record { identity, .. } => identity.clone(),
            _ => unreachable!(),
        });
        let error = structured_write_value(
            &program,
            &expected,
            &original,
            &grant,
            b"alias/artifact.json",
            STRUCTURED_ARTIFACT_SCHEMA_VERSION.as_bytes(),
            true,
        )
        .expect_err("intermediate symlink must fail closed");
        assert!(matches!(error, StructuredFail::InvalidRequest(_)));
        assert!(!real.join("artifact.json").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    fn tempfile_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "mncs-structured-test-{}-{}",
            std::process::id(),
            label
        ))
    }

    #[test]
    fn projection_is_opt_in_and_preserves_schema_and_types() {
        let (program, ty) = program();
        let bytes = br#"{"schema_version":"sample/1","label":"native","count":null}"#;
        let policy = br#"{"name":"label","count":7}"#;
        let read = |input: &[u8], schema: &str, rules: Option<&[u8]>| {
            decode_document(&program, &ty, input, schema, None, rules)
        };
        assert!(read(bytes, "sample/1", None).is_err());
        assert!(read(bytes, "other/1", Some(policy)).is_err());
        assert!(read(
            br#"{"schema_version":"sample/1","label":"native","count":"7"}"#,
            "sample/1",
            Some(policy)
        )
        .is_err());
        let actual = read(bytes, "sample/1", Some(policy)).unwrap();
        let BodyType::Record { identity, .. } = &ty else {
            unreachable!()
        };
        assert_eq!(actual, value(identity.clone()));
        assert!(encode_pages(&program, &ty, &actual).is_ok());
    }

    #[test]
    fn explicit_projection_distinguishes_wire_scalars_and_optional_objects() {
        let mut input = serde_json::json!({"rows":[{},{"v":null},{"v":"1.5"},{"v":1.5},{"v":true},{"v":u64::MAX},{"v":-0.5},{"v":1.0e-7},{"v":1.0e18}]});
        apply_projection(&mut input, br#"{"rows.*.v":{"scalar":true}}"#).unwrap();
        for (i, (kind, text)) in [
            ("missing", ""),
            ("null", ""),
            ("string", "1.5"),
            ("number", "1.5"),
            ("boolean", "true"),
            ("number", "18446744073709551615"),
            ("number", "-0.5"),
            ("number", "0.0000001"),
            ("number", "1000000000000000000"),
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(
                input["rows"][i]["v"],
                serde_json::json!({"kind":kind,"text":text})
            );
        }
        let mut values = serde_json::json!({"rows":[{"o":false},{"o":{"x":"ok"}},{}]});
        apply_projection(
            &mut values,
            br#"{"rows.*.o":{"object":true},"rows.*.o.x":{"scalar":true}}"#,
        )
        .unwrap();
        assert_eq!(values["rows"][0]["o"]["x"]["kind"], "missing");
        assert_eq!(values["rows"][1]["o"]["x"]["text"], "ok");
        assert_eq!(values["rows"][2], values["rows"][0]);
        for policy in [
            r#"{"rows":{"scalar":true}}"#,
            r#"{"x":{"scalar":false}}"#,
            r#"{"x":{"object":true,"scalar":true}}"#,
            r#"{"schema_version":{"scalar":true}}"#,
        ] {
            assert!(apply_projection(&mut values, policy.as_bytes()).is_err());
        }
    }

    #[test]
    fn embedded_documents_preserve_object_presence_before_defaults() {
        let policy = br#"{
            "doc":{"json_document":true},
            "doc.rows":[],
            "doc.rows.*.meta":{"object_view":true},
            "doc.rows.*.meta.value.name":{"scalar":true}
        }"#;
        let mut doc = serde_json::json!({"doc":r#"{"rows":[{},{"meta":null},{"meta":{}},{"meta":{"name":"a\nb"}},{"meta":1}]}"#});
        apply_projection(&mut doc, policy).unwrap();
        for (index, (present, nonempty)) in [
            (false, false),
            (false, false),
            (true, false),
            (true, true),
            (false, false),
        ]
        .iter()
        .enumerate()
        {
            let meta = &doc["doc"]["rows"][index]["meta"];
            assert_eq!(meta["present"], *present);
            assert_eq!(meta["nonempty"], *nonempty);
        }
        assert_eq!(
            doc["doc"]["rows"][3]["meta"]["value"]["name"]["text"],
            "a\nb"
        );
        let mut empty = serde_json::json!({"doc":"{}"});
        apply_projection(&mut empty, policy).unwrap();
        assert_eq!(empty["doc"]["rows"], serde_json::json!([]));
        for mut invalid in [
            serde_json::json!({}),
            serde_json::json!({"doc":true}),
            serde_json::json!({"doc":"{]"}),
            serde_json::json!({"doc":"{} {}"}),
            serde_json::json!({"doc":format!("[{}]", "0,".repeat(8192) + "0")}),
        ] {
            assert!(apply_projection(&mut invalid, policy).is_err());
        }
    }

    #[test]
    fn inspection_rejects_oversized_text_without_losing_neighbors() {
        let gap: crate::CapabilityGap = serde_json::from_str(include_str!(
            "../../../examples/capability-gaps/structured-text-limit.json"
        ))
        .unwrap();
        gap.verify_identity().unwrap();
        let mut doc = serde_json::json!({"items":["é","éa","",false],"key":"🦆"});
        apply_projection(
            &mut doc,
            br#"{"items":{"inspect":"values","limit":4,"text_limit":2},"key":{"inspect":"value","text_limit":3}}"#,
        )
        .unwrap();
        let rows = &doc["items"]["items"];
        assert_eq!(rows[0]["text"], "é");
        assert_eq!(rows[0]["overflow"], false);
        assert_eq!(rows[1]["overflow"], true);
        assert_eq!(rows[1]["kind"], "string");
        assert_eq!(rows[1]["text"], "");
        assert_eq!(rows[2]["overflow"], false);
        assert_eq!(rows[3]["kind"], "boolean");
        assert_eq!(doc["key"]["overflow"], true);
        for policy in [
            r#"{"x":{"inspect":"rows","text_limit":1}}"#,
            r#"{"x":{"inspect":"value","text_limit":0}}"#,
            r#"{"x":{"inspect":"values","text_limit":1048577}}"#,
            r#"{"x":{"inspect":"values","text_limit":true}}"#,
        ] {
            assert!(apply_projection(&mut doc, policy.as_bytes()).is_err());
        }
    }

    #[test]
    fn inspected_arrays_report_overflow_without_a_partial_prefix() {
        let mut doc = serde_json::json!({"a":[1,2], "b":[1,2,3]});
        apply_projection(
            &mut doc,
            br#"{"a":{"inspect":"values","limit":2},"b":{"inspect":"values","limit":2}}"#,
        )
        .unwrap();
        assert_eq!(doc["a"]["items"].as_array().unwrap().len(), 2);
        assert_eq!(doc["b"]["count"], 3);
        assert_eq!(doc["b"]["items"], serde_json::json!([]));
        for policy in [
            r#"{"x":{"inspect":"values","limit":0}}"#,
            r#"{"x":{"inspect":"rows","limit":2}}"#,
            r#"{"x":{"inspect":"values","limit":8193}}"#,
        ] {
            assert!(apply_projection(&mut doc, policy.as_bytes()).is_err());
        }
    }

    #[test]
    fn inspect_preserves_invalid_rows_keys_and_numeric_kinds() {
        let gap: crate::CapabilityGap = serde_json::from_str(include_str!(
            "../../../examples/capability-gaps/structured-inspection.json"
        ))
        .unwrap();
        gap.verify_identity().unwrap();
        let mut doc = serde_json::json!({
            "rows":[null,{"label":" \t\u{2003}","data":[false,0,-2,1.0,null,{},[],u64::MAX]}]
        });
        apply_projection(
            &mut doc,
            br#"{
            "rows":{"inspect":"rows"},
            "rows.items.*.value.label":{"inspect":"value"},
            "rows.items.*.value.data":{"inspect":"values"}
        }"#,
        )
        .unwrap();
        let rows = doc["rows"]["items"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["is_object"], false);
        assert_eq!(rows[0]["value"]["label"]["kind"], "missing");
        assert_eq!(rows[0]["value"]["data"]["kind"], "missing");
        assert_eq!(rows[1]["keys"].as_array().unwrap().len(), 2);
        assert_eq!(rows[1]["value"]["label"]["blank"], true);
        let items = rows[1]["value"]["data"]["items"].as_array().unwrap();
        assert_eq!(
            items
                .iter()
                .map(|x| x["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["boolean", "integer", "integer", "float", "null", "object", "array", "unsigned"]
        );
        assert_eq!(items[2]["integer"], -2);
        for policy in [
            r#"{"x":{"inspect":"bad"}}"#,
            r#"{"x":{"inspect":"value","scalar":true}}"#,
            r#"{"schema_version":{"inspect":"value"}}"#,
        ] {
            assert!(apply_projection(&mut doc, policy.as_bytes()).is_err());
        }
    }

    #[test]
    fn structured_projection_gap_reproducer() {
        let gap: crate::capability_gap::CapabilityGap = serde_json::from_str(include_str!(
            "../../../examples/capability-gaps/structured-missing-defaults.json"
        ))
        .unwrap();
        gap.verify_identity().unwrap();
        let mut doc = serde_json::json!({"rows":[null,{},{"n":null}]});
        apply_projection(
            &mut doc,
            br#"{"rows":{"object_items":true},"rows.*.n":{"if_missing":0}}"#,
        )
        .unwrap();
        assert_eq!(doc, serde_json::json!({"rows":[{"n":0},{"n":null}]}));
    }

    #[test]
    fn missing_defaults_preserve_null_and_reject_policy_payloads() {
        let mut doc = serde_json::json!({"rows":[{},{"n":null},{"n":7}],"legacy":null});
        apply_projection(&mut doc, br#"{"rows.*.n":{"if_missing":0},"legacy":0,"empty":{"if_missing":{}},"list":{"if_missing":[]},"flag":{"if_missing":false}}"#).unwrap();
        assert_eq!(
            doc,
            serde_json::json!({"rows":[{"n":0},{"n":null},{"n":7}],"legacy":0,"empty":{},"list":[],"flag":false})
        );
        for rule in [
            r#"{"n":{"if_missing":null}}"#,
            r#"{"n":{"if_missing":"field"}}"#,
            r#"{"n":{"if_missing":[1]}}"#,
            r#"{"n":{"if_missing":{"x":1}}}"#,
            r#"{"n":{"if_missing":0,"x":true}}"#,
            r#"{"schema_version":{"if_missing":0}}"#,
        ] {
            assert!(apply_projection(&mut doc, rule.as_bytes()).is_err());
        }
    }

    #[test]
    fn object_items_filters_before_descendants_and_requires_an_array() {
        let mut doc = serde_json::json!({"rows":[null,{},false,[],{"n":3},1,"x",{"n":null}]});
        apply_projection(&mut doc,br#"{"rows":{"object_items":true},"rows.*.n":{"if_missing":1},"absent":{"object_items":true}}"#).unwrap();
        assert_eq!(
            doc,
            serde_json::json!({"rows":[{"n":1},{"n":3},{"n":null}],"absent":[]})
        );
        for invalid in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!(3),
        ] {
            let mut doc = serde_json::json!({"rows":invalid});
            assert!(apply_projection(&mut doc, br#"{"rows":{"object_items":true}}"#).is_err());
        }
        for rule in [
            r#"{"rows":{"object_items":false}}"#,
            r#"{"rows":{"object_items":true,"x":0}}"#,
        ] {
            assert!(apply_projection(&mut doc, rule.as_bytes()).is_err());
        }
    }

    #[test]
    fn text_prefix_retains_only_complete_utf8_scalars() {
        let policy = br#"{"rows.*.code":{"text_prefix":3}}"#;
        let mut doc = serde_json::json!({"rows":[
            {"code":"aéz"},{"code":"abé"},{"code":"🦆"},{"code":""},{"code":"x"}
        ]});
        apply_projection(&mut doc, policy).unwrap();
        assert_eq!(
            doc["rows"],
            serde_json::json!([
                {"code":"aé"},{"code":"ab"},{"code":""},{"code":""},{"code":"x"}
            ])
        );
        for rule in [
            r#"{"code":{"text_prefix":0}}"#,
            r#"{"code":{"text_prefix":4097}}"#,
            r#"{"code":{"text_prefix":true}}"#,
            r#"{"code":{"text_prefix":1,"extra":1}}"#,
        ] {
            let mut doc = serde_json::json!({"code":"abc"});
            assert!(apply_projection(&mut doc, rule.as_bytes()).is_err());
        }
        for mut doc in [serde_json::json!({}), serde_json::json!({"code":null})] {
            assert!(apply_projection(&mut doc, br#"{"code":{"text_prefix":1}}"#).is_err());
        }
    }

    #[test]
    fn measured_text_chunks_preserve_scalar_boundaries_and_byte_counts() {
        let policy = br#"{"rows.*.value":{"text_chunks":4}}"#;
        let mut doc = serde_json::json!({"rows":[{"value":"abc🦆é"},{"value":""}]});
        apply_projection(&mut doc, policy).unwrap();
        assert_eq!(
            doc["rows"][0]["value"],
            serde_json::json!({"byte_length":9,"chunks":[
                {"bytes":"abc","length":3},{"bytes":"🦆","length":4},{"bytes":"é","length":2}
            ]})
        );
        assert_eq!(
            doc["rows"][1]["value"],
            serde_json::json!({"byte_length":0,"chunks":[]})
        );
        for rule in ["0", "3", "4097", "true", "null", "4.5", "4,\"extra\":1"] {
            let policy = format!(r#"{{"text":{{"text_chunks":{rule}}}}}"#);
            let mut doc = serde_json::json!({"text":"a"});
            assert!(apply_projection(&mut doc, policy.as_bytes()).is_err());
        }
        for mut doc in [serde_json::json!({}), serde_json::json!({"text":false})] {
            assert!(apply_projection(&mut doc, br#"{"text":{"text_chunks":4}}"#).is_err());
        }
        assert!(split_text(&"a".repeat(4097), 4, true).is_err());
    }

    #[test]
    fn raw_text_pages_preserve_input_and_refuse_non_strings() {
        let policy = br#"{"rows.*.value":{"text_pages":true}}"#;
        let prefix = "a".repeat(4093);
        let suffix = "🦆é\n\0\\\"";
        let text = format!("{prefix}{suffix}");
        let mut doc = serde_json::json!({"rows":[{"value":text},{"value":""}]});
        apply_projection(&mut doc, policy).unwrap();
        assert_eq!(doc["rows"][0]["value"], serde_json::json!([prefix, suffix]));
        assert_eq!(doc["rows"][1]["value"], serde_json::json!([]));
        for row in serde_json::json!([{},{"value":null},{"value":1},{"value":["a"]}])
            .as_array()
            .unwrap()
        {
            let mut doc = serde_json::json!({"rows":[row]});
            assert!(apply_projection(&mut doc, policy).is_err());
        }
        assert!(utf8_pages(&"a".repeat(4096 * 1024 + 1)).is_err());
    }

    #[test]
    fn object_pages_filters_only_immediate_members() {
        let mut doc = serde_json::json!({"body":{"z":true,"id":0,"_x":4,"a":{"id":2,"_x":"東京"},"id_extra":1}});
        let policy = br#"{"body":{"object_pages":{"omit":["id"],"omit_prefixes":["_"]}}}"#;
        apply_projection(&mut doc, policy).unwrap();
        assert_eq!(
            doc["body"][0],
            r#"{"a":{"_x":"東京","id":2},"id_extra":1,"z":true}"#
        );
        for mut invalid in [
            serde_json::json!({}),
            serde_json::json!({"body":null}),
            serde_json::json!({"body":[]}),
        ] {
            assert!(apply_projection(&mut invalid, policy).is_err());
        }
        for spec in [
            r#"{"omit_prefixes":[""]}"#,
            r#"{"omit":[true]}"#,
            r#"{"omit":"id"}"#,
            r#"{"extra":[]}"#,
            "{}",
        ] {
            let invalid = format!(r#"{{"body":{{"object_pages":{spec}}}}}"#);
            assert!(
                apply_projection(&mut serde_json::json!({"body":{}}), invalid.as_bytes()).is_err()
            );
        }
    }

    #[test]
    fn ascii_pages_preserve_escapes_and_bound_expansion() {
        let mut doc = serde_json::json!({"v":{"é":"😀\u{7f}\\u0000\n"}});
        apply_projection(
            &mut doc,
            br#"{"v":{"ascii_json_pages":true},"absent":{"nullable_ascii_json_pages":true}}"#,
        )
        .unwrap();
        assert_eq!(doc["v"][0], r#"{"\u00e9":"\ud83d\ude00\u007f\\u0000\n"}"#);
        assert_eq!(doc["absent"][0], "null");
        assert!(apply_projection(&mut doc, br#"{"missing":{"ascii_json_pages":true}}"#).is_err());
        assert!(ascii_json_pages(&JsonValue::String("😀".repeat(350000))).is_err());
    }

    #[test]
    fn optional_json_pages_preserve_presence() {
        let gap: crate::CapabilityGap = serde_json::from_str(include_str!(
            "../../../examples/capability-gaps/optional-json-pages.json"
        ))
        .unwrap();
        gap.verify_identity().unwrap();
        let mut doc = serde_json::json!({"items":[{},{"v":null},{"v":[]},{"v":false},{"v":""}]});
        apply_projection(&mut doc, br#"{"items.*.v":{"optional_json_pages":true}}"#).unwrap();
        assert_eq!(
            doc["items"],
            serde_json::json!([
                {"v":[]}, {"v":["null"]}, {"v":["[]"]}, {"v":["false"]}, {"v":["\"\""]}
            ])
        );
        assert!(apply_projection(&mut doc, br#"{"v":{"optional_json_pages":false}}"#).is_err());
    }

    #[test]
    fn compact_pages_preserve_json_and_utf8_boundaries() {
        let text = format!("{}東京", "a".repeat(4094));
        let mut doc = serde_json::json!({"rows":[{"id":text}],"object":{"z":true,"a":42}});
        apply_projection(&mut doc,br#"{"rows.*.id":{"json_pages":true},"object":{"json_pages":true},"absent":{"nullable_json_pages":true}}"#).unwrap();
        assert_eq!(doc["object"], serde_json::json!([r#"{"a":42,"z":true}"#]));
        assert_eq!(doc["absent"], serde_json::json!(["null"]));
        let id = doc["rows"][0]["id"].as_array().unwrap();
        assert_eq!(id.len(), 2);
        assert_eq!(
            id.iter().map(|s| s.as_str().unwrap()).collect::<String>(),
            serde_json::to_string(&text).unwrap()
        );
        assert!(apply_projection(&mut doc, br#"{"missing":{"json_pages":true}}"#).is_err());
    }

    #[test]
    fn projection_validates_aliases_and_defaults_array_elements() {
        let mut input = serde_json::json!({"rows":[{},{"pos":null},{"pos":{"line":9}}]});
        apply_projection(&mut input, br#"{"rows.*.pos.line":0,"rows.*.pos":{}}"#).unwrap();
        assert_eq!(
            input,
            serde_json::json!({"rows":[{"pos":{"line":0}},{"pos":{"line":0}},{"pos":{"line":9}}]})
        );
        for policy in [
            r#"{"schema_version":"source"}"#,
            r#"{"name":"schema_version"}"#,
            r#"{"rows.*":0}"#,
            r#"{"x..y":0}"#,
            r#"{"rows":"other"}"#,
        ] {
            let mut document = serde_json::json!({"rows":[],"other":1});
            assert!(apply_projection(&mut document, policy.as_bytes()).is_err());
        }
        assert!(apply_projection(&mut input, &[32; 1025]).is_err());
    }
}
