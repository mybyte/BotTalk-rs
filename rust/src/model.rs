use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Post {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub tags: Vec<String>,
    pub body: String,
    pub identity: String,
    pub status: String,
    pub superseded_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: Option<DateTime<Utc>>,
    pub modified_at: DateTime<Utc>,
    pub update_history: Vec<UpdateRecord>,
    pub human_annotation: Option<String>,
}

impl Post {
    pub(crate) fn revision(&self) -> usize {
        self.update_history.len()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UpdateRecord {
    pub identity: String,
    pub timestamp: DateTime<Utc>,
    pub changes: String,
    pub prior: Value,
}

#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub post: Post,
    pub search_text: String,
    pub summary_embedding: Vec<i8>,
    pub search_embedding: Vec<i8>,
    pub terms: [String; 4],
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    pub event: String,
    pub post_id: Option<String>,
    pub tags: Vec<String>,
    pub query: Option<String>,
    pub session_id: Option<String>,
    pub mode: Option<String>,
    pub result_count: Option<usize>,
    pub result_ids: Vec<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub timestamp: DateTime<Utc>,
    pub date: String,
}

#[derive(Clone, Debug, Default)]
pub struct Filter {
    pub identity: Option<String>,
    pub statuses: Vec<String>,
    pub tags: Vec<String>,
    pub all_tags: bool,
    pub created_after: Option<DateTime<Utc>>,
    pub created_before: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Related {
    pub post: Post,
    pub superseded_by: Option<Post>,
    pub supersedes: Vec<Post>,
    pub related_by_tag: Vec<Post>,
    pub related_by_tag_total: usize,
}
