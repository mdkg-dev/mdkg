//! The system clock and mdkg's RFC 3339 timestamps, written and read
//! back: the one home for both (KERNELFIRST P2HELPERS). An operation still
//! reads time through the clock its caller passes; this is that clock's
//! default.

use std::fmt::Write;

/// The system clock in milliseconds since the Unix epoch (0 before it).
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// Unix milliseconds as RFC 3339 UTC to the second.
pub fn rfc3339(ms: u64) -> String {
    rfc3339_seconds(i128::from(ms / 1000))
}

/// Unix milliseconds as RFC 3339 UTC, always with three fractional digits.
pub fn rfc3339_ms(ms: u64) -> String {
    format_utc(i128::from(ms / 1000), Some((ms % 1000) as u16))
}

/// Unix seconds as RFC 3339 UTC, including dates before the epoch.
pub fn rfc3339_seconds(secs: i128) -> String {
    format_utc(secs, None)
}

fn format_utc(secs: i128, millis: Option<u16>) -> String {
    let days = secs.div_euclid(86_400);
    let (year, month, day) = civil_date(days);
    let rem = secs.rem_euclid(86_400);
    let hours = rem / 3600;
    let minutes = rem % 3600 / 60;
    let seconds = rem % 60;
    let mut date = format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}");
    if let Some(ms) = millis {
        write!(date, ".{ms:03}").expect("writing to a String");
    }
    date.push('Z');
    date
}

/// Proleptic Gregorian date for a count of days since 1970-01-01.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let (year, month, day) = civil_date(i128::from(days));
    (year as i64, month, day)
}

fn civil_date(days: i128) -> (i128, u32, u32) {
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i128::from(month <= 2);
    (year, month as u32, day as u32)
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let month = i64::from(month);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The milliseconds an [`rfc3339_ms`] string names, if it is exactly one.
pub fn parse_rfc3339_ms(ts: &str) -> Option<u64> {
    let b = ts.as_bytes();
    if b.len() != 24
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'.'
        || b[23] != b'Z'
    {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u64> {
        let s = ts.get(r)?;
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse().ok())
            .flatten()
    };
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, m, s, frac) = (num(11..13)?, num(14..16)?, num(17..19)?, num(20..23)?);
    if !(1..=12).contains(&month) || day == 0 || h > 23 || m > 59 || s > 59 || year < 1970 {
        return None;
    }
    let days = days_from_civil(
        i64::try_from(year).ok()?,
        u32::try_from(month).ok()?,
        u32::try_from(day).ok()?,
    );
    let ms = u64::try_from(days).ok()? * 86_400_000 + (h * 3600 + m * 60 + s) * 1000 + frac;
    // Rejects days past the month's end (Feb 30 reads back as Mar 2).
    (rfc3339_ms(ms) == ts).then_some(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_preserves_precision_and_pre_epoch_dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400_123), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339_ms(951_782_400_123), "2000-02-29T00:00:00.123Z");
        assert_eq!(rfc3339_ms(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339_ms(1_793_361_928_894), "2026-10-30T12:05:28.894Z");
        assert_eq!(rfc3339_ms(1_793_329_718_123), "2026-10-30T03:08:38.123Z");
        assert_eq!(rfc3339_seconds(-1), "1969-12-31T23:59:59Z");
    }

    #[test]
    fn rfc3339_ms_round_trips_and_refuses_other_shapes() {
        assert_eq!(rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339_ms(951_782_400_123), "2000-02-29T00:00:00.123Z");
        assert_eq!(rfc3339_ms(1_792_303_505_007), "2026-10-18T06:05:05.007Z");
        for ms in [0, 1, 951_782_400_123, 1_792_303_505_007, 4_102_444_799_999] {
            assert_eq!(parse_rfc3339_ms(&rfc3339_ms(ms)), Some(ms));
        }
        for bad in [
            "2026-02-30T00:00:00.000Z",
            "2026-10-18T06:05:05Z",
            "2026-10-18T06:05:05.007+00:00",
            "2026-10-18 06:05:05.007Z",
            "2026-13-01T00:00:00.000Z",
            "+026-10-18T06:05:05.007Z",
        ] {
            assert_eq!(parse_rfc3339_ms(bad), None, "{bad}");
        }
    }
}
