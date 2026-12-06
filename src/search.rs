//! The main window's search matching: fuzzy for plain text, regex
//! when the query asks for it.
//!
//! A query is matched against each file's name and each of its tag
//! names (the full tag path, so `school` also finds files under
//! `school/art`, the same reach the old backend query had). The
//! rules:
//!
//! - A query containing regex metacharacters is compiled as a
//!   case-insensitive regex (the `regex` crate) when it compiles.
//! - Anything else — and any regex that fails to compile — is
//!   matched fuzzily: a case-insensitive subsequence match scored
//!   with skim's matcher, best score first. A malformed pattern
//!   therefore degrades to fuzzy instead of erroring out.
//!
//! Pure functions over plain data so the semantics are unit-tested
//! without a display. The portal backend's boolean tag grammar is a
//! separate implementation and is not affected by this module.

use crate::sortutil::natural_cmp;
use fuzzy_matcher::skim::SkimMatcherV2;
use fuzzy_matcher::FuzzyMatcher;
use regex::RegexBuilder;

/// One searchable file: its path, its display name, and the names of
/// every tag attached to it.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchItem {
    pub path: String,
    pub name: String,
    pub tags: Vec<String>,
}

impl SearchItem {
    pub fn new(path: String, tags: Vec<String>) -> Self {
        let name = std::path::Path::new(&path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.clone());
        SearchItem { path, name, tags }
    }
}

/// True when the query uses any regex syntax. Deliberately the
/// standard metacharacter set: a user typing `report.pdf` gets a
/// regex whose `.` still matches the literal dot in practice, and a
/// user typing plain words never trips this.
pub fn has_regex_metachars(query: &str) -> bool {
    query.chars().any(|c| {
        matches!(
            c,
            '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
        )
    })
}

enum CompiledQuery {
    Fuzzy { matcher: SkimMatcherV2, pattern: String },
    Regex(regex::Regex),
}

/// Compile a user query. Regex when it has metacharacters AND
/// compiles; fuzzy otherwise (including broken regexes).
fn compile_query(query: &str) -> CompiledQuery {
    if has_regex_metachars(query) {
        if let Ok(re) = RegexBuilder::new(query).case_insensitive(true).build() {
            return CompiledQuery::Regex(re);
        }
    }
    CompiledQuery::Fuzzy {
        matcher: SkimMatcherV2::default(),
        // Lowercased once here; candidates are lowercased at match
        // time so the fuzzy path is case-insensitive regardless of
        // the matcher's smart-case behavior.
        pattern: query.to_lowercase(),
    }
}

impl CompiledQuery {
    fn is_regex(&self) -> bool {
        matches!(self, CompiledQuery::Regex(_))
    }

    /// Best match score over the item's name and tag names.
    /// `None` = no match. Regex matches all score 0 (they are
    /// ordered by name instead); fuzzy scores rank the results.
    fn score(&self, item: &SearchItem) -> Option<i64> {
        match self {
            CompiledQuery::Fuzzy { matcher, pattern } => {
                let mut best: Option<i64> = None;
                if let Some(s) = matcher.fuzzy_match(&item.name.to_lowercase(), pattern) {
                    best = Some(s);
                }
                for tag in &item.tags {
                    if let Some(s) = matcher.fuzzy_match(&tag.to_lowercase(), pattern) {
                        best = Some(best.map_or(s, |b| b.max(s)));
                    }
                }
                best
            }
            CompiledQuery::Regex(re) => {
                if re.is_match(&item.name) || item.tags.iter().any(|t| re.is_match(t)) {
                    Some(0)
                } else {
                    None
                }
            }
        }
    }
}

