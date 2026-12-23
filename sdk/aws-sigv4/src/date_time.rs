/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

// Some of the functions in this file are unused when disabling certain features
#![allow(dead_code)]

use std::time::SystemTime;
use time::{OffsetDateTime, Time};

/// Truncates the subseconds from the given `SystemTime` to zero.
pub(crate) fn truncate_subsecs(time: SystemTime) -> SystemTime {
    let date_time = OffsetDateTime::from(time);
    let time = date_time.time();
    date_time
        .replace_time(
            Time::from_hms(time.hour(), time.minute(), time.second()).expect("was already a time"),
        )
        .into()
}

/// Formats a `SystemTime` in `YYYYMMDD` format.
pub(crate) fn format_date(time: SystemTime) -> String {
    let time = OffsetDateTime::from(time);
    let mut out = String::with_capacity(8);
    push_date(&mut out, time.year(), u8::from(time.month()), time.day());
    out
}

/// Formats a `SystemTime` in `YYYYMMDD'T'HHMMSS'Z'` format.
pub(crate) fn format_date_time(time: SystemTime) -> String {
    let time = OffsetDateTime::from(time);
    let mut out = String::with_capacity(16);
    push_date(&mut out, time.year(), u8::from(time.month()), time.day());
    out.push('T');
    push_two_digits(&mut out, time.hour());
    push_two_digits(&mut out, time.minute());
    push_two_digits(&mut out, time.second());
    out.push('Z');
    out
}

/// Appends `YYYYMMDD`, the same text as `format!("{:04}{:02}{:02}", year, month, day)`,
/// without going through `core::fmt`.
fn push_date(out: &mut String, year: i32, month: u8, day: u8) {
    match u16::try_from(year) {
        Ok(year) if year <= 9999 => {
            push_two_digits(out, (year / 100) as u8);
            push_two_digits(out, (year % 100) as u8);
        }
        // Years `{:04}` would not render as exactly four digits: keep `core::fmt`.
        _ => {
            use std::fmt::Write as _;
            write!(out, "{year:04}").expect("writing to a String cannot fail");
        }
    }
    push_two_digits(out, month);
    push_two_digits(out, day);
}

/// Appends `value` (0..=99) as two digits, like `{:02}`.
fn push_two_digits(out: &mut String, value: u8) {
    debug_assert!(value < 100);
    out.push(char::from(b'0' + value / 10));
    out.push(char::from(b'0' + value % 10));
}

/// Parse functions that are only needed for unit tests.
#[cfg(test)]
pub(crate) mod test_parsers {
    use std::{borrow::Cow, error::Error, fmt, time::SystemTime};
    use time::format_description;
    use time::{Date, PrimitiveDateTime, Time};

    const DATE_TIME_FORMAT: &str = "[year][month][day]T[hour][minute][second]Z";
    const DATE_FORMAT: &str = "[year][month][day]";

    /// Parses `YYYYMMDD'T'HHMMSS'Z'` formatted dates into a `SystemTime`.
    pub(crate) fn parse_date_time(date_time_str: &str) -> Result<SystemTime, ParseError> {
        let date_time = PrimitiveDateTime::parse(
            date_time_str,
            &format_description::parse_borrowed::<2>(DATE_TIME_FORMAT).unwrap(),
        )
        .map_err(|err| ParseError(err.to_string().into()))?
        .assume_utc();
        Ok(date_time.into())
    }

    /// Parses `YYYYMMDD` formatted dates into a `SystemTime`.
    pub(crate) fn parse_date(date_str: &str) -> Result<SystemTime, ParseError> {
        let date_time = PrimitiveDateTime::new(
            Date::parse(
                date_str,
                &format_description::parse_borrowed::<2>(DATE_FORMAT).unwrap(),
            )
            .map_err(|err| ParseError(err.to_string().into()))?,
            Time::from_hms(0, 0, 0).unwrap(),
        )
        .assume_utc();
        Ok(date_time.into())
    }

