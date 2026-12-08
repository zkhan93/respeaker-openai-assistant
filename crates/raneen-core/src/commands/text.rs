//! Words in, words out: the normalisation every utterance and every phrase
//! goes through before anything is compared.
//!
//! **Both sides through the same function, always.** A phrase written in
//! the commands file and a sentence Whisper produced are only comparable
//! after identical treatment — "Switch to Linux." and "switch to linux"
//! must become the same tokens, and so must "let's" and "lets". A matcher
//! that normalised one side differently from the other would pass every
//! test written in lowercase and fail on the first real transcript.

/// Words that carry no command meaning and are dropped before matching.
///
/// Deliberately short. Every word here makes two sentences that differ only
/// by it the same command, which is the point for "please" and "the" and a
/// mistake for anything with meaning. Negations are **not** here and must
/// never be: "don't lock the screen" losing its "don't" would lock it.
pub const FILLER: &[&str] = &[
    "the", "a", "an", "my", "please", "ok", "okay", "hey", "um", "uh", "can", "could", "would",
    "you", "just", "only", "percent",
];

/// Words that may never be the one extra word a fuzzy match tolerates.
///
/// The fuzzy tier accepts a known phrase plus one inserted word, so "mute
/// it" means "mute". Without this list "never mute" and "don't lock my
/// screen" would mean the opposite of what was said.
pub const NEGATION: &[&str] = &[
    "not", "dont", "never", "no", "without", "except", "cancel", "stop", "wont", "cant",
];

/// Lowercased words, punctuation gone, apostrophes closed up.
///
/// `keep_braces` is for phrases from the commands file, where `{target}` is
/// a placeholder. **An utterance never keeps them**: Whisper does not emit
/// braces, but if one ever did, letting the speaker type a placeholder into
/// the shape would make "{target}" match anything.
pub fn tokens(text: &str, keep_braces: bool) -> Vec<String> {
    let mut cleaned = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\'' || c == '’' {
            // Closed up rather than split: "let's" is one word, and "let s"
            // would put a stray "s" into every shape that contains it.
            continue;
        }
        if c.is_alphanumeric() || (keep_braces && (c == '{' || c == '}')) {
            cleaned.extend(c.to_lowercase());
        } else {
            cleaned.push(' ');
        }
    }
    cleaned.split_whitespace().map(str::to_string).collect()
}

/// Whether a token is a placeholder such as `{target}`.
pub fn is_placeholder(token: &str) -> bool {
    token.len() > 2 && token.starts_with('{') && token.ends_with('}')
}

/// The slot a placeholder names: `{target}` → `target`.
pub fn placeholder_name(token: &str) -> &str {
    &token[1..token.len() - 1]
}

const UNITS: &[&str] = &[
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];
const TENS: &[&str] = &[
    "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];

/// A number at `tokens[at..]`, and how many tokens it used.
///
/// Digits or English words up to a hundred — "30", "thirty", "thirty
/// five", "a hundred" (the "a" is filler, so that arrives as "hundred").
/// Whisper writes either form depending on context, so both must land on
/// the same value or "volume to 30" and "volume to thirty" become two
/// different sentences.
pub fn number_at(tokens: &[String], at: usize) -> Option<(i64, usize)> {
    let first = tokens.get(at)?.as_str();
    if let Ok(value) = first.parse::<i64>() {
        return Some((value, 1));
    }
    if first == "hundred" {
        return Some((100, 1));
    }
    if let Some(unit) = UNITS.iter().position(|w| *w == first) {
        if unit == 1 && tokens.get(at + 1).map(String::as_str) == Some("hundred") {
            return Some((100, 2));
        }
        return Some((unit as i64, 1));
    }
    if let Some(tens) = TENS.iter().position(|w| !w.is_empty() && *w == first) {
        let base = tens as i64 * 10;
        if let Some(next) = tokens.get(at + 1) {
            if let Some(unit) = UNITS[1..10].iter().position(|w| *w == next.as_str()) {
                return Some((base + unit as i64 + 1, 2));
            }
        }
        return Some((base, 1));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Vec<String> {
        tokens(s, false)
    }

    #[test]
    fn punctuation_and_case_do_not_survive() {
        assert_eq!(t("Switch to Linux."), t("switch to linux"));
        assert_eq!(
            t("keyboard, mouse & screen"),
            ["keyboard", "mouse", "screen"]
        );
    }

    /// "let's" splitting into "let s" would plant a stray "s" in every shape.
    #[test]
    fn apostrophes_close_up() {
        assert_eq!(t("let's go"), ["lets", "go"]);
        assert_eq!(t("don’t lock it"), ["dont", "lock", "it"]);
    }

    #[test]
    fn only_phrases_keep_placeholders() {
        assert_eq!(
            tokens("switch to {target}", true),
            ["switch", "to", "{target}"]
        );
        assert_eq!(
            tokens("switch to {target}", false),
            ["switch", "to", "target"]
        );
    }

    #[test]
    fn numbers_in_words_and_digits_agree() {
        let n = |s: &str| number_at(&t(s), 0);
        assert_eq!(n("30"), Some((30, 1)));
        assert_eq!(n("thirty"), Some((30, 1)));
        assert_eq!(n("thirty five"), Some((35, 2)));
        assert_eq!(n("fifteen"), Some((15, 1)));
        assert_eq!(n("hundred"), Some((100, 1)));
        assert_eq!(n("one hundred"), Some((100, 2)));
        assert_eq!(n("linux"), None);
    }

    /// The fuzzy tier's safety rests on this list; a negation dropped as
    /// filler would invert a command instead of refusing it.
    #[test]
    fn no_negation_is_filler() {
        for word in NEGATION {
            assert!(
                !FILLER.contains(word),
                "{word} is both filler and a negation"
            );
        }
    }
}
