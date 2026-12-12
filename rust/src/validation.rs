//! Validate the JSON object before deserialization. In particular, keep the
//! distinction between a missing field and explicit null on partial updates.
use crate::AppError;
use anyhow::Result;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

const MAX_BODY: usize = 4096;

/// Check the final UTF-8 size, including separators added by an append.
pub(crate) fn check_body_size(body: &str) -> Result<(), String> {
    if body.len() > MAX_BODY {
        return Err(format!(
            "body is {} bytes; the limit is {MAX_BODY}",
            body.len()
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub enum Body {
    Create,
    Update,
    Dedupe,
    Annotation,
}

enum Presence {
    Required,
    Defaulted,
    Nullable,
}
use Presence::*;

struct Validator<'a> {
    raw: &'a Value,
    errors: Vec<Value>,
}

fn error(field: &str, input: &Value, kind: &str, message: impl AsRef<str>) -> Value {
    json!({ "type":kind, "loc":["body",field], "msg":message.as_ref(), "input":input })
}

fn value_error(field: &str, input: &Value, message: impl AsRef<str>) -> Value {
    let mut issue = error(
        field,
        input,
        "value_error",
        format!("Value error, {}", message.as_ref()),
    );
    issue["ctx"] = json!({"error": {}});
    issue
}

impl<'a> Validator<'a> {
    fn field(&mut self, key: &str, presence: Presence) -> Option<&'a Value> {
        match (self.raw.get(key), presence) {
            (None, Required) => {
                self.errors
                    .push(error(key, self.raw, "missing", "Field required"));
                None
            }
            (Some(Value::Null), Nullable) => None,
            (value, _) => value,
        }
    }

    fn string(&mut self, key: &str, presence: Presence, min: usize, max: usize) {
        let Some(input) = self.field(key, presence) else {
            return;
        };
        let issue = match input.as_str() {
            None => error(key, input, "string_type", "Input should be a valid string"),
            Some("") if min == 1 => {
                let mut issue = error(
                    key,
                    input,
                    "string_too_short",
                    "String should have at least 1 character",
                );
                issue["ctx"] = json!({"min_length":1});
                issue
            }
            Some(s) if s.chars().count() > max => {
                let mut issue = error(
                    key,
                    input,
                    "string_too_long",
                    format!("String should have at most {max} characters"),
                );
                issue["ctx"] = json!({"max_length":max});
                issue
            }
            Some(s) if key == "body" && check_body_size(s).is_err() => {
                value_error(key, input, "body exceeds 4 KB limit (UTF-8 encoded)")
            }
            Some(s) if key == "status" && !matches!(s, "active" | "superseded" | "deprecated") => {
                value_error(
                    key,
                    input,
                    "status must be one of active, superseded, deprecated",
                )
            }
            _ => return,
        };
        self.errors.push(issue);
    }

    fn tags(&mut self, creating: bool) {
        let Some(input) = self.field("tags", if creating { Defaulted } else { Nullable }) else {
            return;
        };
        let Some(tags) = input.as_array() else {
            self.errors.push(error(
                "tags",
                input,
                "list_type",
                "Input should be a valid list",
            ));
            return;
        };
        let before = self.errors.len();
        for (i, tag) in tags.iter().enumerate() {
            if !tag.is_string() {
                let mut issue = error("tags", tag, "string_type", "Input should be a valid string");
                issue["loc"] = json!(["body", "tags", i]);
                self.errors.push(issue);
            }
        }
        // The create-only list validator runs after all element types passed.
        if creating
            && before == self.errors.len()
            && let Some(long) = tags
                .iter()
                .filter_map(Value::as_str)
                .find(|tag| tag.chars().count() > 50)
        {
            let prefix: String = long.chars().take(20).collect();
            self.errors.push(value_error(
                "tags",
                input,
                format!("tag too long: '{prefix}...' (max 50 chars)"),
            ));
        }
    }
}

// Pydantic accepts integral floats, booleans and signed decimal strings with
// optional digit separators. Never round a fractional candidate limit.
fn limit(input: &Value) -> Result<usize, Value> {
    static INTEGER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[+-]?[0-9](?:_?[0-9])*(?:\.0+)?$").unwrap());
    let invalid = |kind, msg: &str| error("limit", input, kind, msg);
    let n = match input {
        Value::Bool(v) => f64::from(*v),
        Value::Number(number) => {
            let n = number.as_f64().expect("JSON numbers fit f64");
            if n.fract() != 0.0 {
                return Err(invalid(
                    "int_from_float",
                    "Input should be a valid integer, got a number with a fractional part",
                ));
            }
            n
        }
        Value::String(s) => {
            let s = s.trim();
            if !INTEGER.is_match(s) {
                return Err(invalid(
                    "int_parsing",
                    "Input should be a valid integer, unable to parse string as an integer",
                ));
            }
            s.replace('_', "")
                .parse::<f64>()
                .expect("validated decimal")
        }
        _ => return Err(invalid("int_type", "Input should be a valid integer")),
    };
    if n < 1.0 {
        let mut issue = invalid(
            "greater_than_equal",
            "Input should be greater than or equal to 1",
        );
        issue["ctx"] = json!({"ge":1});
        Err(issue)
    } else if n > 20.0 {
        let mut issue = invalid(
            "less_than_equal",
            "Input should be less than or equal to 20",
        );
        issue["ctx"] = json!({"le":20});
        Err(issue)
    } else {
        Ok(n as usize)
    }
}

pub fn dedupe_limit(raw: &Value) -> Result<usize> {
    match raw.get("limit").map(limit) {
        None => Ok(5),
        Some(Ok(n)) => Ok(n),
        Some(Err(issue)) => Err(AppError::validation(json!([issue])).into()),
    }
}

fn issues(kind: Body, raw: &Value) -> Vec<Value> {
    if raw.is_null() {
        return vec![json!({"type":"missing","loc":["body"],"msg":"Field required","input":null})];
    }
    if !raw.is_object() {
        return vec![json!({"type":"model_attributes_type","loc":["body"],
            "msg":"Input should be a valid dictionary or object to extract fields from","input":raw})];
    }
    let mut v = Validator {
        raw,
        errors: vec![],
    };
    // Error order follows declaration order in the four original request models.
    match kind {
        Body::Create => {
            v.string("title", Required, 1, 200);
            v.string("summary", Required, 1, 1000);
            v.tags(true);
            v.string("body", Required, 0, MAX_BODY);
            v.string("identity", Required, 1, 200);
            v.string("status", Defaulted, 0, usize::MAX);
            v.string("superseded_by", Nullable, 0, usize::MAX);
        }
        Body::Update => {
            v.string("identity", Required, 1, 200);
            v.string("title", Nullable, 0, 200);
            v.string("summary", Nullable, 0, 1000);
            v.tags(false);
            v.string("body", Nullable, 0, MAX_BODY);
            v.string("human_annotation", Nullable, 0, 4096);
            v.string("status", Nullable, 0, usize::MAX);
            v.string("superseded_by", Nullable, 0, usize::MAX);
        }
        Body::Dedupe => {
            v.string("summary", Required, 1, 1000);
            v.string("title", Nullable, 0, 200);
            v.string("body", Nullable, 0, MAX_BODY);
            v.tags(false);
            v.string("identity", Nullable, 0, 200);
            if let Some(Err(issue)) = raw.get("limit").map(limit) {
                v.errors.push(issue);
            }
        }
        Body::Annotation => v.string("annotation", Required, 0, 4096),
    }
    v.errors
}

pub fn validate(kind: Body, raw: &Value) -> Result<()> {
    let detail = issues(kind, raw);
    if detail.is_empty() {
        Ok(())
    } else {
        Err(AppError::validation(Value::Array(detail)).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_reports_multiple_errors_in_model_order() {
        let raw = json!({"summary":"","tags":[7,"ok",null],"body":false,"identity":"agent","status":"Active"});
        let errors = issues(Body::Create, &raw);
        assert_eq!(errors.len(), 6);
        assert_eq!(
            errors[0],
            json!({"type":"missing","loc":["body","title"],"msg":"Field required","input":raw})
        );
        assert_eq!(errors[1]["ctx"], json!({"min_length":1}));
        assert_eq!(errors[2]["loc"], json!(["body", "tags", 0]));
        assert_eq!(errors[3]["loc"], json!(["body", "tags", 2]));
        assert_eq!(errors[4]["type"], "string_type");
        assert_eq!(errors[5]["type"], "value_error");
    }

    #[test]
    fn partial_updates_and_creates_have_distinct_null_and_tag_rules() {
        let mut raw = json!({"identity":"agent","title":"","summary":"","body":null,
            "status":null,"superseded_by":null,"human_annotation":null,"tags":null});
        assert!(validate(Body::Update, &raw).is_ok());
        assert_eq!(issues(Body::Create, &raw).len(), 5);
        raw["tags"] = json!(["é".repeat(51)]);
        assert!(validate(Body::Update, &raw).is_ok());
        assert_eq!(issues(Body::Create, &raw)[2]["type"], "value_error");
        assert!(validate(Body::Annotation, &json!({"annotation":null})).is_err());
        assert!(validate(Body::Annotation, &json!({"annotation":""})).is_ok());
        assert!(validate(Body::Update, &json!({"title":"missing identity"})).is_err());
    }

    #[test]
    fn body_is_bytes_while_other_limits_count_characters() {
        let mut raw = json!({"title":"é".repeat(200),"summary":"🪶".repeat(1000),
            "identity":"a","body":"🪶".repeat(1024),"tags":["é".repeat(50)]});
        assert!(validate(Body::Create, &raw).is_ok());
        raw["body"] = json!("✓".repeat(1366));
        for kind in [Body::Create, Body::Update, Body::Dedupe] {
            assert_eq!(issues(kind, &raw)[0]["type"], "value_error");
        }
        raw["body"] = json!("x".repeat(4097));
        assert_eq!(issues(Body::Create, &raw)[0]["type"], "string_too_long");
        assert!(validate(Body::Annotation, &json!({"annotation":"✓".repeat(4096)})).is_ok());
    }

    #[test]
    fn dedupe_coercion_and_bounds_are_shared_with_the_handler() {
        assert_eq!(dedupe_limit(&json!({})).unwrap(), 5);
        for (raw, expected) in [
            (json!(1), 1),
            (json!(true), 1),
            (json!(20.0), 20),
            (json!(" +1_9.0 "), 19),
        ] {
            let data = json!({"summary":"s","limit":raw});
            assert!(validate(Body::Dedupe, &data).is_ok());
            assert_eq!(dedupe_limit(&data).unwrap(), expected);
        }
        for bad in [
            json!(false),
            json!("21"),
            json!(null),
            json!(0),
            json!(1.7),
            json!("3.2"),
        ] {
            let data = json!({"summary":"s","limit":bad});
            assert!(validate(Body::Dedupe, &data).is_err());
            assert!(dedupe_limit(&data).is_err());
        }
    }
}