    #[derive(Debug)]
    pub(crate) struct ParseError(Cow<'static, str>);

    impl fmt::Display for ParseError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "failed to parse time: {}", self.0)
        }
    }

    impl Error for ParseError {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::date_time::test_parsers::{parse_date, parse_date_time};
    use time::format_description::well_known::Rfc3339;

    // TODO(https://github.com/smithy-lang/smithy-rs/issues/1857)
    #[cfg(not(any(target_arch = "powerpc", target_arch = "x86", target_os = "windows")))]
    #[test]
    fn date_format() {
        let time: SystemTime = OffsetDateTime::parse("2039-02-04T23:01:09.104Z", &Rfc3339)
            .unwrap()
            .into();
        assert_eq!("20390204", format_date(time));
        let time: SystemTime = OffsetDateTime::parse("0100-01-02T00:00:00.000Z", &Rfc3339)
            .unwrap()
            .into();
        assert_eq!("01000102", format_date(time));
    }

    // TODO(https://github.com/smithy-lang/smithy-rs/issues/1857)
    #[cfg(not(any(target_arch = "powerpc", target_arch = "x86", target_os = "windows")))]
    #[test]
    fn date_time_format() {
        let time: SystemTime = OffsetDateTime::parse("2039-02-04T23:01:09.104Z", &Rfc3339)
            .unwrap()
            .into();
        assert_eq!("20390204T230109Z", format_date_time(time));
        let time: SystemTime = OffsetDateTime::parse("0100-01-02T00:00:00.000Z", &Rfc3339)
            .unwrap()
            .into();
        assert_eq!("01000102T000000Z", format_date_time(time));
    }

    #[test]
    fn date_formats_match_core_fmt() {
        // About one day a month, at a spread of times of day, from 1970 to the end of 9999.
        let mut secs: u64 = 0;
        while secs < 253_402_300_800 {
            let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs);
            let t = OffsetDateTime::from(time);
            assert_eq!(
                format_date(time),
                format!("{:04}{:02}{:02}", t.year(), u8::from(t.month()), t.day())
            );
            assert_eq!(
                format_date_time(time),
                format!(
                    "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
                    t.year(),
                    u8::from(t.month()),
                    t.day(),
                    t.hour(),
                    t.minute(),
                    t.second()
                )
            );
            secs += 86_399 * 29 + secs % 7;
        }
    }

    #[test]
    fn push_date_matches_core_fmt_for_any_year() {
        // Years outside 0..=9999 take the `core::fmt` fallback; `time` only produces them with
        // its `large-dates` feature, so they are checked here directly.
        for year in [
            -999_999, -10_000, -9_999, -1_000, -999, -100, -10, -1, 0, 1, 9, 10, 99, 100, 999,
            1_000, 1_970, 9_999, 10_000, 123_456, 999_999,
        ] {
            for (month, day) in [(1, 1), (12, 31)] {
                let mut out = String::new();
                push_date(&mut out, year, month, day);
                assert_eq!(out, format!("{year:04}{month:02}{day:02}"), "year {year}");
            }
        }
    }

    #[test]
    fn date_time_roundtrip() {
        let time = parse_date_time("20150830T123600Z").unwrap();
        assert_eq!("20150830T123600Z", format_date_time(time));
    }

    #[test]
    fn date_roundtrip() {
        let time = parse_date("20150830").unwrap();
        assert_eq!("20150830", format_date(time));
    }

    // TODO(https://github.com/smithy-lang/smithy-rs/issues/1857)
    #[cfg(not(any(target_arch = "powerpc", target_arch = "x86")))]
    #[test]
    fn test_truncate_subsecs() {
        let time: SystemTime = OffsetDateTime::parse("2039-02-04T23:01:09.104Z", &Rfc3339)
            .unwrap()
            .into();
        let expected: SystemTime = OffsetDateTime::parse("2039-02-04T23:01:09.000Z", &Rfc3339)
            .unwrap()
            .into();
        assert_eq!(expected, truncate_subsecs(time));
    }
}
