//! Idle lifespans, such as `2d`.

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;
const MIN: u64 = 15 * MINUTE;
const MAX: u64 = 365 * DAY;

pub const DEFAULT: u64 = 7 * DAY;

/// Parses a lifespan into seconds.
pub fn parse(text: &str) -> Result<u64, String> {
    let error = || {
        format!(
            "invalid lifespan {text:?}: use a whole number with m (minutes), h, d, w or mo \
             (30 days), from 15m to 365d"
        )
    };
    let split = text.find(|c: char| !c.is_ascii_digit()).ok_or_else(error)?;
    let (number, unit) = text.split_at(split);
    let number: u64 = number.parse().map_err(|_| error())?;
    let unit = match unit {
        "m" => MINUTE,
        "h" => HOUR,
        "d" => DAY,
        "w" => 7 * DAY,
        "mo" => 30 * DAY,
        _ => return Err(error()),
    };
    number
        .checked_mul(unit)
        .filter(|seconds| (MIN..=MAX).contains(seconds))
        .ok_or_else(error)
}

pub fn is_valid(seconds: u64) -> bool {
    (MIN..=MAX).contains(&seconds)
}

/// Formats seconds with at most two units, such as `1d 4h`.
pub fn format(seconds: u64) -> String {
    let units = [(DAY, "d"), (HOUR, "h"), (MINUTE, "m")];
    let Some(first) = units.iter().position(|(size, _)| seconds >= *size) else {
        return "0m".into();
    };
    let (size, unit) = units[first];
    let mut text = format!("{}{unit}", seconds / size);
    if let Some((next, next_unit)) = units.get(first + 1) {
        let rest = seconds % size / next;
        if rest > 0 {
            text.push_str(&format!(" {rest}{next_unit}"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_units_and_bounds() {
        for (text, seconds) in [
            ("15m", 900),
            ("3h", 10_800),
            ("2d", 172_800),
            ("1w", 604_800),
            ("2mo", 60 * DAY),
            ("365d", MAX),
        ] {
            assert_eq!(parse(text), Ok(seconds), "{text}");
        }
    }

    #[test]
    fn rejects_everything_else() {
        for text in [
            "",
            "5m",
            "14m",
            "0h",
            "366d",
            "2y",
            "forever",
            "2",
            "d",
            "-1d",
            "+1d",
            "1.5d",
            "1 d",
            "1D",
            "99999999999999999999d",
            "9999999999999999999w",
            "٣d",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn formats() {
        for (seconds, text) in [
            (0, "0m"),
            (59, "0m"),
            (900, "15m"),
            (DAY + 4 * HOUR, "1d 4h"),
            (2 * DAY, "2d"),
            (DAY + 60, "1d"),
        ] {
            assert_eq!(format(seconds), text);
        }
    }
}
