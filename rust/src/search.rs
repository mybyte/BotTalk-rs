use crate::{
    Database,
    embedding::QUERY_PREFIX,
    model::{Filter, Post},
    posts::terms,
    store::Snapshot,
    validation::{Body, dedupe_limit, validate},
};
use anyhow::{Result, ensure};
use indexmap::IndexMap;
use serde_json::{Value, json};

pub(crate) const FLOOR: f64 = 0.45;
const STRONG: f64 = 0.55;
const DUPLICATE: f64 = 0.70;

pub(crate) struct Search {
    pub query: Option<String>,
    pub mode: String,
    pub filter: Filter,
    pub skip: usize,
    pub limit: usize,
    pub floor: f64,
    pub session: Option<String>,
}

type Scores = Vec<(String, f64)>;

#[derive(Default, Debug)]
struct Hit {
    score: f64,
    semantic: Option<f64>,
    lexical: Option<f64>,
}

fn keywords(snapshot: &Snapshot<'_>, filter: &Filter, query: &str, k: usize) -> Result<Scores> {
    let query = terms(query);
    let mut scores = IndexMap::<String, f64>::new();
    for field in ["title", "summary", "tags", "body"] {
        let boost = if field == "title" { 1.5 } else { 1. };
        for (id, score) in snapshot.lexical(filter, field, &query, k)? {
            // TigerKitten uses Lucene's BM25, omitting the constant (k1 + 1).
            // Restore it for clients that display absolute lexical leg scores.
            let weighted = score * (1.2 + 1.) * boost;
            scores
                .entry(id)
                .and_modify(|v| *v = v.max(weighted))
                .or_insert(weighted);
        }
    }
    scores.sort_by(|_, a, _, b| b.total_cmp(a));
    Ok(scores.into_iter().collect())
}

// Stable ties follow insertion order. For hybrid this is semantic rank first,
// then lexical-only candidates, including the full union of all four fields.
fn rank(mode: &str, semantic: Scores, lexical: Scores, limit: usize) -> IndexMap<String, Hit> {
    let mut hits = IndexMap::<String, Hit>::new();
    for (is_semantic, scores) in [(true, semantic), (false, lexical)] {
        for (i, (id, score)) in scores.into_iter().enumerate() {
            let hit = hits.entry(id).or_default();
            if is_semantic {
                hit.semantic = Some(score);
            } else {
                hit.lexical = Some(score);
            }
            hit.score += if mode == "hybrid" {
                1.0 / (61 + i) as f64
            } else {
                score
            };
        }
    }
    hits.sort_by(|_, a, _, b| b.score.total_cmp(&a.score));
    hits.truncate(limit);
    hits
}

// Rust's decimal formatter, like Python round(x, digits), uses ties to even.
fn round(value: f64, digits: usize) -> f64 {
    format!("{value:.digits$}")
        .parse()
        .expect("formatted float")
}

