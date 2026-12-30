//! Global chat search: regex or escaped literal, grouped by thread.

use regex::Regex;
use serde::{Deserialize, Serialize};

pub const PAGE_SIZE: usize = 20;

#[derive(Clone, Debug)]
pub struct SearchDoc {
    pub channel: String,
    pub thread: String,
    pub seq: u64,
    pub author: String,
    pub body: String,
    pub thought: String,
    pub created_at_ms: i64,
    pub visibility: String,
    pub embedding: Vec<f32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchHit {
    pub channel: String,
    pub thread: String,
    pub seq: u64,
    pub author: String,
    pub snippet: String,
    pub thought_hit: bool,
    pub body_matches: usize,
    pub thought_matches: usize,
    pub created_at_ms: i64,
    pub visibility: String,
    pub score: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchGroup {
    pub channel: String,
    pub thread: String,
    pub visibility: String,
    pub hits: Vec<SearchHit>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchPage {
    pub groups: Vec<SearchGroup>,
    pub page: usize,
    pub pages: usize,
    pub total: usize,
    pub query: String,
    pub regex: bool,
}

pub struct CompiledQuery {
    pub raw: String,
    pub regex: Regex,
    pub used_regex: bool,
}

pub fn escape_regex(text: &str) -> String {
    regex::escape(text)
}

/// Compile the prompt as a case-insensitive regex. Invalid patterns are
/// escaped and matched as literal text.
pub fn compile_query(query: &str) -> Result<CompiledQuery, String> {
    let raw = query.trim();
    if raw.is_empty() {
        return Err("search query is empty".into());
    }
    match Regex::new(&format!("(?i){raw}")) {
        Ok(regex) => Ok(CompiledQuery {
            raw: raw.to_string(),
            regex,
            used_regex: true,
        }),
        Err(_) => {
            let escaped = escape_regex(raw);
            let regex = Regex::new(&format!("(?i){escaped}"))
                .map_err(|err| format!("search pattern failed: {err}"))?;
            Ok(CompiledQuery {
                raw: raw.to_string(),
                regex,
                used_regex: false,
            })
        }
    }
}

pub fn count_matches(regex: &Regex, text: &str) -> usize {
    regex.find_iter(text).count()
}

pub fn snippet(text: &str, regex: &Regex) -> String {
    if let Some(found) = regex.find(text) {
        let start = found.start().saturating_sub(48);
        let end = (found.end() + 72).min(text.len());
        let mut cut = start;
        while cut < text.len() && !text.is_char_boundary(cut) {
            cut += 1;
        }
        let mut stop = end;
        while stop < text.len() && !text.is_char_boundary(stop) {
            stop += 1;
        }
        let slice = crate::text::between(text, cut, stop);
        let mut out = String::new();
        if cut > 0 {
            out.push('…');
        }
        out.push_str(slice);
        if stop < text.len() {
            out.push('…');
        }
        out
    } else {
        text.chars().take(140).collect()
    }
}

pub fn score_doc(doc: &SearchDoc, query: &CompiledQuery, query_emb: &[f32]) -> Option<SearchHit> {
    let body_matches = count_matches(&query.regex, &doc.body);
    let thought_matches = count_matches(&query.regex, &doc.thought);
    let dense = if !query_emb.is_empty()
        && !doc.embedding.is_empty()
        && doc.embedding.len() == query_emb.len()
    {
        crate::retrieve::cosine_sim(&doc.embedding, query_emb).max(0.0)
    } else {
        0.0
    };
    if body_matches == 0 && thought_matches == 0 && dense < 0.55 {
        return None;
    }
    let thought_hit = body_matches == 0;
    let source = if thought_hit && thought_matches > 0 {
        doc.thought.as_str()
    } else {
        doc.body.as_str()
    };
    let score = (body_matches as f32) * 1000.0
        + (thought_matches as f32) * 10.0
        + dense * 50.0
        + (doc.created_at_ms as f32) / 1.0e13;
    Some(SearchHit {
        channel: doc.channel.clone(),
        thread: doc.thread.clone(),
        seq: doc.seq,
        author: doc.author.clone(),
        snippet: snippet(source, &query.regex),
        thought_hit,
        body_matches,
        thought_matches,
        created_at_ms: doc.created_at_ms,
        visibility: doc.visibility.clone(),
        score,
    })
}

pub fn sort_hits(hits: &mut [SearchHit]) {
    hits.sort_by(|a, b| {
        b.body_matches
            .cmp(&a.body_matches)
            .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
            .then_with(|| a.thought_hit.cmp(&b.thought_hit))
            .then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
}

pub fn page_hits(hits: Vec<SearchHit>, page: usize, query: &CompiledQuery) -> SearchPage {
    page_hits_sized(hits, page, PAGE_SIZE, query)
}

pub fn page_hits_sized(
    hits: Vec<SearchHit>,
    page: usize,
    page_size: usize,
    query: &CompiledQuery,
) -> SearchPage {
    let total = hits.len();
    let page_size = page_size.max(1);
    let pages = total.div_ceil(page_size).max(1);
    let page = page.min(pages.saturating_sub(1));
    let start = page.saturating_mul(page_size);
    let slice: Vec<SearchHit> = hits.into_iter().skip(start).take(page_size).collect();
    let mut groups: Vec<SearchGroup> = Vec::new();
    for hit in slice {
        if let Some(group) = groups
            .iter_mut()
            .find(|group| group.channel == hit.channel && group.thread == hit.thread)
        {
            group.hits.push(hit);
        } else {
            groups.push(SearchGroup {
                channel: hit.channel.clone(),
                thread: hit.thread.clone(),
                visibility: hit.visibility.clone(),
                hits: vec![hit],
            });
        }
    }
    SearchPage {
        groups,
        page,
        pages,
        total,
        query: query.raw.clone(),
        regex: query.used_regex,
    }
}

pub fn channel_rank(visibility: &str, include_private: bool) -> Option<u8> {
    match visibility {
        "private" if include_private => Some(0),
        "private" => None,
        "shared" => Some(1),
        _ => Some(2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(body: &str, thought: &str, created: i64, seq: u64) -> SearchDoc {
        SearchDoc {
            channel: "general".into(),
            thread: "main".into(),
            seq,
            author: "user".into(),
            body: body.into(),
            thought: thought.into(),
            created_at_ms: created,
            visibility: "public".into(),
            embedding: Vec::new(),
        }
    }

    #[test]
    fn invalid_regex_is_escaped_and_matched_literally() {
        let query = compile_query("foo(").unwrap();
        assert!(!query.used_regex);
        assert_eq!(count_matches(&query.regex, "a foo( bar"), 1);
        assert_eq!(escape_regex("a+b"), "a\\+b");
    }

    #[test]
    fn body_matches_outrank_thoughts_and_newer_ties_win() {
        let query = compile_query("patch").unwrap();
        let mut hits = vec![
            score_doc(&doc("no", "patch notes", 30, 1), &query, &[]).unwrap(),
            score_doc(&doc("patch patch", "", 10, 2), &query, &[]).unwrap(),
            score_doc(&doc("one patch", "", 20, 3), &query, &[]).unwrap(),
        ];
        sort_hits(&mut hits);
        assert_eq!(hits.first().map(|hit| hit.seq), Some(2));
        assert_eq!(hits.get(1).map(|hit| hit.seq), Some(3));
        assert_eq!(hits.get(2).map(|hit| hit.seq), Some(1));
        assert!(hits.get(2).map(|hit| hit.thought_hit).unwrap_or(false));
    }

    #[test]
    fn pages_keep_twenty_hits_and_group_by_thread() {
        let query = compile_query("hit").unwrap();
        let hits: Vec<_> = (0..25)
            .map(|i| SearchHit {
                channel: if i < 3 { "a".into() } else { "b".into() },
                thread: "main".into(),
                seq: i,
                author: "user".into(),
                snippet: "hit".into(),
                thought_hit: false,
                body_matches: 1,
                thought_matches: 0,
                created_at_ms: i as i64,
                visibility: "public".into(),
                score: 1.0,
            })
            .collect();
        let page = page_hits(hits, 0, &query);
        assert_eq!(page.total, 25);
        assert_eq!(page.pages, 2);
        assert_eq!(page.groups.iter().map(|g| g.hits.len()).sum::<usize>(), 20);
        assert_eq!(
            page.groups.first().map(|group| group.channel.as_str()),
            Some("a")
        );
    }

    #[test]
    fn private_channels_are_skipped_unless_requested() {
        assert_eq!(channel_rank("private", false), None);
        assert_eq!(channel_rank("private", true), Some(0));
        assert_eq!(channel_rank("public", false), Some(2));
    }
}
