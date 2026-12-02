//! AD-9 chunking: a turn's `prompt` and `summary`, split by a char budget,
//! with stable UUIDv5 ids.

use uuid::Uuid;

/// Budget per chunk, in Unicode chars (not bytes).
pub const CHUNK_CHAR_BUDGET: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub id: Uuid,
    pub turn_id: Uuid,
    pub part: u32,
    pub text: String,
}

/// Chunk id = UUIDv5(namespace = `turn_id`, name = decimal `part`).
pub fn chunk_id(turn_id: Uuid, part: u32) -> Uuid {
    Uuid::new_v5(&turn_id, part.to_string().as_bytes())
}

/// Chunks one turn. Absent or blank parts are skipped; the rest are joined by
/// `"\n\n"` and split into parts `0..n` of at most [`CHUNK_CHAR_BUDGET`] chars.
pub fn chunk_turn(turn_id: Uuid, prompt: Option<&str>, summary: Option<&str>) -> Vec<Chunk> {
    let source = [prompt, summary]
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    split_budget(&source, CHUNK_CHAR_BUDGET)
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let part = i as u32;
            Chunk {
                id: chunk_id(turn_id, part),
                turn_id,
                part,
                text: text.to_string(),
            }
        })
        .collect()
}

/// Splits `text` into exact substrings of at most `budget` chars. Each cut is
/// after the last whitespace in the window, or a hard cut at the budget when
/// the window has none. Concatenating the parts restores `text`.
fn split_budget(text: &str, budget: usize) -> Vec<&str> {
    assert!(budget > 0, "budget must be positive");
    let mut parts = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let Some((limit, _)) = rest.char_indices().nth(budget) else {
            parts.push(rest);
            break;
        };
        let window = &rest[..limit];
        let cut = window
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(limit, |(i, c)| i + c.len_utf8());
        parts.push(&rest[..cut]);
        rest = &rest[cut..];
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn() -> Uuid {
        Uuid::from_u128(0x1234)
    }

    #[test]
    fn empty_turn_has_no_chunks() {
        assert!(chunk_turn(turn(), None, Some("  ")).is_empty());
        assert!(chunk_turn(turn(), None, None).is_empty());
        assert!(chunk_turn(turn(), Some(""), Some("\n\t")).is_empty());
    }

    #[test]
    fn prompt_and_summary_join_and_blank_skip() {
        let c = chunk_turn(turn(), Some("hello"), Some("world"));
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].text, "hello\n\nworld");
        assert_eq!(c[0].part, 0);
        assert_eq!(c[0].turn_id, turn());
        assert_eq!(c[0].id, chunk_id(turn(), 0));

        let c = chunk_turn(turn(), Some("  "), Some("only summary"));
        assert_eq!(c[0].text, "only summary");
        let c = chunk_turn(turn(), Some("only prompt"), None);
        assert_eq!(c[0].text, "only prompt");
    }

    #[test]
    fn long_turn_splits_into_three_parts() {
        let source = "x".repeat(2 * CHUNK_CHAR_BUDGET + 1);
        let chunks = chunk_turn(turn(), Some(&source), None);
        let parts: Vec<u32> = chunks.iter().map(|c| c.part).collect();
        assert_eq!(parts, vec![0, 1, 2]);
        let joined: String = chunks.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(joined, source);
        assert_eq!(chunks[2].text.chars().count(), 1);
    }

    #[test]
    fn long_turn_with_words_round_trips() {
        let prompt = "tìm kiếm phiên làm việc ".repeat(300);
        let summary = "searching session indexes ".repeat(200);
        let chunks = chunk_turn(turn(), Some(&prompt), Some(&summary));
        assert!(chunks.len() > 2);
        for c in &chunks {
            assert!(c.text.chars().count() <= CHUNK_CHAR_BUDGET);
        }
        let joined: String = chunks.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(joined, format!("{prompt}\n\n{summary}"));
    }

    #[test]
    fn budget_counts_chars_not_bytes() {
        let source = "ế".repeat(CHUNK_CHAR_BUDGET);
        assert!(source.len() > CHUNK_CHAR_BUDGET);
        let chunks = chunk_turn(turn(), Some(&source), None);
        assert_eq!(chunks.len(), 1);
    }

    #[test]
    fn cut_at_last_whitespace_in_window() {
        assert_eq!(split_budget("a b c", 4), vec!["a b ", "c"]);
        assert_eq!(split_budget("abcdef", 4), vec!["abcd", "ef"]);
        assert_eq!(split_budget("abcd", 4), vec!["abcd"]);
        assert!(split_budget("", 4).is_empty());
    }

    #[test]
    fn chunk_id_is_stable_uuid_v5() {
        assert_eq!(chunk_id(turn(), 7), chunk_id(turn(), 7));
        assert_eq!(chunk_id(turn(), 7), Uuid::new_v5(&turn(), b"7"));
        assert_ne!(chunk_id(turn(), 7), chunk_id(turn(), 8));
        assert_ne!(chunk_id(turn(), 7), chunk_id(Uuid::from_u128(9), 7));
        assert_eq!(chunk_id(turn(), 0).get_version_num(), 5);
    }
}
