# tibero

[![crates.io](https://img.shields.io/crates/v/tibero)](https://crates.io/crates/tibero)
[![docs.rs](https://img.shields.io/docsrs/tibero)](https://docs.rs/tibero)
[![CI](https://github.com/coimstark/tibero-rs/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/coimstark/tibero-rs/actions/workflows/ci.yml)
[![Licence](https://img.shields.io/crates/l/tibero)](#licence)

An asynchronous client for the [Tibero](https://www.tmaxtibero.com) database. It speaks the
server's network protocol itself, so there is nothing to install: no vendor library, no Java, no
ODBC. It has a connection pool, transactions, prepared statements, typed rows, streaming results
and real server-side cancellation.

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
programs to run: one runs a query, the other tells whether a vendor client can be used.

## What was tested

| | State |
| --- | --- |
| Reading, parameters, large objects, blocks, cancellation: macOS arm64, Linux x86_64, Linux arm64 | tested against a real Tibero 7 server with a UTF-8 database |
| Writing: inserted and changed rows, `MERGE`, large objects, transactions, savepoints, definitions, triggers, locks, lost connections: macOS arm64 | tested against the same server |
| TLS | tested against an invented server only |
| Windows, macOS x86_64 | the same code; not tested against a real server |
| Tibero 6, databases with another character set | not tested |

TmaxTibero does not publish its protocol. What this crate knows about it, and how well each part was
checked, is in [docs/protocol.md](https://github.com/coimstark/tibero-rs/blob/main/docs/protocol.md).
If your server behaves differently, please [report it](https://github.com/coimstark/tibero-rs/issues).

## Encryption

The password is always encrypted with a key that the server sends, but nothing proves whose key it is, and
the rest is readable on the network. Use TLS in networks that you do not trust. The server must be set up
for it; it then listens two ports above its normal port.

```rust,no_run
# use tibero::{ConnectOptions, Tls};
# fn example() -> tibero::Result<()> {
let options = ConnectOptions::direct("db.example.com", 8629, "tibero", "scott", "secret")?.tls(Tls::Verified);
# Ok(())
# }
```

`Tls::Verified` checks the certificate against the authorities that the system trusts,
`Tls::Authority` against your own. `Tls::Unverified` encrypts without checking who answers.

## The vendor client

`ConnectOptions::vendor_client` connects through the vendor's own library tbCLI instead, with the
same results. You need it only for entries of an existing `tbdsn.tbr`
(`ConnectOptions::alias`), or if the server does something that this crate does not know yet.

This crate contains no vendor code. The library comes from your own Tibero installation or from
TmaxTibero, under their licence. It is loaded while your program runs, from the first of these:

1. the directory given to `ConnectOptions::client_directory`,
2. the directory in `TIBERO_NATIVE_LIB_DIR`,
3. `client/lib`, `client/bin`, `lib` and `bin` of `TB_HOME`,
4. where the system looks for libraries.

It was tested on Linux x86_64 with glibc. No vendor client is known for macOS or musl. One process can
use one version. tbCLI reads its settings from environment variables, so the first such connection sets
those it needs; see `ConnectOptions::vendor_client` for the list.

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

Two things that the server does with exact values:

- A `CLOB` cannot hold characters of more than 16 bits, such as emoji. The server stores U+FFFD instead,
  without an error, also for a literal. `NCLOB`, `VARCHAR` and `NVARCHAR2` keep them.
- An `f64` is sent as `NUMBER`, so that 0.1 stays 0.1 in a `NUMBER` column. In a `BINARY_DOUBLE` column the
  server's conversion can change its last bit.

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
Check the data before you repeat the change. A commit that the server refuses, for example because of a
deferred constraint, is an ordinary error, and the transaction is rolled back.

**Errors can be logged.** `Display` and `Debug` contain the operation, the server's error code and
the SQLSTATE, but never SQL, values or the server's text. `Error::message` gives you that text to
show to the user. `Error::kind` groups errors.

**Each connection has its own thread,** which all calls for that connection run on. Tokio's
threads are never blocked.

## Features

- `tls` (on by default): encrypted connections.
- `chrono`: conversions for `NaiveDate` and `NaiveDateTime`.
- `checksums`: `client::identify` recognises the vendor client builds that this crate was tested with.

## Limits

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
