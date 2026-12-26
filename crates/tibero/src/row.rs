use crate::{Error, Result, Timestamp};
use std::sync::Arc;

/// Type of a parameter, needed to bind NULL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Type {
    /// `VARCHAR` and other text.
    Text,
    /// `CLOB`.
    Clob,
    /// `BLOB`.
    Blob,
    /// `DATE` and `TIMESTAMP`.
    Timestamp,
    /// Whole numbers.
    Integer,
    /// Floating point numbers.
    Float,
    /// Exact numbers.
    Decimal,
    /// `RAW`.
    Binary,
}

/// A parameter or a cell.
///
/// Cells arrive as `Text`, `Binary` or `Null`: numbers and dates keep every digit that the
/// server sent, and [`Row::try_get`] converts them exactly or fails.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub enum Value {
    /// No value.
    Null(Type),
    /// Text, and every cell that is not binary.
    Text(String),
    /// Parameter for a `CLOB`.
    Clob(String),
    /// Whole number.
    Integer(i64),
    /// Floating point number.
    Float(f64),
    /// Exact number.
    Decimal(Decimal),
    /// Parameter for a `RAW`, and every binary cell.
    Binary(Vec<u8>),
    /// Parameter for a `BLOB`.
    Blob(Vec<u8>),
    /// Date and time.
    Timestamp(Timestamp),
}

/// Shows the kind and the size, never the content.
impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Null(kind) => write!(f, "Null({kind:?})"),
            Self::Text(value) => write!(f, "Text({} bytes)", value.len()),
            Self::Clob(value) => write!(f, "Clob({} bytes)", value.len()),
            Self::Binary(value) => write!(f, "Binary({} bytes)", value.len()),
            Self::Blob(value) => write!(f, "Blob({} bytes)", value.len()),
            Self::Integer(_) => f.write_str("Integer(..)"),
            Self::Float(_) => f.write_str("Float(..)"),
            Self::Decimal(_) => f.write_str("Decimal(..)"),
            Self::Timestamp(_) => f.write_str("Timestamp(..)"),
        }
    }
}

impl Value {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Text(v) | Self::Clob(v) => v.len(),
            Self::Binary(v) | Self::Blob(v) => v.len(),
            Self::Decimal(v) => v.as_str().len(),
            Self::Integer(_) | Self::Float(_) => 8,
            Self::Timestamp(_) => 16,
            Self::Null(_) => 0,
        }
    }
    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::Clob(value) | Self::Text(value) if value.contains('\0') => {
                Err(Error::Input("Text parameter contains NUL"))
            }
            Self::Float(value) if !value.is_finite() => Err(Error::Input("Non-finite float parameter")),
            _ => Ok(()),
        }
    }
}

/// Text for a `CLOB` column. Ordinary strings of more than 4000 bytes are sent the same way.
#[derive(Clone, PartialEq, Eq)]
pub struct Clob(pub String);
impl Parameter for Clob {
    fn into_value(self) -> Value {
        Value::Clob(self.0)
    }
    fn sql_type() -> Type {
        Type::Clob
    }
}

/// Bytes for a `BLOB` column. Plain `Vec<u8>` is sent as `RAW`.
#[derive(Clone, PartialEq, Eq)]
pub struct Blob(pub Vec<u8>);
impl Parameter for Blob {
    fn into_value(self) -> Value {
        Value::Blob(self.0)
    }
    fn sql_type() -> Type {
        Type::Blob
    }
}

