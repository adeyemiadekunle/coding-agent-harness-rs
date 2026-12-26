//! Checks values against a JSON Schema, such as an answer that has to have a certain shape.
//!
//! Knows the parts of JSON Schema that describe data: types, `enum`, `const`, limits, `pattern`,
//! `format` for dates, times, email addresses and URLs, objects, lists, `anyOf`, `oneOf`, `allOf`,
//! `not`, `if` and `$ref` inside the same schema. Other keywords are ignored, as the standard asks.

use regex::Regex;
use serde_json::{json, Value};

const MAX_PROBLEMS: usize = 8;
/// How far `$ref` and nested schemas may go down.
const MAX_DEPTH: usize = 64;
/// How many parts of a schema may look at the same value.
const MAX_LOOKS: usize = 10_000;

/// Whether this can be used as a schema: an object whose `$ref`s, patterns and types make sense.
pub fn check_schema(schema: &Value) -> Result<(), String> {
    if !schema.is_object() {
        return Err("a JSON Schema has to be an object, such as {\"type\": \"object\"}".into());
    }
    check_part(schema, schema, "the schema", 0)
}

/// Counts how often a part looks at one value, with all the parts that it leads to for that same
/// value. Fails if there is no end to it. `above` are the parts that led here.
fn count_looks<'a>(
    root: &'a Value,
    part: &'a Value,
    at: &str,
    above: &mut Vec<&'a Value>,
) -> Result<usize, String> {
    if above.iter().any(|other| std::ptr::eq(*other, part)) {
        return Err(format!("{at} refers to itself without an end"));
    }
    if above.len() > MAX_DEPTH {
        return Err(format!("{at} is nested too deeply"));
    }
    above.push(part);
    let mut looks = 1;
    let mut add = |inner: &'a Value, times: usize| {
        looks += times * count_looks(root, inner, at, above)?;
        match looks > MAX_LOOKS {
            true => Err(format!("{at} is too complicated")),
            false => Ok(()),
        }
    };
    if let Some(inner) = part.get("$ref").and_then(Value::as_str) {
        if let Some(inner) = find(root, inner) {
            add(inner, 1)?;
        }
    }
    // If none of the choices fits, each is looked at again to say why.
    for (name, times) in [("allOf", 1), ("anyOf", 2), ("oneOf", 2)] {
        for inner in part
            .get(name)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            add(inner, times)?;
        }
    }
    for name in ["not", "if", "then", "else"] {
        if let Some(inner) = part.get(name) {
            add(inner, 1)?;
        }
    }
    above.pop();
    Ok(looks)
}

fn check_part(root: &Value, part: &Value, at: &str, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("{at} is nested too deeply"));
    }
    let map = match part {
        Value::Object(map) => map,
        Value::Bool(_) => return Ok(()),
        _ => return Err(format!("{at} has to be an object")),
    };
    if let Some(name) = map.get("$ref") {
        let name = name.as_str().unwrap_or_default();
        if find(root, name).is_none() {
            return Err(format!(
                "{at} has a $ref to {name:?}, which is not in this schema"
            ));
        }
    }
    count_looks(root, part, at, &mut Vec::new())?;
    let types = match map.get("type") {
        Some(Value::Array(types)) => types.iter().collect(),
        Some(one) => vec![one],
        None => Vec::new(),
    };
    for kind in types {
        let known = [
            "object", "array", "string", "number", "integer", "boolean", "null",
        ];
        if !kind.as_str().is_some_and(|kind| known.contains(&kind)) {
            return Err(format!("{at} has the unknown type {kind}"));
        }
    }
    if let Some(pattern) = map.get("pattern").and_then(Value::as_str) {
        Regex::new(pattern)
            .map_err(|_| format!("{at} has a pattern that cannot be used: {pattern}"))?;
    }
    for (key, inner) in map {
        let at = format!("{at}/{key}");
        match key.as_str() {
            "properties" | "$defs" | "definitions" | "patternProperties" => {
                let inner = inner
                    .as_object()
                    .ok_or(format!("{at} has to be an object"))?;
                for (name, part) in inner {
                    check_part(root, part, &format!("{at}/{name}"), depth + 1)?;
                }
            }
            "anyOf" | "oneOf" | "allOf" | "prefixItems" => {
                let inner = inner.as_array().ok_or(format!("{at} has to be a list"))?;
                for part in inner {
                    check_part(root, part, &at, depth + 1)?;
                }
            }
            "items" | "additionalProperties" | "not" | "if" | "then" | "else" => {
                check_part(root, inner, &at, depth + 1)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Checks a value. The error names what is wrong, one problem in each line.
pub fn check(schema: &Value, value: &Value) -> Result<(), String> {
    let mut problems = Vec::new();
    look(schema, schema, value, "", 0, &mut problems);
    if problems.is_empty() {
        return Ok(());
    }
    let more = problems.len().saturating_sub(MAX_PROBLEMS);
    problems.truncate(MAX_PROBLEMS);
    if more > 0 {
        problems.push(format!("and {more} more"));
    }
    Err(problems.join("\n"))
}

/// The part of the schema that a `$ref` such as `#/$defs/address` names.
fn find<'a>(root: &'a Value, name: &str) -> Option<&'a Value> {
    root.pointer(name.strip_prefix('#')?)
}

fn fits(root: &Value, schema: &Value, value: &Value, depth: usize) -> bool {
    let mut problems = Vec::new();
    look(root, schema, value, "", depth, &mut problems);
    problems.is_empty()
}

fn is_a(value: &Value, kind: &str) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => {
            value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|n| n.fract() == 0.0)
        }
        _ => true,
    }
}