/// Run a search over the corpus and return matching paths, best
/// first: fuzzy hits by score (ties by natural name order), regex
/// hits in natural name order.
pub fn run_search(items: &[SearchItem], query: &str) -> Vec<String> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    let compiled = compile_query(query);
    let mut hits: Vec<(i64, &SearchItem)> = items
        .iter()
        .filter_map(|item| compiled.score(item).map(|s| (s, item)))
        .collect();
    if compiled.is_regex() {
        hits.sort_by(|a, b| {
            natural_cmp(&a.1.name, &b.1.name).then_with(|| a.1.path.cmp(&b.1.path))
        });
    } else {
        hits.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| natural_cmp(&a.1.name, &b.1.name))
                .then_with(|| a.1.path.cmp(&b.1.path))
        });
    }
    hits.into_iter().map(|(_, item)| item.path.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, tags: &[&str]) -> SearchItem {
        SearchItem::new(
            path.to_string(),
            tags.iter().map(|t| t.to_string()).collect(),
        )
    }

    fn corpus() -> Vec<SearchItem> {
        vec![
            item("/pics/Hawaii 2014.jpg", &["vacation", "photos"]),
            item("/pics/hw-notes.txt", &["school"]),
            item("/docs/Report final.PDF", &["work", "work/reports"]),
            item("/docs/notes.txt", &["school", "school/art"]),
            item("/pics/IMG_2041.jpg", &["photos"]),
        ]
    }

    #[test]
    fn metachar_detection() {
        assert!(!has_regex_metachars("hawaii"));
        assert!(!has_regex_metachars("school art 2014"));
        assert!(!has_regex_metachars("plain-words_only"));
        assert!(has_regex_metachars("report.pdf"));
        assert!(has_regex_metachars("c++"));
        assert!(has_regex_metachars("^img"));
        assert!(has_regex_metachars("a|b"));
        assert!(has_regex_metachars("file[1]"));
    }

    #[test]
    fn fuzzy_matches_subsequence_case_insensitively() {
        let items = corpus();
        // Subsequence of the file name, mixed case query.
        let hits = run_search(&items, "HW2014");
        assert_eq!(hits, vec!["/pics/Hawaii 2014.jpg".to_string()]);
        // Not a subsequence of anything.
        assert!(run_search(&items, "zzzz").is_empty());
        // Plain word matches the name directly.
        let hits = run_search(&items, "notes");
        assert!(hits.contains(&"/docs/notes.txt".to_string()));
        assert!(hits.contains(&"/pics/hw-notes.txt".to_string()));
    }

    #[test]
    fn fuzzy_matches_tag_names_with_hierarchy_reach() {
        let items = corpus();
        // "schart" is a subsequence of the tag path "school/art"
        // only — the file name does not contain it.
        let hits = run_search(&items, "schart");
        assert_eq!(hits, vec!["/docs/notes.txt".to_string()]);
        // A parent tag name finds files tagged below it, because
        // matching runs against the full tag path.
        let hits = run_search(&items, "work");
        assert_eq!(hits, vec!["/docs/Report final.PDF".to_string()]);
    }

    #[test]
    fn fuzzy_ranks_tight_matches_first() {
        let items = vec![
            item("/x/a-b-c.txt", &[]),
            item("/x/abc.txt", &[]),
            item("/x/zzzabc.txt", &[]),
        ];
        let hits = run_search(&items, "abc");
        assert_eq!(hits.len(), 3);
        // The consecutive match must outrank the scattered one.
        let pos = |p: &str| hits.iter().position(|h| h == p).unwrap();
        assert!(pos("/x/abc.txt") < pos("/x/a-b-c.txt"));
    }

    #[test]
    fn regex_queries_use_regex_semantics() {
        let items = corpus();
        // Anchored, case-insensitive, \d classes work.
        let hits = run_search(&items, r"^img_\d+\.jpg$");
        assert_eq!(hits, vec!["/pics/IMG_2041.jpg".to_string()]);
        // "." is a wildcard here, not a literal: "a.c" regex-matches
        // "abc", which a fuzzy subsequence match for "a.c" would
        // reject (no literal dot in the name).
        let items = vec![item("/x/abc.txt", &[]), item("/x/a.c.txt", &[])];
        let hits = run_search(&items, "a.c");
        assert!(hits.contains(&"/x/abc.txt".to_string()));
        assert!(hits.contains(&"/x/a.c.txt".to_string()));
        // Regex also matches tag names.
        let hits = run_search(&corpus(), r"^work/");
        assert_eq!(hits, vec!["/docs/Report final.PDF".to_string()]);
    }

    #[test]
    fn invalid_regex_falls_back_to_fuzzy() {
        // "file[" has a metacharacter but does not compile (unclosed
        // character class). It must degrade to fuzzy matching, not
        // an error and not an empty dead-end.
        let items = vec![
            item("/x/file[1].txt", &[]),
            item("/x/file1.txt", &[]),
        ];
        let hits = run_search(&items, "file[");
        assert_eq!(hits, vec!["/x/file[1].txt".to_string()]);
    }

    #[test]
    fn empty_query_matches_nothing() {
        assert!(run_search(&corpus(), "   ").is_empty());
    }

    #[test]
    fn item_name_is_the_file_name() {
        let it = item("/a/b/c.txt", &[]);
        assert_eq!(it.name, "c.txt");
    }
}
