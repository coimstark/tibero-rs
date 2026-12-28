use crate::native::{Batch, Environment, Limits, Running};
use crate::query::Execution;
use crate::settings::Target;
use crate::{Column, ConnectOptions, Error, Query, Result, Value, direct, native};
use std::{
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver as StdReceiver, RecvTimeoutError, Sender as StdSender},
    },
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

/// Size and time limits of a [`Pool`].
#[derive(Clone, Copy, Debug)]
pub struct PoolOptions {
    /// Most connections, each with its own thread. At most 1024.
    pub max_connections: usize,
    /// Connections that are opened at once. The others are opened when they are needed.
    /// At least one is always opened, so that wrong settings are reported immediately.
    pub min_connections: usize,
    /// Callers that may wait for a connection. The next one gets [`Error::Busy`].
    pub queue_capacity: usize,
    /// Longest wait for a free connection.
    pub acquire_timeout: Duration,
    /// Longest duration of a statement that sets no time limit itself.
    pub operation_timeout: Duration,
    /// Longest wait for the first connections.
    pub connect_timeout: Duration,
}
impl Default for PoolOptions {
    fn default() -> Self {
        Self {
            max_connections: 4,
            min_connections: 1,
            queue_capacity: 32,
            acquire_timeout: Duration::from_secs(5),
            operation_timeout: Duration::from_secs(8),
            connect_timeout: Duration::from_secs(30),
        }
    }
}
#[derive(Default)]
struct Counters {
    acquired: AtomicU64,
    busy: AtomicU64,
    completed: AtomicU64,
    failed: AtomicU64,
    canceled: AtomicU64,
    reconnected: AtomicU64,
    operation_micros: AtomicU64,
}
/// Counters since the pool was opened.
#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    /// Connections handed out.
    pub acquired: u64,
    /// Refused because the queue was full.
    pub busy: u64,
    /// Operations that succeeded.
    pub completed: u64,
    /// Operations that failed.
    pub failed: u64,
    /// Operations that ran out of time.
    pub canceled: u64,
    /// Connections that replaced a lost one.
    pub reconnected: u64,
    /// Time spent in operations, in microseconds.
    pub operation_micros: u64,
}

pub(crate) enum Kind {
    Prepare(String),
    Execute(Query),
    Fetch(Query, mpsc::Sender<Batch>),
    Begin,
    Commit,
    Rollback,
}
pub(crate) enum Reply {
    Done,
    Prepared(usize, Arc<[Column]>),
    Executed(Execution),
}
pub(crate) struct Request {
    number: u64,
    kind: Kind,
    deadline: Instant,
    started: Arc<AtomicBool>,
    reply: oneshot::Sender<Result<Reply>>,
}
enum Command {
    Run(Request),
    Release(OwnedSemaphorePermit),
    Stop,
}
struct State {
    workers: Vec<mpsc::Sender<Command>>,
    idle: Mutex<Vec<usize>>,
    available: Arc<Semaphore>,
    queue: Arc<Semaphore>,
    finished: Vec<watch::Receiver<bool>>,
    closed: AtomicBool,
    options: PoolOptions,
    metrics: Counters,
    failed: Mutex<Option<Error>>,
    // Counts lost connections, so that the other workers check theirs before using it.
    lost: AtomicU64,
    requests: AtomicU64,
    // Worker and request that nobody waits for any more.
    cancel: StdSender<Abandoned>,
}

/// A worker and the request that it runs.
type Abandoned = (usize, u64);

/// Asks the server to stop a statement when its caller is gone.
pub(crate) struct CancelOnDrop {
    abandoned: Option<(StdSender<Abandoned>, Abandoned)>,
}
impl CancelOnDrop {
    pub(crate) fn none() -> Self {
        Self { abandoned: None }
    }
    pub(crate) fn disarm(&mut self) {
        self.abandoned = None;
    }
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some((cancel, abandoned)) = self.abandoned.take() {
            let _ = cancel.send(abandoned);
        }
    }
}

