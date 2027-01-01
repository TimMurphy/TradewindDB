//! Dates and points in time, in the calendar that is used today, also for the
//! time before there was one.

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};

/// The days from the 1st of January 1970 to the first and last date.
const DAYS: std::ops::RangeInclusive<i32> = -719_162..=2_932_896;

const MICROS_PER_SECOND: i64 = 1_000_000;
const MICROS_PER_DAY: i64 = 86_400 * MICROS_PER_SECOND;

/// A day, from the year 1 to 9999.
///
/// ```
/// use tradewinddb::Date;
///
/// let date: Date = "2027-01-31".parse()?;
/// assert_eq!(Some(date), Date::new(2027, 1, 31));
/// assert_eq!((date.year(), date.month(), date.day()), (2027, 1, 31));
/// # Ok::<(), tradewinddb::Error>(())
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date(i32);

/// A point in time, in UTC and with microseconds, from the year 1 to 9999.
///
/// ```
/// use tradewinddb::Timestamp;
///
/// let time: Timestamp = "1970-01-02 00:00:00.5".parse()?;
/// assert_eq!(time.micros(), 86_400_500_000);
/// assert_eq!(time.date().to_string(), "1970-01-02");
/// # Ok::<(), tradewinddb::Error>(())
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

/// The days before a month, in a year that starts with March. The leap day is
/// then the last of a year.
fn days_before(month: i32) -> i32 {
    (153 * month + 2) / 5
}

impl Date {
    /// Returns `None` if there is no such day, or if the year isn't from 1 to 9999.
    pub fn new(year: i32, month: u8, day: u8) -> Option<Date> {
        if !(1..=9999).contains(&year) || !(1..=12).contains(&month) || day == 0 {
            return None;
        }
        let (month, day) = (i32::from(month), i32::from(day));
        let (year_from_march, month_from_march) = match month {
            1 | 2 => (year - 1, month + 9),
            _ => (year, month - 3),
        };
        let leap_days = year_from_march / 4 - year_from_march / 100 + year_from_march / 400;
        let days = year_from_march * 365 + leap_days + days_before(month_from_march) + day - 1;
        // There are so many from the 1st of March of the year 0.
        let date = Date::from_days(days - 719_468)?;
        // Otherwise, the month is shorter.
        (i32::from(date.day()) == day).then_some(date)
    }

    /// The date that is so many days after the 1st of January 1970, or before it.
    pub fn from_days(days: i32) -> Option<Date> {
        DAYS.contains(&days).then_some(Date(days))
    }

    /// How many days the date is after the 1st of January 1970.
    pub fn days(self) -> i32 {
        self.0
    }

    /// The year, month and day.
    fn parts(self) -> (i32, u8, u8) {
        let days = self.0 + 719_468;
        // The calendar repeats after 400 years.
        let (era, day) = (days.div_euclid(146_097), days.rem_euclid(146_097));
        let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
        let day = day - (365 * year + year / 4 - year / 100);
        let month = (5 * day + 2) / 153;
        let year = era * 400 + year + i32::from(month >= 10);
        let of_month = (day - days_before(month) + 1) as u8;
        let month = if month < 10 { month + 3 } else { month - 9 };
        (year, month as u8, of_month)
    }

    /// From 1 to 9999.
    pub fn year(self) -> i32 {
        self.parts().0
    }

    /// From 1 to 12.
    pub fn month(self) -> u8 {
        self.parts().1
    }

    /// The day of the month, from 1.
    pub fn day(self) -> u8 {
        self.parts().2
    }
}

impl Timestamp {
    /// The start of 1970.
    pub const EPOCH: Timestamp = Timestamp(0);

    /// The time that is so many microseconds after the start of 1970, or before it.
    /// Returns `None` if that isn't in the years from 1 to 9999.
    pub fn from_micros(micros: i64) -> Option<Timestamp> {
        let days = i32::try_from(micros.div_euclid(MICROS_PER_DAY)).ok()?;
        Date::from_days(days).map(|_| Timestamp(micros))
    }