/// JSON makes no difference between 1 and 1.0.
fn same(a: &Value, b: &Value) -> bool {
    a == b || (a.is_number() && b.is_number() && a.as_f64() == b.as_f64())
}

fn has_format(text: &str, format: &str) -> bool {
    let pattern = match format {
        "email" => r"^[^\s@]+@[^\s@]+\.[^\s@]+$",
        "date" => r"^\d{4}-(0[1-9]|1[0-2])-(0[1-9]|[12]\d|3[01])$",
        "date-time" => {
            r"^\d{4}-(0[1-9]|1[0-2])-(0[1-9]|[12]\d|3[01])[Tt]([01]\d|2[0-3]):[0-5]\d:([0-5]\d|60)(\.\d+)?([Zz]|[+-]\d{2}:\d{2})$"
        }
        "uri" => r"^[A-Za-z][A-Za-z0-9+.-]*:\S+$",
        "uuid" => r"^[0-9A-Fa-f]{8}(-[0-9A-Fa-f]{4}){3}-[0-9A-Fa-f]{12}$",
        _ => return true,
    };
    Regex::new(pattern).is_ok_and(|regex| regex.is_match(text))
}

fn look(
    root: &Value,
    schema: &Value,
    value: &Value,
    at: &str,
    depth: usize,
    problems: &mut Vec<String>,
) {
    let place = if at.is_empty() { "the value" } else { at };
    let map = match schema {
        Value::Bool(false) => {
            problems.push(format!("{place} must not be there"));
            return;
        }
        Value::Object(map) => map,
        _ => return,
    };
    if depth > MAX_DEPTH {
        problems.push(format!("{place} is nested too deeply"));
        return;
    }
    let mut wrong = |what: String| problems.push(format!("{place} {what}"));

    let kinds: Vec<&str> = match map.get("type") {
        Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).collect(),
        Some(kind) => kind.as_str().into_iter().collect(),
        None => Vec::new(),
    };
    if !kinds.is_empty() && !kinds.iter().any(|kind| is_a(value, kind)) {
        wrong(format!("has to be of type {}", kinds.join(" or ")));
        return;
    }
    if let Some(options) = map.get("enum").and_then(Value::as_array) {
        if !options.iter().any(|option| same(option, value)) {
            let options: Vec<String> = options.iter().map(Value::to_string).collect();
            wrong(format!("has to be one of {}", options.join(", ")));
        }
    }
    if let Some(only) = map.get("const").filter(|only| !same(only, value)) {
        wrong(format!("has to be {only}"));
    }
    let limit = |name: &str| map.get(name).and_then(Value::as_f64);

    if let Some(number) = value.as_f64() {
        if let Some(least) = limit("minimum").filter(|least| number < *least) {
            wrong(format!("has to be at least {least}"));
        }
        if let Some(most) = limit("maximum").filter(|most| number > *most) {
            wrong(format!("has to be at most {most}"));
        }
        if let Some(least) = limit("exclusiveMinimum").filter(|least| number <= *least) {
            wrong(format!("has to be more than {least}"));
        }
        if let Some(most) = limit("exclusiveMaximum").filter(|most| number >= *most) {
            wrong(format!("has to be less than {most}"));
        }
        if let Some(step) = limit("multipleOf").filter(|step| *step > 0.0) {
            let times = number / step;
            if (times - times.round()).abs() > 1e-9 {
                wrong(format!("has to be a multiple of {step}"));
            }
        }
    }
    if let Some(text) = value.as_str() {
        let length = text.chars().count() as f64;
        if let Some(least) = limit("minLength").filter(|least| length < *least) {
            wrong(format!("needs at least {least} characters"));
        }
        if let Some(most) = limit("maxLength").filter(|most| length > *most) {
            wrong(format!("may have at most {most} characters"));
        }
        if let Some(pattern) = map.get("pattern").and_then(Value::as_str) {
            if Regex::new(pattern).is_ok_and(|regex| !regex.is_match(text)) {
                wrong(format!("has to match the pattern {pattern}"));
            }
        }
        if let Some(format) = map.get("format").and_then(Value::as_str) {
            if !has_format(text, format) {
                wrong(format!("has to have the format {format}"));
            }
        }
    }
    if let Some(items) = value.as_array() {
        let length = items.len() as f64;
        if let Some(least) = limit("minItems").filter(|least| length < *least) {
            wrong(format!("needs at least {least} items"));
        }
        if let Some(most) = limit("maxItems").filter(|most| length > *most) {
            wrong(format!("may have at most {most} items"));
        }
        let is_twice = |(n, item): (usize, &Value)| items[..n].iter().any(|old| same(old, item));
        if map.get("uniqueItems") == Some(&json!(true)) && items.iter().enumerate().any(is_twice) {
            wrong("has the same item twice".into());
        }
    }
    if let Some(object) = value.as_object() {
        for name in map.get("required").and_then(Value::as_array).into_iter() {
            for name in name.iter().filter_map(Value::as_str) {
                if !object.contains_key(name) {
                    wrong(format!("needs {name:?}"));
                }
            }
        }
        let size = object.len() as f64;
        if let Some(least) = limit("minProperties").filter(|least| size < *least) {
            wrong(format!("needs at least {least} properties"));
        }
        if let Some(most) = limit("maxProperties").filter(|most| size > *most) {
            wrong(format!("may have at most {most} properties"));
        }
    }

    // The parts, each with a place of its own.
    if let Some(inner) = map.get("$ref").and_then(Value::as_str) {
        if let Some(inner) = find(root, inner) {
            look(root, inner, value, at, depth + 1, problems);
        }
    }
    if let Some(items) = value.as_array() {
        let first = map.get("prefixItems").and_then(Value::as_array);
        let first = first.map(Vec::as_slice).unwrap_or_default();
        for (n, item) in items.iter().enumerate() {
            if problems.len() > MAX_PROBLEMS {
                return;
            }
            if let Some(schema) = first.get(n).or(map.get("items")) {
                look(
                    root,
                    schema,
                    item,
                    &format!("{at}[{n}]"),
                    depth + 1,
                    problems,
                );
            }
        }
    }
    if let Some(object) = value.as_object() {
        let known = map.get("properties").and_then(Value::as_object);
        let patterns = map.get("patternProperties").and_then(Value::as_object);
        for (name, item) in object {
            if problems.len() > MAX_PROBLEMS {
                return;
            }
            let at = match at {
                "" => name.clone(),
                _ => format!("{at}.{name}"),
            };
            let mut is_known = false;
            if let Some(schema) = known.and_then(|known| known.get(name)) {
                is_known = true;
                look(root, schema, item, &at, depth + 1, problems);
            }
            for (pattern, schema) in patterns.into_iter().flatten() {
                if Regex::new(pattern).is_ok_and(|regex| regex.is_match(name)) {
                    is_known = true;
                    look(root, schema, item, &at, depth + 1, problems);
                }
            }
            if let Some(others) = map.get("additionalProperties").filter(|_| !is_known) {
                look(root, others, item, &at, depth + 1, problems);
            }
        }
    }
    let parts = |name: &str| map.get(name).and_then(Value::as_array);
    for part in parts("allOf").into_iter().flatten() {
        look(root, part, value, at, depth + 1, problems);
    }
    if let Some(options) = parts("anyOf") {
        if !options
            .iter()
            .any(|part| fits(root, part, value, depth + 1))
        {
            problems.push(none_fits(root, options, value, at, place, depth));
        }
    }
    if let Some(options) = parts("oneOf") {
        let fitting = options.iter();
        let fitting = fitting.filter(|part| fits(root, part, value, depth + 1));
        match fitting.count() {
            1 => {}
            0 => problems.push(none_fits(root, options, value, at, place, depth)),
            _ => problems.push(format!("{place} fits several shapes, but may only fit one")),
        }
    }
    if let Some(part) = map.get("not") {
        if fits(root, part, value, depth + 1) {
            problems.push(format!("{place} has a shape that is not allowed"));
        }
    }
    if let Some(condition) = map.get("if") {
        let branch = match fits(root, condition, value, depth + 1) {
            true => "then",
            false => "else",
        };
        if let Some(part) = map.get(branch) {
            look(root, part, value, at, depth + 1, problems);
        }
    }
}