/// An exact decimal number, kept as text.
#[derive(Clone, PartialEq, Eq)]
pub struct Decimal(String);
impl Decimal {
    /// Reads digits with an optional sign and point. `.5` becomes `0.5`; nothing else changes.
    ///
    /// Fails for more than 40 significant digits, which `NUMBER` could not hold exactly.
    pub fn parse(value: &str) -> Result<Self> {
        const INVALID: Error = Error::Decode("Expected an exact decimal number with at most 40 significant digits");
        let unsigned = value.strip_prefix(['-', '+']).unwrap_or(value);
        let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
        if unsigned.is_empty() {
            return Err(INVALID);
        }
        let digits = [whole, fraction].concat();
        if fraction.is_empty()
            || digits.len() > 300
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
            || digits.trim_matches('0').len() > 40
        {
            return Err(INVALID);
        }
        let sign = if value.starts_with('-') { "-" } else { "" };
        Ok(Self(match whole {
            "" => format!("{sign}0{unsigned}"),
            _ => format!("{sign}{unsigned}"),
        }))
    }
    /// The number as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A type that can be bound to a `?` in a statement.
pub trait Parameter {
    /// The value to send.
    fn into_value(self) -> Value;
    /// The type to use for `NULL`.
    fn sql_type() -> Type;
}
impl Parameter for String {
    fn into_value(self) -> Value {
        Value::Text(self)
    }
    fn sql_type() -> Type {
        Type::Text
    }
}
impl Parameter for &str {
    fn into_value(self) -> Value {
        Value::Text(self.into())
    }
    fn sql_type() -> Type {
        Type::Text
    }
}
impl Parameter for i64 {
    fn into_value(self) -> Value {
        Value::Integer(self)
    }
    fn sql_type() -> Type {
        Type::Integer
    }
}
impl Parameter for i32 {
    fn into_value(self) -> Value {
        Value::Integer(self.into())
    }
    fn sql_type() -> Type {
        Type::Integer
    }
}
impl Parameter for bool {
    fn into_value(self) -> Value {
        Value::Integer(i64::from(self))
    }
    fn sql_type() -> Type {
        Type::Integer
    }
}
impl Parameter for f64 {
    fn into_value(self) -> Value {
        Value::Float(self)
    }
    fn sql_type() -> Type {
        Type::Float
    }
}
impl Parameter for Vec<u8> {
    fn into_value(self) -> Value {
        Value::Binary(self)
    }
    fn sql_type() -> Type {
        Type::Binary
    }
}
impl Parameter for Decimal {
    fn into_value(self) -> Value {
        Value::Decimal(self)
    }
    fn sql_type() -> Type {
        Type::Decimal
    }
}
impl<T: Parameter> Parameter for Option<T> {
    fn into_value(self) -> Value {
        self.map_or(Value::Null(T::sql_type()), Parameter::into_value)
    }
    fn sql_type() -> Type {
        T::sql_type()
    }
}

/// What the server says about a result column.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Column {
    /// Name or alias. Several columns can have the same.
    pub name: String,
    /// Type name of the server, for example `NUMBER`. `None` if the client cannot tell.
    pub type_name: Option<String>,
    /// Type code of tbCLI, see the `SQL_*` constants of `tibero-sys`.
    pub sql_type: i16,
    /// Length or precision as declared. 0 if there is none.
    pub size: u64,
    /// Digits after the point. 0 if there is no scale.
    pub scale: i16,
    /// `None` if the server does not say.
    pub nullable: Option<bool>,
}

