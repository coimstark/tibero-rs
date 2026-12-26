# tibero

[![crates.io](https://img.shields.io/crates/v/tibero)](https://crates.io/crates/tibero)
[![docs.rs](https://img.shields.io/docsrs/tibero)](https://docs.rs/tibero)
[![CI](https://github.com/coimstark/tibero-rs/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/coimstark/tibero-rs/actions/workflows/ci.yml)
[![Licence](https://img.shields.io/crates/l/tibero)](#licence)

An asynchronous client for the [Tibero](https://www.tmaxtibero.com) database, built on the
vendor's native client library, tbCLI. It has a connection pool, transactions, prepared
statements, typed rows, streaming results and real server-side cancellation. There is no
Java, no ODBC driver manager and no home-made network protocol.

```bash
cargo add tibero
cargo add tokio --features full
```

```rust,no_run
use tibero::{ConnectOptions, Pool, PoolOptions, query};

# async fn example() -> tibero::Result<()> {
let options = ConnectOptions::direct("db.example.com", 8629, "tibero", "scott", "secret")?;
let pool = Pool::connect(options, PoolOptions::default()).await?;

let row = query("SELECT ? AS ID, SYSDATE AS TODAY FROM DUAL").bind(42i64).fetch_one(&pool).await?;
let id: i64 = row.try_get("ID")?;
let today: tibero::Timestamp = row.try_get("TODAY")?;

let mut transaction = pool.begin().await?;
query("UPDATE ACCOUNT SET BALANCE = BALANCE - ? WHERE ID = ?")
    .bind(10i64)
    .bind(id)
    .execute(&mut transaction)
    .await?;
transaction.commit().await?;
# let _ = today;
# Ok(())
# }
```

## Examples

A transaction is rolled back when it is dropped without `commit`:

```rust,no_run
# use tibero::{Pool, query};
# async fn example(pool: &Pool) -> tibero::Result<()> {
let mut transaction = pool.begin().await?;
let done = query("UPDATE ACCOUNT SET BALANCE = BALANCE - ? WHERE ID = ?")
    .bind(10i64)
    .bind(42i64)
    .execute(&mut transaction)
    .await?;
if done.rows_affected == Some(1) {
    transaction.commit().await?;
} else {
    transaction.rollback().await?;
}
# Ok(())
# }
```

A prepared statement belongs to one connection, and runs again with other values:

```rust,no_run
# use tibero::Pool;
# async fn example(pool: &Pool) -> tibero::Result<()> {
let mut connection = pool.acquire().await?;
let by_id = connection.prepare("SELECT NAME FROM CUSTOMER WHERE ID = ?").await?;
for id in [1i64, 2, 3] {
    for row in by_id.query().bind(id).fetch_all(&mut connection).await? {
        println!("{:?}", row.try_get::<Option<String>>("NAME")?);
    }
}
# Ok(())
# }
```

Whether a failed statement may be sent again:

```rust,no_run
# use tibero::{Error, Pool, query};
# async fn example(pool: &Pool) {
match query("DELETE FROM CART WHERE ID = ?").bind(7i64).execute(pool).await {
    Ok(done) => println!("{:?}", done.rows_affected),
    Err(Error::OutcomeUnknown(_)) => println!("Look at the table before you repeat this."),
    Err(error) => println!("Refused: {error} ({:?})", error.native_code()),
}
# }
```

[`examples/`](https://github.com/coimstark/tibero-rs/tree/main/crates/tibero/examples) has two
programs to run: one tells whether the client on your computer can be used, the other runs a query.

## The vendor client

This crate contains no vendor code. You need the Tibero client from your own Tibero
installation or from TmaxTibero, under their licence. It is loaded while your program runs,
so everything compiles without it, on every platform.

The client is looked for in this order:

1. the directory given to `ConnectOptions::client_directory`,
2. the directory in `TIBERO_NATIVE_LIB_DIR`,
3. `client/lib`, `client/bin`, `lib` and `bin` of `TB_HOME`,
4. where the system looks for libraries.

On Linux, `LD_LIBRARY_PATH` is not needed for the first three. `client::check` tells whether a
client can be used, before you connect. The error names the places that were searched, or the
reason the system gave.

| Platform | State |
| --- | --- |
| Linux x86_64 with glibc, Tibero 7 | tested against a real server |
| Linux aarch64 with glibc | compiles; not tested, needs a client for that architecture |
| Windows x86_64 | compiles; not tested against a server |
| macOS, musl | compiles; no vendor client is known, so connecting fails with `Error::Client` |

## Behaviour worth knowing

**Values are exact.** Cells arrive as the text the server sent, or as bytes. Converting to
`i64`, `f64`, `Decimal`, `Timestamp`, `bool` and so on either works exactly or is an error. `NULL`
is only accepted by `Option`.

| Tibero | Rust |
| --- | --- |
| `NUMBER` | `i64`, `i32`, `Decimal`, `f64`, `String` |
| `BINARY_FLOAT`, `BINARY_DOUBLE` | `f64`, `String` |
| `CHAR`, `VARCHAR`, `NCHAR`, `NVARCHAR2`, `CLOB`, `NCLOB`, `LONG` | `String` |
| `RAW`, `BLOB`, `LONG RAW` | `Vec<u8>` |
| `DATE`, `TIMESTAMP` | `Timestamp`, `chrono::NaiveDateTime` and `NaiveDate` (feature `chrono`), `String` |
| `TIMESTAMP WITH TIME ZONE`, intervals | `String` |

Bind `Clob` and `Blob` for large parameters.

**Results are never shortened silently.** `Limits` protects `fetch_all` from results that are too
large. More than the limit is an error. Use `Limits::unlimited()` with a stream, which holds only
a few batches in memory:

```rust,no_run
# use tibero::{Limits, Pool, query};
# async fn example(pool: &Pool) -> tibero::Result<()> {
let mut rows = query("SELECT * FROM BIG_TABLE").limits(Limits::unlimited()).no_timeout().fetch(pool).await?;
let columns = rows.columns().await?; // also for an empty result
while let Some(batch) = rows.next_batch().await? {
    println!("{} rows of {} columns", batch.len(), columns.len());
}
# Ok(())
# }
```

**Dropping cancels.** A statement whose future or stream is dropped, or whose time is up, is
stopped on the server. Its connection is used again only after the server has answered.

**Unknown outcomes are reported as unknown.** If the time runs out or the connection breaks
while a change is being made, you get `Error::OutcomeUnknown`. Nothing is ever sent a second time.
Check the data before you repeat the change.

**Errors can be logged.** `Display` and `Debug` contain the operation, the server's error code and
the SQLSTATE, but never SQL, values or the server's text. `Error::message` gives you that text to
show to the user. `Error::kind` groups errors.

**Each connection has its own thread,** which all calls for that connection run on. Tokio's
threads are never blocked.

**The environment is changed once.** tbCLI reads its settings from environment variables. The
first connection made with `ConnectOptions::direct` or `definition` sets those it needs. See
`ConnectOptions::direct` for the list. `ConnectOptions::alias` uses your own `tbdsn.tbr` and
changes nothing.

## Features

- `chrono`: conversions for `NaiveDate` and `NaiveDateTime`.
- `checksums`: `client::identify` recognises the client builds that this crate was tested with.

## Limits

- One process can use one client version.
- Array binding, output parameters, `REF CURSOR` and named types are not supported yet.
- Requires Rust 1.100 and a Tokio runtime with the time driver enabled.

[Thoptera](https://github.com/coimstark/thoptera), a database manager, uses this crate through its
[driver for DBX](https://github.com/coimstark/dbx/tree/thoptera/crates/dbx-driver-tibero).

Questions are welcome in [Discussions](https://github.com/coimstark/tibero-rs/discussions), and
changes as described in [CONTRIBUTING.md](https://github.com/coimstark/tibero-rs/blob/main/CONTRIBUTING.md).
Report security problems [privately](https://github.com/coimstark/tibero-rs/security/advisories/new).

## Licence

This is an independent project. It is not affiliated with TmaxTibero. Licensed under
[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), as you prefer.
