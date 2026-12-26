use crate::native::Batch;
use crate::pool::{CancelOnDrop, Kind, Reply};
use crate::{Column, Connection, Error, FromRow, Limits, Parameter, Pool, Result, Row, Transaction, Value};
use futures_core::Stream;
use std::{
    collections::VecDeque,
    future::{Future, poll_fn},
    marker::PhantomData,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

/// What a statement without rows did.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Execution {
    /// `None` when the server gives no number, as for DDL.
    pub rows_affected: Option<u64>,
    /// The statement took effect, but with a warning. Tibero does this for a procedure that
    /// was created with compilation errors.
    pub warning: Option<Error>,
}

/// A statement with its parameters, time limit and result limits.
#[derive(Clone)]
pub struct Query {
    pub(crate) sql: String,
    pub(crate) values: Vec<Value>,
    pub(crate) deadline: Option<Instant>,
    pub(crate) limits: Limits,
}
/// Starts a statement. Parameters are written as `?`.
pub fn query(sql: impl Into<String>) -> Query {
    Query { sql: sql.into(), values: Vec::new(), deadline: None, limits: Limits::default() }
}
/// 30 years.
const FOREVER: Duration = Duration::from_secs(30 * 365 * 24 * 3600);

impl Query {
    /// Binds the next `?`.
    pub fn bind(mut self, value: impl Parameter) -> Self {
        self.values.push(value.into_value());
        self
    }
    /// Like [`Query::timeout`], with a point in time.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }
    /// Counts from now, and for a stream until its last row was read.
    pub fn timeout(self, timeout: Duration) -> Self {
        self.deadline(Instant::now() + timeout.min(FOREVER))
    }
    /// Lets the statement run as long as it needs. Dropping the future or stream still
    /// cancels it.
    pub fn no_timeout(self) -> Self {
        self.timeout(FOREVER)
    }
    /// Replaces the default [`Limits`].
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }
    pub(crate) fn validate(&self) -> Result<()> {
        self.limits.validate()?;
        if self.sql.is_empty() || self.sql.contains('\0') {
            return Err(Error::Input("The SQL text is empty or contains NUL"));
        }
        if self.sql.len() > i32::MAX as usize || self.values.len() > u16::MAX as usize {
            return Err(Error::Input("The SQL text is too long or has too many parameters"));
        }
        // The length is passed as a C `long`, which has 32 bits on Windows.
        if self.values.iter().any(|value| value.len() >= i32::MAX as usize) {
            return Err(Error::Input("A parameter is too large"));
        }
        for value in &self.values {
            value.validate()?;
        }
        Ok(())
    }
    /// Runs a statement that returns no rows. Outside a [`Transaction`] it is committed.
    pub async fn execute<'a>(self, executor: impl Executor<'a>) -> Result<Execution> {
        self.validate()?;
        executor.execute(self).await
    }
    /// Runs a query and returns its rows as they arrive.
    pub async fn fetch<'a>(self, executor: impl Executor<'a>) -> Result<RowStream<'a>> {
        self.validate()?;
        executor.fetch(self).await
    }
    /// All rows. More than the [`Limits`] allow is an error.
    pub async fn fetch_all<'a>(self, executor: impl Executor<'a>) -> Result<Vec<Row>> {
        let mut stream = self.fetch(executor).await?;
        let mut rows = Vec::new();
        while let Some(batch) = stream.next_batch().await? {
            rows.extend(batch);
        }
        Ok(rows)
    }
    /// The first row, or [`Error::RowNotFound`].
    pub async fn fetch_one<'a>(self, executor: impl Executor<'a>) -> Result<Row> {
        let mut stream = self.fetch(executor).await?;
        stream.next().await.transpose()?.ok_or(Error::RowNotFound)
    }
}
/// A statement that the server has parsed.
#[derive(Clone)]
pub struct Statement {
    pub(crate) sql: String,
    pub(crate) parameters: usize,
    pub(crate) columns: Arc<[Column]>,
}
impl Statement {
    /// Number of `?` in the statement.
    pub fn parameters(&self) -> usize {
        self.parameters
    }
    /// Columns of the result. Empty for a statement that returns no rows.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }
    /// Starts a [`Query`] with this text.
    pub fn query(&self) -> Query {
        query(self.sql.clone())
    }
}

