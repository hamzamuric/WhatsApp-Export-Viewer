//! Chat search helpers: case- and accent-insensitive matching, like WhatsApp.
//!
//! Text is "folded" one char to one char (lower case, accents stripped), so
//! positions in the folded text map straight back to the original text.

use std::ops::Range;

/// Lower-cases `c` and strips common Latin diacritics (č → c, ž → z, é → e …).
pub fn fold(c: char) -> char {
    let c = c.to_lowercase().next().unwrap_or(c);
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'č' | 'ĉ' | 'ċ' => 'c',
        'ď' | 'đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' | 'ß' => 's',
        'ţ' | 'ť' | 'ț' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        other => other,
    }
}

/// Folded copy of `text` (same number of chars).
pub fn fold_str(text: &str) -> Vec<char> {
    text.chars().map(fold).collect()
}

/// The search term as typed: surrounding spaces ignored, then folded.
/// Empty means "no search".
pub fn needle(query: &str) -> Vec<char> {
    fold_str(query.trim())
}

fn find_from(hay: &[char], needle: &[char], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() || from > hay.len() - needle.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()] == *needle)
}

pub fn contains(hay: &[char], needle: &[char]) -> bool {
    find_from(hay, needle, 0).is_some()
}

/// Indices of the entries whose text contains the needle, oldest first.
pub fn find_matches(hays: &[Option<Vec<char>>], needle: &[char]) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }
    hays.iter()
        .enumerate()
        .filter(|(_, h)| h.as_deref().is_some_and(|h| contains(h, needle)))
        .map(|(i, _)| i)
        .collect()
}

/// Byte ranges of every (non-overlapping) occurrence of the needle in `text`.
pub fn ranges(text: &str, needle: &[char]) -> Vec<Range<usize>> {
    if needle.is_empty() {
        return Vec::new();
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let folded: Vec<char> = chars.iter().map(|&(_, c)| fold(c)).collect();

    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = find_from(&folded, needle, from) {
        let last = i + needle.len() - 1;
        let (start, (end, c)) = (chars[i].0, chars[last]);
        out.push(start..end + c.len_utf8());
        from = i + needle.len();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_case_and_accents() {
        assert_eq!(fold_str("Čaša ŽĐ é"), fold_str("casa zd e"));
        assert_eq!(needle("  Zdravo "), fold_str("zdravo"));
    }

    #[test]
    fn finds_matches() {
        let hays = vec![
            Some(fold_str("Dobar dan")),
            None,
            Some(fold_str("kako ste, DOBRO?")),
            Some(fold_str("ništa")),
        ];
        assert_eq!(find_matches(&hays, &needle("dobar")), vec![0]);
        assert_eq!(find_matches(&hays, &needle("DOB")), vec![0, 2]);
        assert_eq!(find_matches(&hays, &needle("nista")), vec![3]);
        assert!(find_matches(&hays, &needle("   ")).is_empty());
    }

    #[test]
    fn ranges_are_byte_offsets_of_the_original() {
        let text = "Čaša, čaša, CASA";
        let r = ranges(text, &needle("casa"));
        let found: Vec<&str> = r.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(found, vec!["Čaša", "čaša", "CASA"]);
    }

    #[test]
    fn ranges_do_not_overlap() {
        let r = ranges("aaaa", &needle("aa"));
        assert_eq!(r, vec![0..2, 2..4]);
    }

    #[test]
    fn no_match_and_empty_needle() {
        assert!(ranges("hello", &needle("xyz")).is_empty());
        assert!(ranges("hello", &needle("")).is_empty());
    }
}