fn response(input: &Search, posts: Vec<Post>, hits: IndexMap<String, Hit>, corpus: usize) -> Value {
    let max_lex = hits.values().filter_map(|h| h.lexical).fold(0., f64::max);
    let examined = hits.len();
    let mut best: Option<f64> = None;
    let mut results = Vec::new();
    for (post, hit) in posts.into_iter().zip(hits.into_values()) {
        let (signal, kind, confidence) = if let Some(cosine) = hit.semantic {
            let signal = cosine.clamp(0., 1.);
            if signal < input.floor {
                continue;
            }
            let rounded = round(signal, 4);
            best = Some(best.map_or(rounded, |prev| prev.max(rounded)));
            (
                Some(rounded),
                Some("cosine"),
                if signal >= STRONG { "strong" } else { "weak" },
            )
        } else if let Some(score) = hit.lexical
            && max_lex > 0.
        {
            (
                Some(round((score / max_lex).clamp(0., 1.), 4)),
                Some("relative"),
                "unscored",
            )
        } else {
            (None, None, "unscored")
        };
        let scores = match input.mode.as_str() {
            "semantic" => json!({"semantic":hit.semantic}),
            "lexical" => json!({"lexical":hit.lexical}),
            _ => json!({"semantic":hit.semantic,"lexical":hit.lexical}),
        };
        results.push(
            json!({"post":post,"rank":results.len()+1,"score":round(hit.score,5),"scores":scores,
                           "match_signal":signal,"signal_kind":kind,"confidence":confidence}),
        );
    }
    let surfaced = results.len();
    let confident = best.is_some_and(|s| s >= STRONG);
    let advisory=match best{
        _ if confident => None,
        _ if surfaced==0 => Some(format!("No post scored above the confidence floor ({:?}) — examined {examined} candidate(s) of a {corpus}-post corpus, surfaced 0. The corpus most likely has nothing on this topic — prefer saying so over guessing. Re-run with min_signal=0 to see the near misses.",input.floor)),
        None=>Some("Lexical matches only: BM25 has no absolute score, so these cannot be graded (match_signal is relative to the best hit in this result set). Verify them, or re-run with mode=semantic or hybrid to get a cosine.".to_string()),
        Some(s) if s>=FLOOR=>Some(format!("Best semantic match is cos {s:.2}, under the {STRONG} 'strong' bar. {FLOOR}-{STRONG} is the weak band, where real answers often land: treat these as leads and verify before building on them.")),
        Some(s)=>Some(format!("Best semantic match is cos {s:.2}, below the {FLOOR} floor: the corpus most likely has nothing on this topic. These are the closest posts, not answers.")),
    };
    json!({"results":results,"total":surfaced,"mode":input.mode,"query":input.query,
           "confident":confident,"filtered":examined-surfaced,"corpus":corpus,
           "examined":examined,"surfaced":surfaced,"advisory":advisory})
}

fn verdict(score: f64) -> (&'static str, &'static str) {
    if score >= DUPLICATE {
        ("duplicate", "update")
    } else if score >= STRONG {
        ("possible", "review")
    } else {
        ("distinct", "create")
    }
}

impl Database {
    pub fn lexical(&self, query: &str, limit: usize) -> Result<Vec<Post>> {
        let read = self.repo.snapshot();
        let scores = keywords(&read, &Filter::default(), query, limit)?;
        let ids: Vec<_> = scores.into_iter().take(limit).map(|h| h.0).collect();
        read.posts(&ids)
    }

    fn record_search(&self, input: &Search, posts: &[Post], total: usize) -> Result<()> {
        let mut event = self.event("memory_search", None, input.session.clone());
        event.mode = Some(if input.query.is_some() {
            input.mode.clone()
        } else {
            "tags".into()
        });
        event.tags = input.filter.tags.clone();
        event.query = input.query.clone();
        event.result_count = Some(total);
        event.result_ids = posts.iter().map(|p| p.id.clone()).collect();
        self.repo.record(&event)
    }

    pub(crate) fn search(&self, input: Search) -> Result<Value> {
        let Some(query) = &input.query else {
            let (posts, total) = self.page(&input.filter, input.skip, input.limit, false)?;
            self.record_search(&input, &posts, total)?;
            let results:Vec<_>=posts.into_iter().enumerate().map(|(i,post)|json!({
                "post":post,"rank":input.skip+i+1,"score":1.0,"scores":null,"match_signal":null,
                "signal_kind":null,"confidence":null
            })).collect();
            return Ok(
                json!({"results":results,"total":total,"mode":"tags","query":"",
                       "confident":true,"filtered":0,"corpus":0,"examined":0,"surfaced":0,"advisory":null}),
            );
        };
        let vector = if input.mode == "lexical" {
            None
        } else {
            Some(self.model.embed(&format!("{QUERY_PREFIX}{query}"))?)
        };
        let k = if input.mode == "hybrid" {
            input.limit * 3
        } else {
            input.limit
        };
        let read = self.repo.snapshot();
        let filter = Self::expand(&read, &input.filter)?;
        let semantic = match vector {
            Some(v) => read.semantic(&filter, &v, k)?,
            None => vec![],
        };
        let lexical = if input.mode == "semantic" {
            vec![]
        } else {
            keywords(&read, &filter, query, k)?
        };
        let hits = rank(&input.mode, semantic, lexical, input.limit);
        let posts = read.posts(&hits.keys().cloned().collect::<Vec<_>>())?;
        let corpus = read.count()?;
        drop(read);
        ensure!(hits.len() == posts.len(), "missing ranked post");
        self.record_search(&input, &posts, hits.len())?;
        Ok(response(&input, posts, hits, corpus))
    }

