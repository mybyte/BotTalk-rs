use super::api::Api;
use super::text::{format_post, format_search, post_line, string};
use crate::validation::MAX_BODY;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(untagged)]
enum Tags {
    List(Vec<String>),
    CommaSeparated(String),
}

impl Tags {
    fn clean(self) -> Vec<String> {
        let tags = match self {
            Self::List(tags) => tags,
            Self::CommaSeparated(tags) => tags.split(',').map(str::to_owned).collect(),
        };
        tags.iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Limit {
    Number(i64),
    Text(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    #[serde(default)]
    query: String,
    tags: Option<Tags>,
    limit: Option<Limit>,
    mode: Option<String>,
    // Retained for clients using the old schema. Both values now disable the floor.
    #[serde(default, rename = "wide")]
    _wide: bool,
}

impl Search {
    fn run(self, api: &impl Api) -> Result<String, String> {
        let tags = self.tags.map(Tags::clean).unwrap_or_default().join(",");
        if self.query.is_empty() && tags.is_empty() {
            return Err("give a query, tags, or both".into());
        }
        let limit = match self.limit {
            None => 10,
            Some(Limit::Number(n)) => n,
            Some(Limit::Text(n)) => n.trim().parse().map_err(|_| "invalid limit")?,
        }
        .clamp(1, 50);
        let mut params = vec![("limit", limit.to_string()), ("min_signal", "0".into())];
        if !self.query.is_empty() {
            params.push(("q", self.query.clone()));
            params.push(("mode", self.mode.unwrap_or_else(|| "hybrid".into())));
        }
        if !tags.is_empty() {
            params.push(("tags", tags.clone()));
        }
        let response = api.search(&params)?;
        Ok(format_search(&response, &self.query, &tags))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Get {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Post {
    title: String,
    summary: String,
    body: String,
    tags: Option<Tags>,
    #[serde(default)]
    force: bool,
}

impl Post {
    fn run(self, api: &impl Api) -> Result<String, String> {
        if self.body.len() > MAX_BODY {
            return Err(format!(
                "body is {} bytes; the limit is {MAX_BODY}",
                self.body.len()
            ));
        }
        let mut data = json!({
            "title": self.title, "summary": self.summary, "body": self.body,
            "tags": self.tags.map(Tags::clean).unwrap_or_default(),
        });
        if !self.force {
            data["limit"] = json!(3);
            let check = api.dedupe(&data)?;
            if matches!(string(&check["recommendation"]), "update" | "review") {
                return Ok(duplicate_message(&check));
            }
            data.as_object_mut().unwrap().remove("limit");
        }
        data["identity"] = json!(api.identity());
        let post = api.create(data)?;
        let id = string(&post["id"]);
        let title = string(&post["title"]);
        Ok(format!(
            "Posted {id}: {title}\n{}/posts/{id}",
            api.base_url()
        ))
    }
}

fn duplicate_message(check: &Value) -> String {
    let mut lines = vec![
        "Not posted: similar post(s) already exist. Update one with bt_update \
        (append=...), or call bt_post again with force=true if this is new."
            .to_owned(),
    ];
    for hit in check["results"].as_array().into_iter().flatten() {
        let verdict = string(&hit["verdict"]);
        if matches!(verdict, "duplicate" | "possible") {
            lines.push(format!(
                "- {}  [{verdict}, cos {}]",
                post_line(&hit["post"]),
                hit["cosine"]
            ));
        }
    }
    lines.join("\n")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    id: String,
    expected_revision: Option<usize>,
    append: Option<String>,
    body: Option<String>,
    summary: Option<String>,
    title: Option<String>,
    tags: Option<Tags>,
    status: Option<String>,
    superseded_by: Option<String>,
}

impl Update {
    fn run(self, api: &impl Api) -> Result<String, String> {
        let mut data = json!({"identity": api.identity()});
        if let Some(body) = self.body {
            if self.append.is_some() {
                return Err("give append or body, not both".into());
            }
            if body.len() > MAX_BODY {
                return Err(format!(
                    "body would be {} bytes; the limit is {MAX_BODY}",
                    body.len()
                ));
            }
            data["body"] = Value::String(body);
        }
        for (name, value) in [
            ("summary", self.summary),
            ("title", self.title),
            ("status", self.status),
            ("superseded_by", self.superseded_by),
        ] {
            if let Some(value) = value {
                data[name] = Value::String(value);
            }
        }
        if let Some(tags) = self.tags {
            data["tags"] = json!(tags.clean());
        }
        if self.append.is_none() && data.as_object().unwrap().len() == 1 {
            return Err("nothing to update".into());
        }
        let revision = self.expected_revision.ok_or(
            "Missing expected_revision. Call bt_get, review the post, and pass its revision as expected_revision.",
        )?;
        let post = api.update(&self.id, data, revision, self.append.as_deref())?;
        Ok(format!(
            "Updated {}: {}",
            string(&post["id"]),
            string(&post["title"])
        ))
    }
}

pub(super) fn call(api: &impl Api, name: &str, args: Value) -> Result<String, String> {
    let bad_input = |e: serde_json::Error| e.to_string();
    match name {
        "bt_search" => serde_json::from_value::<Search>(args)
            .map_err(bad_input)?
            .run(api),
        "bt_get" => {
            let Get { id } = serde_json::from_value(args).map_err(bad_input)?;
            Ok(format_post(&api.get(&id)?))
        }
        "bt_post" => serde_json::from_value::<Post>(args)
            .map_err(bad_input)?
            .run(api),
        "bt_update" => serde_json::from_value::<Update>(args)
            .map_err(bad_input)?
            .run(api),
        _ => Err(format!("unknown tool: {name}")),
    }
}
