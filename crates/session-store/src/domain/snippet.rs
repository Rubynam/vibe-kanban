//! Short excerpts of stored text.

use std::ops::Range;

use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

/// Maximum snippet length in Unicode scalar values, ellipses included.
pub const SNIPPET_MAX: usize = 300;
/// How far before a match a search window may start, in scalar values.
pub const SNIPPET_LEAD: usize = 80;

const ELLIPSIS: char = '\u{2026}';

#[derive(Debug, Clone, Copy)]
pub enum SnippetPolicy<'a> {
    /// Start at the beginning of the text.
    Prefix,
    /// Start at most `lead` scalar values before the earliest match. `matches`
    /// are byte ranges into the text given to [`snippet`]. Without matches
    /// this is `Prefix`.
    Window {
        matches: &'a [Range<usize>],
        lead: usize,
    },
}

/// NFC, collapsed whitespace, at most [`SNIPPET_MAX`] scalar values, cut only
/// on grapheme boundaries. Text that already fits is returned whole, whatever
/// the policy. Returns `""` for blank text.
pub fn snippet(text: &str, policy: SnippetPolicy<'_>) -> String {
    let clean = clean(text);
    let total = clean.chars().count();
    if total <= SNIPPET_MAX {
        return clean;
    }

    let start = match policy {
        SnippetPolicy::Prefix => 0,
        SnippetPolicy::Window { matches, lead } => matches
            .iter()
            .map(|m| m.start)
            .min()
            .map_or(0, |at| window_start(&clean, clean_offset(text, at), lead)),
    };

    let mut out = String::new();
    let mut budget = SNIPPET_MAX;
    if start > 0 {
        out.push(ELLIPSIS);
        budget -= 1;
    }
    let rest = &clean[byte_index(&clean, start)..];
    if total - start <= budget {
        out.push_str(rest);
        return out;
    }
    budget -= 1; // the trailing ellipsis
    for grapheme in rest.graphemes(true) {
        let len = grapheme.chars().count();
        if len > budget {
            break;
        }
        budget -= len;
        out.push_str(grapheme);
    }
    out.push(ELLIPSIS);
    out
}

/// NFC with every whitespace run collapsed to one space, trimmed.
fn clean(text: &str) -> String {
    let mut out = collapse(text);
    out.truncate(out.trim_end().len());
    out
}

/// Like [`clean`], but keeps one trailing space.
fn collapse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.nfc() {
        if !c.is_whitespace() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out
}

/// Maps a byte offset in the original text to a scalar offset in its cleaned
/// form. Offsets past the end or inside a character are rounded down.
fn clean_offset(text: &str, byte: usize) -> usize {
    collapse(&text[..text.floor_char_boundary(byte)])
        .chars()
        .count()
}

/// The first grapheme boundary within `lead` scalars before `at`, or the last
/// boundary before that window when one huge grapheme covers it.
fn window_start(clean: &str, at: usize, lead: usize) -> usize {
    let target = at.saturating_sub(lead);
    let mut previous = 0;
    let mut offset = 0;
    for grapheme in clean.graphemes(true) {
        if offset >= target {
            return if offset <= at { offset } else { previous };
        }
        previous = offset;
        offset += grapheme.chars().count();
    }
    previous
}

fn byte_index(s: &str, scalar: usize) -> usize {
    s.char_indices().nth(scalar).map_or(s.len(), |(i, _)| i)
}

#[cfg(test)]
mod tests {
    use unicode_normalization::is_nfc;

    use super::*;

    fn prefix(text: &str) -> String {
        snippet(text, SnippetPolicy::Prefix)
    }

    fn window(text: &str, needle: &str) -> String {
        let start = text.find(needle).unwrap();
        let matched = start..start + needle.len();
        snippet(
            text,
            SnippetPolicy::Window {
                matches: std::slice::from_ref(&matched),
                lead: SNIPPET_LEAD,
            },
        )
    }

    fn assert_valid(s: &str) {
        assert!(s.chars().count() <= SNIPPET_MAX, "{}", s.chars().count());
        assert!(is_nfc(s));
    }

    /// CT-U-01
    #[test]
    fn length_boundary() {
        let exact = "a".repeat(300);
        assert_eq!(prefix(&exact), exact);
        assert_eq!(
            prefix(&"a".repeat(301)),
            format!("{}\u{2026}", "a".repeat(299))
        );
    }

