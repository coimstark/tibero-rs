//! Tibero's network protocol, without the vendor client. `docs/protocol.md` describes it.

mod charset;
mod link;
mod login;
pub(crate) mod sql;
#[cfg(feature = "tls")]
mod tls;
mod values;
mod wire;

use crate::native::{Batch, Budget, Limits, Running};
use crate::settings::Address;
use crate::{Column, Error, Execution, Row, Value};
use charset::Charset;
use link::{Input, Message, connection_error, failure};
use std::cell::{Cell as Flag, RefCell};
use std::sync::Arc;
use std::time::{Duration, Instant};
use values::{Bound, Cell, FIELD_BYTES, Field, bind, cell, pieces, ty};
use wire::{MALFORMED, Reader, Request, kind};

pub(crate) use link::Link;

/// How long the server may take to confirm a cancellation, or to send the rest of a message.
const GRACE: Duration = Duration::from_secs(20);
/// For requests that do not run a statement of the caller.
const CONTROL: Duration = Duration::from_secs(60);
/// Memory for the rows of one answer.
const FETCH_BYTES: usize = 8 * 1024 * 1024;
/// The server sends about 64 KiB of rows for each answer, whatever the requested number is. So
/// many answers can be on their way, so that a distant server is not asked for each of them.
const AHEAD: i32 = 16;
/// One piece of a large object.
const LARGE_PIECE: usize = 256 * 1024;
/// The error number for "canceled by the user".
const CANCELED: i32 = -12_040;
/// The error number for a wrong user name or password.
const REFUSED: i32 = -17_001;

/// One session.
pub(crate) struct Connection {
    link: Arc<Link>,
    input: RefCell<Input>,
    running: Arc<Running>,
    charset: Charset,
    national: Charset,
    /// Byte order of row addresses, the only values that depend on it.
    big_endian: bool,
    /// Older servers send nothing after a changed session setting.
    answers_twice: bool,
    autocommit: Flag<bool>,
    /// Set when the two sides may no longer agree on what comes next.
    broken: Flag<bool>,
}

impl Connection {
    pub(crate) fn open(
        address: &Address,
        user: &str,
        password: &str,
        timeout: Duration,
        running: &Arc<Running>,
    ) -> Result<Self, Error> {
        login::connect(address, user, password, timeout, running)
    }

    fn lose(&self, operation: &'static str, error: &std::io::Error) -> Error {
        tracing::warn!(operation, kind = ?error.kind(), "the connection to Tibero failed");
        self.broken.set(true);
        self.link.close();
        connection_error(operation, error)
    }

    fn send(&self, operation: &'static str, request: Request) -> Result<(), Error> {
        let bytes = request.finish()?;
        if self.broken.get() {
            return Err(failure(operation, "08003", "the connection was lost before".to_owned()));
        }
        self.link.send(&bytes).map_err(|error| self.lose(operation, &error))
    }

    /// Waits for the next message. When the time is up, the server is asked to stop.
    fn receive(&self, operation: &'static str, deadline: Instant) -> Result<Message, Error> {
        let mut input = self.input.borrow_mut();
        let mut wait = input.wait(&self.link, deadline);
        if wait.as_ref().is_err_and(|error| error.kind() == std::io::ErrorKind::TimedOut) && self.running.cancel_now() {
            wait = input.wait(&self.link, Instant::now() + GRACE);
        }
        let message = wait.and_then(|()| input.message(&self.link, Instant::now() + GRACE));
        drop(input);
        let message = message.map_err(|error| self.lose(operation, &error))?;
        match message.kind {
            kind::FAILED => {
                let (error, disconnected) = server_error(operation, &message.body, self.charset);
                if disconnected {
                    self.broken.set(true);
                }
                Err(error)
            }
            _ => Ok(message),
        }
    }

    fn call(&self, operation: &'static str, request: Request, deadline: Instant) -> Result<Message, Error> {
        self.send(operation, request)?;
        self.receive(operation, deadline)
    }