    /// How many microseconds the time is after the start of 1970.
    pub fn micros(self) -> i64 {
        self.0
    }

    /// The time now, as the computer's clock has it.
    pub fn now() -> Timestamp {
        // A clock that is so wrong that it isn't in any of these years gives 1970.
        SystemTime::now().try_into().unwrap_or(Timestamp::EPOCH)
    }

    /// The day that this is on, in UTC.
    pub fn date(self) -> Date {
        Date(self.0.div_euclid(MICROS_PER_DAY) as i32)
    }

    /// The microseconds since the start of the day.
    fn time_of_day(self) -> i64 {
        self.0.rem_euclid(MICROS_PER_DAY)
    }
}

/// The start of the day.
impl From<Date> for Timestamp {
    fn from(date: Date) -> Timestamp {
        Timestamp(i64::from(date.0) * MICROS_PER_DAY)
    }
}

/// Leaves out what is less than a microsecond. Fails outside of the years from 1
/// to 9999.
impl TryFrom<SystemTime> for Timestamp {
    type Error = Error;

    fn try_from(time: SystemTime) -> Result<Timestamp> {
        let micros = match time.duration_since(UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_micros()).ok(),
            Err(before) => {
                let before = before.duration().as_nanos().div_ceil(1000);
                i64::try_from(before).ok().map(|before| -before)
            }
        };
        let time = micros.and_then(Timestamp::from_micros);
        time.ok_or_else(|| Error::Type("the time doesn't fit a TIMESTAMP".into()))
    }
}

/// Fails if the system can't represent the time, which is only the case for one
/// that is centuries ago.
impl TryFrom<Timestamp> for SystemTime {
    type Error = Error;

    fn try_from(time: Timestamp) -> Result<SystemTime> {
        let distance = Duration::from_micros(time.0.unsigned_abs());
        let found = match time.0 < 0 {
            true => UNIX_EPOCH.checked_sub(distance),
            false => UNIX_EPOCH.checked_add(distance),
        };
        found.ok_or_else(|| Error::Type(format!("{time} doesn't fit SystemTime")))
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (year, month, day) = self.parts();
        write!(f, "{year:04}-{month:02}-{day:02}")
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let time = self.time_of_day();
        let (seconds, micros) = (time / MICROS_PER_SECOND, time % MICROS_PER_SECOND);
        let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
        write!(f, "{} {hour:02}:{minute:02}:{second:02}", self.date())?;
        if micros == 0 {
            return Ok(());
        }
        let digits = format!("{micros:06}");
        write!(f, ".{}", digits.trim_end_matches('0'))
    }
}

impl fmt::Debug for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl fmt::Debug for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

/// Takes a number with exactly so many digits from the start of a text.
fn take_number(text: &mut &str, digits: usize) -> Option<i32> {
    let (number, rest) = text.split_at_checked(digits)?;
    *text = rest;
    let is_number = number.bytes().all(|byte| byte.is_ascii_digit());
    is_number.then(|| number.parse().ok())?
}

fn take_date(text: &mut &str) -> Option<Date> {
    let year = take_number(text, 4)?;
    *text = text.strip_prefix('-')?;
    let month = take_number(text, 2)?;
    *text = text.strip_prefix('-')?;
    let day = take_number(text, 2)?;
    Date::new(year, month as u8, day as u8)
}

