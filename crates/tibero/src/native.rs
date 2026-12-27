use crate::{Error, direct::Link, error::Diagnostic};
use std::{cell::Cell, marker::PhantomData, rc::Rc, sync::Arc, sync::Mutex};
use tibero_sys::*;

static INITIALIZATION: Mutex<()> = Mutex::new(());

const _: () = {
    assert!(size_of::<SqlReturn>() == 2);
    // Scalars are passed in pointer-sized arguments.
    assert!(size_of::<SqlPointer>() >= size_of::<usize>());
};

pub(crate) fn driver_error(api: &Api, operation: &'static str, result: SqlReturn, of: Option<&Handle>) -> Error {
    let (mut sqlstate, mut native_code, mut text) = (None, None, None);
    if let Some(handle) = of {
        let mut state = [0_u8; 6];
        let mut native = 0;
        let mut message = vec![0_u8; 4096];
        let mut length = 0;
        // All buffers live through this synchronous call.
        let diagnostic = unsafe {
            (api.SQLGetDiagRec)(
                handle.kind,
                handle.raw,
                1,
                state.as_mut_ptr(),
                &mut native,
                message.as_mut_ptr(),
                message.len() as i16,
                &mut length,
            )
        };
        if succeeded(diagnostic)
            && state[5] == 0
            && state[..5].iter().all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        {
            sqlstate = String::from_utf8(state[..5].to_vec()).ok();
            #[allow(clippy::useless_conversion)] // `long` has 32 bits on Windows.
            {
                native_code = Some(native.into());
            }
            // A longer message was cut at the buffer, which ends with NUL.
            message.truncate(usize::try_from(length).unwrap_or(0).min(message.len() - 1));
            let message = String::from_utf8_lossy(&message);
            let message = message.trim_matches(|ch: char| ch.is_whitespace() || ch == '\0');
            if !message.is_empty() {
                text = Some(Diagnostic(message.to_owned()));
            }
        }
    }
    Error::Driver { operation, result, sqlstate, native_code, message: text }
}

pub(crate) fn succeeded(result: SqlReturn) -> bool {
    result == SQL_SUCCESS as i16 || result == SQL_SUCCESS_WITH_INFO as i16
}

/// The statement that a worker is running, so that another thread can cancel it.
#[derive(Default)]
pub(crate) struct Running(Mutex<RunningStatement>);

#[derive(Default)]
struct RunningStatement {
    /// Number of the request, 0 while the worker is idle.
    request: u64,
    statement: Option<(SqlHandle, &'static Api)>,
    /// A session without the vendor client, with its number and serial number.
    link: Option<(Arc<Link>, u32, u32)>,
    /// A cancellation was sent on the link.
    canceled: bool,
}

impl Running {
    fn lock(&self) -> std::sync::MutexGuard<'_, RunningStatement> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    pub(crate) fn begin(&self, request: u64) {
        self.lock().request = request;
    }
    pub(crate) fn end(&self) {
        self.lock().request = 0;
    }
    /// Asks the server to stop the statement of `request`. Returns whether that request is
    /// still running. The lock keeps the statement alive during the call.
    pub(crate) fn cancel(&self, request: u64) -> bool {
        let mut running = self.lock();
        if running.request != request {
            return false;
        }
        if running.cancel_link() {
            return true;
        }
        // The client reads TB_SID for this function only, and crashes if it is not set.
        let possible = std::env::var_os("TB_SID").is_some_and(|value| !value.is_empty());
        if let (true, Some((statement, api))) = (possible, running.statement)
            && let Some(cancel) = api.SQLCancel
        {
            // The interface allows this one function to be called from another thread.
            unsafe { cancel(statement) };
        }
        true
    }
    pub(crate) fn set_link(&self, link: Option<(Arc<Link>, u32, u32)>) {
        let mut running = self.lock();
        running.link = link;
        running.canceled = false;
    }
    /// The worker's own cancellation, when the time is up. Returns whether it was sent.
    pub(crate) fn cancel_now(&self) -> bool {
        let mut running = self.lock();
        running.request != 0 && running.cancel_link()
    }
    /// Ends the request and tells whether a cancellation was sent during it.
    pub(crate) fn finish(&self) -> bool {
        let mut running = self.lock();
        running.request = 0;
        std::mem::take(&mut running.canceled)
    }
}

impl RunningStatement {
    fn cancel_link(&mut self) -> bool {
        let sent = self.link.as_ref().is_some_and(|(link, session, serial)| link.cancel(*session, *serial));
        self.canceled |= sent;
        sent
    }
}

