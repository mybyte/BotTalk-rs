use regex::Regex;
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

const ALIASES: &[(&str, &str)] = &[
    ("skills", "skill"),
    ("opensource", "open-source"),
    ("openai-proxy", "llmproxy"),
    ("llm-proxy", "llmproxy"),
    ("max-length", "max-length"),
    ("bot-talk", "bottalk"),
    ("llama-cpp", "llama.cpp"),
    ("game-dev", "gamedev"),
    ("bug-fix", "bugfix"),
    ("gotchas", "gotcha"),
    ("pengy-r", "pengyr"),
];

pub fn normalize(tag: &str) -> String {
    let mut out = String::new();
    for c in tag.trim().to_lowercase().chars() {
        let c = if c.is_ascii_alphanumeric() || c == '.' {
            c
        } else {
            '-'
        };
        if !matches!(c, '-' | '.') || !out.ends_with(c) {
            out.push(c);
        }
    }
    out.trim_matches(['-', '.']).chars().take(50).collect()
}

#[derive(Default)]
struct Usage {
    count: usize,
    titles: BTreeSet<String>,
}

#[derive(Default)]
pub struct Tags(BTreeMap<String, Usage>);

impl Tags {
    pub fn from_rows(
        rows: impl IntoIterator<Item = anyhow::Result<(String, Vec<String>)>>,
    ) -> anyhow::Result<Self> {
        let mut usage = BTreeMap::<_, Usage>::new();
        for row in rows {
            let (title, tags) = row?;
            for tag in tags {
                let entry = usage.entry(tag).or_default();
                entry.count += 1;
                // Lint shows the first six distinct titles of the union.
                // A seventh title from either tag can never make that cut.
                if !title.is_empty() {
                    entry.titles.insert(title.clone());
                    if entry.titles.len() > 6 {
                        entry.titles.pop_last();
                    }
                }
            }
        }
        Ok(Self(usage))
    }

    fn sorted(&self) -> Vec<(&str, usize)> {
        let mut counts = self
            .0
            .iter()
            .map(|(tag, v)| (tag.as_str(), v.count))
            .collect::<Vec<_>>();
        counts.sort_by_key(|(_, n)| Reverse(*n));
        counts
    }

    /// Write and all-of queries use canonical spellings. Any-of can also
    /// return an older spelling still present in the vocabulary.
    pub fn expand(&self, raw: &[String], any: bool) -> Vec<String> {
        let mut lookup: HashMap<_, _> = self
            .sorted()
            .into_iter()
            .map(|(tag, _)| (normalize(tag), tag))
            .collect();
        for &(alias, canonical) in ALIASES {
            lookup.insert(alias.to_owned(), canonical);
        }
        let mut result = Vec::new();
        let mut seen = BTreeSet::new();
        for tag in raw {
            let key = normalize(tag);
            if key.is_empty() && !any {
                continue;
            }
            let canon = lookup.get(&key).copied().unwrap_or(&key);
            if seen.insert(canon.to_owned()) {
                result.push(canon.to_owned());
            }
            if any && seen.insert(key.clone()) {
                result.push(key);
            }
        }
        result
    }

    pub fn cloud(&self, prefix: &str, min_count: usize, limit: usize) -> Value {
        let mut tags: Vec<_> = self
            .sorted()
            .into_iter()
            .filter(|(tag, n)| *n >= min_count && tag.starts_with(prefix))
            .map(|(tag, count)| json!({"tag":tag,"count":count}))
            .collect();
        let total = tags.len();
        tags.truncate(limit);
        json!({"tags":tags,"total":total,"min_count":min_count})
    }