/// Takes the microseconds since the start of the day.
fn take_time(text: &mut &str) -> Option<i64> {
    let hour = take_number(text, 2)?;
    *text = text.strip_prefix(':')?;
    let minute = take_number(text, 2)?;
    let (mut second, mut micros) = (0, 0);
    if let Some(rest) = text.strip_prefix(':') {
        *text = rest;
        second = take_number(text, 2)?;
        if let Some(rest) = text.strip_prefix('.') {
            let count = rest.bytes().take_while(u8::is_ascii_digit).count();
            let digits;
            (digits, *text) = rest.split_at(count);
            if digits.is_empty() {
                return None;
            }
            // The digit after the last one that fits decides how to round.
            let mut digits = digits.bytes().map(|digit| i64::from(digit - b'0'));
            let mut next = || digits.next().unwrap_or(0);
            micros = (0..6).fold(0, |micros, _| micros * 10 + next());
            micros += i64::from(next() >= 5);
        }
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let seconds = i64::from(hour * 3600 + minute * 60 + second);
    Some(seconds * MICROS_PER_SECOND + micros)
}

/// Reads a date such as `2027-01-31`.
impl FromStr for Date {
    type Err = Error;

    fn from_str(text: &str) -> Result<Date> {
        let mut rest = text;
        let date = take_date(&mut rest).filter(|_| rest.is_empty());
        date.ok_or_else(|| Error::Type(format!("{text:?} is not a DATE")))
    }
}

/// Reads a date, and maybe a time such as `12:30`, `12:30:59` or `12:30:59.25`
/// after a space or a `T`. Digits after the sixth are rounded. A `Z` at the end makes
/// no difference.
impl FromStr for Timestamp {
    type Err = Error;

    fn from_str(text: &str) -> Result<Timestamp> {
        let mut rest = text;
        let mut parse = || {
            let start = Timestamp::from(take_date(&mut rest)?);
            if let Some(time) = rest.strip_prefix([' ', 'T', 't']) {
                rest = time;
                let time = take_time(&mut rest)?;
                rest = rest.strip_suffix(['Z', 'z']).unwrap_or(rest);
                return Timestamp::from_micros(start.0 + time);
            }
            Some(start)
        };
        let time = parse().filter(|_| rest.is_empty());
        time.ok_or_else(|| Error::Type(format!("{text:?} is not a TIMESTAMP")))
    }
}

/// What `EXTRACT` can take out of a date or time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Year,
    /// From 1 to 4.
    Quarter,
    Month,
    Day,
    /// The day of the week, from 0 for Sunday.
    Dow,
    /// The day of the year, from 1.
    Doy,
    Hour,
    Minute,
    /// With digits after the point.
    Second,
    /// The seconds since the start of 1970, with digits after the point.
    Epoch,
}

impl Field {
    pub const ALL: [(Field, &str); 10] = [
        (Field::Year, "YEAR"),
        (Field::Quarter, "QUARTER"),
        (Field::Month, "MONTH"),
        (Field::Day, "DAY"),
        (Field::Dow, "DOW"),
        (Field::Doy, "DOY"),
        (Field::Hour, "HOUR"),
        (Field::Minute, "MINUTE"),
        (Field::Second, "SECOND"),
        (Field::Epoch, "EPOCH"),
    ];