pub(crate) struct Handle {
    pub(crate) raw: SqlHandle,
    kind: SqlSmallInt,
    pub(crate) api: &'static Api,
    pub(crate) failed_cleanup: Rc<Cell<bool>>,
    running: Option<Arc<Running>>,
    // Native handles remain on their creating worker; no vendor thread-safety assumption.
    _owner: PhantomData<Rc<()>>,
}

impl Handle {
    fn environment(api: &'static Api) -> Result<Self, Error> {
        let mut raw = SQL_NULL_HANDLE as SqlHandle;
        let input = SQL_NULL_HANDLE as SqlHandle;
        // The output slot is correctly aligned and exclusively borrowed until the call returns.
        let result = match api.SQLAllocHandle2 {
            // On UNIX tbCLI is only safe in several threads when it is told so here.
            Some(allocate) => unsafe { allocate(SQL_HANDLE_ENV as _, input, &mut raw, 1) },
            None if cfg!(windows) => unsafe { (api.SQLAllocHandle)(SQL_HANDLE_ENV as _, input, &mut raw) },
            None => return Err(tibero_sys::LoadError::MissingFunction("SQLAllocHandle2").into()),
        };
        Self::adopt(api, SQL_HANDLE_ENV as _, "allocate environment", raw, result, None)
    }

    pub(crate) fn child(&self, kind: u32) -> Result<Self, Error> {
        let operation = match (self.kind as u32, kind) {
            (SQL_HANDLE_ENV, SQL_HANDLE_DBC) => "allocate connection",
            (SQL_HANDLE_DBC, SQL_HANDLE_STMT) => "allocate statement",
            _ => return Err(Error::Input("Invalid native handle allocation context")),
        };
        let mut raw = SQL_NULL_HANDLE as SqlHandle;
        let result = unsafe { (self.api.SQLAllocHandle)(kind as _, self.raw, &mut raw) };
        Self::adopt(self.api, kind as _, operation, raw, result, Some(self))
    }

    fn adopt(
        api: &'static Api,
        kind: SqlSmallInt,
        operation: &'static str,
        raw: SqlHandle,
        result: SqlReturn,
        parent: Option<&Handle>,
    ) -> Result<Self, Error> {
        if !succeeded(result) {
            // Failed child allocation stores diagnostics on its still-owned input handle.
            return Err(driver_error(api, operation, result, parent));
        }
        if raw == SQL_NULL_HANDLE as SqlHandle {
            return Err(Error::Input("tbCLI returned a null handle on successful allocation"));
        }
        let handle = Self {
            raw,
            kind,
            api,
            failed_cleanup: parent.map_or_else(|| Rc::new(Cell::new(false)), |p| p.failed_cleanup.clone()),
            running: None,
            _owner: PhantomData,
        };
        handle.check(operation, result)?;
        Ok(handle)
    }

    /// Lets `running` cancel this statement until it is released.
    pub(crate) fn cancellable(&mut self, running: &Arc<Running>) {
        running.lock().statement = Some((self.raw, self.api));
        self.running = Some(running.clone());
    }

    pub(crate) fn check(&self, operation: &'static str, result: SqlReturn) -> Result<(), Error> {
        if result == SQL_SUCCESS as i16 { Ok(()) } else { Err(driver_error(self.api, operation, result, Some(self))) }
    }

