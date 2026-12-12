use crate::{
    AppError,
    model::Filter,
    search::{FLOOR, Search},
};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(transparent)]
pub(crate) struct Params(HashMap<String, String>);

fn invalid(name: &str, input: &str, kind: &str, message: &str, ctx: Value) -> AppError {
    let mut detail = json!({"type":kind,"loc":["query",name],"msg":message,"input":input});
    if !ctx.is_null() {
        detail["ctx"] = ctx;
    }
    AppError::validation(json!([detail]))
}

fn bound(name: &str, input: &str, lower: bool, value: usize) -> AppError {
    let (kind, word, key) = if lower {
        ("greater_than_equal", "greater", "ge")
    } else {
        ("less_than_equal", "less", "le")
    };
    invalid(
        name,
        input,
        kind,
        &format!("Input should be {word} than or equal to {value}"),
        json!({(key):value}),
    )
}

impl Params {
    pub(crate) fn from_pairs(pairs: &[(&str, String)]) -> Self {
        Self(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }
    pub fn int(
        &self,
        key: &str,
        default: usize,
        min: usize,
        max: usize,
    ) -> Result<usize, AppError> {
        let Some(input) = self.get(key) else {
            return Ok(default);
        };
        let trimmed = input.trim();
        let number = trimmed
            .split_once('.')
            .filter(|(_, part)| !part.is_empty() && part.bytes().all(|b| b == b'0'))
            .map_or(trimmed, |(whole, _)| whole);
        let value = number.parse::<i128>().map_err(|_| {
            invalid(
                key,
                input,
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
                Value::Null,
            )
        })?;
        if value < (min as i128) {
            return Err(bound(key, input, true, min));
        }
        if value > (max as i128) {
            return Err(bound(key, input, false, max));
        }
        Ok(value as usize)
    }
    fn choice<'a>(
        &'a self,
        key: &str,
        values: &'a [&'a str],
        default: &'a str,
    ) -> Result<&'a str, AppError> {
        let input = self.get(key).unwrap_or(default);
        if values.contains(&input) {
            return Ok(input);
        }
        let pattern = format!("^({})$", values.join("|"));
        Err(invalid(
            key,
            input,
            "string_pattern_mismatch",
            &format!("String should match pattern '{pattern}'"),
            json!({"pattern":pattern}),
        ))
    }
    fn date(&self, name: &str) -> Result<Option<DateTime<Utc>>, AppError> {
        let Some(input) = self.get(name) else {
            return Ok(None);
        };
        let time = input
            .parse::<DateTime<Utc>>()
            .ok()
            .or_else(|| {
                [
                    "%Y-%m-%dT%H:%M:%S%.f",
                    "%Y-%m-%d %H:%M:%S%.f",
                    "%Y-%m-%dT%H:%M",
                    "%Y-%m-%d %H:%M",
                ]
                .iter()
                .find_map(|fmt| {
                    NaiveDateTime::parse_from_str(input, fmt)
                        .ok()
                        .map(|n| n.and_utc())
                })
            })
            .or_else(|| {
                input
                    .parse::<NaiveDate>()
                    .ok()?
                    .and_hms_opt(0, 0, 0)
                    .map(|d| d.and_utc())
            });
        time.map(Some).ok_or_else(|| {
            AppError::validation(json!(format!(
                "Invalid '{name}': must be ISO-8601 (e.g. 2026-08-25T00:00:00Z)."
            )))
        })
    }
    pub fn page(&self) -> Result<(usize, usize), AppError> {
        Ok((
            self.int("skip", 0, 0, usize::MAX)?,
            self.int("limit", 20, 1, 100)?,
        ))
    }
    fn statuses(&self, relevance: bool) -> Result<Vec<String>, AppError> {
        let mut statuses = Vec::new();
        for token in self.get("status").unwrap_or_default().split(',') {
            let status = token.trim().to_ascii_lowercase();
            match status.as_str() {
                "" => continue,
                "all" => return Ok(vec![]),
                "active" | "superseded" | "deprecated" => statuses.push(status),
                _ => {
                    return Err(AppError::validation(json!(format!(
                        "Invalid status '{status}'. Valid: active, superseded, deprecated, all."
                    ))));
                }
            }
        }
        if statuses.is_empty() && !relevance {
            statuses.push("active".into());
        }
        Ok(statuses)
    }
    pub fn filter(&self, relevance: bool) -> Result<Filter, AppError> {
        let tags = self
            .get("tags")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        Ok(Filter {
            identity: self.get("identity").map(str::to_owned),
            tags,
            all_tags: self.choice("tag_mode", &["any", "all"], "any")? == "all",
            created_after: self.date("created_after")?,
            created_before: self.date("created_before")?,
            statuses: self.statuses(relevance)?,
        })
    }
    pub fn search(&self, session: Option<String>) -> Result<Search, AppError> {
        let query = self.get("q").map(str::to_string);
        if query.as_deref() == Some("") {
            return Err(invalid(
                "q",
                "",
                "string_too_short",
                "String should have at least 1 character",
                json!({"min_length":1}),
            ));
        }
        let mode = self
            .choice("mode", &["semantic", "lexical", "hybrid"], "hybrid")?
            .to_owned();
        let (skip, limit) = self.page()?;
        let mut floor = FLOOR;
        if let Some(input) = self.get("min_signal") {
            floor = input.trim().parse().map_err(|_| {
                invalid(
                    "min_signal",
                    input,
                    "float_parsing",
                    "Input should be a valid number, unable to parse string as a number",
                    Value::Null,
                )
            })?;
            if floor < 0. {
                return Err(bound("min_signal", input, true, 0));
            }
            if !floor.is_finite() || floor > 1. {
                return Err(bound("min_signal", input, false, 1));
            }
        }
        let filter = self.filter(query.is_some())?;
        if query.is_none() && filter.tags.is_empty() {
            return Err(AppError::validation(json!(
                "Either 'q' or 'tags' is required"
            )));
        }
        Ok(Search {
            query,
            mode,
            skip,
            limit,
            floor,
            session,
            filter,
        })
    }
}
