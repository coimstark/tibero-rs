# Changelog

## 0.5.1

Writing was checked against a real server. These defects were found and corrected:

- A commit that the server refuses, for example because of a deferred constraint, was reported as
  `OutcomeUnknown`. It is now the server's own error.
- `SELECT … FOR UPDATE` outside a transaction left the rows locked until the connection was used for
  something else.
- Text of more than 4000 bytes lost characters of more than 16 bits, such as emoji, in an `NCLOB` column.
- Syntax errors have the kind `Statement`, and values that cannot be converted have the kind `Data`.

## 0.5.0

- Connections no longer need the vendor client. The crate speaks Tibero's network protocol itself, on
  every platform. `ConnectOptions::direct` and `definition` use it by default.
- `ConnectOptions::vendor_client` selects the vendor's library as before. `alias`, `from_env` and
  `client_directory` always use it.
- `ConnectOptions::tls` and `Tls` for encrypted connections, with the feature `tls`. A definition with
  `PROTOCOL=TCPS` also encrypts.
- `definition` accepts only the keys that it understands, unless the vendor client is used.
- A refused login has the SQLSTATE 28000.
- `tibero-sys` has not changed.

## 0.4.0

First public version.

- The vendor client is loaded at run time. The crates build on every platform and without it.
- `ConnectOptions::direct` and `definition` connect without a `tbdsn.tbr` file.
- Abandoned and expired statements are canceled on the server.
- `Timestamp` for `DATE` and `TIMESTAMP`, conversions for `chrono`, and `Blob` parameters.
- `RowStream::columns` and `Statement::columns` describe a result, also an empty one. Columns
  carry the server's type name, size, scale and whether they can be `NULL`.
- `Execution` reports affected rows and warnings, such as a procedure with compilation errors.
- A `Pool` passed by value runs a query whose `RowStream` borrows nothing, so that a program can
  keep a cursor open.
- `Limits::unlimited` and `Query::no_timeout` for exports.
- Connections beyond `min_connections` are opened when they are needed.
- `Error::kind`, `message`, `sqlstate` and `native_code`.
- `Decimal` accepts every `NUMBER`, up to 40 significant digits.
