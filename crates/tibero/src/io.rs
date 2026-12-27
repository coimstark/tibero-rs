use super::*;
use crate::{Column, Row, Type, Value, query::Execution};
use std::time::Instant;

/// Memory for one rowset. A result with wider rows is read in smaller rowsets.
const ROWSET_BYTES: usize = 16 * 1024 * 1024;
/// Longest wait that is passed to the client, in seconds. Longer ones mean "no limit".
const LONGEST_TIMEOUT: u64 = 10 * 365 * 24 * 3600;

/// How much one result may use.
///
/// More than this is always an error, never a shortened result. The defaults protect
/// `fetch_all`. A stream holds only a few batches at a time, so it can use
/// [`Limits::unlimited`].
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Rows of the result.
    pub rows: usize,
    /// Columns of the result.
    pub columns: usize,
    /// Largest value of an ordinary column, at most 1 MiB.
    pub cell_bytes: usize,
    /// Largest value of a CLOB, BLOB or other long column, which is read in pieces.
    pub large_bytes: usize,
    /// All values of the result together.
    pub bytes: usize,
    /// Rows that are fetched in one round trip.
    pub batch_size: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            rows: 10_000,
            columns: 1000,
            cell_bytes: 65_536,
            large_bytes: 1024 * 1024,
            bytes: 8 * 1024 * 1024,
            batch_size: 256,
        }
    }
}
impl Limits {
    /// No limit for the number of rows, the size of the result or the size of a large value.
    pub fn unlimited() -> Self {
        Self { rows: usize::MAX, large_bytes: usize::MAX, bytes: usize::MAX, ..Self::default() }
    }
    pub(crate) fn validate(self) -> Result<(), Error> {
        let Self { rows, columns, cell_bytes, large_bytes, bytes, batch_size } = self;
        if [rows, columns, cell_bytes, large_bytes, bytes, batch_size].contains(&0)
            || cell_bytes > 1024 * 1024
            || batch_size > 4096
        {
            return Err(Error::Input("Invalid Tibero result limits"));
        }
        Ok(())
    }
}

/// Seconds until the client gives up a statement. 0 is no limit.
fn timeout_seconds(remaining: std::time::Duration) -> usize {
    match remaining.as_secs().saturating_add(1) {
        seconds if seconds > LONGEST_TIMEOUT => 0,
        seconds => seconds as usize,
    }
}