    /// A request whose only good answer is `expected`.
    fn expect(
        &self,
        operation: &'static str,
        request: Request,
        expected: u32,
        deadline: Instant,
    ) -> Result<Vec<u8>, Error> {
        let message = self.call(operation, request, deadline)?;
        if message.kind == expected { Ok(message.body) } else { Err(self.confused(operation)) }
    }

    /// An answer that does not fit the request. Nothing after it can be trusted.
    fn confused(&self, operation: &'static str) -> Error {
        self.broken.set(true);
        failure(operation, "08P01", "the server sent an unexpected answer".to_owned())
    }

    /// The rows, which follow after their message.
    fn rows(&self, reader: &mut Reader<'_>) -> Result<Rows, Error> {
        let (count, complete, size) = (reader.u32()? as usize, reader.u32()? != 0, reader.u32()? as usize);
        let bytes = self
            .input
            .borrow_mut()
            .bytes(&self.link, size, Instant::now() + GRACE)
            .map_err(|error| self.lose("fetch", &error))?;
        Ok(Rows { count, complete, bytes })
    }

    /// The next of the answers to a fetch. The last rows and an error end them early.
    fn answer(&self, coming: &mut i32, deadline: Instant) -> Result<Rows, Error> {
        let message = self.receive("fetch", deadline).inspect_err(|_| *coming = 0)?;
        if message.kind != kind::FETCHED {
            return Err(self.confused("fetch"));
        }
        *coming -= 1;
        self.rows(&mut Reader::new(&message.body)).inspect_err(|_| self.broken.set(true))
    }

    pub(crate) fn autocommit(&self, enabled: bool) -> Result<(), Error> {
        // Each statement says whether it is committed at once.
        self.autocommit.set(enabled);
        Ok(())
    }

    pub(crate) fn end(&self, commit: bool) -> Result<(), Error> {
        let (operation, request) = match commit {
            true => ("commit", Request::new(kind::COMMIT)),
            false => ("rollback", Request::new(kind::ROLLBACK).bytes(b"")),
        };
        self.expect(operation, request, kind::OK, Instant::now() + CONTROL).map(drop)
    }

    /// The connection cannot be used any more.
    pub(crate) fn broken(&self) -> bool {
        self.broken.get()
    }

    /// Asks the server for a sign of life. Any failure counts as a lost connection.
    pub(crate) fn alive(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        !self.broken.get()
            && self.expect("check connection", Request::new(kind::PING).u32(0), kind::OK, deadline).is_ok()
    }

    pub(crate) fn close(self) -> Result<(), Error> {
        // The server ends the session in any case when the connection is closed.
        if self.send("disconnect", Request::new(kind::CLOSE_SESSION).u32(0)).is_ok() {
            let _ = self.input.borrow_mut().wait(&self.link, Instant::now() + Duration::from_secs(1));
        }
        Ok(())
    }

    /// Makes sure that a cancellation which came too late does not hit the next statement.
    fn settle(&self) {
        if self.running.finish() && !self.broken.get() && !self.alive() && !self.alive() {
            self.broken.set(true);
        }
    }

    pub(crate) fn inspect(&self, sql: &str, deadline: Instant) -> Result<(usize, Arc<[Column]>), Error> {
        let result = self.plan(sql, deadline).map(|plan| (plan.parameters, plan.columns()));
        self.settle();
        result
    }

