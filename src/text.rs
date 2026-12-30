//! Makes text that looks the same be the same.

use unicode_normalization::UnicodeNormalization;

/// One spelling for each visible text. Burmese marks can be typed in more than one
/// order, and copied text can carry invisible characters.
pub fn clean(value: &str) -> String {
    let visible: String = value
        .nfc()
        .filter(|c| !matches!(c, '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}'))
        .collect();
    // Unicode leaves these two marks in either order, though they look the same.
    visible
        .trim()
        .replace("\u{1036}\u{102F}", "\u{102F}\u{1036}")
        .replace("\u{1036}\u{1030}", "\u{1030}\u{1036}")
}

/// Burmese digits as Latin ones, because scanners and labels mix both.
pub fn latin_digits(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '\u{1040}'..='\u{1049}' => char::from(b'0' + (c as u32 - 0x1040) as u8),
            other => other,
        })
        .collect()
}

pub fn code(value: &str) -> String {
    latin_digits(&clean(value))
}

/// What searches look through. Spaces are left out because Burmese is typed with
/// and without them.
pub fn search_text<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let joined: Vec<String> = parts.into_iter().map(|part| words(part).concat()).collect();
    joined.join("\n")
}

/// The pieces of a search. A match must contain every one of them.
pub fn words(value: &str) -> Vec<String> {
    code(value)
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// An SQL condition that `search_text` contains every word, and the words to bind.
/// The condition's placeholders start at `$1`.
pub fn contains_all(query: &str) -> (String, Vec<String>) {
    let mut words: Vec<String> = words(query).into_iter().take(8).collect();
    // Check the number in a name before a common word. Keep the same first
    // eight words and leave the order used to rank the results alone.
    words.sort_by_key(|word| !word.bytes().any(|b| b.is_ascii_digit()));
    words.dedup();
    let mut clause = String::from("true");
    for index in 1..=words.len() {
        clause += &format!(" AND STRPOS(search_text, ${index}) > 0");
    }
    (clause, words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_that_looks_the_same_is_the_same() {
        assert_eq!(clean("ခွင\u{1037}\u{103A}"), clean("ခွင\u{103A}\u{1037}"));
        assert_eq!(clean("က\u{1036}\u{102F}"), clean("က\u{102F}\u{1036}"));
        assert_eq!(clean(" K1\u{200B} "), "K1");
        assert_eq!(code("၈၈၅၀"), "8850");
        assert_eq!(search_text(["ကော်ဖီမစ် ထုပ်", "A 1"]), "ကော်ဖီမစ်ထုပ်\na1");
    }
}