struct Bound {
    bytes: Vec<u8>,
    integer: Option<Box<i64>>,
    float: Option<Box<f64>>,
    timestamp: Option<Box<SqlTimestamp>>,
    indicator: Box<SqlLen>,
    sql_type: i16,
    c_type: i16,
    precision: SqlULen,
    scale: i16,
}
impl Bound {
    fn new(value: &Value) -> Result<Self, Error> {
        value.validate()?;
        let mut bound = Self {
            bytes: vec![0],
            integer: None,
            float: None,
            timestamp: None,
            indicator: Box::new(0),
            sql_type: SQL_VARCHAR as i16,
            c_type: SQL_CHAR as i16,
            precision: 1,
            scale: 0,
        };
        match value {
            Value::Null(kind) => {
                *bound.indicator = SQL_NULL_DATA as _;
                bound.sql_type = match kind {
                    Type::Text => SQL_VARCHAR as i16,
                    Type::Clob => SQL_LONGVARCHAR as i16,
                    Type::Integer => SQL_BIGINT as i16,
                    Type::Float => SQL_DOUBLE as i16,
                    Type::Decimal => SQL_DECIMAL as i16,
                    Type::Binary => SQL_VARBINARY as i16,
                    Type::Blob => SQL_LONGVARBINARY as i16,
                    Type::Timestamp => SQL_TYPE_TIMESTAMP as i16,
                };
            }
            Value::Integer(v) => {
                bound.integer = Some(Box::new(*v));
                bound.c_type = SQL_C_SBIGINT as i16;
                bound.sql_type = SQL_BIGINT as i16;
                bound.precision = 19;
                *bound.indicator = 8;
            }
            Value::Float(v) => {
                bound.float = Some(Box::new(*v));
                bound.c_type = SQL_DOUBLE as i16;
                bound.sql_type = SQL_DOUBLE as i16;
                bound.precision = 15;
                *bound.indicator = 8;
            }
            Value::Timestamp(v) => {
                bound.timestamp = Some(Box::new(SqlTimestamp {
                    year: v.year(),
                    month: v.month().into(),
                    day: v.day().into(),
                    hour: v.hour().into(),
                    minute: v.minute().into(),
                    second: v.second().into(),
                    fraction: v.nanosecond() as _,
                }));
                bound.c_type = SQL_C_TYPE_TIMESTAMP as i16;
                bound.sql_type = SQL_TYPE_TIMESTAMP as i16;
                bound.precision = 29;
                bound.scale = 9;
                *bound.indicator = size_of::<SqlTimestamp>() as _;
            }
            Value::Binary(v) | Value::Blob(v) => {
                bound.bytes = v.clone();
                bound.bytes.push(0);
                bound.c_type = SQL_C_BINARY as i16;
                bound.sql_type = if matches!(value, Value::Blob(_)) { SQL_LONGVARBINARY } else { SQL_VARBINARY } as i16;
                bound.precision = v.len().max(1) as _;
                *bound.indicator = v.len() as _;
            }
            Value::Text(v) | Value::Clob(v) => {
                bound.bytes = v.as_bytes().to_vec();
                bound.bytes.push(0);
                bound.precision = v.len().max(1) as _;
                *bound.indicator = v.len() as _;
                if v.len() > 4000 || matches!(value, Value::Clob(_)) {
                    bound.sql_type = SQL_LONGVARCHAR as i16;
                }
            }
            Value::Decimal(v) => {
                bound.bytes = v.as_str().as_bytes().to_vec();
                bound.bytes.push(0);
                *bound.indicator = (bound.bytes.len() - 1) as _;
                bound.sql_type = SQL_DECIMAL as i16;
                // The text is what counts. These two only describe it, within what the type allows.
                let digits = v.as_str().bytes().filter(u8::is_ascii_digit).count();
                bound.precision = digits.min(38) as _;
                bound.scale = v.as_str().split_once('.').map_or(0, |(_, f)| f.len().min(38) as i16);
            }
        }
        Ok(bound)
    }
    fn pointer(&mut self) -> (SqlPointer, SqlLen) {
        if let Some(v) = self.integer.as_mut() {
            (v.as_mut() as *mut i64 as _, 8)
        } else if let Some(v) = self.float.as_mut() {
            (v.as_mut() as *mut f64 as _, 8)
        } else if let Some(v) = self.timestamp.as_mut() {
            (v.as_mut() as *mut SqlTimestamp as _, size_of::<SqlTimestamp>() as _)
        } else {
            (self.bytes.as_mut_ptr().cast(), self.bytes.len() as _)
        }
    }
}