    pub(crate) fn prepare(&self, sql: &str, values: &[Value], deadline: Instant) -> Result<Prepared<'_>, Error> {
        let bounds =
            values.iter().map(|value| bind(value, self.charset, self.national)).collect::<Result<Vec<_>, _>>()?;
        let plan = self.plan(sql, deadline).inspect_err(|_| self.settle())?;
        if plan.parameters != values.len() {
            return Err(Error::Input("Parameter count mismatch"));
        }
        Ok(Prepared { connection: self, plan, bounds, sql: sql.to_owned(), deadline })
    }

    fn plan(&self, sql: &str, deadline: Instant) -> Result<Plan, Error> {
        if sql::is_block(sql) {
            let fields = Fields { all: Vec::new(), visible: 0 };
            return Ok(Plan { parameters: sql::parameters(sql), fields });
        }
        let request = Request::new(kind::PREPARE).bytes(&sql::encode(sql, self.charset)?);
        let body = self.expect("prepare", request, kind::PREPARED, deadline)?;
        let mut reader = Reader::new(&body);
        reader.take(12)?;
        let (parameters, definition, hidden) = (reader.u32()?, reader.u32()? == 1, reader.u32()?);
        reader.bytes()?;
        let fields = self.fields(&mut reader, hidden)?;
        // Marks inside the definition of a procedure or a trigger are not parameters.
        Ok(Plan { parameters: if definition { 0 } else { parameters as usize }, fields })
    }

    fn fields(&self, reader: &mut Reader<'_>, hidden: u32) -> Result<Fields, Error> {
        let count = reader.count(FIELD_BYTES)?;
        let all = (0..count).map(|_| Field::read(reader, self.charset)).collect::<Result<Vec<_>, _>>()?;
        let visible = count.checked_sub(hidden as usize).ok_or(MALFORMED)?;
        Ok(Fields { all, visible })
    }

    fn close_cursor(&self, cursor: u32) -> Result<(), Error> {
        let request = Request::new(kind::CLOSE_CURSOR).u32(cursor);
        self.expect("close cursor", request, kind::OK, Instant::now() + CONTROL).map(drop)
    }

    /// The whole of a large object, or an error if it is larger than `limit`.
    fn large(&self, binary: bool, locator: &[u8], limit: usize, deadline: Instant) -> Result<Vec<u8>, Error> {
        const TOO_LARGE: Error = Error::Input("Value is larger than the result limit");
        // Text has at least one byte of UTF-8 for two bytes of UTF-16.
        let limit = if binary { limit } else { limit.saturating_mul(2) };
        let Some(flags) = locator.get(5) else {
            // An empty object has a locator of one byte.
            return if locator.len() == 1 { Ok(Vec::new()) } else { Err(MALFORMED) };
        };
        const INLINE: u8 = 16;
        const REMOTE: u8 = 2;
        const XML: u8 = 8;
        if flags & INLINE != 0 {
            let header = usize::from(u16::from_be_bytes([locator[0], locator[1]]));
            let header = match (flags & REMOTE != 0, flags & XML != 0) {
                (true, true) => header * 2,
                (true, false) => return Err(Error::Decode("Large objects of another database cannot be read")),
                _ => header,
            };
            let value = locator.get(header..).ok_or(MALFORMED)?;
            return if value.len() > limit { Err(TOO_LARGE) } else { Ok(value.to_vec()) };
        }
        let locator = if flags & 4 != 0 { locator.get(..96).ok_or(MALFORMED)? } else { locator };
        let request = Request::new(kind::LOB_LENGTH).bytes(locator);
        let body = self.expect("read value", request, kind::LOB_LENGTH_REPLY, deadline)?;
        let length = u64::from_be_bytes(Reader::new(&body).array()?);
        let length = usize::try_from(length).ok().filter(|length| *length <= limit).ok_or(TOO_LARGE)?;
        let mut value = Vec::with_capacity(length.min(LARGE_PIECE));
        while value.len() < length {
            let asked = (length - value.len()).min(LARGE_PIECE);
            let at = value.len() as u64;
            let request = Request::new(kind::LOB_READ).raw(&at.to_be_bytes()).u32(asked as u32).bytes(locator);
            let body = self.expect("read value", request, kind::LOB_DATA, deadline)?;
            let piece = Reader::new(&body).bytes()?;
            if piece.is_empty() || piece.len() > asked {
                return Err(Error::Decode("Value arrived incomplete"));
            }
            value.extend_from_slice(piece);
        }
        Ok(value)
    }

    fn long(&self, locator: &[u8], limit: usize, deadline: Instant) -> Result<Vec<u8>, Error> {
        let (mut locator, mut value) = (locator.to_vec(), Vec::new());
        loop {
            let request = Request::new(kind::LONG_READ).u32(65_532).bytes(&locator);
            let body = self.expect("read value", request, kind::LONG_DATA, deadline)?;
            let mut reader = Reader::new(&body);
            let last = reader.u32()? != 0;
            let next = reader.bytes()?;
            let piece = reader.bytes()?;
            if value.len() + piece.len() > limit {
                return Err(Error::Input("Value is larger than the result limit"));
            }
            value.extend_from_slice(piece);
            if last {
                return Ok(value);
            }
            if piece.is_empty() && next == locator {
                return Err(Error::Decode("Value arrived incomplete"));
            }
            locator = next.to_vec();
        }
    }

    /// Lets the server write times in their zone: only it knows the numbers of the zones.
    fn zoned(&self, data_type: u32, scale: i32, times: &[Vec<u8>], deadline: Instant) -> Result<Vec<String>, Error> {
        let zone = if data_type == ty::TIMESTAMP_TZ { " TZR" } else { "" };
        let mut texts = Vec::with_capacity(times.len());
        for times in times.chunks(100) {
            let columns = vec![format!("TO_CHAR(?,'SYYYY-MM-DD HH24:MI:SS.FF9{zone}')"); times.len()].join(",");
            let sql = format!("SELECT {columns} FROM DUAL");
            let bounds: Vec<_> = times.iter().map(|time| Bound::Inline(data_type, time.clone())).collect();
            let Outcome::Rows { cursor, rows, fields } = self.execute(&sql, &bounds, 1, deadline)? else {
                return Err(self.confused("read time zone"));
            };
            if !rows.complete {
                self.close_cursor(cursor)?;
            }
            for cell in rows.cells(&fields, self)?.into_iter().next().ok_or(MALFORMED)? {
                let Cell::Ready(Value::Text(text)) = cell else { return Err(MALFORMED) };
                let (time, rest) = text.trim_start().split_once('.').ok_or(MALFORMED)?;
                let (digits, zone) = rest.split_at_checked(9).ok_or(MALFORMED)?;
                let nanoseconds = digits.parse().map_err(|_| MALFORMED)?;
                texts.push(format!("{time}{}{zone}", values::fraction(nanoseconds, scale)));
            }
        }
        Ok(texts)
    }

    /// Runs a statement. Its text is sent again, because the server settles the types of
    /// parameters only when it has text and values together.
    fn execute(&self, sql: &str, bounds: &[Bound], rows: usize, deadline: Instant) -> Result<Outcome, Error> {
        const OPERATION: &str = "execute";
        let (commit, rows) = (self.autocommit.get().into(), rows as u32);
        let text = sql::encode(sql, self.charset)?;
        let mut request = if bounds.is_empty() {
            Request::new(kind::EXECUTE_DIRECT).u32(commit).u32(rows).bytes(&text)
        } else {
            Request::new(kind::EXECUTE).bytes(&text).u32(commit).u32(rows).u32(bounds.len() as u32)
        };
        for bound in bounds {
            const IN: u32 = 1;
            const LATER: u32 = 8;
            request = match bound {
                Bound::Inline(data_type, bytes) => request.u32(data_type << 8 | IN).value(bytes)?,
                Bound::Later(data_type, _) => request.u32(data_type << 8 | LATER).value(&[])?,
            };
        }
        let mut message = self.call(OPERATION, request, deadline)?;
        loop {
            let mut reader = Reader::new(&message.body);
            let answer = match message.kind {
                kind::SESSION_INFO if self.answers_twice => self.receive(OPERATION, deadline)?,
                kind::SESSION_INFO | kind::CALLED | kind::BLOCK_DONE => {
                    return Ok(Outcome::Done(Execution { rows_affected: None, warning: None }));
                }
                kind::OK => {
                    let warning = self.charset.decode(reader.bytes()?)?;
                    let warning = (!warning.trim().is_empty()).then(|| Error::Driver {
                        operation: OPERATION,
                        result: 1,
                        sqlstate: Some("01000".to_owned()),
                        native_code: None,
                        message: Some(crate::Diagnostic(warning.trim().to_owned())),
                    });
                    return Ok(Outcome::Done(Execution { rows_affected: None, warning }));
                }
                kind::COUNT => {
                    reader.take(8)?;
                    let count = u64::from_be_bytes(reader.array()?);
                    return Ok(Outcome::Done(Execution { rows_affected: Some(count), warning: None }));
                }
                kind::NEED_DATA => {
                    let (index, cursor) = (reader.u32()?, reader.u32()?);
                    let Some(Bound::Later(data_type, bytes)) = bounds.get(index as usize) else {
                        return Err(self.confused(OPERATION));
                    };
                    let piece = |bytes: &[u8]| Request::new(kind::PUT_DATA).u32(index).u32(cursor).bytes(bytes);
                    let charset = if *data_type == ty::NCLOB { self.national } else { self.charset };
                    for bytes in pieces(*data_type, bytes, charset)? {
                        self.send(OPERATION, piece(&bytes))?;
                    }
                    self.call(OPERATION, piece(&[]), deadline)?
                }
                kind::RESULT | kind::ROWS => {
                    reader.take(12)?;
                    let cursor = reader.u32()?;
                    let (_, hidden) = (reader.u32()?, reader.u32()?);
                    // The rows follow outside this message, so it must be understood.
                    let fields = self.fields(&mut reader, hidden).inspect_err(|_| self.broken.set(true))?;
                    let rows = if message.kind == kind::ROWS { self.rows(&mut reader)? } else { Rows::default() };
                    return Ok(Outcome::Rows { cursor, rows, fields });
                }
                _ => return Err(self.confused(OPERATION)),
            };
            message = answer;
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.running.set_link(None);
        self.link.close();
    }
}