    /// CT-U-01: NFD input is composed before it is counted.
    #[test]
    fn vietnamese_nfd_is_composed_and_never_split() {
        let word = "lỗi gọi lại ";
        let nfd: String = word.repeat(200).nfd().collect();
        let nfc: String = word.repeat(200).nfc().collect();
        let out = prefix(&nfd);
        assert_valid(&out);
        assert_eq!(out.chars().count(), 300);
        assert!(nfc.starts_with(out.strip_suffix('\u{2026}').unwrap()));

        // 300 composed scalars fit although the NFD form is much longer.
        let fits: String = "ỗ".repeat(300).nfd().collect();
        assert_eq!(prefix(&fits), "ỗ".repeat(300));
    }

    /// CT-U-01: marks with no composed form stay attached to their base.
    #[test]
    fn uncomposable_marks_stay_with_their_base() {
        let unit = "q\u{0303}\u{0301}";
        let out = prefix(&unit.repeat(150));
        assert_valid(&out);
        // 299 is not a multiple of 3: the last whole grapheme ends at 297.
        assert_eq!(out, format!("{}\u{2026}", unit.repeat(99)));
    }

    /// CT-U-01
    #[test]
    fn emoji_zwj_sequences_are_not_split() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        let out = prefix(&family.repeat(100));
        assert_valid(&out);
        assert_eq!(out, format!("{}\u{2026}", family.repeat(59)));
    }

    #[test]
    fn whitespace_is_collapsed_and_trimmed() {
        assert_eq!(prefix("  a\r\n\t b\u{00A0}\n c  "), "a b c");
        assert_eq!(prefix(" \n\t "), "");
        assert_eq!(prefix(""), "");
    }

    #[test]
    fn window_has_both_ellipses_and_the_lead() {
        let text = format!("{}NEEDLE{}", "x".repeat(500), "y".repeat(500));
        let out = window(&text, "NEEDLE");
        assert_valid(&out);
        assert_eq!(out.chars().count(), 300);
        assert!(out.starts_with(&format!("\u{2026}{}NEEDLE", "x".repeat(80))));
        assert!(out.ends_with("y\u{2026}"));
    }

    #[test]
    fn window_near_the_edges() {
        let early = format!("ab NEEDLE {}", "y".repeat(500));
        assert!(window(&early, "NEEDLE").starts_with("ab NEEDLE y"));

        let late = format!("{} NEEDLE end", "x".repeat(500));
        let out = window(&late, "NEEDLE");
        assert_eq!(out, format!("\u{2026}{} NEEDLE end", "x".repeat(79)));
    }

    #[test]
    fn window_uses_the_earliest_match_and_falls_back_to_prefix() {
        let text = format!("{}ONE{}TWO", "x".repeat(400), "y".repeat(400));
        let matches = [803..806, 400..403];
        let out = snippet(
            &text,
            SnippetPolicy::Window {
                matches: &matches,
                lead: 0,
            },
        );
        assert!(out.starts_with("\u{2026}ONEy"));

        let none = SnippetPolicy::Window {
            matches: &[],
            lead: 80,
        };
        assert_eq!(snippet(&text, none), prefix(&text));
    }

    #[test]
    fn window_offsets_survive_normalization_and_collapsing() {
        let nfd: String = "lỗi \n\n ".repeat(120).nfd().collect();
        let text = format!("{nfd}NEEDLE {}", "y".repeat(400));
        let out = window(&text, "NEEDLE");
        assert_valid(&out);
        assert_eq!(
            out.chars().skip(1).position(|c| c == 'N'),
            Some(SNIPPET_LEAD)
        );
    }

    #[test]
    fn bad_offsets_do_not_panic() {
        let text = "ỗ".repeat(400);
        for at in [1, 2, text.len() - 1, text.len(), usize::MAX] {
            let out = snippet(
                &text,
                SnippetPolicy::Window {
                    matches: &[Range { start: at, end: at }],
                    lead: 80,
                },
            );
            assert_valid(&out);
            assert!(!out.is_empty());
        }
        // One grapheme longer than the whole budget.
        let zalgo = format!("q{}", "\u{0303}".repeat(400));
        assert_eq!(prefix(&zalgo), "\u{2026}");
    }
}