struct RowsetBuffers {
    buffers: Vec<Vec<u8>>,
    indicators: Vec<Vec<SqlLen>>,
    fetched: Box<SqlULen>,
    statuses: Vec<u16>,
}
pub(crate) struct Prepared<'a> {
    handle: Handle,
    _bounds: Vec<Bound>,
    rowset: Option<RowsetBuffers>,
    _owner: PhantomData<&'a ()>,
}
impl Connection<'_> {
    pub(crate) fn autocommit(&self, enabled: bool) -> Result<(), Error> {
        // Scalar attribute values are encoded as pointer values by the vendor API.
        self.handle.check("autocommit", unsafe {
            (self.handle.api.SQLSetConnectAttr)(
                self.handle.raw,
                SQL_ATTR_AUTOCOMMIT as _,
                std::ptr::without_provenance_mut(if enabled {
                    SQL_AUTOCOMMIT_ON as _
                } else {
                    SQL_AUTOCOMMIT_OFF as _
                }),
                0,
            )
        })
    }
    pub(crate) fn end(&self, commit: bool) -> Result<(), Error> {
        self.handle.check(if commit { "commit" } else { "rollback" }, unsafe {
            (self.handle.api.SQLEndTran)(
                SQL_HANDLE_DBC as _,
                self.handle.raw,
                if commit { SQL_COMMIT as _ } else { SQL_ROLLBACK as _ },
            )
        })
    }
    /// Asks the server for one row. Any failure counts as a lost connection.
    pub(crate) fn alive(&self) -> bool {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        self.prepare("SELECT 1 FROM DUAL", &[], deadline)
            .and_then(|statement| {
                let result = statement
                    .handle
                    .check("check connection", unsafe { (self.handle.api.SQLExecute)(statement.handle.raw) })
                    .and_then(|()| {
                        statement
                            .handle
                            .check("check connection", unsafe { (self.handle.api.SQLFetch)(statement.handle.raw) })
                    });
                statement.finish(result)
            })
            .is_ok()
    }
    fn prepare_handle(&self, sql: &str, deadline: Instant) -> Result<(Handle, usize), Error> {
        let mut handle = self.handle.child(SQL_HANDLE_STMT)?;
        handle.cancellable(self.running());
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::Deadline);
        }
        for (attribute, value) in
            [(SQL_ATTR_ASYNC_ENABLE, SQL_ASYNC_ENABLE_OFF as usize), (SQL_QUERY_TIMEOUT, timeout_seconds(remaining))]
        {
            handle.check("statement attributes", unsafe {
                (self.handle.api.SQLSetStmtAttr)(handle.raw, attribute as _, std::ptr::without_provenance_mut(value), 0)
            })?;
        }
        let mut text = sql.as_bytes().to_vec();
        handle.check("prepare", unsafe {
            (self.handle.api.SQLPrepare)(handle.raw, text.as_mut_ptr(), text.len() as _)
        })?;
        let mut count = 0;
        // The server may report a mistake in the SQL text only now.
        handle.check("prepare", unsafe { (self.handle.api.SQLNumParams)(handle.raw, &mut count) })?;
        Ok((handle, usize::try_from(count).map_err(|_| Error::Decode("Invalid parameter count"))?))
    }
    pub(crate) fn inspect(&self, sql: &str, deadline: Instant) -> Result<(usize, Arc<[Column]>), Error> {
        let (mut handle, parameters) = self.prepare_handle(sql, deadline)?;
        let columns = describe(&handle, usize::MAX)?;
        handle.release()?;
        Ok((parameters, columns))
    }
    pub(crate) fn prepare(&self, sql: &str, values: &[Value], deadline: Instant) -> Result<Prepared<'_>, Error> {
        let bounds = values.iter().map(Bound::new).collect::<Result<Vec<_>, _>>()?;
        let (handle, count) = self.prepare_handle(sql, deadline)?;
        if count != values.len() {
            return Err(Error::Input("Parameter count mismatch"));
        }
        let mut prepared = Prepared { handle, _bounds: bounds, rowset: None, _owner: PhantomData };
        for (index, bound) in prepared._bounds.iter_mut().enumerate() {
            let (pointer, length) = bound.pointer();
            // All target buffers and indicators are heap-stable and outlive the statement.
            prepared.handle.check("bind parameter", unsafe {
                (self.handle.api.SQLBindParameter)(
                    prepared.handle.raw,
                    (index + 1) as _,
                    SQL_PARAM_INPUT as _,
                    bound.c_type,
                    bound.sql_type,
                    bound.precision,
                    bound.scale,
                    pointer,
                    length,
                    bound.indicator.as_mut(),
                )
            })?;
        }
        Ok(prepared)
    }
}