/// What the server says about a statement before it runs.
struct Plan {
    parameters: usize,
    fields: Fields,
}
impl Plan {
    fn columns(&self) -> Arc<[Column]> {
        self.fields.columns()
    }
}

/// The columns that rows consist of. The last ones can be for the server's own use.
struct Fields {
    all: Vec<Field>,
    visible: usize,
}
impl Fields {
    fn columns(&self) -> Arc<[Column]> {
        self.all[..self.visible].iter().map(|field| field.column.clone()).collect()
    }
}

enum Outcome {
    Done(Execution),
    Rows { cursor: u32, rows: Rows, fields: Fields },
}

#[derive(Default)]
struct Rows {
    count: usize,
    complete: bool,
    bytes: Vec<u8>,
}
impl Rows {
    fn cells(&self, fields: &Fields, connection: &Connection) -> Result<Vec<Vec<Cell>>, Error> {
        let mut reader = Reader::new(&self.bytes);
        if self.count == 0 {
            return Ok(Vec::new());
        }
        if self.count > self.bytes.len() {
            return Err(MALFORMED);
        }
        reader.take(1)?;
        let rows = (0..self.count).map(|_| {
            // Not needed: they describe the row for the server.
            reader.take(3)?;
            let mut cells = Vec::with_capacity(fields.visible);
            for (index, field) in fields.all.iter().enumerate() {
                let bytes = reader.cell()?;
                if index < fields.visible {
                    cells.push(match field.data_type {
                        ty::ROWID if !bytes.is_empty() => {
                            Cell::Ready(Value::Text(values::rowid(bytes, connection.big_endian)?))
                        }
                        _ => cell(field, bytes, connection.charset, connection.national)?,
                    });
                }
            }
            Ok(cells)
        });
        rows.collect()
    }
}

