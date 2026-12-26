//! Explicit TOML input for structured_project. The format label selects
//! transport only. The owner's schema_version stays inside the document.
use super::{compact_json_pages, enforce_json_bounds, StructuredFail, STRUCTURED_MAX_DEPTH};
use serde_json::{Map, Number, Value as Json};
use toml_edit::{ImDocument, Item, TableLike, Value};

pub(super) const SCHEMA: &str = "mncs.structured-toml/1";

fn invalid(reason: &str) -> StructuredFail {
    StructuredFail::invalid(format!("invalid TOML: {reason}"))
}

fn table(fields: &dyn TableLike, depth: usize) -> Result<Json, StructuredFail> {
    if depth > STRUCTURED_MAX_DEPTH {
        return Err(invalid("table depth exceeds structured bound"));
    }
    let mut out = Map::new();
    for (name, item) in fields.iter() {
        let projected = match item {
            Item::None => return Err(invalid("missing table value")),
            Item::Table(inner) => table(inner, depth + 1)?,
            Item::ArrayOfTables(tables) => Json::Array(
                tables
                    .iter()
                    .map(|row| table(row, depth + 2))
                    .collect::<Result<_, _>>()?,
            ),
            Item::Value(item) => value(item, depth + 1)?,
        };
        out.insert(name.to_owned(), projected);
    }
    Ok(Json::Object(out))
}

fn value(input: &Value, depth: usize) -> Result<Json, StructuredFail> {
    if depth > STRUCTURED_MAX_DEPTH {
        return Err(invalid("value depth exceeds structured bound"));
    }
    Ok(match input {
        Value::String(v) => Json::String(v.value().clone()),
        Value::Integer(v) => Json::from(*v.value()),
        Value::Float(v) => Json::Number(
            Number::from_f64(*v.value())
                .ok_or_else(|| invalid("non-finite numbers have no JSON representation"))?,
        ),
        Value::Boolean(v) => Json::Bool(*v.value()),
        Value::Array(items) => Json::Array(
            items
                .iter()
                .map(|element| value(element, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        Value::InlineTable(fields) => table(fields, depth)?,
        Value::Datetime(_) => return Err(invalid("dates and times have no JSON representation")),
    })
}

pub(super) fn decode(bytes: &[u8]) -> Result<Json, StructuredFail> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("input is not UTF-8"))?;
    // Report the location without echoing configuration values in diagnostics.
    let parsed = ImDocument::parse(text).map_err(|error| {
        let offset = error.span().map_or(0, |span| span.start);
        invalid(&format!("syntax error at byte {offset}"))
    })?;
    let document = table(parsed.as_table(), 0)?;
    enforce_json_bounds(&document)?;
    let pages = compact_json_pages(&document)?;
    Ok(Json::Object(Map::from_iter([
        ("schema_version".into(), Json::String(SCHEMA.to_owned())),
        ("document".into(), document),
        ("pages".into(), pages),
    ])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_original_keys_types_and_opaque_values() {
        let input = r#"
schema_version = "owner/1"
"title.key" = "東京"
[[tests]]
id = "a"
args = [-9, 2.5, true, {nested = [1, 2]}]
[[tests]]
id = "b"
[tests.more]
enabled = false
"#;
        let result = decode(input.as_bytes()).unwrap();
        let doc = &result["document"];
        assert_eq!(doc["schema_version"], "owner/1");
        assert_eq!(doc["title.key"], "東京");
        assert_eq!(
            doc["tests"][0]["args"],
            serde_json::json!([-9,2.5,true,{"nested":[1,2]}])
        );
        assert_eq!(doc["tests"][1]["more"]["enabled"], false);
        let text = result["pages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect::<String>();
        assert_eq!(&serde_json::from_str::<Json>(&text).unwrap(), doc);
    }

    #[test]
    fn refuses_malformed_or_lossy_inputs() {
        for bytes in [
            b"x=1\nx=2".as_slice(),
            b"x=inf",
            b"x=-nan",
            b"x=2000-01-01",
            b"x=12:00:00",
            b"x=[",
            b"x=\xff",
        ] {
            assert!(matches!(
                decode(bytes),
                Err(StructuredFail::InvalidRequest(_))
            ));
        }
        let input = format!(
            "x=[{}]",
            "1,".repeat(super::super::STRUCTURED_MAX_COLLECTION + 1)
        );
        assert!(decode(input.as_bytes()).is_err());
    }
}