impl Prepared<'_> {
    fn finish<T>(mut self, result: Result<T, Error>) -> Result<T, Error> {
        match (result, self.handle.release()) {
            (Ok(v), Ok(())) => Ok(v),
            (Err(e), Ok(())) => Err(e),
            (Ok(_), Err(e)) => Err(Error::Cleanup {
                primary: Box::new(Error::Input("Statement completed but cleanup failed")),
                cleanup: Box::new(e),
            }),
            (Err(primary), Err(cleanup)) => {
                Err(Error::Cleanup { primary: Box::new(primary), cleanup: Box::new(cleanup) })
            }
        }
    }
    pub(crate) fn execute(self) -> Result<Execution, Error> {
        let result = self.execute_inner();
        self.finish(result)
    }
    /// Runs the statement. Returns the warning of a statement that succeeded with one.
    fn run(&self) -> Result<Option<Error>, Error> {
        let result = unsafe { (self.handle.api.SQLExecute)(self.handle.raw) };
        // A searched update or delete that found no row.
        if result == SQL_NO_DATA as i16 {
            return Ok(None);
        }
        match self.handle.check("execute", result) {
            Ok(()) => Ok(None),
            Err(warning) if succeeded(result) => Ok(Some(warning)),
            Err(error) => Err(error),
        }
    }
    fn execute_inner(&self) -> Result<Execution, Error> {
        let warning = self.run()?;
        let mut affected = 0;
        self.handle.check("row count", unsafe { (self.handle.api.SQLRowCount)(self.handle.raw, &mut affected) })?;
        Ok(Execution { rows_affected: u64::try_from(affected).ok(), warning })
    }
    pub(crate) fn fetch(
        mut self,
        limits: Limits,
        stop: impl Fn() -> bool,
        emit: impl FnMut(Batch) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let result = self.fetch_inner(limits, stop, emit);
        self.finish(result)
    }
    fn fetch_inner(
        &mut self,
        limits: Limits,
        stop: impl Fn() -> bool,
        mut emit: impl FnMut(Batch) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if stop() {
            return Err(Error::Canceled);
        }
        if let Some(warning) = self.run()? {
            tracing::warn!(%warning, "Tibero query succeeded with a warning");
        }
        let columns = describe(&self.handle, limits.columns)?;
        if columns.is_empty() {
            return Err(Error::Input("The statement returns no rows; use execute"));
        }
        emit(Batch::Columns(columns.clone()))?;
        let binary: Vec<_> = columns.iter().map(|column| is_binary(column.sql_type)).collect();
        let widths: Vec<_> = columns.iter().map(|column| cell_width(column, limits.cell_bytes)).collect();
        let row_bytes: usize = widths.iter().sum();
        // Bound buffers have a fixed size: long values, and rows too wide for one rowset,
        // are read value by value instead.
        if row_bytes > ROWSET_BYTES || columns.iter().any(|column| is_long(column.sql_type)) {
            return self.fetch_unbound(limits, columns, &binary, stop, emit);
        }
        let batch = limits.batch_size.min(ROWSET_BYTES / row_bytes);
        let count = columns.len();
        self.rowset = Some(RowsetBuffers {
            buffers: widths.iter().map(|width| vec![0u8; width * batch]).collect(),
            indicators: vec![vec![0 as SqlLen; batch]; count],
            fetched: Box::new(0),
            statuses: vec![0u16; batch],
        });
        let rowset = self.rowset.as_mut().expect("rowset allocated");
        // Prepared drops the statement before its bound rowset buffers on every exit.
        for (attribute, pointer) in [
            (SQL_ATTR_ROW_ARRAY_SIZE, std::ptr::without_provenance_mut(batch)),
            (SQL_ATTR_ROWS_FETCHED_PTR, (rowset.fetched.as_mut() as *mut SqlULen).cast()),
            (SQL_ATTR_ROW_STATUS_PTR, rowset.statuses.as_mut_ptr().cast()),
        ] {
            self.handle.check("rowset attributes", unsafe {
                (self.handle.api.SQLSetStmtAttr)(self.handle.raw, attribute as _, pointer, 0)
            })?;
        }
        for column in 0..count {
            self.handle.check("bind rowset", unsafe {
                (self.handle.api.SQLBindCol)(
                    self.handle.raw,
                    (column + 1) as _,
                    if binary[column] { SQL_C_BINARY as _ } else { SQL_CHAR as _ },
                    rowset.buffers[column].as_mut_ptr().cast(),
                    widths[column] as _,
                    rowset.indicators[column].as_mut_ptr(),
                )
            })?;
        }
        let mut budget = Budget::new(limits);
        loop {
            if stop() {
                return Err(Error::Canceled);
            }
            let result = unsafe { (self.handle.api.SQLFetch)(self.handle.raw) };
            if result == SQL_NO_DATA as i16 {
                break;
            }
            self.handle.check("fetch rowset", result)?;
            if *rowset.fetched == 0 || *rowset.fetched as usize > batch {
                return Err(Error::Decode("Invalid fetched row count"));
            }
            let mut rows = Vec::with_capacity(*rowset.fetched as usize);
            for row in 0..*rowset.fetched as usize {
                if rowset.statuses[row] != SQL_ROW_SUCCESS as u16 {
                    return Err(Error::Decode("Rowset row failed"));
                }
                budget.row(count)?;
                let mut values = Vec::with_capacity(count);
                for column in 0..count {
                    let length = rowset.indicators[column][row];
                    let value = if length == SQL_NULL_DATA as _ {
                        Value::Null(if binary[column] { Type::Binary } else { Type::Text })
                    } else {
                        let length = usize::try_from(length).map_err(|_| Error::Decode("Invalid value length"))?;
                        // The last byte is for the terminator of text.
                        if length >= widths[column] {
                            return Err(Error::Decode("Cell truncated"));
                        }
                        budget.bytes(length)?;
                        let start = row * widths[column];
                        let bytes = rowset.buffers[column][start..start + length].to_vec();
                        decode(bytes, binary[column])?
                    };
                    values.push(value);
                }
                rows.push(Row { columns: columns.clone(), values });
            }
            emit(Batch::Rows(rows))?;
        }
        Ok(())
    }

    /// One row at a time, each value read with `SQLGetData` in column order.
    fn fetch_unbound(
        &self,
        limits: Limits,
        columns: Arc<[Column]>,
        binary: &[bool],
        stop: impl Fn() -> bool,
        mut emit: impl FnMut(Batch) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut budget = Budget::new(limits);
        let mut buffer = vec![0u8; PIECE_BYTES];
        let (mut rows, mut held) = (Vec::new(), 0usize);
        loop {
            if stop() {
                return Err(Error::Canceled);
            }
            let result = unsafe { (self.handle.api.SQLFetch)(self.handle.raw) };
            if result == SQL_NO_DATA as i16 {
                break;
            }
            self.handle.check("fetch row", result)?;
            budget.row(binary.len())?;
            let mut values = Vec::with_capacity(binary.len());
            for (column, &binary) in binary.iter().enumerate() {
                let value = self.read_value(column, binary, limits, &mut budget, &mut buffer, &stop)?;
                values.push(match value {
                    Some(bytes) => {
                        held += bytes.len();
                        decode(bytes, binary)?
                    }
                    None if binary => Value::Null(Type::Binary),
                    None => Value::Null(Type::Text),
                });
            }
            rows.push(Row { columns: columns.clone(), values });
            if rows.len() >= limits.batch_size || held >= 1024 * 1024 {
                emit(Batch::Rows(std::mem::take(&mut rows)))?;
                held = 0;
            }
        }
        if !rows.is_empty() {
            emit(Batch::Rows(rows))?;
        }
        Ok(())
    }

    fn read_value(
        &self,
        column: usize,
        binary: bool,
        limits: Limits,
        budget: &mut Budget,
        buffer: &mut [u8],
        stop: &impl Fn() -> bool,
    ) -> Result<Option<Vec<u8>>, Error> {
        let mut value = Vec::new();
        let mut announced = None;
        loop {
            if stop() {
                return Err(Error::Canceled);
            }
            // 0xFF never occurs in UTF-8, so the terminator the vendor writes stays findable
            // even if the text itself contains NUL.
            buffer.fill(0xFF);
            let mut length: SqlLen = 0;
            let result = unsafe {
                (self.handle.api.SQLGetData)(
                    self.handle.raw,
                    (column + 1) as _,
                    if binary { SQL_C_BINARY as _ } else { SQL_CHAR as _ },
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as _,
                    &mut length,
                )
            };
            if result == SQL_NO_DATA as i16 {
                break;
            }
            let more = result == SQL_SUCCESS_WITH_INFO as i16
                && driver_error(self.handle.api, "read value", result, Some(&self.handle)).sqlstate() == Some("01004");
            if !more {
                self.handle.check("read value", result)?;
            }
            if length == SQL_NULL_DATA as _ {
                return Ok(None);
            }
            let piece = piece_length(buffer, length, binary, more)?;
            if announced.is_none() {
                announced = Some(usize::try_from(length).ok());
            }
            if value.len() + piece > limits.large_bytes.max(limits.cell_bytes) {
                return Err(Error::Input("Value is larger than the result limit"));
            }
            budget.bytes(piece)?;
            value.extend_from_slice(&buffer[..piece]);
            if !more {
                break;
            }
        }
        // The first call names the size of the whole value: a short one must not pass as complete.
        if let Some(Some(total)) = announced
            && total != value.len()
        {
            return Err(Error::Decode("Value arrived incomplete"));
        }
        Ok(Some(value))
    }
}

