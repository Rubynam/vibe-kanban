//! AD-10 Normalizer (Vietnamese + English, versioned). The same function runs
//! at ingest and at query time. Only terms (key + alias) leave this module.

use std::collections::HashSet;

use rust_stemmers::{Algorithm, Stemmer};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

/// Bump on any change that alters the keys produced for the same input.
pub const NORMALIZER_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TermKind {
    Unigram,
    Bigram,
}

/// `key` is the canonical (folded, stemmed for English) form; `alias` is the
/// NFC-lowercased surface form.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Term {
    pub key: String,
    pub alias: String,
    pub kind: TermKind,
}

/// English stopwords, stored folded (lowercase ASCII).
const ENGLISH_STOPWORDS: &[&str] = &[
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "all",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "could",
    "did",
    "do",
    "does",
    "doing",
    "down",
    "during",
    "each",
    "few",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "me",
    "more",
    "most",
    "my",
    "myself",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "on",
    "once",
    "only",
    "or",
    "other",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "same",
    "she",
    "should",
    "so",
    "some",
    "such",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "too",
    "under",
    "until",
    "up",
    "very",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "why",
    "will",
    "with",
    "would",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
];

/// Vietnamese stopwords, stored folded (diacritics removed, `đ` → `d`).
const VIETNAMESE_STOPWORDS: &[&str] = &[
    "bi", "boi", "cac", "cai", "can", "chi", "cho", "chua", "co", "con", "cua", "cung", "da",
    "dang", "day", "de", "deu", "do", "duoc", "gi", "hay", "hon", "khi", "khong", "la", "lai",
    "len", "ma", "minh", "moi", "mot", "nay", "neu", "nhung", "nhu", "noi", "nua", "o", "ra",
    "rang", "rat", "roi", "sau", "se", "tai", "theo", "thi", "toi", "trong", "tu", "va", "vao",
    "van", "ve", "vi", "voi",
];

/// Lowercase, strip diacritics and map `đ` → `d`. Used for keys and stopwords.
fn fold(token: &str) -> String {
    token
        .to_lowercase()
        .nfd()
        .filter(|c| !is_combining_mark(*c))
        .map(|c| if c == 'đ' { 'd' } else { c })
        .collect()
}

fn is_stopword(folded: &str) -> bool {
    ENGLISH_STOPWORDS.contains(&folded) || VIETNAMESE_STOPWORDS.contains(&folded)
}

/// Turns text into terms: unigrams plus bigrams of adjacent non-stopword
/// tokens, in occurrence order, duplicates kept.
pub fn normalize(text: &str) -> Vec<Term> {
    let stemmer = Stemmer::create(Algorithm::English);
    let lowered: String = text.to_lowercase().nfc().collect();
    let mut terms = Vec::new();
    let mut prev: Option<(String, &str)> = None;

    for surface in lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
    {
        let folded = fold(surface);
        if is_stopword(&folded) {
            prev = None;
            continue;
        }
        // A token with any non-ASCII char counts as Vietnamese: folded only.
        let key = if surface.is_ascii() {
            stemmer.stem(&folded).into_owned()
        } else {
            folded
        };
        if let Some((prev_key, prev_surface)) = &prev {
            terms.push(Term {
                key: format!("{prev_key} {key}"),
                alias: format!("{prev_surface} {surface}"),
                kind: TermKind::Bigram,
            });
        }
        terms.push(Term {
            key: key.clone(),
            alias: surface.to_string(),
            kind: TermKind::Unigram,
        });
        prev = Some((key, surface));
    }
    terms
}

/// Distinct keys of `normalize(text)`, in first-seen order.
pub fn query_keys(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut keys: Vec<String> = Vec::new();
    for term in normalize(text) {
        if seen.insert(term.key.clone()) {
            keys.push(term.key);
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(text: &str) -> Vec<String> {
        query_keys(text)
    }

    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }

    #[test]
    fn accents_fold_to_same_keys() {
        assert_eq!(keys("Tìm kiếm"), vec!["tim", "tim kiem", "kiem"]);
        assert_eq!(keys("tim kiem"), keys("Tìm kiếm"));
        assert_eq!(keys("TÌM KIẾM"), keys("tim kiem"));
    }

    #[test]
    fn accented_aliases_are_kept() {
        let terms = normalize("Tìm kiếm");
        let aliases: Vec<&str> = terms.iter().map(|t| t.alias.as_str()).collect();
        assert_eq!(aliases, vec!["tìm", "tìm kiếm", "kiếm"]);
        assert_eq!(
            terms.iter().map(|t| t.kind).collect::<Vec<_>>(),
            vec![TermKind::Unigram, TermKind::Bigram, TermKind::Unigram]
        );
    }

    #[test]
    fn d_stroke_maps_to_d() {
        let terms = normalize("Đường");
        assert_eq!(
            terms,
            vec![Term {
                key: "duong".into(),
                alias: "đường".into(),
                kind: TermKind::Unigram,
            }]
        );
        assert_eq!(keys("duong"), keys("Đường"));
    }

    #[test]
    fn english_is_stemmed() {
        assert_eq!(
            sorted(keys("searching indexes")),
            sorted(vec!["search".into(), "index".into(), "search index".into()])
        );
        let terms = normalize("searching indexes");
        let bigram = terms.iter().find(|t| t.kind == TermKind::Bigram).unwrap();
        assert_eq!(bigram.alias, "searching indexes");
    }

    #[test]
    fn stopwords_are_dropped() {
        let k = keys("the session của tôi");
        for stop in ["the", "của", "cua", "tôi", "toi"] {
            assert!(
                !k.iter().any(|key| key.split(' ').any(|w| w == stop)),
                "{stop} in {k:?}"
            );
        }
        assert_eq!(k, vec!["session"]);
    }

    #[test]
    fn stopwords_match_on_folded_form() {
        assert_eq!(keys("session của agent"), keys("session cua agent"));
        assert_eq!(keys("session cua agent"), vec!["session", "agent"]);
        assert_eq!(keys("ăn cơm"), keys("an com"));
        assert_eq!(keys("an com"), vec!["com"]);
    }

    #[test]
    fn stopword_breaks_bigram_adjacency() {
        let k = keys("search the index");
        assert!(!k.contains(&"search index".to_string()));
        assert_eq!(k, vec!["search", "index"]);
    }

    #[test]
    fn empty_and_punctuation_yield_nothing() {
        assert!(normalize("").is_empty());
        assert!(normalize("  ...!?,;  —  ").is_empty());
        assert!(query_keys("").is_empty());
    }

    #[test]
    fn nfd_input_matches_nfc_input() {
        let nfd: String = "Tìm kiếm Đường".nfd().collect();
        assert_eq!(normalize(&nfd), normalize("Tìm kiếm Đường"));
    }

    #[test]
    fn normalize_keeps_duplicates_query_keys_dedups() {
        let terms = normalize("index index");
        assert_eq!(terms.len(), 3);
        assert_eq!(keys("index index"), vec!["index", "index index"]);
    }

    #[test]
    fn version_is_one() {
        assert_eq!(NORMALIZER_VERSION, 1);
    }
}