/// One row of a result.
#[derive(Clone)]
pub struct Row {
    pub(crate) columns: Arc<[Column]>,
    pub(crate) values: Vec<Value>,
}
impl Row {
    /// All cells as text by column name. Fails for binary cells and repeated names.
    pub fn into_text_map(self) -> Result<std::collections::HashMap<String, Option<String>>> {
        if (1..self.columns.len()).any(|i| self.columns[..i].iter().any(|c| c.name == self.columns[i].name)) {
            return Err(Error::Decode("Ambiguous column name"));
        }
        self.columns
            .iter()
            .map(|column| column.name.clone())
            .zip(self.values)
            .map(|(name, value)| match value {
                Value::Text(text) | Value::Clob(text) => Ok((name, Some(text))),
                Value::Null(_) => Ok((name, None)),
                _ => Err(Error::Decode("Expected text projection")),
            })
            .collect()
    }
    /// The columns, in the order of the cells.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }
    /// The cells in column order, without any conversion.
    pub fn values(&self) -> &[Value] {
        &self.values
    }
    /// The cells in column order.
    pub fn into_values(self) -> Vec<Value> {
        self.values
    }
    /// Fails when several columns have this name; read those with [`Row::try_get_at`].
    pub fn try_get<T: FromValue>(&self, name: &str) -> Result<T> {
        let mut found = (0..self.columns.len()).filter(|i| self.columns[*i].name == name);
        let index = found.next().ok_or(Error::Decode("Column not found"))?;
        if found.next().is_some() {
            return Err(Error::Decode("Ambiguous column name"));
        }
        self.try_get_at(index)
    }
    /// The cell at this position, counted from 0.
    pub fn try_get_at<T: FromValue>(&self, index: usize) -> Result<T> {
        T::from_value(self.values.get(index).ok_or(Error::Decode("Column index out of bounds"))?)
    }
}
/// A type that a cell can be converted to.
pub trait FromValue: Sized {
    /// Converts the cell exactly, or fails.
    fn from_value(value: &Value) -> Result<Self>;
}
impl FromValue for String {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Text(v) | Value::Clob(v) => Ok(v.clone()),
            _ => Err(Error::Decode("Expected non-null text")),
        }
    }
}
impl FromValue for Vec<u8> {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Binary(v) | Value::Blob(v) => Ok(v.clone()),
            _ => Err(Error::Decode("Expected non-null binary")),
        }
    }
}
impl FromValue for i64 {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Integer(v) => Ok(*v),
            Value::Text(v) | Value::Clob(v) => v.parse().map_err(|_| Error::Decode("Invalid exact signed integer")),
            _ => Err(Error::Decode("Expected non-null integer")),
        }
    }
}
impl FromValue for i32 {
    fn from_value(value: &Value) -> Result<Self> {
        i64::from_value(value)?.try_into().map_err(|_| Error::Decode("Integer out of range"))
    }
}
impl FromValue for bool {
    fn from_value(value: &Value) -> Result<Self> {
        match i64::from_value(value)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::Decode("Boolean must be zero or one")),
        }
    }
}
impl FromValue for Decimal {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Decimal(v) => Ok(v.clone()),
            Value::Text(v) | Value::Clob(v) => Self::parse(v),
            _ => Err(Error::Decode("Expected exact decimal")),
        }
    }
}
impl FromValue for f64 {
    fn from_value(value: &Value) -> Result<Self> {
        let number = match value {
            Value::Float(v) => *v,
            Value::Text(v) | Value::Clob(v) => v.parse().map_err(|_| Error::Decode("Invalid floating point value"))?,
            _ => return Err(Error::Decode("Expected non-null float")),
        };
        if number.is_finite() { Ok(number) } else { Err(Error::Decode("Non-finite float")) }
    }
}
impl<T: FromValue> FromValue for Option<T> {
    fn from_value(value: &Value) -> Result<Self> {
        if matches!(value, Value::Null(_)) { Ok(None) } else { T::from_value(value).map(Some) }
    }
}
/// A type that is made from a whole row, for [`query_as`](crate::query_as).
pub trait FromRow: Sized {
    /// Reads the columns that the type needs.
    fn from_row(row: &Row) -> Result<Self>;
}
impl FromRow for Row {
    fn from_row(row: &Row) -> Result<Self> {
        Ok(row.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns(names: &[&str]) -> Arc<[Column]> {
        names
            .iter()
            .map(|name| Column {
                name: name.to_string(),
                type_name: None,
                sql_type: 12,
                size: 0,
                scale: 0,
                nullable: None,
            })
            .collect()
    }

    #[test]
    fn exact_values_and_nulls_do_not_coerce_lossily() {
        let row = Row {
            columns: columns(&["ID", "AMOUNT", "NULL"]),
            values: vec![
                Value::Text("9007199254740993".into()),
                Value::Text("12345678901234567890.12345678".into()),
                Value::Null(Type::Integer),
            ],
        };
        assert_eq!(row.try_get::<i64>("ID").unwrap(), 9007199254740993);
        assert_eq!(row.try_get::<Decimal>("AMOUNT").unwrap().as_str(), "12345678901234567890.12345678");
        assert_eq!(row.try_get::<Option<i64>>("NULL").unwrap(), None);
        assert!(row.try_get::<i64>("NULL").is_err());
        assert!(row.try_get::<i32>("ID").is_err());
        assert!(Decimal::parse("NaN").is_err());
        for invalid in ["", "-", ".", "1.", "1.2.3", "1e5", &"9".repeat(41)] {
            assert!(Decimal::parse(invalid).is_err(), "{invalid:?}");
        }
        assert_eq!(Decimal::parse("-.05").unwrap().as_str(), "-0.05");
        assert_eq!(Decimal::parse("+1.50").unwrap().as_str(), "1.50");
        assert!(Decimal::parse(&format!("1{}", "0".repeat(125))).is_ok());
        assert!(Decimal::parse(&format!(".{}1", "0".repeat(125))).is_ok());
    }
    #[test]
    fn repeated_names_are_read_by_position_only() {
        let row = Row {
            columns: columns(&["ID", "ID", "NOTE"]),
            values: ["1", "2", "secret"].map(|v| Value::Text(v.into())).to_vec(),
        };
        assert_eq!(row.try_get_at::<i64>(0).unwrap(), 1);
        assert_eq!(row.try_get_at::<i64>(1).unwrap(), 2);
        assert_eq!(row.try_get::<String>("NOTE").unwrap(), "secret");
        assert!(row.try_get::<i64>("ID").is_err());
        assert!(!format!("{:?}", row.values()).contains("secret"), "values must not reach logs");
        assert!(row.into_text_map().is_err());
    }
}
