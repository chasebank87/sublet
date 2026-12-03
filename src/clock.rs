//! UTC dates.

/// Days from 1970-01-01 to a date, after 1969.
pub fn days(year: u64, month: u64, day: u64) -> u64 {
    // Counts years from March, so that leap days come last.
    let year = if month <= 2 { year - 1 } else { year };
    let month = (month + 9) % 12;
    let of_year = (153 * month + 2) / 5 + day - 1;
    let of_era = year % 400 * 365 + year % 400 / 4 - year % 400 / 100 + of_year;
    year / 400 * 146_097 + of_era - 719_468
}

/// Formats Unix seconds, such as `2026-12-03T05:40:29Z`.
pub fn format(seconds: u64) -> String {
    let (day, time) = (seconds / 86_400 + 719_468, seconds % 86_400);
    let of_era = day % 146_097;
    let of_400 = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * of_400 + of_400 / 4 - of_400 / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day_of_month = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = day / 146_097 * 400 + of_400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day_of_month:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        time % 3600 / 60,
        time % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_times() {
        for (seconds, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_709_164_800, "2024-02-29T00:00:00Z"),
            (1_796_276_429, "2026-12-03T05:40:29Z"),
            (4_107_542_400, "2100-03-01T00:00:00Z"),
        ] {
            assert_eq!(format(seconds), text);
        }
        for day in (0..60_000).step_by(17) {
            let text = format(day * 86_400);
            let part = |range: std::ops::Range<usize>| text[range].parse().unwrap();
            assert_eq!(days(part(0..4), part(5..7), part(8..10)), day, "{text}");
        }
    }
}
