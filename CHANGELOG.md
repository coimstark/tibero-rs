# Changelog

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