/// Most abandoned statements end by themselves at the next batch. The others are cancelled
/// on the server. That is repeated for a while, because a cancellation that arrives just
/// before the statement starts has no effect.
fn cancel_abandoned(running: Vec<Arc<Running>>, abandoned: StdReceiver<Abandoned>) {
    const FIRST: Duration = Duration::from_millis(50);
    let mut waiting: Vec<(usize, u64, Instant, u32)> = Vec::new();
    loop {
        let next = waiting.iter().map(|(_, _, due, _)| due.saturating_duration_since(Instant::now())).min();
        let received = match next {
            Some(wait) => abandoned.recv_timeout(wait),
            None => abandoned.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match received {
            Ok((worker, request)) => waiting.push((worker, request, Instant::now() + FIRST, 0)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        waiting.retain_mut(|(worker, request, due, attempts)| {
            if *due > Instant::now() {
                return true;
            }
            *attempts += 1;
            *due = Instant::now() + FIRST * 2u32.pow(*attempts);
            running[*worker].cancel(*request) && *attempts < 8
        });
    }
}
/// An idle connection is checked before use after this long.
const IDLE_CHECK: Duration = Duration::from_secs(30);
impl State {
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.available.close();
        for sender in &self.workers {
            let _ = sender.try_send(Command::Stop);
        }
    }
    fn fail(&self, error: Error) {
        if let Ok(mut failure) = self.failed.lock()
            && failure.is_none()
        {
            *failure = Some(error);
        }
        self.close();
    }
    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}
/// Connections to one server, shared by any number of tasks. Cloning it is cheap.
#[derive(Clone)]
pub struct Pool(Arc<State>);
impl Pool {
    /// Opens the first connections, after loading the vendor client if `options` ask for it.
    pub async fn connect(options: ConnectOptions, tuning: PoolOptions) -> Result<Self> {
        if tuning.max_connections == 0
            || tuning.max_connections > 1024
            || tuning.queue_capacity == 0
            || tuning.queue_capacity > Semaphore::MAX_PERMITS
            || tuning.acquire_timeout.is_zero()
            || tuning.operation_timeout.is_zero()
            || tuning.connect_timeout.is_zero()
        {
            return Err(Error::Input("Invalid Tibero pool configuration"));
        }
        // Can read files and load a library.
        let (options, resolved) = tokio::task::spawn_blocking(move || {
            let resolved = options.resolve();
            (options, resolved)
        })
        .await
        .map_err(|_| Error::Closed)?;
        let login = Arc::new(Login { target: resolved?, options, timeout: tuning.connect_timeout });
        let running: Vec<_> = (0..tuning.max_connections).map(|_| Arc::new(Running::default())).collect();
        let (cancel, abandoned) = std::sync::mpsc::channel();
        let canceller = running.clone();
        std::thread::Builder::new()
            .name("tibero-cancel".into())
            .spawn(move || cancel_abandoned(canceller, abandoned))
            .map_err(|_| Error::Closed)?;
        let mut senders = Vec::new();
        let mut receivers = Vec::new();
        let mut finished = Vec::new();
        let mut signals = Vec::new();
        for _ in 0..tuning.max_connections {
            let (tx, rx) = mpsc::channel(2);
            senders.push(tx);
            receivers.push(rx);
            let (tx, rx) = watch::channel(false);
            signals.push(tx);
            finished.push(rx);
        }
        let state = Arc::new(State {
            workers: senders,
            // The last one is taken first; that is the one that is already connected.
            idle: Mutex::new((0..tuning.max_connections).rev().collect()),
            available: Arc::new(Semaphore::new(tuning.max_connections)),
            queue: Arc::new(Semaphore::new(tuning.queue_capacity)),
            finished,
            closed: AtomicBool::new(false),
            options: tuning,
            metrics: Counters::default(),
            failed: Mutex::new(None),
            lost: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            cancel,
        });
        let mut ready = Vec::new();
        for (index, (receiver, finished)) in receivers.into_iter().zip(signals).enumerate() {
            let (tx, rx) = oneshot::channel();
            ready.push(rx);
            let weak = Arc::downgrade(&state);
            let login = login.clone();
            let running = running[index].clone();
            let eager = index < tuning.min_connections.max(1);
            let spawned = std::thread::Builder::new().name(format!("tibero-{index}")).spawn(move || {
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    worker(index, &login, running, eager, weak.clone(), receiver, tx)
                }));
                if done.is_err() {
                    if let Some(state) = weak.upgrade() {
                        state.fail(Error::Closed);
                    }
                    tracing::error!(worker = index, "Tibero worker panicked");
                }
                finished.send_replace(true);
            });
            if spawned.is_err() {
                state.close();
                return Err(Error::Closed);
            }
        }
        let pool = Self(state);
        let deadline = tokio::time::Instant::now() + tuning.connect_timeout;
        for ready in ready {
            match tokio::time::timeout_at(deadline, ready).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => {
                    pool.0.close();
                    return Err(error);
                }
                _ => {
                    pool.0.close();
                    return Err(Error::Deadline);
                }
            }
        }
        Ok(pool)
    }
    /// [`Pool::connect`] with [`ConnectOptions::from_env`] and the default limits.
    pub async fn from_env() -> Result<Self> {
        Self::connect(ConnectOptions::from_env()?, PoolOptions::default()).await
    }
    /// Takes a connection out of the pool, for several statements on the same session.
    pub async fn acquire(&self) -> Result<Connection> {
        self.acquire_until(None).await
    }
    pub(crate) async fn acquire_until(&self, deadline: Option<Instant>) -> Result<Connection> {
        if self.0.closed() {
            return Err(Error::Closed);
        }
        let _queued = self.0.queue.clone().try_acquire_owned().map_err(|_| {
            self.0.metrics.busy.fetch_add(1, Ordering::Relaxed);
            Error::Busy
        })?;
        let permit = tokio::time::timeout(
            deadline.map_or(self.0.options.acquire_timeout, |d| {
                d.saturating_duration_since(Instant::now()).min(self.0.options.acquire_timeout)
            }),
            self.0.available.clone().acquire_owned(),
        )
        .await
        .map_err(|_| Error::Deadline)?
        .map_err(|_| Error::Closed)?;
        let index = self.0.idle.lock().map_err(|_| Error::Closed)?.pop().ok_or(Error::Closed)?;
        self.0.metrics.acquired.fetch_add(1, Ordering::Relaxed);
        Ok(Connection { lease: Some(Lease { state: self.0.clone(), index, permit: Some(permit) }) })
    }
    /// Starts a transaction on its own connection.
    pub async fn begin(&self) -> Result<Transaction> {
        let mut connection = self.acquire().await?;
        connection.run(Kind::Begin, None).await?;
        Ok(Transaction { connection })
    }
    /// Asks the server for one row.
    pub async fn health(&self) -> Result<()> {
        let row = crate::query("SELECT 1 AS OK FROM DUAL").fetch_one(self).await?;
        if row.try_get::<i64>("OK")? != 1 {
            return Err(Error::Decode("Unexpected Tibero health result"));
        }
        Ok(())
    }
    /// The counters so far.
    pub fn metrics(&self) -> Metrics {
        let c = &self.0.metrics;
        let get = |v: &AtomicU64| v.load(Ordering::Relaxed);
        Metrics {
            acquired: get(&c.acquired),
            busy: get(&c.busy),
            completed: get(&c.completed),
            failed: get(&c.failed),
            canceled: get(&c.canceled),
            reconnected: get(&c.reconnected),
            operation_micros: get(&c.operation_micros),
        }
    }
    /// Closes all connections. Statements that still run are given `timeout` to finish.
    pub async fn close(&self, timeout: Duration) -> Result<()> {
        self.0.close();
        let deadline = tokio::time::Instant::now() + timeout;
        for mut done in self.0.finished.clone() {
            while !*done.borrow_and_update() {
                tokio::time::timeout_at(deadline, done.changed())
                    .await
                    .map_err(|_| Error::Deadline)?
                    .map_err(|_| Error::Closed)?;
            }
        }
        if let Some(error) = self.0.failed.lock().map_err(|_| Error::Closed)?.clone() {
            return Err(error);
        }
        Ok(())
    }
}
struct Lease {
    state: Arc<State>,
    index: usize,
    permit: Option<OwnedSemaphorePermit>,
}
impl Lease {
    fn next_request(&self) -> u64 {
        self.state.requests.fetch_add(1, Ordering::Relaxed) + 1
    }
    fn cancel_on_drop(&self, request: u64) -> CancelOnDrop {
        CancelOnDrop { abandoned: Some((self.state.cancel.clone(), (self.index, request))) }
    }
    fn send(&self, request: Request) -> Result<()> {
        self.state.workers[self.index].try_send(Command::Run(request)).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => {
                self.state.metrics.busy.fetch_add(1, Ordering::Relaxed);
                Error::Busy
            }
            mpsc::error::TrySendError::Closed(_) => Error::Closed,
        })
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            if self.state.closed() {
                return;
            }
            match self.state.workers[self.index].try_send(Command::Release(permit)) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(command)) => {
                    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                        let sender = self.state.workers[self.index].clone();
                        let state = self.state.clone();
                        // At most one pending release exists per leased connection; retain its permit.
                        drop(runtime.spawn(async move {
                            if sender.send(command).await.is_err() {
                                state.fail(Error::Closed);
                            }
                        }));
                    } else {
                        self.state.fail(Error::Closed);
                    }
                }
                Err(mpsc::error::TrySendError::Closed(_)) => self.state.fail(Error::Closed),
            }
        }
    }
}
/// One connection, taken from the pool until it is dropped.
pub struct Connection {
    lease: Option<Lease>,
}
impl Connection {
    /// Lets the server parse a statement and tells what it needs and returns.
    pub async fn prepare(&mut self, sql: impl Into<String>) -> Result<crate::Statement> {
        let query = crate::query(sql);
        query.validate()?;
        match self.run(Kind::Prepare(query.sql.clone()), None).await? {
            Reply::Prepared(parameters, columns) => Ok(crate::Statement { sql: query.sql, parameters, columns }),
            _ => Err(Error::Decode("Missing statement description")),
        }
    }
    pub(crate) fn deadline(&self) -> Instant {
        Instant::now() + self.lease.as_ref().expect("owned lease").state.options.operation_timeout
    }
    pub(crate) async fn run(&mut self, kind: Kind, deadline: Option<Instant>) -> Result<Reply> {
        let lease = self.lease.as_ref().ok_or(Error::Closed)?;
        if lease.state.closed() {
            return Err(Error::Closed);
        }
        let deadline = deadline.unwrap_or_else(|| self.deadline());
        if Instant::now() >= deadline {
            return Err(Error::Deadline);
        }
        let mutation = matches!(kind, Kind::Execute(_) | Kind::Commit);
        let statement = matches!(kind, Kind::Execute(_) | Kind::Prepare(_));
        let started = Arc::new(AtomicBool::new(false));
        let (reply, rx) = oneshot::channel();
        let number = lease.next_request();
        lease.send(Request { number, kind, deadline, started: started.clone(), reply })?;
        let mut cancel = lease.cancel_on_drop(number);
        if !statement {
            cancel.disarm();
        }
        let received = tokio::time::timeout_at(deadline.into(), rx).await;
        if received.is_ok() {
            cancel.disarm();
        }
        match received {
            Ok(Ok(value)) => value,
            // The worker ended while it had the statement: "closed" would invite a retry.
            Ok(Err(_)) if mutation && started.load(Ordering::Acquire) => Err(Error::OutcomeUnknown("mutation")),
            Ok(Err(_)) => Err(Error::Closed),
            Err(_) if mutation && started.load(Ordering::Acquire) => Err(Error::OutcomeUnknown("mutation")),
            Err(_) => Err(Error::Deadline),
        }
    }
    pub(crate) fn start_stream(&self, query: Query) -> Result<crate::RowStream<'static>> {
        let lease = self.lease.as_ref().ok_or(Error::Closed)?;
        if lease.state.closed() {
            return Err(Error::Closed);
        }
        let deadline = query.deadline.unwrap_or_else(|| self.deadline());
        if Instant::now() >= deadline {
            return Err(Error::Deadline);
        }
        let (tx, rx) = mpsc::channel(2);
        let (reply, done) = oneshot::channel();
        let number = lease.next_request();
        lease.send(Request {
            number,
            kind: Kind::Fetch(query, tx),
            deadline,
            started: Arc::new(AtomicBool::new(false)),
            reply,
        })?;
        Ok(crate::query::RowStream::new(rx, done, deadline, lease.cancel_on_drop(number)))
    }
}
/// A transaction on its own connection. Dropping it rolls it back.
pub struct Transaction {
    pub(crate) connection: Connection,
}
impl Transaction {
    /// Makes the changes permanent. [`Error::OutcomeUnknown`] means that the server's answer
    /// did not arrive: the changes may or may not have been made.
    pub async fn commit(mut self) -> Result<()> {
        let result = self.connection.run(Kind::Commit, None).await;
        result.map(|_| ())
    }
    /// Undoes the changes.
    pub async fn rollback(mut self) -> Result<()> {
        let result = self.connection.run(Kind::Rollback, None).await;
        result.map(|_| ())
    }
}

