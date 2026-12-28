use std::fmt;

/// Text that the server or the vendor client reported. It can quote SQL or data, so `Debug` hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct Diagnostic(pub(crate) String);

impl Diagnostic {
    /// The text itself.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Diagnostic(..)")
    }
}

/// What went wrong.
///
/// `Display` and `Debug` never contain SQL, values or the server's message, so errors can be
/// logged. Use [`Error::message`] to show the server's own words to the user.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Error {
    /// The vendor client library could not be loaded.
    Client(tibero_sys::LoadError),
    /// The operation was cancelled.
    Canceled,
    /// The queue of the pool is full.
    Busy,
    /// The pool is closed.
    Closed,
    /// The operation did not finish in time. Nothing was changed.
    Deadline,
    /// The query returned no row.
    RowNotFound,
    /// An earlier failure ended the transaction. It cannot be committed.
    TransactionAborted,
    /// The server connection is gone. Nothing was sent again; the pool opens a new one.
    ConnectionLost,
    /// A value does not have the requested type or is not what was expected.
    Decode(&'static str),
    /// It is not known whether a change took effect. Check before you repeat it.
    OutcomeUnknown(&'static str),
    /// Native resources could not be released.
    Cleanup {
        /// What failed first.
        primary: Box<Error>,
        /// Why the cleanup failed.
        cleanup: Box<Error>,
    },
    /// A setting, statement, parameter or limit is not acceptable.
    Input(&'static str),
    /// The client or the server reported an error.
    #[non_exhaustive]
    Driver {
        /// What was being done, for example `prepare`.
        operation: &'static str,
        /// Return code of tbCLI: 1 for a warning, -1 for an error.
        result: i16,
        /// SQLSTATE, five characters.
        sqlstate: Option<String>,
        /// The server's error number.
        native_code: Option<i64>,
        /// The server's text. See [`Error::message`].
        message: Option<Diagnostic>,
    },
}

/// Rough classification of an [`Error`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The vendor client library is missing or unusable.
    ClientLibrary,
    /// The caller's settings, SQL text, parameters or limits.
    Input,
    /// The server refused the credentials.
    Authentication,
    /// The connection could not be opened or was lost.
    Connection,
    /// SQL syntax, unknown objects or missing privileges.
    Statement,
    /// A constraint was violated.
    Constraint,
    /// A value does not fit or cannot be converted.
    Data,
    /// Cancelled by the caller.
    Canceled,
    /// Not finished in time, nothing changed.
    Timeout,
    /// The pool is full or closed.
    Pool,
    /// The query returned no row.
    RowNotFound,
    /// A change may or may not have taken effect.
    OutcomeUnknown,
    /// Anything else.
    Other,
}

impl Error {
    /// The class of this error.
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Client(_) => ErrorKind::ClientLibrary,
            Self::Canceled => ErrorKind::Canceled,
            Self::Busy | Self::Closed => ErrorKind::Pool,
            Self::Deadline => ErrorKind::Timeout,
            Self::RowNotFound => ErrorKind::RowNotFound,
            Self::ConnectionLost => ErrorKind::Connection,
            Self::Decode(_) => ErrorKind::Data,
            Self::OutcomeUnknown(_) => ErrorKind::OutcomeUnknown,
            Self::Input(_) => ErrorKind::Input,
            Self::Cleanup { primary, .. } => primary.kind(),
            Self::TransactionAborted => ErrorKind::Other,
            Self::Driver { sqlstate, .. } => match sqlstate.as_deref().and_then(|state| state.get(..2)) {
                Some("08") => ErrorKind::Connection,
                Some("28") => ErrorKind::Authentication,
                Some("23") => ErrorKind::Constraint,
                Some("21" | "22") => ErrorKind::Data,
                // Tibero has states of its own.
                Some("ER") if sqlstate.as_deref() == Some("ERRPS") => ErrorKind::Statement,
                Some("ER") if sqlstate.as_deref() == Some("ERRDT") => ErrorKind::Data,
                Some("42" | "44") => ErrorKind::Statement,
                _ if sqlstate.as_deref() == Some("HY008") => ErrorKind::Canceled,
                _ if sqlstate.as_deref().is_some_and(|state| state.starts_with("HYT")) => ErrorKind::Timeout,
                _ => ErrorKind::Other,
            },
        }
    }

    /// The server's or client's own message. It can quote SQL, names and values: show it to
    /// the user, but think twice before you log it.
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Driver { message, .. } => message.as_ref().map(Diagnostic::as_str),
            Self::Cleanup { primary, .. } => primary.message(),
            _ => None,
        }
    }

    /// The five-character SQLSTATE.
    pub fn sqlstate(&self) -> Option<&str> {
        match self {
            Self::Driver { sqlstate, .. } => sqlstate.as_deref(),
            Self::Cleanup { primary, .. } => primary.sqlstate(),
            _ => None,
        }
    }

    /// The error number of Tibero.
    pub fn native_code(&self) -> Option<i64> {
        match self {
            Self::Driver { native_code, .. } => *native_code,
            Self::Cleanup { primary, .. } => primary.native_code(),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client(error) => error.fmt(f),
            Self::Canceled => f.write_str("the operation was cancelled"),
            Self::Busy => f.write_str("the queue of the Tibero pool is full"),
            Self::Closed => f.write_str("the Tibero pool is closed"),
            Self::Deadline => f.write_str("the Tibero operation did not finish in time"),
            Self::RowNotFound => f.write_str("the query returned no row"),
            Self::TransactionAborted => f.write_str("the transaction was aborted and cannot be committed"),
            Self::ConnectionLost => f.write_str("the connection to Tibero was lost"),
            Self::Decode(reason) | Self::Input(reason) => f.write_str(reason),
            Self::OutcomeUnknown(operation) => {
                write!(f, "the outcome of the {operation} is unknown; check before you repeat it")
            }
            Self::Cleanup { primary, cleanup } => write!(f, "{primary}; releasing resources failed: {cleanup}"),
            Self::Driver { operation, result, sqlstate, native_code, .. } => {
                write!(f, "Tibero {operation} failed (")?;
                if let Some(code) = native_code {
                    write!(f, "code {code}, ")?;
                }
                match sqlstate {
                    Some(state) => write!(f, "SQLSTATE {state})"),
                    None => write!(f, "result {result})"),
                }
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Client(error) => Some(error),
            Self::Cleanup { primary, .. } => Some(primary.as_ref()),
            _ => None,
        }
    }
}

impl From<tibero_sys::LoadError> for Error {
    fn from(error: tibero_sys::LoadError) -> Self {
        Self::Client(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_errors_never_contain_the_server_message() {
        let error = Error::Driver {
            operation: "prepare",
            result: -1,
            sqlstate: Some("42S02".into()),
            native_code: Some(-8033),
            message: Some(Diagnostic("secret table".into())),
        };
        assert_eq!(error.to_string(), "Tibero prepare failed (code -8033, SQLSTATE 42S02)");
        assert!(!format!("{error:?}").contains("secret"));
        assert_eq!(error.message(), Some("secret table"));
        assert_eq!(error.kind(), ErrorKind::Statement);
    }
}
