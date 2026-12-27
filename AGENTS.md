# Instructions for coding agents

- `tibero` speaks Tibero's network protocol itself (`src/direct`, described in `docs/protocol.md`).
  `tibero-sys` is the raw tbCLI interface; `tibero` uses it when the caller asks for the vendor's
  client. No JDBC, no ODBC driver manager.
- `docs/protocol.md` and the code are in our own words. The vendor's programs may be studied to learn
  how the two sides talk to each other. Never copy code or text from them, and keep nothing that was
  taken out of them in this repository.
- Both clients must give the same values, errors and guarantees. Run the read-only checks with both
  after a change to either.
- The vendor client is loaded at run time. Both crates must build on every platform without it.
- No vendor library, header or licence file goes into this repository, and no credentials, host
  names or names of real databases. That includes tests, documents and commit messages.
- Never log SQL, values, credentials or the server's message. `Display` and `Debug` of an error
  leave them out; only `Error::message` returns the text.
- Native handles stay on the thread that created them and are neither `Send` nor `Sync`. The one
  exception is `SQLCancel`, which crashes the vendor client unless `TB_SID` is set.
- Never shorten a result or round a value silently. Never repeat a statement by yourself. If it is
  unknown whether a change took effect, report that.
- State in the README's platform table only what was tested. A compile check is not a test.
- `docs/testing.md` describes the checks. The writing tests need a server that may be written to;
  never run them on another one.
- No AI attribution in commits.