fn broken(error: &Error) -> bool {
    match error {
        Error::Deadline | Error::ConnectionLost | Error::Cleanup { .. } | Error::OutcomeUnknown(_) => true,
        Error::Driver { sqlstate: Some(state), .. } => state.starts_with("08") || state.starts_with("HYT"),
        _ => false,
    }
}
/// Everything a worker needs to connect, also later.
struct Login {
    target: Target,
    options: ConnectOptions,
    timeout: Duration,
}

/// What a worker keeps between its connections.
enum Client<'a> {
    Direct(&'a crate::settings::Address),
    Vendor(Environment, &'a str),
}
impl<'a> Client<'a> {
    fn new(login: &'a Login, running: &Arc<Running>) -> Result<Self> {
        Ok(match &login.target {
            Target::Direct(address) => Self::Direct(address),
            Target::Vendor(client, alias) => Self::Vendor(Environment::new(client, running.clone())?, alias),
        })
    }
    fn connect(&self, login: &Login, running: &Arc<Running>) -> Result<Session<'_>> {
        let ConnectOptions { username, password, .. } = &login.options;
        Ok(match self {
            Self::Direct(address) => {
                Session::Direct(direct::Connection::open(address, username, password, login.timeout, running)?)
            }
            Self::Vendor(environment, alias) => Session::Vendor(environment.connect(alias, username, password)?),
        })
    }
    fn failed_cleanup(&self) -> bool {
        matches!(self, Self::Vendor(environment, _) if environment.failed_cleanup())
    }
    /// Drops a connection the server no longer has.
    fn discard_lost(&self, session: Session<'_>) {
        if let (Self::Vendor(environment, _), Session::Vendor(connection)) = (self, session) {
            environment.discard_lost(connection);
        }
    }
    fn close(self) -> Result<()> {
        match self {
            Self::Direct(_) => Ok(()),
            Self::Vendor(environment, _) => environment.close(),
        }
    }
}

