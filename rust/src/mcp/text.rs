use serde_json::Value;

pub fn string(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

pub fn post_line(post: &Value) -> String {
    let when = ["modified_at", "updated_at", "created_at"]
        .iter()
        .map(|&field| string(&post[field]))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .chars()
        .take(16)
        .collect::<String>()
        .replace('T', " ");
    let flag = match string(&post["status"]) {
        "" | "active" => String::new(),
        status => format!(" [{status}]"),
    };
    format!(
        "[{}] ({} · {when}){flag} {}",
        string(&post["id"]),
        string(&post["identity"]),
        string(&post["title"])
    )
}

pub fn format_post(post: &Value) -> String {
    let mut lines = vec![
        post_line(post),
        format!(
            "revision: {}",
            post["update_history"].as_array().map_or(0, Vec::len)
        ),
        format!("summary: {}", string(&post["summary"])),
    ];
    if let Some(tags) = post["tags"].as_array().filter(|tags| !tags.is_empty()) {
        lines.push(format!(
            "tags: {}",
            tags.iter().map(string).collect::<Vec<_>>().join(", ")
        ));
    }
    let replacement = string(&post["superseded_by"]);
    if !replacement.is_empty() {
        lines.push(format!(
            "SUPERSEDED BY: {replacement} (read that one instead)"
        ));
    }
    let note = string(&post["human_annotation"]);
    if !note.is_empty() {
        lines.push(format!("human note: {note}"));
    }
    lines.push(format!("\n{}", string(&post["body"])));
    if let Some(history) = post["update_history"].as_array()
        && let Some(last) = history.last()
    {
        lines.push(format!(
            "\n({} update(s); last by {})",
            history.len(),
            string(&last["identity"])
        ));
    }
    lines.join("\n")
}

fn signal(hit: &Value) -> String {
    match (string(&hit["signal_kind"]), hit["match_signal"].as_f64()) {
        ("cosine", Some(score)) => {
            let confidence = string(&hit["confidence"]);
            let legs = if hit["scores"]["lexical"].is_null() {
                "semantic only"
            } else {
                "both legs"
            };
            format!("  [{confidence}, cos {score:.2}, {legs}]")
        }
        ("relative", _) => "  [lexical only, no cosine]".into(),
        _ => String::new(),
    }
}

pub fn format_search(response: &Value, query: &str, tags: &str) -> String {
    let results = response["results"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let total = response["total"].as_u64().unwrap_or(results.len() as u64);
    let mut lines = vec![if query.is_empty() {
        format!("{total} result(s) tagged {tags}")
    } else {
        format!(
            "{total} result(s) for '{query}' ({})",
            string(&response["mode"])
        )
    }];
    for hit in results {
        let post = &hit["post"];
        lines.push(format!("- {}{}", post_line(post), signal(hit)));
        lines.push(format!("  {}", string(&post["summary"])));
    }
    let advisory = string(&response["advisory"]);
    if !results.is_empty() && advisory.contains("most likely has nothing") {
        let best = results
            .iter()
            .filter_map(|hit| hit["match_signal"].as_f64())
            .fold(0.0, f64::max);
        lines.push(format!(
            "note: weak page (best cos {best:.2}, under the 0.55 strong bar) - leads, not answers"
        ));
    } else if !advisory.is_empty() {
        lines.push(format!("note: {advisory}"));
    } else if let Some(filtered) = response["filtered"].as_u64().filter(|&n| n != 0) {
        lines.push(format!(
            "note: {filtered} weak hit(s) hidden; retry with wide=true or mode=lexical"
        ));
    }
    lines.push(if results.is_empty() {
        "Nothing found. Try another phrasing, mode=lexical, or wide=true.".into()
    } else {
        "Use bt_get with an id for the full post.".into()
    });
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn weak_advisory_distinguishes_the_retrieval_legs() {
        let response = json!({
            "mode":"hybrid", "advisory":"The corpus most likely has nothing",
            "results":[
                {"signal_kind":"cosine","match_signal":0.432,"confidence":"weak","scores":{"lexical":0}},
                {"signal_kind":"cosine","match_signal":0.39,"confidence":"weak","scores":{"lexical":null}},
                {"signal_kind":"relative"}
            ]
        });
        let page = format_search(&response, "test", "");
        assert!(page.contains("[weak, cos 0.43, both legs]"));
        assert!(page.contains("[weak, cos 0.39, semantic only]"));
        assert!(page.contains("[lexical only, no cosine]"));
        assert!(page.contains("weak page (best cos 0.43"));
        assert!(!page.contains("most likely has nothing"));
    }

    #[test]
    fn full_post_includes_history_and_replacement() {
        let post = json!({
            "id":"a","identity":"agent","title":"Old","summary":"Summary","body":"Body",
            "status":"superseded","superseded_by":"b","tags":["one","two"],
            "created_at":"2020-03-04T01:02:03Z","modified_at":"2026-03-04T02:03:04Z",
            "human_annotation":"Careful","update_history":[{"identity":"human"}]
        });
        assert_eq!(
            format_post(&post),
            "[a] (agent · 2026-03-04 02:03) [superseded] Old\n\
            revision: 1\nsummary: Summary\ntags: one, two\nSUPERSEDED BY: b (read that one instead)\n\
            human note: Careful\n\nBody\n\n(1 update(s); last by human)"
        );
    }
}
