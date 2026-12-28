//! How values are written on the wire.

use super::charset::Charset;
use super::wire::{MALFORMED, Reader};
use crate::{Column, Error, Timestamp, Type, Value};
use tibero_sys::*;

/// Numbers of the data types.
pub(super) mod ty {
    pub const NUMBER: u32 = 1;
    pub const CHAR: u32 = 2;
    pub const VARCHAR: u32 = 3;
    pub const RAW: u32 = 4;
    pub const DATE: u32 = 5;
    pub const TIME: u32 = 6;
    pub const TIMESTAMP: u32 = 7;
    pub const INTERVAL_YEAR: u32 = 8;
    pub const INTERVAL_DAY: u32 = 9;
    pub const LONG: u32 = 10;
    pub const LONG_RAW: u32 = 11;
    pub const BLOB: u32 = 12;
    pub const CLOB: u32 = 13;
    pub const ROWID: u32 = 15;
    pub const NCHAR: u32 = 18;
    pub const NVARCHAR: u32 = 19;
    pub const NCLOB: u32 = 20;
    pub const TIMESTAMP_TZ: u32 = 21;
    pub const TIMESTAMP_LTZ: u32 = 22;
    pub const BINARY_FLOAT: u32 = 23;
    pub const BINARY_DOUBLE: u32 = 24;
    pub const JSON: u32 = 34;
}

/// A column as the server describes it.
pub(super) struct Field {
    pub data_type: u32,
    pub scale: i32,
    pub width: usize,
    pub column: Column,
}

/// Smallest size of a description, for checking how many there can be.
pub(super) const FIELD_BYTES: usize = 28;

/// Name and tbCLI code of a type. The codes are the ones that the vendor client reports.
fn names(data_type: u32) -> (Option<&'static str>, i32) {
    let (name, code) = match data_type {
        ty::NUMBER => ("NUMBER", SQL_DECIMAL),
        ty::CHAR => ("CHAR", SQL_CHAR),
        ty::VARCHAR => ("VARCHAR", SQL_VARCHAR),
        ty::RAW => ("RAW", SQL_VARBINARY),
        ty::DATE => ("DATE", SQL_TYPE_TIMESTAMP),
        ty::TIME => ("TIME", SQL_TYPE_TIME),
        ty::TIMESTAMP => ("TIMESTAMP", SQL_TYPE_TIMESTAMP),
        ty::INTERVAL_YEAR => ("INTERVAL YEAR TO MONTH", SQL_VARCHAR),
        ty::INTERVAL_DAY => ("INTERVAL DAY TO SECOND", SQL_VARCHAR),
        ty::LONG => ("LONG", SQL_LONGVARCHAR),
        ty::LONG_RAW => ("LONG RAW", SQL_LONGVARBINARY),
        ty::BLOB => ("BLOB", SQL_BLOB),
        ty::CLOB => ("CLOB", SQL_CLOB),
        14 => ("BFILE", 0),
        ty::ROWID => ("ROWID", SQL_CHAR),
        16 => ("CURSOR", 0),
        ty::NCHAR => ("NCHAR", SQL_WCHAR),
        ty::NVARCHAR => ("NVARCHAR2", SQL_WVARCHAR),
        ty::NCLOB => ("NCLOB", SQL_WLONGVARCHAR),
        ty::TIMESTAMP_TZ => ("TIMESTAMP WITH TIME ZONE", SQL_TYPE_TIMESTAMP),
        ty::TIMESTAMP_LTZ => ("TIMESTAMP WITH LOCAL TIME ZONE", SQL_TYPE_TIMESTAMP),
        ty::BINARY_FLOAT => ("BINARY_FLOAT", SQL_BFLOAT),
        ty::BINARY_DOUBLE => ("BINARY_DOUBLE", SQL_BDOUBLE),
        29 => ("VARRAY", 0),
        30 => ("TABLE", 0),
        32 => ("OBJECT", 0),
        33 => ("REF", 0),
        ty::JSON => ("JSON", SQL_CLOB),
        _ => return (None, 0),
    };
    (Some(name), code)
}

