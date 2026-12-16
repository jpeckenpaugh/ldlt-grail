//! UTC time parsing and formatting helpers for the native host.
//!
//! All timestamps are Unix seconds UTC, matching `grail-core` and GRAIL's
//! recorded time contract.

use std::time::{SystemTime, UNIX_EPOCH};

/// Returns the current Unix timestamp in seconds UTC.
pub fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parses a time value: Unix integer seconds, `YYYY-MM-DD`, or an ISO-8601
/// UTC instant such as `2026-12-06T00:00:00Z`.
pub fn parse_time(value: &str) -> Result<i64, String> {
    let s = value.trim();
    if s.is_empty() {
        return Err("empty time".to_string());
    }

    // Unix seconds (optionally negative).
    let is_integer = match s.strip_prefix('-') {
        Some(rest) => !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()),
        None => s.bytes().all(|b| b.is_ascii_digit()),
    };
    if is_integer {
        return s
            .parse::<i64>()
            .map_err(|_| format!("invalid unix time: {value:?}"));
    }

    // YYYY-MM-DD (interpreted as 00:00:00 UTC).
    if s.len() == 10 && s.as_bytes().get(4) == Some(&b'-') && s.as_bytes().get(7) == Some(&b'-') {
        let y = parse_u32(&s[0..4], value)? as i32;
        let m = parse_u32(&s[5..7], value)?;
        let d = parse_u32(&s[8..10], value)?;
        return ymd_hms_to_epoch(y, m, d, 0, 0, 0)
            .ok_or_else(|| format!("invalid date: {value:?}"));
    }

    // ISO-8601 UTC: YYYY-MM-DDTHH:MM:SS[.ffff][Z|+00:00|+0000].
    if s.len() >= 19
        && s.as_bytes().get(4) == Some(&b'-')
        && s.as_bytes().get(10) == Some(&b'T')
        && s.as_bytes().get(13) == Some(&b':')
        && s.as_bytes().get(16) == Some(&b':')
    {
        let y = parse_u32(&s[0..4], value)? as i32;
        let mo = parse_u32(&s[5..7], value)?;
        let d = parse_u32(&s[8..10], value)?;
        let hh = parse_u32(&s[11..13], value)?;
        let mm = parse_u32(&s[14..16], value)?;
        let ss = parse_u32(&s[17..19], value)?;

        let mut rest = &s[19..];
        if let Some(fraction) = rest.strip_prefix('.') {
            let digits = fraction.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits == 0 {
                return Err(format!("invalid datetime fraction: {value:?}"));
            }
            rest = &fraction[digits..];
        }
        if !(rest.is_empty() || rest == "Z" || rest == "z" || rest == "+00:00" || rest == "+0000") {
            return Err(format!(
                "unsupported datetime timezone (use UTC/Z): {value:?}"
            ));
        }
        return ymd_hms_to_epoch(y, mo, d, hh, mm, ss)
            .ok_or_else(|| format!("invalid datetime: {value:?}"));
    }

    Err(format!(
        "invalid time (expected unix seconds, YYYY-MM-DD, or ISO-8601 UTC): {value:?}"
    ))
}

fn parse_u32(part: &str, original: &str) -> Result<u32, String> {
    part.parse::<u32>()
        .map_err(|_| format!("invalid time component in {original:?}"))
}

/// Formats Unix seconds UTC as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn epoch_to_iso(ts: i64) -> String {
    let (y, m, d, hh, mm, ss) = epoch_to_ymd_hms(ts);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Formats Unix seconds UTC as `YYYY-MM-DD`.
pub fn epoch_to_date(ts: i64) -> String {
    let (y, m, d, _, _, _) = epoch_to_ymd_hms(ts);
    format!("{y:04}-{m:02}-{d:02}")
}

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(y: i32, m: u32, d: u32) -> Option<i64> {
    if !(1..=12).contains(&m) {
        return None;
    }
    let dim = days_in_month(y, m);
    if !(1..=dim).contains(&d) {
        return None;
    }
    // Howard Hinnant's civil-date algorithm (public domain).
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u32;
    let mp = if m > 2 { m as i64 - 3 } else { m as i64 + 9 };
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe as i64 * 365 + yoe as i64 / 4 - yoe as i64 / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn ymd_hms_to_epoch(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> Option<i64> {
    if hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let days = days_from_civil(y, m, d)?;
    Some(days * 86_400 + (hh as i64) * 3_600 + (mm as i64) * 60 + ss as i64)
}

fn epoch_to_ymd_hms(ts: i64) -> (i32, u32, u32, u32, u32, u32) {
    let mut days = ts.div_euclid(86_400);
    let sod = ts.rem_euclid(86_400);
    let hh = (sod / 3_600) as u32;
    let mm = ((sod % 3_600) / 60) as u32;
    let ss = (sod % 60) as u32;
    // Howard Hinnant's civil-date algorithm (public domain).
    days += 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let doe = (days - era * 146_097) as u32;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m, d, hh, mm, ss)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_time_formats() {
        assert_eq!(parse_time("0").unwrap(), 0);
        assert_eq!(parse_time("1770123255").unwrap(), 1_770_123_255);
        assert_eq!(parse_time("-1").unwrap(), -1);
        assert_eq!(parse_time("1970-01-01").unwrap(), 0);
        assert_eq!(
            parse_time("2026-12-06T00:00:00Z").unwrap(),
            parse_time("2026-12-06").unwrap()
        );
        assert_eq!(
            parse_time("2026-12-06T00:00:00.123Z").unwrap(),
            parse_time("2026-12-06T00:00:00Z").unwrap()
        );
        assert_eq!(
            parse_time("2026-12-06T00:00:00+00:00").unwrap(),
            parse_time("2026-12-06T00:00:00Z").unwrap()
        );
        assert!(parse_time("not-a-time").is_err());
        assert!(parse_time("2026-13-01").is_err());
        assert!(parse_time("2026-12-06T00:00:00+02:00").is_err());
    }

    #[test]
    fn formats_epoch_round_trip() {
        let ts = parse_time("2026-12-06T12:34:56Z").unwrap();
        assert_eq!(epoch_to_iso(ts), "2026-12-06T12:34:56Z");
        assert_eq!(epoch_to_date(ts), "2026-12-06");
        assert_eq!(epoch_to_iso(0), "1970-01-01T00:00:00Z");
    }
}
