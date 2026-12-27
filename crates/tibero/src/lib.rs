#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

mod direct;
mod error;
mod native;
mod pool;
mod query;
mod row;
mod settings;
mod time;

pub use error::{Diagnostic, Error, ErrorKind};
pub use native::Limits;
pub use pool::{Connection, Metrics, Pool, PoolOptions, Transaction};
pub use query::{Execution, Executor, Query, QueryAs, RowStream, Statement, query, query_as};
pub use row::{Blob, Clob, Column, Decimal, FromRow, FromValue, Parameter, Row, Type, Value};
pub use settings::{ConnectOptions, Tls};
pub use tibero_sys::LoadError;
pub use time::Timestamp;

/// What the functions of this crate return.
pub type Result<T> = std::result::Result<T, Error>;

/// Finding and loading the vendor client, for [`ConnectOptions::vendor_client`].
///
/// Other connections do not need it. A pool loads it by itself; use these functions to tell the
/// user early what is missing.
pub mod client {
    #[cfg(feature = "checksums")]
    pub use tibero_sys::identify;
    pub use tibero_sys::{Client, load, loaded, locate};

    /// Loads the client and initializes it once, without connecting anywhere.
    pub fn check(directory: Option<&std::path::Path>) -> crate::Result<()> {
        let client = load(directory)?;
        crate::native::Environment::new(client, Default::default())?.close()
    }
}