/// A statement that is ready to run, with its parameters.
pub(crate) struct Prepared<'a> {
    connection: &'a Connection,
    plan: Plan,
    bounds: Vec<Bound>,
    sql: String,
    deadline: Instant,
}

impl Prepared<'_> {
    pub(crate) fn execute(self) -> Result<Execution, Error> {
        let result = self.run(1).and_then(|outcome| match outcome {
            Outcome::Done(execution) => Ok(execution),
            Outcome::Rows { cursor, rows, .. } => {
                if !rows.complete {
                    self.connection.close_cursor(cursor)?;
                }
                Ok(Execution { rows_affected: None, warning: None })
            }
        });
        self.connection.settle();
        result
    }
    fn run(&self, rows: usize) -> Result<Outcome, Error> {
        // The server does not answer at all when rows of a statement without rows are wanted.
        let rows = if self.plan.fields.visible == 0 { 0 } else { rows };
        self.connection.execute(&self.sql, &self.bounds, rows, self.deadline)
    }

    pub(crate) fn fetch(
        self,
        limits: Limits,
        stop: impl Fn() -> bool,
        emit: impl FnMut(Batch) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let result = self.fetch_all(limits, stop, emit);
        self.connection.settle();
        result
    }

    fn fetch_all(
        &self,
        limits: Limits,
        stop: impl Fn() -> bool,
        mut emit: impl FnMut(Batch) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if stop() {
            return Err(Error::Canceled);
        }
        let planned = &self.plan.fields;
        // Known before it runs, so a statement that changes something is not run by mistake.
        if planned.visible == 0 {
            return Err(Error::Input("The statement returns no rows; use execute"));
        }
        if planned.visible > limits.columns {
            return Err(Error::Input("The result has more columns than the limit"));
        }
        let width: usize = planned.all.iter().map(|field| field.width.min(65_535) + 3).sum();
        let batch = limits.batch_size.min(FETCH_BYTES / width).max(1);
        let Outcome::Rows { cursor, mut rows, fields } = self.run(batch)? else {
            return Err(Error::Input("The statement returns no rows; use execute"));
        };
        let mut complete = rows.complete;
        // Answers that were asked for and have not been read. Values that take requests of their
        // own to complete cannot have any.
        let mut coming = 0;
        let mut ahead = if fields.all.iter().any(Field::needs_requests) { 0 } else { 1 };
        let mut read = || {
            let columns = fields.columns();
            let mut budget = Budget::new(limits);
            emit(Batch::Columns(columns.clone()))?;
            loop {
                self.pass_on(&rows, &fields, &columns, limits, &mut budget, &stop, &mut emit)?;
                if rows.complete {
                    return Ok(());
                }
                if stop() {
                    return Err(Error::Canceled);
                }
                if coming == 0 {
                    ahead = (ahead * 2).min(AHEAD);
                    // A negative number counts answers instead of rows.
                    let wanted = if ahead == 0 { batch as i32 } else { -ahead };
                    self.connection.send("fetch", Request::new(kind::FETCH).u32(cursor).u32(wanted as u32))?;
                    coming = ahead.max(1);
                }
                rows = self.connection.answer(&mut coming, self.deadline)?;
                complete = rows.complete;
            }
        };
        let result = read();
        while coming > 0 && !complete && !self.connection.broken.get() {
            complete = self.connection.answer(&mut coming, self.deadline).is_ok_and(|rows| rows.complete);
        }
        if complete || self.connection.broken.get() {
            return result;
        }
        // The server may have closed it already when the statement failed.
        match (result, self.connection.close_cursor(cursor)) {
            (Ok(()), closed) => closed,
            (Err(error), _) => Err(error),
        }
    }

    /// Completes the values of these rows and hands them on.
    #[allow(clippy::too_many_arguments)]
    fn pass_on(
        &self,
        rows: &Rows,
        fields: &Fields,
        columns: &Arc<[Column]>,
        limits: Limits,
        budget: &mut Budget,
        stop: &impl Fn() -> bool,
        emit: &mut impl FnMut(Batch) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut cells = rows.cells(fields, self.connection)?;
        for (index, field) in fields.all[..fields.visible].iter().enumerate() {
            let mut times = Vec::new();
            for row in &mut cells {
                if let Cell::Zoned(time) = &mut row[index] {
                    times.push(std::mem::take(time));
                }
            }
            if times.is_empty() {
                continue;
            }
            let mut texts = self.connection.zoned(field.data_type, field.scale, &times, self.deadline)?.into_iter();
            for row in &mut cells {
                if matches!(row[index], Cell::Zoned(_)) {
                    row[index] = Cell::Ready(Value::Text(texts.next().ok_or(MALFORMED)?));
                }
            }
        }
        let (mut ready, mut held) = (Vec::new(), 0);
        for row in cells {
            if stop() {
                return Err(Error::Canceled);
            }
            budget.row(columns.len())?;
            let mut values = Vec::with_capacity(columns.len());
            for (field, cell) in fields.all.iter().zip(row) {
                let value = match cell {
                    Cell::Ready(value) => {
                        if value.len() > limits.cell_bytes {
                            return Err(Error::Input("Value is larger than the result limit"));
                        }
                        value
                    }
                    other => self.complete(field, other, limits)?,
                };
                budget.bytes(value.len())?;
                held += value.len();
                values.push(value);
            }
            ready.push(Row { columns: columns.clone(), values });
            if held >= 1024 * 1024 || ready.len() >= limits.batch_size {
                emit(Batch::Rows(std::mem::take(&mut ready)))?;
                held = 0;
            }
        }
        if ready.is_empty() { Ok(()) } else { emit(Batch::Rows(ready)) }
    }

    /// Reads a value that did not come with its row.
    fn complete(&self, field: &Field, cell: Cell, limits: Limits) -> Result<Value, Error> {
        let limit = limits.large_bytes.max(limits.cell_bytes);
        let connection = self.connection;
        let bytes = match cell {
            Cell::Large(locator) => {
                let binary = matches!(field.data_type, ty::BLOB | ty::JSON);
                let bytes = connection.large(binary, &locator, limit, self.deadline)?;
                if !binary {
                    let text = charset::utf16(&bytes)?;
                    if text.len() > limit {
                        return Err(Error::Input("Value is larger than the result limit"));
                    }
                    return Ok(Value::Text(text));
                }
                bytes
            }
            Cell::Long(locator) => connection.long(&locator, limit, self.deadline)?,
            Cell::Ready(_) | Cell::Zoned(_) => return Err(MALFORMED),
        };
        match field.data_type {
            ty::JSON => Charset::Utf8.decode(&bytes).map(Value::Text),
            ty::LONG => connection.charset.decode(&bytes).map(Value::Text),
            _ => Ok(Value::Binary(bytes)),
        }
    }
}

