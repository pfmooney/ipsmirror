// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid timestamp {0:?}")]
pub struct TimestampError(String);

/// A UTC time in ISO 8601 basic format, with optional microseconds:
/// `20261220T224429Z` or `20261220T224429.984946Z`.
///
/// Compare these rather than their text: the text without a fraction would
/// sort after the same second with one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Timestamp {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    micros: u32,
}

impl Timestamp {
    /// Whole seconds since `1970-01-01T00:00:00Z` (truncated toward negative
    /// infinity, ignoring microseconds).
    pub fn unix_seconds(&self) -> i64 {
        let y = i64::from(self.year) - i64::from(self.month <= 2);
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400);
        let m = i64::from(self.month);
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        days * 86_400
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    fn parse(s: &str) -> Option<Self> {
        let (date, time) = s.strip_suffix('Z')?.split_once('T')?;
        let (time, micros) = match time.split_once('.') {
            Some((time, fraction)) => (time, digits(fraction, 6)?),
            None => (time, 0),
        };
        let date = digits(date, 8)?;
        let time = digits(time, 6)?;

        let (year, month, day) = (date / 10_000, date / 100 % 100, date % 100);
        let (hour, minute, second) = (time / 10_000, time / 100 % 100, time % 100);
        let valid = year >= 1
            && (1..=days_in_month(year, month)).contains(&day)
            && hour < 24
            && minute < 60
            && second < 60;
        valid.then_some(Self {
            year: year as u16,
            month: month as u8,
            day: day as u8,
            hour: hour as u8,
            minute: minute as u8,
            second: second as u8,
            micros,
        })
    }
}

/// Parses exactly `len` ASCII digits. `len` must be small enough for a `u32`.
fn digits(s: &str, len: usize) -> Option<u32> {
    (s.len() == len && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok())?
}

/// Returns 0 for a month that does not exist.
fn days_in_month(year: u32, month: u32) -> u32 {
    let leap = year.is_multiple_of(4) && !year.is_multiple_of(100) || year.is_multiple_of(400);
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    }
}

impl FromStr for Timestamp {
    type Err = TimestampError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| TimestampError(s.to_owned()))
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}{:02}{:02}T{:02}{:02}{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )?;
        if self.micros != 0 {
            write!(f, ".{:06}", self.micros)?;
        }
        f.write_str("Z")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for s in [
            "20261220T224429Z",
            "20261220T224429.004946Z",
            "20240229T000000Z",
            "20000229T000000Z",
        ] {
            assert_eq!(s.parse::<Timestamp>().unwrap().to_string(), s);
        }
    }

    #[test]
    fn unix_seconds_values() {
        for (s, expected) in [
            ("19700101T000000Z", 0),
            ("19691231T235959Z", -1),
            ("20000229T000000Z", 951_782_400),
            ("20261220T224429.984946Z", 1_797_806_669),
        ] {
            assert_eq!(
                s.parse::<Timestamp>().unwrap().unix_seconds(),
                expected,
                "{s}"
            );
        }
    }

    #[test]
    fn whole_second_sorts_before_its_fractions() {
        let whole: Timestamp = "20261220T224429Z".parse().unwrap();
        let fraction: Timestamp = "20261220T224429.000001Z".parse().unwrap();
        assert!(whole < fraction);
    }

    #[test]
    fn rejects_invalid() {
        for s in [
            "",
            "Z",
            "20261220T224429",
            "20261320T224429Z",
            "20260229T000000Z",
            "19000229T000000Z",
            "20260200T000000Z",
            "20261220T244429Z",
            "20261220T226029Z",
            "20261220T224460Z",
            "00001220T224429Z",
            "+2261220T224429Z",
            "20261220 224429Z",
            "20261220T224429.12Z",
            "2026122\u{0660}T224429Z",
        ] {
            assert!(s.parse::<Timestamp>().is_err(), "{s:?}");
        }
    }
}
