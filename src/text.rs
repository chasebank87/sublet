//! Terminal-safe text.

use std::env;

/// Whether the locale and settings allow Unicode output.
pub fn unicode() -> bool {
    if env::var_os("SUBLET_ASCII").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|name| env::var(name).ok().filter(|v| !v.is_empty()))
        .is_some_and(|v| {
            let v = v.to_ascii_lowercase();
            v.contains("utf-8") || v.contains("utf8")
        })
}

/// Replaces characters that could control or reorder terminal output.
pub fn clean(text: &str, unicode: bool) -> String {
    text.chars()
        .map(|c| match c {
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' => '?',
            // Invisible and direction marks.
            '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{feff}' => '?',
            '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}' => '?',
            c if c.is_control() || (!unicode && !c.is_ascii()) => '?',
            c => c,
        })
        .collect()
}

/// Quotes text for a shell command, unless it needs none.
pub fn shell(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+=:@%,".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        return text.into();
    }
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub fn bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 999.95 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_for_a_shell() {
        assert_eq!(
            shell("/Users/a/.sublet/leases/x"),
            "/Users/a/.sublet/leases/x"
        );
        assert_eq!(shell("/Volumes/Dev Boy/x"), "'/Volumes/Dev Boy/x'");
        assert_eq!(shell("it's"), "'it'\\''s'");
        assert_eq!(shell(""), "''");
    }

    #[test]
    fn removes_control_and_direction_characters() {
        assert_eq!(clean("a\x1b[31m\n\u{202e}é", true), "a?[31m??é");
        assert_eq!(clean("é\u{9b}", false), "??");
        assert_eq!(
            clean("a\u{61c}\u{ad}\u{180e}\u{fffa}\u{e0041}b", true),
            "a?????b"
        );
        assert_eq!(clean("東京 عربي 👍", true), "東京 عربي 👍");
    }

    #[test]
    fn formats_bytes() {
        for (n, text) in [
            (0, "0 B"),
            (999, "999 B"),
            (1_000, "1.0 KB"),
            (999_999, "1.0 MB"),
            (84_200_000_000, "84.2 GB"),
        ] {
            assert_eq!(bytes(n), text);
        }
    }
}
