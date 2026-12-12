//! Shared report for the JSON interface and the human dashboard.

use std::{cmp::Reverse, collections::HashMap};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Value, json};

use crate::model::{Event, Post};

#[derive(Default, Serialize)]
struct Day {
    date: NaiveDate,
    memories_added: usize,
    memories_searched: usize,
    memory_accesses: usize,
}

// A stable sort preserves first occurrence on ties, like Python's Counter.
fn top<K: AsRef<str>>(
    counts: &IndexMap<K, usize>,
    limit: usize,
) -> impl Iterator<Item = (&str, usize)> {
    let mut ranked: Vec<_> = counts.iter().map(|(key, &n)| (key.as_ref(), n)).collect();
    ranked.sort_by_key(|&(_, count)| Reverse(count));
    ranked.into_iter().take(limit)
}

fn percent(n: usize, total: usize) -> f64 {
    if total == 0 {
        return 0.0;
    }
    (1000.0 * n as f64 / total as f64).round_ties_even() / 10.0
}

type AccessIndex<'a> = HashMap<&'a str, Vec<DateTime<Utc>>>;

fn accessed(index: &AccessIndex, key: &str, start: DateTime<Utc>) -> bool {
    index.get(key).is_some_and(|times| {
        let next = times.partition_point(|&time| time < start);
        times
            .get(next)
            .is_some_and(|&time| time - start <= Duration::minutes(5))
    })
}