impl Field {
    /// Whether `cell` leaves values of this type incomplete.
    pub fn needs_requests(&self) -> bool {
        matches!(
            self.data_type,
            ty::BLOB | ty::CLOB | ty::NCLOB | ty::JSON | ty::LONG | ty::LONG_RAW | ty::TIMESTAMP_TZ | ty::TIMESTAMP_LTZ
        )
    }

    pub fn read(reader: &mut Reader<'_>, charset: Charset) -> Result<Self, Error> {
        let name = charset.decode(reader.bytes()?)?;
        let (data_type, precision, scale) = (reader.u32()?, reader.u32()?.cast_signed(), reader.u32()?.cast_signed());
        let (flags, width) = (reader.u32()?, reader.u32()?);
        let (type_name, sql_type) = names(data_type);
        let size = if data_type == ty::NUMBER { precision.max(0).cast_unsigned() } else { width };
        Ok(Self {
            data_type,
            scale,
            width: width as usize,
            column: Column {
                name,
                type_name: type_name.map(str::to_owned),
                sql_type: sql_type as i16,
                size: size.into(),
                scale: i16::try_from(scale).unwrap_or(0),
                nullable: Some(flags & 1 == 1),
            },
        })
    }
    pub fn is_binary(&self) -> bool {
        matches!(self.data_type, ty::RAW | ty::LONG_RAW | ty::BLOB)
    }
}

/// A cell, or what is needed to get it.
#[derive(Debug, PartialEq)]
pub(super) enum Cell {
    Ready(Value),
    /// The locator of a large object.
    Large(Vec<u8>),
    /// The locator of a `LONG`.
    Long(Vec<u8>),
    /// A time that only the server can express in its time zone.
    Zoned(Vec<u8>),
}

pub(super) fn cell(field: &Field, bytes: &[u8], charset: Charset, national: Charset) -> Result<Cell, Error> {
    if bytes.is_empty() {
        return Ok(Cell::Ready(Value::Null(if field.is_binary() { Type::Binary } else { Type::Text })));
    }
    let text = match field.data_type {
        ty::RAW => return Ok(Cell::Ready(Value::Binary(bytes.to_vec()))),
        ty::BLOB | ty::CLOB | ty::NCLOB | ty::JSON => return Ok(Cell::Large(bytes.to_vec())),
        ty::LONG | ty::LONG_RAW => return Ok(Cell::Long(bytes.to_vec())),
        ty::TIMESTAMP_LTZ => return Ok(Cell::Zoned(bytes.to_vec())),
        ty::CHAR | ty::VARCHAR => charset.decode(bytes)?,
        ty::NCHAR | ty::NVARCHAR => national.decode(bytes)?,
        ty::NUMBER => number(bytes)?,
        ty::DATE => {
            let bytes: &[u8; 8] = bytes.try_into().map_err(|_| MALFORMED)?;
            Moment::read(bytes).text(None)
        }
        ty::TIME => {
            let bytes: &[u8; 8] = bytes.try_into().map_err(|_| MALFORMED)?;
            let nanoseconds = u32::from_be_bytes(bytes[4..].try_into().expect("four bytes"));
            format!("{:02}:{:02}:{:02}{}", bytes[0], bytes[1], bytes[2], fraction(nanoseconds, field.scale))
        }
        ty::TIMESTAMP => {
            let bytes: &[u8; 12] = bytes.try_into().map_err(|_| MALFORMED)?;
            Moment::read(bytes).text(Some((nanoseconds(bytes), field.scale)))
        }
        ty::TIMESTAMP_TZ => match offset_time(bytes, field.scale)? {
            Some(text) => text,
            None => return Ok(Cell::Zoned(bytes.to_vec())),
        },
        ty::INTERVAL_YEAR => {
            let bytes: &[u8; 5] = bytes.try_into().map_err(|_| MALFORMED)?;
            let (years, months) = (middle(bytes, 0), i64::from(bytes[4]) - 11);
            let sign = if years < 0 || months < 0 { '-' } else { '+' };
            format!("{sign}{:02}-{:02}", years.abs(), months.abs())
        }
        ty::INTERVAL_DAY => {
            let bytes: &[u8; 12] = bytes.try_into().map_err(|_| MALFORMED)?;
            let (days, seconds, nanoseconds) = (middle(bytes, 0), middle(bytes, 4), middle(bytes, 8));
            let sign = if days < 0 || seconds < 0 || nanoseconds < 0 { '-' } else { '+' };
            let (days, seconds, nanoseconds) = (days.abs(), seconds.abs(), nanoseconds.unsigned_abs() as u32);
            let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
            format!("{sign}{days:02} {hours:02}:{minutes:02}:{seconds:02}{}", fraction(nanoseconds, field.scale))
        }
        ty::BINARY_FLOAT => {
            let bits = u32::from_be_bytes(bytes.try_into().map_err(|_| MALFORMED)?);
            // Stored so that the bytes sort like the numbers.
            float(f32::from_bits(if bits >> 31 == 1 { bits ^ 1 << 31 } else { !bits }))
        }
        ty::BINARY_DOUBLE => {
            let bits = u64::from_be_bytes(bytes.try_into().map_err(|_| MALFORMED)?);
            float(f64::from_bits(if bits >> 63 == 1 { bits ^ 1 << 63 } else { !bits }))
        }
        _ => return Err(Error::Decode("Columns of this type are not supported")),
    };
    Ok(Cell::Ready(Value::Text(text)))
}