/// Why a value fits none of these: what is missing for the one that it comes closest to.
fn none_fits(
    root: &Value,
    options: &[Value],
    value: &Value,
    at: &str,
    place: &str,
    depth: usize,
) -> String {
    let closest = options.iter().map(|part| {
        let mut problems = Vec::new();
        look(root, part, value, at, depth + 1, &mut problems);
        problems
    });
    let other_type = format!("{place} has to be of type");
    let is_other = |problems: &Vec<String>| problems.iter().any(|p| p.starts_with(&other_type));
    let closest = closest.min_by_key(|problems| (is_other(problems), problems.len()));
    let closest = closest.unwrap_or_default();
    format!(
        "{place} fits none of the {} allowed shapes ({})",
        options.len(),
        closest.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem(schema: Value, value: Value) -> String {
        check_schema(&schema).unwrap();
        check(&schema, &value).unwrap_err()
    }

    #[test]
    fn says_what_is_wrong_and_where() {
        let schema = json!({
            "type": "object",
            "properties": {
                "title": { "type": "string", "minLength": 3 },
                "files": { "type": "array", "items": { "$ref": "#/$defs/file" }, "maxItems": 2 },
                "kind": { "enum": ["bug", "feature"] },
            },
            "required": ["title", "files"],
            "additionalProperties": false,
            "$defs": { "file": {
                "type": "object",
                "properties": { "line": { "type": "integer", "minimum": 1 } },
                "required": ["line"],
            } },
        });
        check_schema(&schema).unwrap();
        let good = json!({ "title": "Fix", "files": [{ "line": 1.0 }], "kind": "bug" });
        check(&schema, &good).unwrap();
        let bad = json!({ "title": "ab", "files": [{ "line": 0 }, {}, 3], "kind": "x", "y": 1 });
        let said = check(&schema, &bad).unwrap_err();
        for expected in [
            "title needs at least 3 characters",
            "files may have at most 2 items",
            "files[0].line has to be at least 1",
            "files[1] needs \"line\"",
            "files[2] has to be of type object",
            "kind has to be one of \"bug\", \"feature\"",
            "y must not be there",
        ] {
            assert!(said.contains(expected), "{expected} is missing in:\n{said}");
        }
    }

    #[test]
    fn refuses_a_schema_that_never_ends() {
        let itself = json!({ "$ref": "#" });
        let mut endless = vec![itself.clone()];
        for name in ["anyOf", "oneOf", "allOf"] {
            endless.push(json!({ name: [itself] }));
        }
        for name in ["not", "if"] {
            endless.push(json!({ name: itself }));
        }
        endless.push(json!({
            "properties": { "a": { "$ref": "#/$defs/a" } },
            "$defs": { "a": { "$ref": "#/$defs/b" }, "b": { "anyOf": [{ "$ref": "#/$defs/a" }] } },
        }));
        for schema in endless {
            let why = check_schema(&schema).unwrap_err();
            assert!(why.contains("refers to itself"), "{schema}: {why}");
        }

        // This one ends, but only after a very long time.
        let mut defs = json!({ "d20": { "type": "string" } });
        for n in 0..20 {
            let next = json!({ "$ref": format!("#/$defs/d{}", n + 1) });
            defs[format!("d{n}")] = json!({ "anyOf": [next, next] });
        }
        let why = check_schema(&json!({ "$ref": "#/$defs/d0", "$defs": defs })).unwrap_err();
        assert!(why.contains("too complicated"), "{why}");

        // A tree refers to itself too, but each time for a smaller value.
        let tree = json!({
            "type": "object",
            "properties": {
                "left": { "anyOf": [{ "$ref": "#" }, { "type": "null" }] },
                "more": { "type": "array", "items": { "$ref": "#" } },
            },
            "required": ["left"],
        });
        check_schema(&tree).unwrap();
        check(
            &tree,
            &json!({ "left": { "left": null }, "more": [{ "left": null }] }),
        )
        .unwrap();
        assert!(check(&tree, &json!({ "left": { "left": 1 } })).is_err());
    }

    #[test]
    fn knows_choices_formats_and_conditions() {
        let choice =
            json!({ "anyOf": [{ "type": "string" }, { "type": "integer", "maximum": 5 }] });
        check(&choice, &json!(3)).unwrap();
        assert!(problem(choice, json!(9)).contains("at most 5"));
        let one = json!({ "oneOf": [{ "type": "number" }, { "type": "integer" }] });
        assert!(problem(one, json!(1)).contains("several"));
        let not = json!({ "not": { "type": "null" } });
        assert!(problem(not, json!(null)).contains("not allowed"));
        let when = json!({ "if": { "type": "string" }, "then": { "minLength": 2 } });
        check(&when, &json!(1)).unwrap();
        assert!(problem(when, json!("a")).contains("at least 2"));
        for (format, good, bad) in [
            ("email", "a@example.com", "a@b"),
            ("date", "2026-12-26", "26.12.2026"),
            ("date-time", "2026-12-26T10:00:00Z", "2026-12-26 10:00"),
            ("uri", "https://example.com/a", "example.com"),
        ] {
            let schema = json!({ "type": "string", "format": format });
            check(&schema, &json!(good)).unwrap();
            assert!(problem(schema, json!(bad)).contains(format));
        }
        let twice = json!({ "uniqueItems": true, "prefixItems": [{ "const": 1 }] });
        assert!(problem(twice.clone(), json!([1, 1.0])).contains("twice"));
        assert!(problem(twice, json!([2])).contains("has to be 1"));
        let null = json!({ "type": ["string", "null"], "pattern": "^a" });
        check(&null, &json!(null)).unwrap();
        assert!(problem(null, json!("b")).contains("^a"));
    }

    #[test]
    fn a_schema_can_be_wrong_too() {
        for bad in [
            json!("string"),
            json!({ "type": "text" }),
            json!({ "$ref": "#/$defs/missing" }),
            json!({ "$ref": "https://example.com/schema.json" }),
            json!({ "properties": { "a": { "pattern": "(" } } }),
            json!({ "properties": [] }),
        ] {
            assert!(check_schema(&bad).is_err(), "{bad}");
        }
        // One that goes round in circles is refused, and ends if it is used all the same.
        let circle = json!({ "$ref": "#" });
        assert!(check_schema(&circle).is_err());
        assert!(check(&circle, &json!(1))
            .unwrap_err()
            .contains("too deeply"));
        let tree = json!({
            "type": "object",
            "properties": { "next": { "$ref": "#" } },
            "additionalProperties": false,
        });
        check(&tree, &json!({ "next": { "next": {} } })).unwrap();
        assert!(problem(tree, json!({ "next": { "x": 1 } })).contains("next.x"));
    }
}
