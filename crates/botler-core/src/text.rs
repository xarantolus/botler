//! Cutting text to a size without splitting a character: the one implementation of it.

/// The first `max` bytes of `s`, or fewer to end on a character boundary.
pub fn head_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let end = (0..=max).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0);
    &s[..end]
}

/// The first `max` characters of `s`.
pub fn head_chars(s: &str, max: usize) -> &str {
    s.char_indices().nth(max).map_or(s, |(i, _)| &s[..i])
}

/// `s` cut to `max` bytes in place; whether anything was cut.
pub fn truncate_bytes(s: &mut String, max: usize) -> bool {
    let end = head_bytes(s, max).len();
    let cut = end < s.len();
    s.truncate(end);
    cut
}

/// `s` in at most `max` characters, with "…" in place of what was cut.
pub fn ellipsize(s: &str, max: usize) -> String {
    let head = head_chars(s, max);
    if head.len() == s.len() { s.to_string() } else { format!("{head}…") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_never_split_a_character() {
        assert_eq!(head_bytes("aä", 2), "a");
        assert_eq!(head_bytes("aä", 3), "aä");
        assert_eq!(head_chars("ääb", 2), "ää");
        assert_eq!(head_chars("ä", 5), "ä");
        let mut s = String::from("äää");
        assert!(truncate_bytes(&mut s, 3));
        assert_eq!(s, "ä");
        assert!(!truncate_bytes(&mut s, 3));
        assert_eq!(ellipsize("abcdef", 3), "abc…");
        assert_eq!(ellipsize("abc", 3), "abc");
    }
}