/// The address of a row: segment, file, block and row in the byte order of the server, written
/// as 18 digits of Base64 like the server does itself.
pub(super) fn rowid(bytes: &[u8], big_endian: bool) -> Result<String, Error> {
    let bytes: &[u8; 12] = bytes.try_into().map_err(|_| MALFORMED)?;
    let part = |at: usize, length: usize| {
        let bytes = &bytes[at..at + length];
        let add = |sum: u32, byte: &u8| sum << 8 | u32::from(*byte);
        if big_endian { bytes.iter().fold(0, add) } else { bytes.iter().rev().fold(0, add) }
    };
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(18);
    for (value, digits) in [(part(0, 4), 6), (part(8, 2), 3), (part(4, 4), 6), (part(10, 2), 3)] {
        for digit in (0..digits).rev() {
            text.push(char::from(DIGITS[(value >> (6 * digit) & 63) as usize]));
        }
    }
    Ok(text)
}

/// Shortest text that gives the same number again.
fn float(value: impl Into<f64> + std::fmt::Display + Copy) -> String {
    let wide: f64 = value.into();
    match () {
        () if wide.is_nan() => "Nan".to_owned(),
        () if wide.is_infinite() => if wide > 0.0 { "Inf" } else { "-Inf" }.to_owned(),
        () => value.to_string(),
    }
}

/// The parts of intervals are stored around the middle of the range, so that they sort.
fn middle(bytes: &[u8], at: usize) -> i64 {
    i64::from(u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes"))) - (1 << 30)
}

fn nanoseconds(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[8..12].try_into().expect("four bytes"))
}

/// As many digits as the type has, but never fewer than the value needs.
pub(super) fn fraction(nanoseconds: u32, scale: i32) -> String {
    let digits = format!("{nanoseconds:09}");
    let needed = digits.trim_end_matches('0').len();
    match usize::try_from(scale).unwrap_or(0).min(9).max(needed) {
        0 => String::new(),
        length => format!(".{}", digits.get(..length).unwrap_or(&digits)),
    }
}

/// Year, month, day, hour, minute, second.
struct Moment([i64; 6]);

impl Moment {
    fn read(bytes: &[u8]) -> Self {
        let part = |at: usize| i64::from(bytes[at]);
        Self([(part(0) - 100) * 100 + part(1) - 100, part(2), part(3), part(4), part(5), part(6)])
    }
    fn text(&self, nanoseconds: Option<(u32, i32)>) -> String {
        let [year, month, day, hour, minute, second] = self.0;
        let sign = if year < 0 { "-" } else { "" };
        let fraction = nanoseconds.map_or_else(String::new, |(value, scale)| fraction(value, scale));
        format!("{sign}{:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}{fraction}", year.abs())
    }
    /// The same moment, some minutes later.
    fn plus_minutes(&self, minutes: i64) -> Self {
        let [year, month, day, hour, minute, second] = self.0;
        let total = days(year, month, day) * 1440 + hour * 60 + minute + minutes;
        let (year, month, day) = date(total.div_euclid(1440));
        let minutes = total.rem_euclid(1440);
        Self([year, month, day, minutes / 60, minutes % 60, second])
    }
}