/// What a running query sends: the columns once, then the rows.
pub(crate) enum Batch {
    Columns(Arc<[Column]>),
    Rows(Vec<Row>),
}

fn is_binary(sql_type: i16) -> bool {
    [SQL_BINARY, SQL_VARBINARY, SQL_LONGVARBINARY, SQL_BLOB].contains(&sql_type.into())
}

fn is_long(sql_type: i16) -> bool {
    [SQL_LONGVARCHAR, SQL_LONGVARBINARY, SQL_WLONGVARCHAR, SQL_BLOB, SQL_CLOB].contains(&sql_type.into())
}

/// Buffer for one cell, with the terminator. A value that does not fit is an error, so this
/// may be generous but never has to be exact.
fn cell_width(column: &Column, limit: usize) -> usize {
    let declared = usize::try_from(column.size).unwrap_or(limit);
    let bytes = match i32::from(column.sql_type) {
        _ if declared == 0 => limit,
        // The size may count characters, which have up to four bytes.
        SQL_CHAR | SQL_VARCHAR | SQL_WCHAR | SQL_WVARCHAR => declared.saturating_mul(4).max(256),
        SQL_BINARY | SQL_VARBINARY => declared,
        // The text of a number or of a date.
        SQL_NUMERIC..=SQL_TIMESTAMP | SQL_BIGINT | SQL_BFLOAT | SQL_BDOUBLE => 512,
        SQL_TYPE_DATE..=SQL_TYPE_TIMESTAMP => 512,
        _ => limit,
    };
    bytes.min(limit) + 1
}