    pub(crate) fn dedupe(&self, raw: Value) -> Result<Value> {
        validate(Body::Dedupe, &raw)?;
        let limit = dedupe_limit(&raw)?;
        let mut query = format!("{QUERY_PREFIX}{}", raw["summary"].as_str().unwrap());
        if let Some(body) = raw["body"].as_str().filter(|s| !s.is_empty()) {
            query.push_str("\n\n");
            query.push_str(body);
        }
        let filter = Filter {
            identity: raw["identity"].as_str().map(str::to_owned),
            tags: serde_json::from_value::<Option<Vec<String>>>(raw["tags"].clone())?
                .unwrap_or_default(),
            ..Default::default()
        };
        let vector = self.model.embed(&query)?;
        let read = self.repo.snapshot();
        let scores = read.semantic(&Self::expand(&read, &filter)?, &vector, limit)?;
        let ids: Vec<_> = scores.iter().map(|(id, _)| id.clone()).collect();
        let posts = read.posts(&ids)?;
        ensure!(posts.len() == scores.len(), "missing dedupe post");
        let mut results = Vec::new();
        let mut recommendation = "create";
        let mut best = None;
        for (post, (id, score)) in posts.into_iter().zip(scores) {
            let (label, action) = verdict(score);
            if best.is_none() && action != "create" {
                recommendation = action;
                best = Some(id);
            }
            results.push(json!({"post":post,"cosine":round(score,4),"verdict":label,"likely_duplicate":label=="duplicate"}));
        }
        Ok(json!({"results":results,"recommendation":recommendation,"best_match":best}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raw_decisions_rounded_display() {
        assert_eq!(verdict(0.54996), ("distinct", "create"));
        assert_eq!(verdict(0.55), ("possible", "review"));
        assert_eq!(verdict(0.69999), ("possible", "review"));
        assert_eq!(verdict(0.7), ("duplicate", "update"));
        let hits = rank(
            "hybrid",
            vec![("a".into(), 0.54996), ("b".into(), 0.44999)],
            vec![("b".into(), 3.), ("c".into(), 2.)],
            3,
        );
        assert_eq!(hits.keys().collect::<Vec<_>>(), ["b", "a", "c"]);
        let input = Search {
            query: Some("test".into()),
            filter: Filter::default(),
            mode: "hybrid".into(),
            limit: 3,
            skip: 0,
            floor: FLOOR,
            session: None,
        };
        let page = response(&input, vec![Post::default(); 3], hits, 12);
        assert_eq!(page["results"][0]["confidence"], "weak");
        assert_eq!(page["results"][0]["match_signal"], 0.55);
        assert_eq!(page["confident"], true);
        assert_eq!(page["filtered"], 1);
        assert_eq!(page["results"][1]["confidence"], "unscored");
        assert_eq!(page["results"][1]["match_signal"], 0.6667);
    }

    #[test]
    fn fusion_ties_and_limit() {
        let hits = rank(
            "hybrid",
            vec![("b".into(), 0.8), ("a".into(), 0.7)],
            vec![("a".into(), 15.), ("b".into(), 13.)],
            1,
        );
        assert_eq!(hits["b"].score, 1. / 61. + 1. / 62.);
        assert_eq!(hits.len(), 1);
    }
}