/// Days since 1970-01-01 in the Gregorian calendar, by the well-known method that starts the
/// year in March.
fn days(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let (era, of_era) = (year.div_euclid(400), year.rem_euclid(400));
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

fn date(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let (era, day) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let of_year = day - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let calendar = if month < 10 { month + 3 } else { month - 9 };
    (year + era * 400 + i64::from(calendar <= 2), calendar, of_year - (153 * month + 2) / 5 + 1)
}

/// Number of the time zone that is only an offset.
const OFFSET_ZONE: u16 = 582;

/// The text of a time with an offset. `None` if it has a named zone.
fn offset_time(bytes: &[u8], scale: i32) -> Result<Option<String>, Error> {
    let bytes: &[u8; 17] = bytes.try_into().map_err(|_| MALFORMED)?;
    if u16::from_be_bytes([bytes[15], bytes[16]]) != OFFSET_ZONE {
        return Ok(None);
    }
    let (hours, minutes) = (i64::from(bytes[12]) - 100, i64::from(bytes[13]));
    let (sign, offset) = if hours < 0 { ('-', hours * 60 - minutes) } else { ('+', hours * 60 + minutes) };
    let local = Moment::read(bytes).plus_minutes(offset);
    let time = local.text(Some((nanoseconds(bytes), scale)));
    Ok(Some(format!("{time} {sign}{:02}:{minutes:02}", hours.abs())))
}

/// Digits of a `NUMBER`, exactly.
///
/// The first byte has the sign and the exponent to the base 100, each other byte two digits.
pub(super) fn number(bytes: &[u8]) -> Result<String, Error> {
    let (first, mut digits) = bytes.split_first().ok_or(MALFORMED)?;
    let positive = first & 0x80 != 0;
    if digits.is_empty() {
        return if *first == 0x80 { Ok("0".to_owned()) } else { Err(MALFORMED) };
    }
    match (digits, positive) {
        ([0xF0], true) => return Ok("Inf".to_owned()),
        ([0x10], false) => return Ok("-Inf".to_owned()),
        _ => {}
    }
    // Shorter negative numbers end with a mark that makes them sort correctly.
    if !positive && let [rest @ .., 0xF0] = digits {
        digits = rest;
    }
    let exponent = i32::from(first & 0x7F);
    let exponent = if positive { exponent - 64 } else { 63 - exponent };
    let mut text = String::with_capacity(digits.len() * 2);
    for &digit in digits {
        let pair = if positive { digit.checked_sub(128) } else { 128u8.checked_sub(digit) };
        let pair = pair.filter(|pair| *pair < 100).ok_or(MALFORMED)?;
        text.extend([char::from(b'0' + pair / 10), char::from(b'0' + pair % 10)]);
    }
    // Digits before the point.
    let whole = exponent * 2;
    let (whole, fraction) = match usize::try_from(whole) {
        Err(_) => (String::new(), format!("{}{text}", "0".repeat(whole.unsigned_abs() as usize))),
        Ok(whole) if whole >= text.len() => (format!("{text:0<whole$}"), String::new()),
        Ok(whole) => {
            let fraction = text.split_off(whole);
            (text, fraction)
        }
    };
    let (whole, fraction) = (whole.trim_start_matches('0'), fraction.trim_end_matches('0'));
    let sign = if positive { "" } else { "-" };
    let whole = if whole.is_empty() { "0" } else { whole };
    Ok(if fraction.is_empty() { format!("{sign}{whole}") } else { format!("{sign}{whole}.{fraction}") })
}

/// A decimal number in the form of `NUMBER`, with its own length byte in front, or an error if
/// `NUMBER` cannot hold it exactly.
fn number_bytes(text: &str) -> Result<Vec<u8>, Error> {
    const UNFIT: Error = Error::Input("NUMBER cannot hold this value exactly");
    let (mantissa, power) = match text.split_once(['e', 'E']) {
        Some((mantissa, power)) => (mantissa, power.parse::<i32>().map_err(|_| UNFIT)?),
        None => (text, 0),
    };
    let positive = !mantissa.starts_with('-');
    let (whole, fraction) = mantissa
        .trim_start_matches(['-', '+'])
        .split_once('.')
        .unwrap_or((mantissa.trim_start_matches(['-', '+']), ""));
    let mut digits: Vec<u8> = whole.bytes().chain(fraction.bytes()).map(|digit| digit.wrapping_sub(b'0')).collect();
    if digits.iter().any(|digit| *digit > 9) {
        return Err(UNFIT);
    }
    // Digits before the point, seen from the first one that is not 0.
    let zeros = digits.iter().take_while(|digit| **digit == 0).count();
    let mut point = whole.len() as i32 + power - zeros as i32;
    digits.drain(..zeros);
    if digits.is_empty() {
        return Ok(vec![1, 0x80]);
    }
    // Pairs start at the point.
    if point.rem_euclid(2) == 1 {
        digits.insert(0, 0);
        point += 1;
    }
    if digits.len() % 2 == 1 {
        digits.push(0);
    }
    while digits.ends_with(&[0, 0]) {
        digits.truncate(digits.len() - 2);
    }
    let exponent = point / 2;
    if digits.len() > 40 || !(-64..=63).contains(&exponent) {
        return Err(UNFIT);
    }
    let first = if positive { 128 + 64 + exponent } else { 63 - exponent };
    let mut bytes = vec![0, first as u8];
    let (pairs, _) = digits.as_chunks::<2>();
    bytes.extend(pairs.iter().map(|[tens, ones]| {
        let pair = tens * 10 + ones;
        if positive { 128 + pair } else { 128 - pair }
    }));
    if !positive {
        bytes.push(0xF0);
    }
    bytes[0] = (bytes.len() - 1) as u8;
    Ok(bytes)
}

fn timestamp_bytes(value: &Timestamp) -> Vec<u8> {
    let year = value.year() as u16;
    let mut bytes = vec![(year / 100 + 100) as u8, (year % 100 + 100) as u8, value.month(), value.day()];
    bytes.extend([value.hour(), value.minute(), value.second(), 0]);
    bytes.extend(value.nanosecond().to_be_bytes());
    bytes
}

/// A parameter as it is sent.
pub(super) enum Bound {
    /// With the statement.
    Inline(u32, Vec<u8>),
    /// In pieces, when the server asks for it.
    Later(u32, Vec<u8>),
}

/// Longest text and longest `RAW` that are sent with the statement.
const INLINE_TEXT: usize = 4000;
const INLINE_BYTES: usize = 2000;

pub(super) fn bind(value: &Value, charset: Charset, national: Charset) -> Result<Bound, Error> {
    value.validate()?;
    Ok(match value {
        Value::Null(kind) => {
            let data_type = match kind {
                Type::Text | Type::Clob => ty::VARCHAR,
                Type::Binary | Type::Blob => ty::RAW,
                Type::Integer | Type::Float | Type::Decimal => ty::NUMBER,
                Type::Timestamp => ty::TIMESTAMP,
            };
            Bound::Inline(data_type, Vec::new())
        }
        Value::Text(text) | Value::Clob(text) => {
            let bytes = charset.encode(text)?.into_owned();
            if bytes.len() <= INLINE_TEXT {
                return Ok(Bound::Inline(ty::VARCHAR, bytes));
            }
            // The server loses characters of more than 16 bits in a CLOB, also when the column
            // could hold them.
            match text.chars().any(|ch| ch > '\u{FFFF}').then(|| national.encode(text)) {
                Some(Ok(bytes)) => Bound::Later(ty::NCLOB, bytes.into_owned()),
                _ => Bound::Later(ty::CLOB, bytes),
            }
        }
        Value::Binary(bytes) | Value::Blob(bytes) => {
            if bytes.len() > INLINE_BYTES {
                Bound::Later(ty::BLOB, bytes.clone())
            } else {
                Bound::Inline(ty::RAW, bytes.clone())
            }
        }
        Value::Integer(value) => Bound::Inline(ty::NUMBER, number_bytes(&value.to_string())?),
        Value::Decimal(value) => Bound::Inline(ty::NUMBER, number_bytes(value.as_str())?),
        // The shortest text of a float has at most 17 digits. Only its range can be too large.
        Value::Float(value) => match number_bytes(&format!("{value:e}")) {
            Ok(bytes) => Bound::Inline(ty::NUMBER, bytes),
            Err(_) => {
                let bits = value.to_bits();
                let bits = if bits >> 63 == 0 { bits ^ 1 << 63 } else { !bits };
                Bound::Inline(ty::BINARY_DOUBLE, bits.to_be_bytes().to_vec())
            }
        },
        Value::Timestamp(value) => Bound::Inline(ty::TIMESTAMP, timestamp_bytes(value)),
    })
}

/// Longest piece of a value that is sent later.
const PIECE: usize = 65_532;

/// Splits a value into pieces, text only between characters.
pub(super) fn pieces(data_type: u32, bytes: &[u8], charset: Charset) -> Result<Vec<Vec<u8>>, Error> {
    if data_type == ty::BLOB {
        return Ok(bytes.chunks(PIECE).map(<[u8]>::to_vec).collect());
    }
    // Four bytes are the most that a character needs in any supported character set.
    let text = charset.decode(bytes)?;
    let mut pieces = Vec::new();
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let end = rest.char_indices().nth(PIECE / 4).map_or(rest.len(), |(at, _)| at);
        pieces.push(charset.encode(&rest[..end])?.into_owned());
        rest = &rest[end..];
    }
    Ok(pieces)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(data_type: u32, scale: i32) -> Field {
        let column = Column { name: "C".into(), type_name: None, sql_type: 0, size: 0, scale: 0, nullable: None };
        Field { data_type, scale, width: 0, column }
    }
    fn text(data_type: u32, scale: i32, bytes: &[u8]) -> String {
        match cell(&field(data_type, scale), bytes, Charset::Utf8, Charset::Utf16).unwrap() {
            Cell::Ready(Value::Text(text)) => text,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn numbers_keep_every_digit() {
        for (text, bytes) in [
            ("0", &[1, 0x80][..]),
            ("1", &[2, 0xC1, 0x81]),
            ("-1", &[3, 0x3E, 0x7F, 0xF0]),
            ("100", &[2, 0xC2, 0x81]),
            ("0.5", &[2, 0xC0, 0xB2]),
            ("-123.45", &[5, 0x3D, 0x7F, 0x69, 0x53, 0xF0]),
            ("2147483647", &[6, 197, 149, 175, 176, 164, 175]),
        ] {
            assert_eq!(number_bytes(text).unwrap(), bytes, "{text}");
            assert_eq!(number(&bytes[1..]).unwrap(), text);
        }
        for text in [
            "99999999999999999999999999999999999999",
            "-0.00000000000000000000000000000000000001",
            "-9223372036854775808",
            "1234567890123456789012345678901234567.8",
            "0.0010203",
        ] {
            assert_eq!(number(&number_bytes(text).unwrap()[1..]).unwrap(), text);
        }
        assert_eq!(number(&number_bytes("+01.500").unwrap()[1..]).unwrap(), "1.5");
        assert_eq!(number(&number_bytes("1e125").unwrap()[1..]).unwrap(), format!("1{}", "0".repeat(125)));
        assert_eq!(number(&number_bytes("1e-130").unwrap()[1..]).unwrap(), format!("0.{}1", "0".repeat(129)));
        // More than 40 digits, too large, and not a number.
        for text in [&"9".repeat(41), "1e126", "1e-131", "x", "1.2.3"] {
            assert!(number_bytes(text).is_err(), "{text}");
        }
        for wrong in [&[][..], &[0xC1], &[0xC1, 0x7F], &[0xC1, 0xE4], &[0x3E, 0x81]] {
            assert!(number(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn dates_and_intervals_have_one_form() {
        assert_eq!(text(ty::DATE, 0, &[120, 124, 2, 29, 13, 14, 15, 0]), "2024-02-29 13:14:15");
        assert_eq!(text(ty::DATE, 0, &[99, 56, 3, 15, 0, 0, 0, 0]), "-0144-03-15 00:00:00");
        let timestamp = [120, 124, 2, 29, 23, 14, 15, 0, 0x07, 0x5B, 0xCD, 0x15];
        assert_eq!(text(ty::TIMESTAMP, 6, &timestamp), "2024-02-29 23:14:15.123456789");
        let zoned = [&timestamp[..8], &500_000_000u32.to_be_bytes()[..], &[107, 0, 0, 2, 70]].concat();
        assert_eq!(text(ty::TIMESTAMP_TZ, 6, &zoned), "2024-03-01 06:14:15.500000 +07:00");
        let west = [&timestamp[..8], &[0; 4][..], &[95, 30, 0, 2, 70]].concat();
        assert_eq!(text(ty::TIMESTAMP_TZ, 0, &west), "2024-02-29 17:44:15 -05:30");
        let around = |value: i32| ((1 << 30) + value).to_be_bytes();
        assert_eq!(text(ty::INTERVAL_YEAR, 0, &[&around(1)[..], &[13]].concat()), "+01-02");
        let day = [around(0), around(-3661), around(-500_000_000)].concat();
        assert_eq!(text(ty::INTERVAL_DAY, 6, &day), "-00 01:01:01.500000");
        for days_since in [-800_000, -1, 0, 59, 60, 11_016, 19_782, 2_932_896] {
            let (year, month, day) = date(days_since);
            assert_eq!(days(year, month, day), days_since);
        }
        assert_eq!(date(19_782), (2024, 2, 29));
        assert!(cell(&field(ty::DATE, 0), &[1, 2], Charset::Utf8, Charset::Utf8).is_err());
        assert!(cell(&field(99, 0), &[1], Charset::Utf8, Charset::Utf8).is_err());
    }

    #[test]
    fn floats_are_read_from_their_sorted_form() {
        for value in [1.5f64, -0.1, 1e300, f64::MIN_POSITIVE] {
            let bits = value.to_bits();
            let stored = if value > 0.0 { bits ^ 1 << 63 } else { !bits };
            assert_eq!(text(ty::BINARY_DOUBLE, 0, &stored.to_be_bytes()).parse::<f64>().unwrap(), value);
        }
        assert_eq!(text(ty::BINARY_FLOAT, 0, &(0.1f32.to_bits() ^ 1 << 31).to_be_bytes()), "0.1");
        let Bound::Inline(ty::BINARY_DOUBLE, bytes) =
            bind(&Value::Float(1e300), Charset::Utf8, Charset::Utf16).unwrap()
        else {
            panic!("1e300 does not fit into NUMBER")
        };
        assert_eq!(text(ty::BINARY_DOUBLE, 0, &bytes).parse::<f64>().unwrap(), 1e300);
    }

    #[test]
    fn long_text_is_split_between_characters() {
        let long = "é日😀".repeat(20_000);
        let Bound::Later(kind, bytes) = bind(&Value::Text(long.clone()), Charset::Utf8, Charset::Utf16).unwrap() else {
            panic!("too long to be sent with the statement")
        };
        let pieces = pieces(kind, &bytes, Charset::Utf16).unwrap();
        assert!(pieces.len() > 1 && pieces.iter().all(|piece| piece.len() <= PIECE));
        assert_eq!(pieces.iter().map(|piece| Charset::Utf16.decode(piece).unwrap()).collect::<String>(), long);
        let wide = Value::Text("😀".repeat(1001));
        let Ok(Bound::Later(ty::NCLOB, bytes)) = bind(&wide, Charset::Utf8, Charset::Utf16) else {
            panic!("characters of more than 16 bits are sent as NCLOB")
        };
        assert_eq!(bytes.len(), 4004);
        assert!(matches!(bind(&wide, Charset::Utf8, Charset::Latin1), Ok(Bound::Later(ty::CLOB, _))));
        assert!(matches!(
            bind(&Value::Text("é".repeat(2000)), Charset::Utf8, Charset::Utf16),
            Ok(Bound::Inline(ty::VARCHAR, _))
        ));
    }

    #[test]
    fn row_addresses_follow_the_byte_order_of_the_server() {
        let little = [1, 0, 0, 0, 64, 0, 0, 0, 2, 0, 63, 0];
        let big = [0, 0, 0, 1, 0, 0, 0, 64, 0, 2, 0, 63];
        assert_eq!(rowid(&little, false).unwrap(), "AAAAABAACAAAABAAA/");
        assert_eq!(rowid(&big, true).unwrap(), "AAAAABAACAAAABAAA/");
        assert!(rowid(&big[1..], true).is_err());
    }
}