/// One session, on either client.
enum Session<'a> {
    Direct(direct::Connection),
    Vendor(native::Connection<'a>),
}
impl Session<'_> {
    fn autocommit(&self, enabled: bool) -> Result<()> {
        match self {
            Self::Direct(connection) => connection.autocommit(enabled),
            Self::Vendor(connection) => connection.autocommit(enabled),
        }
    }
    fn end(&self, commit: bool) -> Result<()> {
        match self {
            Self::Direct(connection) => connection.end(commit),
            Self::Vendor(connection) => connection.end(commit),
        }
    }
    fn alive(&self) -> bool {
        match self {
            Self::Direct(connection) => connection.alive(),
            Self::Vendor(connection) => connection.alive(),
        }
    }
    fn inspect(&self, sql: &str, deadline: Instant) -> Result<(usize, Arc<[Column]>)> {
        match self {
            Self::Direct(connection) => connection.inspect(sql, deadline),
            Self::Vendor(connection) => connection.inspect(sql, deadline),
        }
    }
    fn execute(&self, sql: &str, values: &[Value], deadline: Instant) -> Result<Execution> {
        match self {
            Self::Direct(connection) => connection.prepare(sql, values, deadline)?.execute(),
            Self::Vendor(connection) => connection.prepare(sql, values, deadline)?.execute(),
        }
    }
    fn fetch(
        &self,
        query: &Query,
        deadline: Instant,
        stop: impl Fn() -> bool,
        emit: impl FnMut(Batch) -> Result<()>,
    ) -> Result<()> {
        let limits: Limits = query.limits;
        match self {
            Self::Direct(c) => c.prepare(&query.sql, &query.values, deadline)?.fetch(limits, stop, emit),
            Self::Vendor(c) => c.prepare(&query.sql, &query.values, deadline)?.fetch(limits, stop, emit),
        }
    }
    fn close(self) -> Result<()> {
        match self {
            Self::Direct(connection) => connection.close(),
            Self::Vendor(connection) => connection.close(),
        }
    }
    /// Whether the server connection is gone. The vendor reports that in several ways, so an
    /// error that does not clearly concern the statement is settled by asking the server.
    fn lost(&self, error: &Error) -> bool {
        if matches!(self, Self::Direct(connection) if connection.broken()) {
            return true;
        }
        match error {
            Error::Driver { sqlstate: Some(state), .. } if state.starts_with("08") => true,
            Error::Driver { sqlstate: Some(state), .. } if ["21", "22", "23", "42", "44"].contains(&&state[..2]) => {
                false
            }
            Error::Driver { .. } | Error::Cleanup { .. } => !self.alive(),
            _ => false,
        }
    }
}

