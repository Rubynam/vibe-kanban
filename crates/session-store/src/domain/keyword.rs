//! Keyword mentions: what one text contributes to the lexical index.

use std::collections::HashMap;

use super::normalizer::normalize;

/// One canonical key as it occurs in one text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    pub key: String,
    /// Distinct surface forms, in first-seen order.
    pub aliases: Vec<String>,
    /// How often the key occurs.
    pub count: u32,
}

/// The distinct keys of `text`, in first-seen order. Equal texts give equal
/// mentions, so an index can undo what it added for a text.
pub fn mentions(text: &str) -> Vec<Mention> {
    let mut out: Vec<Mention> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for term in normalize(text) {
        if let Some(&i) = by_key.get(&term.key) {
            let mention = &mut out[i];
            mention.count += 1;
            if !mention.aliases.contains(&term.alias) {
                mention.aliases.push(term.alias);
            }
        } else {
            by_key.insert(term.key.clone(), out.len());
            out.push(Mention {
                key: term.key,
                aliases: vec![term.alias],
                count: 1,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_surface_forms_under_one_key() {
        let found = mentions("Tìm, tim; TÌM");
        let tim = found.iter().find(|m| m.key == "tim").unwrap();
        assert_eq!(tim.count, 3);
        assert_eq!(tim.aliases, ["tìm", "tim"]);
        assert_eq!(found.iter().filter(|m| m.key == "tim").count(), 1);
    }

    #[test]
    fn empty_text_has_no_mentions() {
        assert!(mentions(" … ").is_empty());
    }
}