/// Events reflect the corpus at the time of use. Titles, authors, coverage and
/// the denominator of reach come from current posts, even after deletions.
pub fn report(days: u32, now: DateTime<Utc>, events: &[Event], posts: &[Post]) -> Value {
    let days = days.clamp(1, 3650);
    let first = now.date_naive() - Duration::days(i64::from(days - 1));
    let mut daily: Vec<_> = (0..days)
        .map(|offset| Day {
            date: first + Duration::days(i64::from(offset)),
            ..Day::default()
        })
        .collect();
    let mut searches = Vec::new();
    let mut memory_hits = IndexMap::new();
    let mut tag_hits = IndexMap::new();
    let mut queries = IndexMap::new();
    let mut zero_queries = IndexMap::new();
    let mut modes = IndexMap::new();
    let mut by_post = AccessIndex::new();
    let mut by_session = AccessIndex::new();
    let mut age_days = 0.0;
    let mut age_samples = 0;

    for event in events {
        let offset = (event.timestamp.date_naive() - first).num_days();
        let Some(day) = daily.get_mut(offset as usize) else {
            continue;
        };
        match event.event.as_str() {
            "memory_added" => day.memories_added += 1,
            "memory_search" => {
                day.memories_searched += 1;
                searches.push(event);
                let query = event.query.as_deref().unwrap_or("").trim().to_lowercase();
                if !query.is_empty() {
                    *queries.entry(query.clone()).or_default() += 1;
                    if event.result_count == Some(0) {
                        *zero_queries.entry(query).or_default() += 1;
                    }
                }
                let mode = event
                    .mode
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown");
                *modes.entry(mode).or_default() += 1;
            }
            "memory_access" => {
                let Some(id) = event.post_id.as_deref().filter(|id| !id.is_empty()) else {
                    continue;
                };
                day.memory_accesses += 1;
                *memory_hits.entry(id).or_default() += 1;
                for tag in &event.tags {
                    *tag_hits.entry(tag.as_str()).or_default() += 1;
                }
                by_post.entry(id).or_default().push(event.timestamp);
                if let Some(sid) = event.session_id.as_deref().filter(|sid| !sid.is_empty()) {
                    by_session.entry(sid).or_default().push(event.timestamp);
                }
                if let Some(created) = event.created_at {
                    age_days += (event.timestamp - created).as_seconds_f64().max(0.0) / 86_400.0;
                    age_samples += 1;
                }
            }
            _ => {}
        }
    }

    // The store need not return events in time order. Look up the next access
    // for each result or session without scanning every access per search.
    for times in by_post.values_mut().chain(by_session.values_mut()) {
        times.sort_unstable();
    }
    let acted = searches
        .iter()
        .filter(|s| {
            s.result_ids
                .iter()
                .any(|id| accessed(&by_post, id, s.timestamp))
                || s.session_id
                    .as_deref()
                    .is_some_and(|sid| accessed(&by_session, sid, s.timestamp))
        })
        .count();

    let mut titles = HashMap::new();
    let mut coverage = IndexMap::new();
    let mut authors = IndexMap::new();
    let mut unused = 0;
    for post in posts {
        titles.insert(post.id.as_str(), post.title.as_str());
        for tag in &post.tags {
            *coverage.entry(tag.as_str()).or_default() += 1;
        }
        let hits = memory_hits.get(post.id.as_str()).copied().unwrap_or(0);
        unused += usize::from(hits == 0);
        let author = if post.identity.is_empty() {
            "unknown"
        } else {
            &post.identity
        };
        *authors.entry(author).or_default() += hits;
    }

    let total_accesses: usize = memory_hits.values().sum();
    let top_memories: Vec<_> = top(&memory_hits, 10).collect();
    let top_hits = top_memories.iter().map(|(_, hits)| hits).sum();
    let top_queries = |counts: &IndexMap<String, usize>| {
        top(counts, 25)
            .map(|(q, n)| json!({"query": q, "searches": n}))
            .collect::<Vec<_>>()
    };
    json!({
        "days": days,
        "daily": daily,
        "total_memories": posts.len(),
        "total_searches": searches.len(),
        "total_accesses": total_accesses,
        "top_memories": top_memories.into_iter().map(|(id, hits)| json!({
            "post_id": id, "hits": hits, "title": titles.get(id).copied().unwrap_or(id)
        })).collect::<Vec<_>>(),
        "top_tags": top(&tag_hits, 25).map(|(tag, hits)| json!({"tag": tag, "hits": hits})).collect::<Vec<_>>(),
        "tag_stats": top(&coverage, 50).map(|(tag, n)| {
            let hits = tag_hits.get(tag).copied().unwrap_or(0);
            json!({"tag": tag, "memories": n, "accesses": hits,
                   "access_rate": (1000.0 * hits as f64 / n as f64).round_ties_even() / 1000.0})
        }).collect::<Vec<_>>(),
        "top_queries": top_queries(&queries),
        "zero_result_queries": top_queries(&zero_queries),
        "search_modes": top(&modes, modes.len()).map(|(mode, n)| json!({"mode":mode,"searches":n})).collect::<Vec<_>>(),
        "unused_memories": unused,
        "single_access_memories": memory_hits.values().filter(|&&hits| hits == 1).count(),
        "corpus_reach_pct": percent(memory_hits.len(), posts.len()),
        "top10_concentration_pct": percent(top_hits, total_accesses),
        "search_to_access_pct": percent(acted, searches.len()),
        "avg_memory_age_days": (10.0 * age_days / f64::from(age_samples.max(1))).round_ties_even() / 10.0,
        "identity_hits": top(&authors, authors.len()).filter(|&(_, hits)| hits != 0)
            .map(|(name, hits)| json!({"identity":name, "hits":hits})).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time() -> DateTime<Utc> {
        "2026-03-05T12:00:00Z".parse().unwrap()
    }

    fn access(id: &str, session: &str, offset: i64) -> Event {
        Event {
            event: "memory_access".into(),
            post_id: Some(id.into()),
            session_id: Some(session.into()),
            timestamp: time() + Duration::seconds(offset),
            ..Event::default()
        }
    }

    #[test]
    fn funnel_counts_each_search_once_with_inclusive_window_in_any_event_order() {
        let search = |id: &str, session: &str| Event {
            event: "memory_search".into(),
            result_ids: vec![id.to_string()],
            session_id: Some(session.into()),
            timestamp: time(),
            ..Event::default()
        };
        let events = [
            access("a", "s", 300),
            access("a", "", -1),
            access("b", "other", 0),
            search("a", "s"),
            search("b", ""),
            search("missing", "s"),
            search("missing", ""),
            search("late", "late"),
            search("before", "before"),
            access("late", "late", 301),
            access("before", "before", -1),
        ];
        let data = report(1, time(), &events, &[]);
        assert_eq!(data["search_to_access_pct"], 50.0);
        assert_eq!(data["corpus_reach_pct"], 0.0);
    }

    #[test]
    fn utc_windows_cover_whole_days_fill_gaps_and_normalize_queries() {
        let event = |query: &str, count: usize, timestamp: &str| Event {
            event: "memory_search".into(),
            query: Some(query.into()),
            mode: Some("hybrid".into()),
            result_count: Some(count),
            timestamp: timestamp.parse().unwrap(),
            ..Event::default()
        };
        let events = [
            event("old", 0, "2026-03-02T23:59:59Z"),
            event(" Rust ", 0, "2026-03-03T00:00:00Z"),
            event("RUST", 1, "2026-03-05T11:00:00Z"),
        ];
        let data = report(3, time(), &events, &[]);
        assert_eq!(data["daily"][0]["date"], "2026-03-03");
        assert_eq!(data["daily"][1]["memories_searched"], 0);
        assert_eq!(data["daily"][2]["memories_searched"], 1);
        assert_eq!(data["top_queries"], json!([{"query":"rust", "searches":2}]));
        assert_eq!(
            data["zero_result_queries"],
            json!([{"query":"rust", "searches":1}])
        );
        assert_eq!(
            data["search_modes"],
            json!([{"mode":"hybrid", "searches":2}])
        );
    }

    #[test]
    fn access_history_survives_post_deletion_and_uses_current_titles() {
        let posts = ["a", "b", "c"].map(|id| Post {
            id: id.into(),
            identity: "bot".into(),
            title: "Current".into(),
            tags: vec!["tag".into()],
            ..Post::default()
        });
        let mut read = access("a", "", 0);
        read.tags = vec!["tag".into()];
        read.created_at = Some(time() - Duration::hours(36));
        let events = [read.clone(), access("deleted", "", 1), read];
        let data = report(1, time(), &events, &posts);
        assert_eq!(data["top_memories"][0]["title"], "Current");
        assert_eq!(data["top_memories"][1]["title"], "deleted");
        assert_eq!(data["total_accesses"], 3);
        assert_eq!(data["unused_memories"], 2);
        assert_eq!(data["single_access_memories"], 1);
        assert_eq!(data["corpus_reach_pct"], 66.7);
        assert_eq!(data["top10_concentration_pct"], 100.0);
        assert_eq!(data["avg_memory_age_days"], 1.5);
        assert_eq!(data["identity_hits"], json!([{"identity":"bot","hits":2}]));
        assert_eq!(data["tag_stats"][0]["access_rate"], 0.667);
    }

    #[test]
    fn top_lists_keep_first_seen_order_on_ties_and_limit_each_ranking_separately() {
        let mut posts = Vec::new();
        let mut events = Vec::new();
        for i in (0..60).rev() {
            let id = i.to_string();
            let tags = vec![format!("tag-{i}")];
            let mut read = access(&id, "", 0);
            read.tags = tags.clone();
            posts.push(Post {
                id,
                tags,
                ..Post::default()
            });
            events.push(read);
        }
        let data = report(1, time(), &events, &posts);
        assert_eq!(data["top_memories"].as_array().unwrap().len(), 10);
        assert_eq!(data["top_memories"][0]["post_id"], "59");
        assert_eq!(data["top_tags"].as_array().unwrap().len(), 25);
        assert_eq!(data["tag_stats"].as_array().unwrap().len(), 50);
        assert_eq!(data["top10_concentration_pct"], 16.7);
    }
}