/// The result columns of a prepared statement. There are none if it returns no rows.
fn describe(handle: &Handle, limit: usize) -> Result<Arc<[Column]>, Error> {
    let mut count = 0;
    handle.check("column count", unsafe { (handle.api.SQLNumResultCols)(handle.raw, &mut count) })?;
    let count = usize::try_from(count).map_err(|_| Error::Decode("Invalid column count"))?;
    if count > limit {
        return Err(Error::Input("The result has more columns than the limit"));
    }
    (1..=count).map(|number| describe_column(handle, number as _)).collect()
}

fn describe_column(handle: &Handle, number: SqlUSmallInt) -> Result<Column, Error> {
    let mut name = [0u8; 1024];
    let (mut length, mut sql_type, mut size, mut scale, mut nullable) = (0, 0, 0, 0, 0);
    handle.check("column metadata", unsafe {
        (handle.api.SQLDescribeCol)(
            handle.raw,
            number,
            name.as_mut_ptr(),
            name.len() as _,
            &mut length,
            &mut sql_type,
            &mut size,
            &mut scale,
            &mut nullable,
        )
    })?;
    if length <= 0 || length as usize >= name.len() {
        return Err(Error::Decode("Column name truncated"));
    }
    let name = std::str::from_utf8(&name[..length as usize])
        .map_err(|_| Error::Decode("Column name is not UTF-8"))?
        .to_owned();
    #[allow(clippy::useless_conversion, clippy::unnecessary_cast)] // Differs by platform.
    Ok(Column {
        name,
        type_name: type_name(handle, number),
        sql_type,
        size: size as u64,
        scale,
        nullable: match nullable as u32 {
            SQL_NO_NULLS => Some(false),
            SQL_NULLABLE => Some(true),
            _ => None,
        },
    })
}