fn executed(reply: Reply) -> Result<Execution> {
    match reply {
        Reply::Executed(execution) => Ok(execution),
        _ => Err(Error::Decode("Missing execution result")),
    }
}

type QueryFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
/// Something that runs statements: `&Pool`, `&mut Connection` or `&mut Transaction`.
pub trait Executor<'a>: Sized + Send + 'a {
    /// Runs a statement without rows.
    fn execute(self, query: Query) -> QueryFuture<'a, Execution>;
    /// Runs a query.
    fn fetch(self, query: Query) -> QueryFuture<'a, RowStream<'a>>;
}
impl<'a> Executor<'a> for &'a Pool {
    fn execute(self, query: Query) -> QueryFuture<'a, Execution> {
        Box::pin(async move {
            let mut c = self.acquire_until(query.deadline).await?;
            let deadline = query.deadline;
            executed(c.run(Kind::Execute(query), deadline).await?)
        })
    }
    fn fetch(self, query: Query) -> QueryFuture<'a, RowStream<'a>> {
        Box::pin(pooled_stream(self.clone(), query))
    }
}
/// The stream keeps its connection until it ends.
async fn pooled_stream<'a>(pool: Pool, query: Query) -> Result<RowStream<'a>> {
    let c = pool.acquire_until(query.deadline).await?;
    let mut stream = c.start_stream(query)?;
    stream.connection = Some(c);
    Ok(stream)
}
/// A pool by value gives a stream that borrows nothing, for example to keep it in a struct.
/// A clone of a pool is the same pool.
impl Executor<'static> for Pool {
    fn execute(self, query: Query) -> QueryFuture<'static, Execution> {
        Box::pin(async move { (&self).execute(query).await })
    }
    fn fetch(self, query: Query) -> QueryFuture<'static, RowStream<'static>> {
        Box::pin(pooled_stream(self, query))
    }
}
impl<'a> Executor<'a> for &'a mut Connection {
    fn execute(self, query: Query) -> QueryFuture<'a, Execution> {
        Box::pin(async move {
            let deadline = query.deadline;
            executed(self.run(Kind::Execute(query), deadline).await?)
        })
    }
    fn fetch(self, query: Query) -> QueryFuture<'a, RowStream<'a>> {
        Box::pin(async move { self.start_stream(query) })
    }
}
impl<'a> Executor<'a> for &'a mut Transaction {
    fn execute(self, query: Query) -> QueryFuture<'a, Execution> {
        Box::pin(async move {
            let deadline = query.deadline;
            executed(self.connection.run(Kind::Execute(query), deadline).await?)
        })
    }
    fn fetch(self, query: Query) -> QueryFuture<'a, RowStream<'a>> {
        Box::pin(async move { self.connection.start_stream(query) })
    }
}
/// Rows as they arrive. The server is read only a few batches ahead.
///
/// A stream that is dropped early stops the statement on the server.
pub struct RowStream<'a> {
    receiver: mpsc::Receiver<Batch>,
    done: oneshot::Receiver<Result<Reply>>,
    columns: Option<Arc<[Column]>>,
    rows: VecDeque<Row>,
    timer: Pin<Box<tokio::time::Sleep>>,
    terminal: bool,
    cancel: CancelOnDrop,
    pub(crate) connection: Option<Connection>,
    _borrow: PhantomData<&'a mut ()>,
}
impl<'a> RowStream<'a> {
    pub(crate) fn new(
        receiver: mpsc::Receiver<Batch>,
        done: oneshot::Receiver<Result<Reply>>,
        deadline: Instant,
        cancel: CancelOnDrop,
    ) -> Self {
        Self {
            terminal: false,
            timer: Box::pin(tokio::time::sleep_until(deadline.into())),
            receiver,
            done,
            columns: None,
            rows: VecDeque::new(),
            cancel,
            connection: None,
            _borrow: PhantomData,
        }
    }
    /// The columns of the result, also when it has no rows. Waits until the server has run
    /// the statement.
    pub async fn columns(&mut self) -> Result<Arc<[Column]>> {
        if self.columns.is_none() {
            // The columns always come first, so this never takes a row out of the stream.
            if let Some(row) = self.next().await {
                self.rows.push_front(row?);
            }
        }
        self.columns.clone().ok_or(Error::Closed)
    }
    /// The next row, or `None` at the end.
    pub async fn next(&mut self) -> Option<Result<Row>> {
        poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }
    /// The next rows that arrived together, or `None` at the end.
    pub async fn next_batch(&mut self) -> Result<Option<Vec<Row>>> {
        match self.next().await {
            Some(Ok(row)) => {
                let mut rows = Vec::with_capacity(self.rows.len() + 1);
                rows.push(row);
                rows.extend(self.rows.drain(..));
                Ok(Some(rows))
            }
            Some(Err(e)) => Err(e),
            None => Ok(None),
        }
    }
    /// Ends the stream and stops the statement on the server. Dropping it does the same.
    pub fn cancel(&mut self) {
        self.rows.clear();
        self.end();
    }
    fn end(&mut self) {
        self.terminal = true;
        self.receiver.close();
        // Before the connection is given back, so that no later statement can be meant.
        drop(std::mem::replace(&mut self.cancel, CancelOnDrop::none()));
        self.connection.take();
    }
}
impl Stream for RowStream<'_> {
    type Item = Result<Row>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(row) = this.rows.pop_front() {
            return Poll::Ready(Some(Ok(row)));
        }
        if this.terminal {
            return Poll::Ready(None);
        }
        if this.timer.as_mut().poll(cx).is_ready() {
            this.end();
            return Poll::Ready(Some(Err(Error::Deadline)));
        }
        loop {
            if let Some(row) = this.rows.pop_front() {
                return Poll::Ready(Some(Ok(row)));
            }
            match this.receiver.poll_recv(cx) {
                Poll::Ready(Some(Batch::Columns(columns))) => this.columns = Some(columns),
                Poll::Ready(Some(Batch::Rows(rows))) => this.rows.extend(rows),
                Poll::Ready(None) => match Pin::new(&mut this.done).poll(cx) {
                    Poll::Ready(result) => {
                        this.cancel.disarm();
                        this.end();
                        return Poll::Ready(match result {
                            Ok(Ok(_)) => None,
                            Ok(Err(e)) => Some(Err(e)),
                            Err(_) => Some(Err(Error::Closed)),
                        });
                    }
                    Poll::Pending => return Poll::Pending,
                },
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}
/// A [`Query`] whose rows become `T`.
pub struct QueryAs<T> {
    query: Query,
    _row: PhantomData<fn() -> T>,
}
/// Starts a query whose rows become `T`.
pub fn query_as<T: FromRow>(sql: impl Into<String>) -> QueryAs<T> {
    QueryAs { query: query(sql), _row: PhantomData }
}
impl<T: FromRow> QueryAs<T> {
    /// See [`Query::bind`].
    pub fn bind(mut self, value: impl Parameter) -> Self {
        self.query = self.query.bind(value);
        self
    }
    /// See [`Query::timeout`].
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.query = self.query.timeout(timeout);
        self
    }
    /// See [`Query::fetch_all`].
    pub async fn fetch_all<'a>(self, executor: impl Executor<'a>) -> Result<Vec<T>> {
        self.query.fetch_all(executor).await?.iter().map(T::from_row).collect()
    }
    /// See [`Query::fetch_one`].
    pub async fn fetch_one<'a>(self, executor: impl Executor<'a>) -> Result<T> {
        T::from_row(&self.query.fetch_one(executor).await?)
    }
}

#[cfg(test)]
mod validation_tests {
    use super::*;
    use crate::Clob;
    #[test]
    fn unusable_input_is_refused_before_it_is_queued() {
        let one = |value: crate::Value| Query { values: vec![value], ..query("SELECT ? FROM DUAL") };
        assert!(query("SELECT ? FROM DUAL").bind("a\0b").validate().is_err());
        assert!(query("SELECT ? FROM DUAL").bind(Clob("a\0b".into())).validate().is_err());
        assert!(one(crate::Value::Float(f64::NAN)).validate().is_err());
        assert!(query("SELECT 1\0 FROM DUAL").validate().is_err());
        assert!(query("").validate().is_err());
        assert!(query("SELECT ? FROM DUAL").bind(vec![0u8; 3 << 20]).validate().is_ok());
        let limits = Limits { rows: 0, ..Limits::default() };
        assert!(query("SELECT 1 FROM DUAL").limits(limits).validate().is_err());
        assert!(query("SELECT 1 FROM DUAL").limits(Limits::unlimited()).no_timeout().validate().is_ok());
    }
}
