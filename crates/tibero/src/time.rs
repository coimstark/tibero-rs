use crate::{Error, FromValue, Parameter, Result, Type, Value};
use std::fmt;

/// A date and time without a time zone, as in the types `DATE` and `TIMESTAMP`.
///
/// Reading needs the ISO form `YYYY-MM-DD HH24:MI:SS.FF`. Connections made with
/// [`ConnectOptions::direct`](crate::ConnectOptions::direct) use it. Text in any other form is
/// an error and never guessed at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp {
    year: i16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    nanosecond: u32,
}

impl Timestamp {
    /// Midnight of this day.
    pub fn date(year: i16, month: u8, day: u8) -> Result<Self> {
        Self::new(year, month, day, 0, 0, 0, 0)
    }

    /// Fails if there is no such date or time. Years are 1 to 9999.
    pub fn new(year: i16, month: u8, day: u8, hour: u8, minute: u8, second: u8, nanosecond: u32) -> Result<Self> {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => 28 + u8::from(leap),
            _ => 0,
        };
        if !(1..=9999).contains(&year)
            || !(1..=days).contains(&day)
            || hour > 23
            || minute > 59
            || second > 59
            || nanosecond > 999_999_999
        {
            return Err(Error::Decode("Invalid date or time"));
        }
        Ok(Self { year, month, day, hour, minute, second, nanosecond })
    }

    /// Reads `YYYY-MM-DD`, optionally followed by `HH:MM:SS` and a fraction of up to nine digits.
    pub fn parse(text: &str) -> Result<Self> {
        const INVALID: Error = Error::Decode("Expected a date in the form YYYY-MM-DD HH:MM:SS.fraction");
        fn numbers<const N: usize>(text: &str, separator: char, widths: [usize; N]) -> Option<[u16; N]> {
            let mut parts = text.split(separator);
            let mut found = [0; N];
            for (slot, width) in found.iter_mut().zip(widths) {
                let part = parts.next()?;
                if part.len() != width || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                *slot = part.parse().ok()?;
            }
            parts.next().is_none().then_some(found)
        }
        let text = text.trim_end();
        let (date, time) = match text.split_once([' ', 'T']) {
            Some((date, time)) => (date, Some(time)),
            None => (text, None),
        };
        let [year, month, day] = numbers(date, '-', [4, 2, 2]).ok_or(INVALID)?;
        let ([hour, minute, second], nanosecond) = match time {
            None => ([0; 3], 0),
            Some(time) => {
                let (clock, fraction) = time.split_once('.').unwrap_or((time, "0"));
                if fraction.is_empty() || fraction.len() > 9 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(INVALID);
                }
                let nanosecond = format!("{fraction:0<9}").parse().map_err(|_| INVALID)?;
                (numbers(clock, ':', [2, 2, 2]).ok_or(INVALID)?, nanosecond)
            }
        };
        Self::new(year as i16, month as u8, day as u8, hour as u8, minute as u8, second as u8, nanosecond)
    }

    /// 1 to 9999.
    pub fn year(&self) -> i16 {
        self.year
    }
    /// 1 to 12.
    pub fn month(&self) -> u8 {
        self.month
    }
    /// 1 to 31.
    pub fn day(&self) -> u8 {
        self.day
    }
    /// 0 to 23.
    pub fn hour(&self) -> u8 {
        self.hour
    }
    /// 0 to 59.
    pub fn minute(&self) -> u8 {
        self.minute
    }
    /// 0 to 59.
    pub fn second(&self) -> u8 {
        self.second
    }
    /// 0 to 999,999,999.
    pub fn nanosecond(&self) -> u32 {
        self.nanosecond
    }
}

/// `YYYY-MM-DD HH:MM:SS`, with a nine-digit fraction when there is one.
impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { year, month, day, hour, minute, second, nanosecond } = self;
        write!(f, "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")?;
        if *nanosecond > 0 {
            write!(f, ".{nanosecond:09}")?;
        }
        Ok(())
    }
}

impl Parameter for Timestamp {
    fn into_value(self) -> Value {
        Value::Timestamp(self)
    }
    fn sql_type() -> Type {
        Type::Timestamp
    }
}

impl FromValue for Timestamp {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Timestamp(value) => Ok(*value),
            Value::Text(text) => Self::parse(text),
            _ => Err(Error::Decode("Expected non-null date or timestamp")),
        }
    }
}

#[cfg(feature = "chrono")]
mod with_chrono {
    use super::*;
    use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};

    impl TryFrom<NaiveDateTime> for Timestamp {
        type Error = Error;
        fn try_from(value: NaiveDateTime) -> Result<Self> {
            let year = value.year().try_into().map_err(|_| Error::Decode("Invalid date or time"))?;
            Self::new(
                year,
                value.month() as u8,
                value.day() as u8,
                value.hour() as u8,
                value.minute() as u8,
                value.second() as u8,
                value.nanosecond(),
            )
        }
    }
    impl From<Timestamp> for NaiveDateTime {
        fn from(value: Timestamp) -> Self {
            NaiveDate::from_ymd_opt(value.year.into(), value.month.into(), value.day.into())
                .and_then(|date| {
                    date.and_hms_nano_opt(value.hour.into(), value.minute.into(), value.second.into(), value.nanosecond)
                })
                .expect("a timestamp is always valid")
        }
    }
    impl FromValue for NaiveDateTime {
        fn from_value(value: &Value) -> Result<Self> {
            Timestamp::from_value(value).map(Into::into)
        }
    }
    impl FromValue for NaiveDate {
        /// Fails when the value has a time of day, which would otherwise be lost.
        fn from_value(value: &Value) -> Result<Self> {
            let value = NaiveDateTime::from(Timestamp::from_value(value)?);
            if value.time() != chrono::NaiveTime::MIN {
                return Err(Error::Decode("The date has a time of day"));
            }
            Ok(value.date())
        }
    }

    #[cfg(test)]
    #[test]
    fn chrono_values_round_trip() {
        let value = Timestamp::new(2024, 2, 29, 23, 59, 58, 123_456_789).unwrap();
        let chrono = NaiveDateTime::from(value);
        assert_eq!(Timestamp::try_from(chrono).unwrap(), value);
        assert!(NaiveDate::from_value(&Value::Timestamp(value)).is_err());
        let day = Value::Text("2024-02-29 00:00:00".into());
        assert_eq!(NaiveDate::from_value(&day).unwrap().to_string(), "2024-02-29");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_iso_dates_are_accepted() {
        let value = Timestamp::parse("2024-02-29 23:59:58.120").unwrap();
        assert_eq!(value, Timestamp::new(2024, 2, 29, 23, 59, 58, 120_000_000).unwrap());
        assert_eq!(value.to_string(), "2024-02-29 23:59:58.120000000");
        assert_eq!(Timestamp::parse("2024-01-02").unwrap().to_string(), "2024-01-02 00:00:00");
        for wrong in [
            "2024/01/02",
            "24-01-02",
            "2023-02-29",
            "2024-13-01",
            "2024-01-02 24:00:00",
            "2024-01-02 10:00",
            "2024-01-02 10:00:00.",
            "2024-01-02 10:00:00 +09:00",
            "0000-01-01",
            "",
        ] {
            assert!(Timestamp::parse(wrong).is_err(), "{wrong}");
        }
    }
}