    pub(crate) fn release(&mut self) -> Result<(), Error> {
        if let Some(running) = self.running.take() {
            running.lock().statement = None;
        }
        if self.raw == SQL_NULL_HANDLE as SqlHandle {
            return Ok(());
        }
        let raw = std::mem::replace(&mut self.raw, SQL_NULL_HANDLE as SqlHandle);
        // Ownership is consumed once; the handle is never reused after release is attempted.
        let result = unsafe { (self.api.SQLFreeHandle)(self.kind, raw) };
        if result == SQL_SUCCESS as i16 {
            Ok(())
        } else {
            self.failed_cleanup.set(true);
            Err(driver_error(self.api, "free", result, None))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

pub(crate) struct Environment {
    handle: Handle,
    // Set when a lost connection could not be freed; its environment then stays allocated.
    orphaned: Cell<bool>,
    running: Arc<Running>,
}

impl Environment {
    pub(crate) fn failed_cleanup(&self) -> bool {
        self.handle.failed_cleanup.get()
    }
    /// Drops a connection the server no longer has. The vendor may refuse to disconnect or
    /// free it, which must not disable the other connections: whatever it refuses to free
    /// is leaked, never reused.
    pub(crate) fn discard_lost(&self, connection: Connection<'_>) {
        if connection.close().is_err() || self.failed_cleanup() {
            self.orphaned.set(true);
            self.handle.failed_cleanup.set(false);
        }
    }
    pub(crate) fn new(client: &'static Client, running: Arc<Running>) -> Result<Self, Error> {
        // UNIX tbCLI requires multithread mode on the first environment allocation.
        let _initialization = INITIALIZATION.lock().map_err(|_| Error::Closed)?;
        let handle = Handle::environment(client.api())?;
        // This vendor attribute encodes a scalar in the pointer value; it is not dereferenced.
        let result = unsafe {
            (handle.api.SQLSetEnvAttr)(
                handle.raw,
                SQL_ATTR_ODBC_VERSION as SqlInteger,
                std::ptr::without_provenance_mut(SQL_OV_ODBC3 as usize),
                0,
            )
        };
        handle.check("configure environment", result)?;
        Ok(Self { handle, orphaned: Cell::new(false), running })
    }

    pub(crate) fn connect<'a>(&'a self, server: &str, user: &str, password: &str) -> Result<Connection<'a>, Error> {
        // `ConnectOptions` checked the lengths and that there is no NUL.
        let mut server = server.as_bytes().to_vec();
        let mut user = user.as_bytes().to_vec();
        let mut password = zeroize::Zeroizing::new(password.as_bytes().to_vec());
        let handle = self.handle.child(SQL_HANDLE_DBC)?;
        // Explicit lengths bound each mutable input buffer; the CLI must finish before they drop.
        let result = unsafe {
            (handle.api.SQLConnect)(
                handle.raw,
                server.as_mut_ptr(),
                server.len() as i16,
                user.as_mut_ptr(),
                user.len() as i16,
                password.as_mut_ptr(),
                password.len() as i16,
            )
        };
        let connection = Connection { handle, connected: succeeded(result), environment: self };
        // A warning, for example about a password that expires soon, is not a failure.
        if let Err(warning) = connection.handle.check("connect", result) {
            if !connection.connected {
                return Err(warning);
            }
            tracing::warn!(%warning, "Tibero connected with a warning");
        }
        Ok(connection)
    }

    pub(crate) fn close(mut self) -> Result<(), Error> {
        if self.orphaned.get() {
            // Leaked children still refer to it.
            self.handle.raw = SQL_NULL_HANDLE as SqlHandle;
            return Ok(());
        }
        self.handle.release()
    }
}

pub(crate) struct Connection<'a> {
    pub(crate) handle: Handle,
    connected: bool,
    environment: &'a Environment,
}

impl Connection<'_> {
    pub(crate) fn running(&self) -> &Arc<Running> {
        &self.environment.running
    }

    fn disconnect(&mut self) -> Result<(), Error> {
        if !std::mem::replace(&mut self.connected, false) {
            return Ok(());
        }
        // The environment borrow and live handle outlast this synchronous disconnect.
        let result = unsafe { (self.handle.api.SQLDisconnect)(self.handle.raw) };
        match self.handle.check("disconnect", result) {
            // The server may already have closed a timed-out connection; it is never reused.
            Err(error) if error.sqlstate() == Some("08003") => Ok(()),
            result => result,
        }
    }

    pub(crate) fn close(mut self) -> Result<(), Error> {
        let disconnected = self.disconnect();
        let released = self.handle.release();
        disconnected.and(released)
    }
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        let _ = self.disconnect();
    }
}

#[path = "io.rs"]
mod io;
pub use io::Limits;
pub(crate) use io::{Batch, Budget};

#[cfg(test)]
mod affinity_tests {
    use super::*;
    trait NotSend<A> {
        fn proof() {}
    }
    impl<T: ?Sized> NotSend<()> for T {}
    impl<T: ?Sized + Send> NotSend<u8> for T {}
    trait NotSync<A> {
        fn proof() {}
    }
    impl<T: ?Sized> NotSync<()> for T {}
    impl<T: ?Sized + Sync> NotSync<u8> for T {}
    #[test]
    fn native_handles_are_neither_send_nor_sync() {
        let _ = <Handle as NotSend<_>>::proof;
        let _ = <Environment as NotSend<_>>::proof;
        let _ = <Connection<'_> as NotSend<_>>::proof;
        let _ = <Handle as NotSync<_>>::proof;
        let _ = <Environment as NotSync<_>>::proof;
        let _ = <Connection<'_> as NotSync<_>>::proof;
        fn asynchronous_lease_is_send<T: Send>() {}
        fn pool_is_send_sync<T: Send + Sync>() {}
        asynchronous_lease_is_send::<crate::Connection>();
        asynchronous_lease_is_send::<crate::RowStream<'static>>();
        pool_is_send_sync::<crate::Pool>();
    }
}