    pub fn name(self) -> &'static str {
        let all = Field::ALL.iter().find(|(field, _)| *field == self);
        all.expect("all of them are there").1
    }

    /// Whether a date has this by itself.
    pub fn is_of_date(self) -> bool {
        !matches!(self, Field::Hour | Field::Minute | Field::Second)
    }

    /// Whether this is in seconds, and has six digits after the point.
    pub fn is_exact(self) -> bool {
        matches!(self, Field::Second | Field::Epoch)
    }

    /// The value, in microseconds if it is in seconds.
    pub fn of(self, time: Timestamp) -> i64 {
        let date = time.date();
        let (year, month, day) = date.parts();
        let minutes = time.time_of_day() / (60 * MICROS_PER_SECOND);
        match self {
            Field::Year => year.into(),
            Field::Quarter => i64::from(month + 2) / 3,
            Field::Month => month.into(),
            Field::Day => day.into(),
            // The 1st of January 1970 was a Thursday.
            Field::Dow => i64::from((date.0 + 4).rem_euclid(7)),
            Field::Doy => {
                let first = Date::new(year, 1, 1).expect("the year has other days");
                i64::from(date.0 - first.0 + 1)
            }
            Field::Hour => minutes / 60,
            Field::Minute => minutes % 60,
            Field::Second => time.time_of_day() % (60 * MICROS_PER_SECOND),
            Field::Epoch => time.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Counts all days one by one.
    #[test]
    fn every_day_has_the_right_date() {
        let (mut year, mut month, mut day) = (1, 1, 1);
        let mut of_year = 1;
        // It was a Monday.
        let mut of_week = 1;
        for days in DAYS {
            let date = Date::from_days(days).unwrap();
            assert_eq!(date.parts(), (year, month, day));
            assert_eq!(Date::new(year, month, day), Some(date));
            let time = Timestamp::from(date);
            assert_eq!(Field::Dow.of(time), of_week);
            assert_eq!(Field::Doy.of(time), of_year);
            of_week = (of_week + 1) % 7;
            of_year += 1;
            let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            let length = match month {
                2 if is_leap => 29,
                2 => 28,
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            day += 1;
            if day > length {
                assert_eq!(Date::new(year, month, day), None);
                (month, day) = (month + 1, 1);
            }
            if month > 12 {
                assert_eq!(Date::new(year, month, day), None);
                (year, month, of_year) = (year + 1, 1, 1);
            }
        }
        assert_eq!((year, month, day), (10_000, 1, 1));
        assert!(Date::from_days(DAYS.start() - 1).is_none());
        assert!(Date::new(0, 12, 31).is_none() && Date::new(10_000, 1, 1).is_none());
        assert!(Date::new(2027, 1, 0).is_none() && Date::new(2027, 0, 1).is_none());
        assert!(Date::new(2027, 1, 255).is_none() && Date::new(2027, 255, 1).is_none());
    }

    #[test]
    fn times_as_texts() {
        for (text, micros, written) in [
            ("1970-01-01", 0, "1970-01-01 00:00:00"),
            ("1970-01-01 00:01", 60_000_000, "1970-01-01 00:01:00"),
            ("1969-12-31T23:59:59.5Z", -500_000, "1969-12-31 23:59:59.5"),
            (
                "1970-01-01 00:00:00.000001",
                1,
                "1970-01-01 00:00:00.000001",
            ),
            (
                "1970-01-01 00:00:00.0000005",
                1,
                "1970-01-01 00:00:00.000001",
            ),
            ("1970-01-01 00:00:00.00000049", 0, "1970-01-01 00:00:00"),
            (
                "2026-12-31 23:59:59.9999999",
                1_798_761_600_000_000,
                "2027-01-01 00:00:00",
            ),
            ("0001-01-01", -62_135_596_800_000_000, "0001-01-01 00:00:00"),
        ] {
            let time: Timestamp = text.parse().unwrap();
            assert_eq!((time.micros(), &time.to_string()[..]), (micros, written));
            assert_eq!(written.parse::<Timestamp>().unwrap(), time);
        }
        for text in [
            "",
            "1970-01-01 ",
            "1970-01-01 24:00",
            "1970-01-01 1:00",
            "1970-01-01 00:60",
            "1970-01-01 00:00:60",
            "1970-01-01 00:00:00.",
            "1970-01-01 00:00+01",
            "1970-01-01Z",
            "1970-01-01 00:00 Z",
            "1970-1-1",
            "1970-02-29",
            "1970-01-+1",
            "70-01-01",
            "1970-01-0é",
            "9999-12-31 23:59:59.9999995",
            "10000-01-01",
        ] {
            assert!(text.parse::<Timestamp>().is_err(), "{text}");
        }
        assert!("1970-01-01 00:00".parse::<Date>().is_err());
    }

    #[test]
    fn system_times() {
        let now = SystemTime::now();
        let time = Timestamp::try_from(now).unwrap();
        let back = SystemTime::try_from(time).unwrap();
        assert!(now.duration_since(back).unwrap() < Duration::from_micros(1));
        let before = UNIX_EPOCH - Duration::from_nanos(1_500);
        assert_eq!(Timestamp::try_from(before).unwrap().micros(), -2);
        let late = UNIX_EPOCH + Duration::from_secs(1 << 38);
        assert!(Timestamp::try_from(late).is_err());
    }
}
