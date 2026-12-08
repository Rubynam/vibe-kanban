//! AD-10 Normalizer (Vietnamese + English, versioned). The same function runs
//! at ingest and at query time. Only terms (key + alias) leave this module.

use std::{collections::HashSet, ops::Range};

use rust_stemmers::{Algorithm, Stemmer};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use unicode_segmentation::UnicodeSegmentation;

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

/// A word that is not a stopword.
struct Token<'a> {
    /// Byte range in the lowered text.
    range: Range<usize>,
    surface: &'a str,
    key: String,
}

fn lower(text: &str) -> String {
    text.to_lowercase().nfc().collect()
}

/// The words of a text from [`lower`], in order; `None` stands for a stopword.
fn tokens(lowered: &str) -> impl Iterator<Item = Option<Token<'_>>> {
    let stemmer = Stemmer::create(Algorithm::English);
    lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(move |surface| {
            let folded = fold(surface);
            if is_stopword(&folded) {
                return None;
            }
            // A token with any non-ASCII char counts as Vietnamese: folded only.
            let key = if surface.is_ascii() {
                stemmer.stem(&folded).into_owned()
            } else {
                folded
            };
            let start = surface.as_ptr() as usize - lowered.as_ptr() as usize;
            Some(Token {
                range: start..start + surface.len(),
                surface,
                key,
            })
        })
}

fn bigram_key(first: &str, second: &str) -> String {
    format!("{first} {second}")
}

/// Turns text into terms: unigrams plus bigrams of adjacent non-stopword
/// tokens, in occurrence order, duplicates kept.
pub fn normalize(text: &str) -> Vec<Term> {
    let lowered = lower(text);
    let mut terms = Vec::new();
    let mut prev: Option<Token> = None;
    for token in tokens(&lowered) {
        if let Some(token) = &token {
            if let Some(prev) = &prev {
                terms.push(Term {
                    key: bigram_key(&prev.key, &token.key),
                    alias: format!("{} {}", prev.surface, token.surface),
                    kind: TermKind::Bigram,
                });
            }
            terms.push(Term {
                key: token.key.clone(),
                alias: token.surface.to_string(),
                kind: TermKind::Unigram,
            });
        }
        prev = token;
    }
    terms
}

/// The byte ranges of `text` whose words [`normalize`] turns into one of
/// `keys`, by start.
pub fn key_ranges(text: &str, keys: &HashSet<&str>) -> Vec<Range<usize>> {
    let lowered = lower(text);
    // Where each grapheme ends, in the lowered text and in the original.
    // Lowering and NFC change lengths only within a grapheme.
    let mut lowered_end = 0;
    let ends: Vec<(usize, usize)> = text
        .grapheme_indices(true)
        .map(|(at, grapheme)| {
            lowered_end += lower(grapheme).len();
            (lowered_end, at + grapheme.len())
        })
        .collect();
    let original = |range: &Range<usize>| {
        let first = ends.partition_point(|(end, _)| *end <= range.start);
        let last = ends.partition_point(|(end, _)| *end < range.end);
        let start = first.checked_sub(1).map_or(0, |i| ends[i].1);
        start..ends.get(last).map_or(text.len(), |(_, end)| *end)
    };

    let mut ranges = Vec::new();
    let mut prev: Option<Token> = None;
    for token in tokens(&lowered) {
        if let Some(token) = &token {
            if let Some(prev) = &prev
                && keys.contains(bigram_key(&prev.key, &token.key).as_str())
            {
                ranges.push(original(&(prev.range.start..token.range.end)));
            }
            if keys.contains(token.key.as_str()) {
                ranges.push(original(&token.range));
            }
        }
        prev = token;
    }
    ranges.sort_by_key(|r| (r.start, r.end));
    ranges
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

    fn found<'a>(text: &'a str, query: &str) -> Vec<&'a str> {
        let keys = query_keys(query);
        let keys = keys.iter().map(String::as_str).collect();
        let ranges = key_ranges(text, &keys);
        ranges.into_iter().map(|r| &text[r]).collect()
    }

    #[test]
    fn key_ranges_point_into_the_original_text() {
        assert_eq!(found("Đã SỬA lỗi; sửa xong", "sua"), ["SỬA", "sửa"]);
        assert_eq!(found("We were Searching it", "search"), ["Searching"]);
        assert_eq!(
            found("the OAuth callback", "oauth callback"),
            ["OAuth", "OAuth callback", "callback"]
        );
        assert!(found("callback for OAuth", "login").is_empty());
        assert!(found("", "login").is_empty());
    }

    #[test]
    fn key_ranges_survive_length_changes() {
        // NFD shrinks under NFC, and `İ` grows when lowered.
        let nfd: String = "lỗi ".repeat(3).nfd().collect();
        let text = format!("{nfd}İİİ 👨‍👩‍👧 ΟΔΟΣ nhập");
        assert_eq!(found(&text, "nhap"), ["nhập"]);
        assert_eq!(found(&text, "ΟΔΟΣ"), ["ΟΔΟΣ"]);
        let word: String = "lỗi".nfd().collect();
        assert_eq!(found(&text, "loi"), [word.as_str(); 3]);
    }

    #[test]
    fn version_is_one() {
        assert_eq!(NORMALIZER_VERSION, 1);
    }
}