    pub fn lint(&self) -> Value {
        static VALID: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[a-z0-9]+([.-][a-z0-9]+)*$").unwrap());
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        let mut violations = vec![];
        let mut singletons = vec![];
        let mut aliased = vec![];
        let mut names = vec![];
        for (tag, usage) in &self.0 {
            let count = usage.count;
            let key = normalize(tag);
            if let Some((_, canonical)) = ALIASES.iter().find(|(a, c)| *a == key && *c != tag) {
                aliased.push((Reverse(count), tag, canonical));
            }
            groups.entry(key).or_default().push(tag);
            if !VALID.is_match(tag) {
                violations.push(json!({"tag":tag,"count":count}));
            }
            if count == 1 {
                singletons.push(json!({"tag":tag,"count":count}));
            }
            if tag.len() >= 4 {
                names.push(tag);
            }
        }
        aliased.sort();
        let aliased:Vec<_>=aliased.iter().map(|(Reverse(count),tag,canonical)|json!({"tag":tag,"count":count,"canonical":canonical})).collect();
        let collisions:Vec<_>=groups.into_iter().filter(|(_,v)|v.len()>1)
            .map(|(n,v)|json!({"normalized":n,"variants":v,"count":v.iter().map(|t|self.0[*t].count).sum::<usize>()})).collect();
        names.sort_by_key(|t| t.len());
        let mut best = BTreeSet::new();
        for (i, &a) in names.iter().enumerate() {
            for &b in &names[i + 1..] {
                if b.len() - a.len() > 2 {
                    break;
                }
                if let Some(d) = distance(a.as_bytes(), b.as_bytes()) {
                    best.insert((
                        d,
                        Reverse(self.0[a].count.max(self.0[b].count)),
                        a.min(b),
                        a.max(b),
                    ));
                    if best.len() > 40 {
                        best.pop_last();
                    }
                }
            }
        }
        let pairs: Vec<_> = best
            .into_iter()
            .map(|(d, _, a, b)| {
                let titles = self.0[a].titles.union(&self.0[b].titles).take(6).collect::<Vec<_>>();
                json!({"a":a,"b":b,"a_count":self.0[a].count,"b_count":self.0[b].count,"distance":d,"posts":titles})
            })
            .collect();
        json!({"total_tags":self.0.len(),"normalized_collisions":collisions,"pattern_violations":violations,
        "aliased_tags":aliased,"near_duplicates":pairs,"single_use_tags":singletons})
    }
}

// Normalized tags are ASCII and at most 50 bytes. Only distances <= 2 matter.
fn distance(a: &[u8], b: &[u8]) -> Option<usize> {
    if a.len().abs_diff(b.len()) > 2 || b.len() > 50 {
        return None;
    }
    let mut prev = [3usize; 51];
    prev[..3].copy_from_slice(&[0, 1, 2]);
    for i in 1..=a.len() {
        let mut row = [3usize; 51];
        row[0] = i;
        let mut min = i;
        for j in i.saturating_sub(2).max(1)..=b.len().min(i + 2) {
            row[j] = (row[j - 1] + 1)
                .min(prev[j] + 1)
                .min(prev[j - 1] + usize::from(a[i - 1] != b[j - 1]));
            min = min.min(row[j]);
        }
        if min > 2 {
            return None;
        }
        prev = row;
    }
    (prev[b.len()] <= 2).then_some(prev[b.len()])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lint_keeps_exact_counts_and_sorted_distinct_titles() {
        let tags = Tags::from_rows((0..10).rev().map(|n| {
            Ok((
                format!("Note {n}"),
                vec!["station".into(), "stations".into()],
            ))
        }))
        .unwrap();
        let report = tags.lint();
        let pair = &report["near_duplicates"][0];
        assert_eq!(pair["a_count"], 10);
        assert_eq!(
            pair["posts"],
            json!(["Note 0", "Note 1", "Note 2", "Note 3", "Note 4", "Note 5"])
        );
    }
    #[test]
    fn live_alias_and_lengths() {
        let tags = Tags::from_rows([Ok(("a".into(), vec!["skills".into()]))]).unwrap();
        let raw = vec![
            "Skills".into(),
            "skill".into(),
            "Llama_CPP".into(),
            "v1..2".into(),
        ];
        assert_eq!(tags.expand(&raw, false), ["skill", "llama.cpp", "v1.2"]);
        assert_eq!(
            tags.expand(&raw, true),
            ["skill", "skills", "llama.cpp", "llama-cpp", "v1.2"]
        );
        assert_eq!(distance(b"alpha", b"alphabet"), None);
        assert_eq!(distance(b"alpha", b"alphaxs"), Some(2));
        assert_eq!(distance(b"alpha", b"alphp"), Some(1));
        assert_eq!(distance(b"alpha", b"alpha"), Some(0));
    }
}