/// Reads the answer to a failed request. The flag tells that the server ended the session.
fn server_error(operation: &'static str, body: &[u8], charset: Charset) -> (Error, bool) {
    let mut reader = Reader::new(body);
    let disconnected = reader.u32().is_ok_and(|flags| flags >> 31 == 1);
    let entries = error_entries(&mut reader, charset).unwrap_or_default();
    let (code, state) = entries.first().map_or((None, String::new()), |entry| (Some(entry.0), entry.1.clone()));
    let state = match code {
        Some(CANCELED) => "HY008".to_owned(),
        // The server calls it a connection error, which would invite another try.
        Some(REFUSED) => "28000".to_owned(),
        _ if state.len() == 5 && state.bytes().all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit()) => state,
        _ => "HY000".to_owned(),
    };
    let text: Vec<_> = entries.into_iter().map(|(_, _, text)| text).filter(|text| !text.is_empty()).collect();
    let error = Error::Driver {
        operation,
        result: -1,
        sqlstate: Some(state),
        native_code: code.map(i64::from),
        message: (!text.is_empty()).then(|| crate::Diagnostic(text.join("\n"))),
    };
    (error, disconnected)
}

/// Number, SQLSTATE and text of each error.
fn error_entries(reader: &mut Reader<'_>, charset: Charset) -> Result<Vec<(i32, String, String)>, Error> {
    if reader.u32()? == 0 {
        return Ok(Vec::new());
    }
    reader.take(8)?;
    let count = reader.count(936)?;
    reader.take(4)?;
    let text = |bytes: &[u8]| {
        let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
        let text =
            charset.decode(&bytes[..end]).unwrap_or_else(|_| String::from_utf8_lossy(&bytes[..end]).into_owned());
        text.trim().to_owned()
    };
    (0..count)
        .map(|_| {
            reader.take(12)?;
            let code = reader.u32()?.cast_signed();
            reader.take(9)?;
            let state = text(reader.take(6)?);
            let message = text(reader.take(712)?);
            reader.take(193)?;
            Ok((code, state, message))
        })
        .collect()
}