fn type_name(handle: &Handle, number: SqlUSmallInt) -> Option<String> {
    let mut text = [0u8; 128];
    let (mut length, mut numeric) = (0, 0);
    let result = unsafe {
        (handle.api.SQLColAttribute?)(
            handle.raw,
            number,
            SQL_DESC_TYPE_NAME as _,
            text.as_mut_ptr().cast(),
            text.len() as _,
            &mut length,
            &mut numeric,
        )
    };
    let text = text.get(..usize::try_from(length).ok()?)?;
    let name = std::str::from_utf8(text).ok()?.trim_matches(|ch: char| ch == '\0' || ch.is_whitespace());
    // The client translates these to ODBC names. `NUMBER` without a precision becomes
    // `DOUBLE PRECISION`, although it is exact.
    let name = match name {
        "DECIMAL" | "NUMERIC" | "DOUBLE PRECISION" => "NUMBER",
        "NVARCHAR" => "NVARCHAR2",
        name => name,
    };
    (succeeded(result) && !name.is_empty()).then(|| name.to_owned())
}

const PIECE_BYTES: usize = 64 * 1024;

/// Bytes of the value in the buffer after one `SQLGetData` call.
fn piece_length(buffer: &[u8], length: SqlLen, binary: bool, more: bool) -> Result<usize, Error> {
    let piece = if !more {
        usize::try_from(length).map_err(|_| Error::Decode("Invalid value length"))?
    } else if binary {
        buffer.len()
    } else {
        buffer
            .iter()
            .rposition(|byte| *byte != 0xFF)
            .filter(|end| buffer[*end] == 0)
            .ok_or(Error::Decode("Value piece has no terminator"))?
    };
    if piece > buffer.len() || (more && piece == 0) {
        return Err(Error::Decode("Invalid value piece"));
    }
    Ok(piece)
}

fn decode(bytes: Vec<u8>, binary: bool) -> Result<Value, Error> {
    if binary {
        return Ok(Value::Binary(bytes));
    }
    String::from_utf8(bytes).map(Value::Text).map_err(|_| Error::Decode("Value is not UTF-8"))
}

/// What one result may still use.
pub(crate) struct Budget {
    limits: Limits,
    rows: usize,
    bytes: usize,
}
impl Budget {
    pub(crate) fn new(limits: Limits) -> Self {
        Self { limits, rows: 0, bytes: 0 }
    }
    pub(crate) fn row(&mut self, columns: usize) -> Result<(), Error> {
        self.rows += 1;
        if self.rows > self.limits.rows {
            return Err(Error::Input("Result row limit exceeded"));
        }
        self.bytes(columns * size_of::<Value>() + size_of::<Row>())
    }
    pub(crate) fn bytes(&mut self, bytes: usize) -> Result<(), Error> {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > self.limits.bytes {
            return Err(Error::Input("Result byte limit exceeded"));
        }
        Ok(())
    }
}

impl Drop for Prepared<'_> {
    fn drop(&mut self) {
        let failed = self.handle.release().is_err() || self.handle.failed_cleanup.get();
        if failed {
            // A failed foreign free may retain pointers. Quarantine until process exit;
            // the owning pool fails closed instead of reusing an uncertain handle.
            std::mem::forget(std::mem::take(&mut self._bounds));
            if let Some(buffers) = self.rowset.take() {
                std::mem::forget(buffers);
            }
        }
    }
}

#[cfg(test)]
mod piece_tests {
    use super::*;
    #[test]
    fn text_pieces_end_at_the_terminator_even_after_a_nul_or_a_split_character() {
        let mut buffer = [0xFFu8; 8];
        buffer[..5].copy_from_slice(b"a\0bc\0");
        assert_eq!(piece_length(&buffer, 100, false, true).unwrap(), 4);
        assert_eq!(piece_length(&buffer, 4, false, false).unwrap(), 4);
        assert_eq!(piece_length(&buffer, 100, true, true).unwrap(), 8);
        assert!(piece_length(&[0xFF; 8], 100, false, true).is_err());
        assert!(piece_length(&[0xFF; 8], 9, false, false).is_err());
        assert!(piece_length(&[0xFF; 8], -4, false, false).is_err());
    }
}