fn worker(
    index: usize,
    login: &Login,
    running: Arc<Running>,
    eager: bool,
    weak: Weak<State>,
    mut receiver: mpsc::Receiver<Command>,
    ready: oneshot::Sender<Result<()>>,
) {
    let environment = match Client::new(login, &running) {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let connect = || {
        let connection = environment.connect(login, &running)?;
        connection.autocommit(true)?;
        Ok(connection)
    };
    let mut connection = match eager.then(connect).transpose() {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let mut connected_before = eager;
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut transaction = false;
    let mut aborted = false;
    let mut last_used = Instant::now();
    let mut seen_lost = 0;
    while let Some(command) = receiver.blocking_recv() {
        let Some(state) = weak.upgrade() else {
            break;
        };
        if state.closed() {
            break;
        }
        match command {
            Command::Stop => break,
            Command::Release(permit) => {
                let reset = if transaction {
                    connection
                        .as_ref()
                        .ok_or(Error::Closed)
                        .and_then(|v| v.end(false).and_then(|()| v.autocommit(true)))
                } else {
                    Ok(())
                };
                transaction = false;
                aborted = false;
                if let Err(error) = reset
                    && let Some(v) = connection.take()
                {
                    // The server rolls back when its connection is gone.
                    if v.lost(&error) {
                        state.lost.fetch_add(1, Ordering::AcqRel);
                        environment.discard_lost(v);
                    } else if let Err(error) = v.close() {
                        state.fail(error);
                        break;
                    }
                }
                match state.idle.lock() {
                    Ok(mut idle) => idle.push(index),
                    Err(_) => {
                        state.close();
                        break;
                    }
                }
                drop(permit);
            }
            Command::Run(request) => {
                let start = Instant::now();
                let mutation = matches!(&request.kind, Kind::Execute(_) | Kind::Commit);
                let stop = || request.reply.is_closed() || Instant::now() >= request.deadline || state.closed();
                if stop() {
                    let _ = request.reply.send(Err(Error::Deadline));
                    continue;
                }
                if aborted {
                    if matches!(&request.kind, Kind::Rollback) {
                        aborted = false;
                        let _ = request.reply.send(Ok(Reply::Done));
                    } else {
                        let _ = request.reply.send(Err(Error::TransactionAborted));
                    }
                    continue;
                }
                let lost = state.lost.load(Ordering::Acquire);
                if !transaction
                    && (lost != seen_lost || last_used.elapsed() >= IDLE_CHECK)
                    && connection.as_ref().is_some_and(|c| !c.alive())
                    && let Some(v) = connection.take()
                {
                    environment.discard_lost(v);
                }
                seen_lost = lost;
                if connection.is_none() {
                    match connect() {
                        Ok(v) => {
                            connection = Some(v);
                            if std::mem::replace(&mut connected_before, true) {
                                state.metrics.reconnected.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(e) => {
                            let _ = request.reply.send(Err(e));
                            continue;
                        }
                    }
                }
                let c = connection.as_ref().expect("worker connection established");
                request.started.store(true, Ordering::Release);
                let _span = tracing::debug_span!("tibero.operation", worker = index, mutation).entered();
                let control = matches!(&request.kind, Kind::Begin | Kind::Commit | Kind::Rollback);
                running.begin(request.number);
                // The server ends only changes by itself. Without a transaction, a query must not leave
                // its rows locked either.
                let unlock = |query: &Query, result: Result<Reply>| {
                    if transaction
                        || !crate::direct::sql::locks_rows(&query.sql)
                        || result.as_ref().is_err_and(|error| c.lost(error))
                    {
                        return result;
                    }
                    let ended = c.end(true);
                    result.and_then(|reply| ended.map(|()| reply))
                };
                let result = match &request.kind {
                    Kind::Prepare(sql) => c
                        .inspect(sql, request.deadline)
                        .map(|(parameters, columns)| Reply::Prepared(parameters, columns)),
                    Kind::Begin => {
                        if transaction {
                            Err(Error::Input("Nested transactions are not supported"))
                        } else {
                            c.autocommit(false).map(|()| {
                                transaction = true;
                                Reply::Done
                            })
                        }
                    }
                    Kind::Commit | Kind::Rollback => c
                        .end(matches!(request.kind, Kind::Commit))
                        .and_then(|()| {
                            transaction = false;
                            c.autocommit(true)
                        })
                        .map(|()| Reply::Done),
                    Kind::Execute(query) => {
                        unlock(query, c.execute(&query.sql, &query.values, request.deadline).map(Reply::Executed))
                    }
                    Kind::Fetch(query, rows) => unlock(
                        query,
                        c.fetch(
                            query,
                            request.deadline,
                            || stop() || rows.is_closed(),
                            |mut batch| loop {
                                match rows.try_send(batch) {
                                    Ok(()) => break Ok(()),
                                    Err(mpsc::error::TrySendError::Full(value)) => {
                                        batch = value;
                                        if stop() || rows.is_closed() {
                                            break Err(Error::Canceled);
                                        }
                                        std::thread::sleep(Duration::from_millis(1));
                                    }
                                    _ => break Err(Error::Canceled),
                                }
                            },
                        )
                        .map(|()| Reply::Done),
                    ),
                };
                running.end();
                let lost = result.as_ref().is_err_and(|e| c.lost(e));
                let cleanup_failed = !lost && environment.failed_cleanup();
                let result = if lost {
                    // The worker's own next connection is new, so it need not check again.
                    seen_lost = state.lost.fetch_add(1, Ordering::AcqRel) + 1;
                    match result {
                        // The server sent something that this client does not understand.
                        Err(error @ Error::Decode(_)) => Err(error),
                        _ => Err(Error::ConnectionLost),
                    }
                } else if cleanup_failed {
                    Err(Error::Cleanup {
                        primary: Box::new(result.err().unwrap_or(Error::Input("Native operation completed"))),
                        cleanup: Box::new(Error::Input("Native handle cleanup failed")),
                    })
                } else if Instant::now() >= request.deadline || state.closed() {
                    state.metrics.canceled.fetch_add(1, Ordering::Relaxed);
                    Err(if mutation { Error::OutcomeUnknown("mutation") } else { Error::Deadline })
                } else if transaction && mutation && request.reply.is_closed() {
                    // The caller gave up. Nobody will learn whether the statement took effect,
                    // so the transaction must not be committed as if it had not been sent.
                    Err(Error::OutcomeUnknown("mutation"))
                } else {
                    result
                };
                let retire = result.as_ref().is_err_and(|e| lost || broken(e) || control);
                if result.is_ok() {
                    state.metrics.completed.fetch_add(1, Ordering::Relaxed);
                } else {
                    state.metrics.failed.fetch_add(1, Ordering::Relaxed);
                }
                state
                    .metrics
                    .operation_micros
                    .fetch_add(start.elapsed().as_micros().min(u64::MAX as u128) as u64, Ordering::Relaxed);
                // An answer of the server to a commit is certain: it was refused, and the connection
                // is given up, which rolls the transaction back.
                let refused = !lost && control && matches!(result, Err(Error::Driver { .. }));
                let result =
                    if mutation && retire && !refused { Err(Error::OutcomeUnknown("mutation")) } else { result };
                let _ = request.reply.send(result);
                if cleanup_failed {
                    state.fail(Error::Input("Native cleanup failed; pool closed"));
                }
                if retire {
                    aborted = transaction;
                    transaction = false;
                    if lost {
                        if let Some(v) = connection.take() {
                            environment.discard_lost(v);
                        }
                    } else if let Some(v) = connection.take()
                        && let Err(error) = v.close()
                    {
                        state.fail(error);
                        break;
                    }
                }
                last_used = Instant::now();
            }
        }
    }
    if let Some(c) = connection.take() {
        if transaction
            && let Err(error) = c.end(false)
            && let Some(state) = weak.upgrade()
        {
            state.fail(error);
        }
        if let Err(error) = c.close()
            && let Some(state) = weak.upgrade()
        {
            state.fail(error);
        }
    }
    drop(connection);
    if let Err(error) = environment.close()
        && let Some(state) = weak.upgrade()
    {
        state.fail(error);
    }
}
