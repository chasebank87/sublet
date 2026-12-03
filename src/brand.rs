//! Sublet's mark: an open doorway. Tenants move in, and they move out.
//!
//! The Unicode forms use only East Asian Width "Neutral" quadrant blocks, so
//! they stay one cell per character even where ambiguous width means two. That
//! rules out full and half blocks and common box lines, as well as emoji.

/// The open doorway, two cells wide.
pub const ICON: &str = "▛▜";

/// The open doorway for terminals without Unicode.
pub const ICON_ASCII: &str = "|^|";

/// The mark and name.
pub const LOGO: &str = "\
▛▜
▘▝  sublet";

/// The mark and name for terminals without Unicode.
pub const LOGO_ASCII: &str = "\
.--.
|  |
|  |  sublet";

/// One-line description.
pub const TAGLINE: &str = "Disposable storage for AI agents.";

/// Returns the one-line icon.
pub fn icon(unicode: bool) -> &'static str {
    if unicode { ICON } else { ICON_ASCII }
}

/// Returns the multi-line logo, without a trailing newline.
pub fn logo(unicode: bool) -> &'static str {
    if unicode { LOGO } else { LOGO_ASCII }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Neutral-width quadrant blocks, each exactly one cell. Anything else
    /// must be printable ASCII, so `chars().count()` is the display width.
    fn is_one_cell(c: char) -> bool {
        matches!(c, ' '..='~' | '\u{2596}'..='\u{259F}')
    }

    #[test]
    fn ascii_forms_are_printable_ascii() {
        for text in [ICON_ASCII, LOGO_ASCII, TAGLINE] {
            assert!(
                text.lines()
                    .all(|l| l.chars().all(|c| matches!(c, ' '..='~')))
            );
        }
    }

    #[test]
    fn unicode_forms_use_one_cell_characters() {
        for text in [ICON, LOGO] {
            assert!(!text.is_ascii());
            assert!(text.lines().all(|l| l.chars().all(is_one_cell)));
        }
    }

    #[test]
    fn single_line_text_fits() {
        assert_eq!(ICON.chars().count(), 2);
        assert!((1..=4).contains(&ICON_ASCII.len()));
        assert!((1..=50).contains(&TAGLINE.len()));
        for text in [ICON, ICON_ASCII, TAGLINE] {
            assert_eq!(text.lines().count(), 1);
            assert_eq!(text, text.trim());
        }
    }

    #[test]
    fn logos_fit_and_have_no_trailing_whitespace() {
        for text in [LOGO, LOGO_ASCII] {
            assert!((1..=5).contains(&text.split('\n').count()));
            for line in text.split('\n') {
                assert!((1..=40).contains(&line.chars().count()));
                assert_eq!(line, line.trim_end());
            }
        }
    }

    #[test]
    fn selectors_follow_the_flag() {
        assert_eq!(icon(true), ICON);
        assert_eq!(icon(false), ICON_ASCII);
        assert_eq!(logo(true), LOGO);
        assert_eq!(logo(false), LOGO_ASCII);
    }
}
