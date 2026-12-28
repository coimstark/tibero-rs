# Tibero's network protocol

What this crate knows about the protocol between a Tibero client and server. TmaxTibero does not
publish a description. This one was worked out by observing a Tibero 7 server's answers, by studying how
existing clients behave, and from [gibero](https://github.com/sankooc/gibero), an Apache-2.0
driver in Go. It is written in our own words and says for each part how well it was checked. It covers what
the crate uses, not everything there is.

The code is in [`crates/tibero/src/direct`](../crates/tibero/src/direct).

## Messages

All numbers are big-endian. `u32` is four bytes. Every message starts with 16 bytes:

| Bytes | Meaning |
| --- | --- |
| 0–3 | kind of message |
| 4–7 | length of the body |
| 8–15 | a sequence number that only the server uses; a client may send 0 |

A *field* is its length as `u32`, the bytes, and one to four zero bytes up to a multiple of four. A field
that already ends on a multiple of four still gets four.

A *cell* is the value of a column or parameter: one byte with the length up to 250, or the byte 254 and
the length in two bytes. Length 0 is `NULL`.

## Opening a session

1. The client connects. **The server speaks first** with kind 0: protocol version (major, minor), number
   of the character set, whether the server is big-endian, whether it is a NanoBase, product version
   (major, minor), then the product name and version as fields, two numbers of the server's own, the
   number of the national character set, and flags.
2. The client sends kind 282 without a body. The server answers 283 with one field: an RSA public key in
   PEM form, encoded in Base64 once more.
3. The client sends the login, kind 137: the protocol version that it speaks (2.17 here), a 0, the user
   name, the database name, the password, then counted lists of numbered texts about the client (program,
   user, computer) and of session settings (formats, language, time zone), and a last number.
4. The server answers with kind 2 and the numbers of the session, or with an error.

The password is encrypted with that key (RSA with OAEP and SHA-1, which the server prescribes) and sent in
Base64. Protocol versions before 2.9 do not have this; the crate refuses them. The key is not signed by
anyone, so only TLS protects against a computer that pretends to be the server.

The server compares user names as they are sent. A client has to change them to upper case unless they are
in quotation marks.

Error −17001 is a wrong user name or password. It comes with SQLSTATE 08001; the crate reports 28000,
so that nobody takes it for a network problem and tries again. Error −12060 asks the client to use
another server of the cluster.

**TLS.** The server listens for it two ports above its normal port. The handshake comes first, then the
same messages.

## Statements

| Kind | Direction | Purpose |
| --- | --- | --- |
| 3 → 4 | request, answer | prepare: number of parameters, description of the columns |
| 6 | request | run a text without parameters |
| 7 | request | run a text with parameters |
| 8, 11 | answer | a cursor; 11 already has the first rows |
| 13 | answer | number of changed rows |
| 14, 15 | answer | a procedure or a block has run |
| 16 | answer | the server wants the value of a large parameter |
| 54 | request | a piece of that value; an empty one ends it |
| 18 → 19 | request, answer | fetch rows |
| 22 → 75 | request, answer | close a cursor |
| 23, 24 → 75 | request, answer | commit, roll back |
| 65 | request | cancel the running statement; sent while the server is busy |
| 75, 76 | answer | done, error |
| 129 → 75 | request, answer | ping |
| 28 | request | end the session |

Things that are easy to get wrong:

- An anonymous block cannot be prepared (−15002). It can only be run.
- The server settles the types of parameters when it has the text and the values together. Running a
  prepared statement by its number with typed values fails (−12018), so the text is sent again.
- A request to run a statement says how many rows to send at once. **It must say 0 if the statement
  returns none.** Otherwise the server does not answer at all.
- Since protocol 2.17 the answer to `ALTER SESSION` is kind 2, followed by a second message.
- Rows are not inside the body of their message. The body has the number of rows, whether these are the
  last ones, and the number of bytes that follow after the message.
- The server sends about 64 KiB of rows for each answer, whatever number of rows is requested. A
  *negative* number *−n* requests *n* answers in a row. The last rows end them early, and so does an error.
- A cancellation is answered by the statement itself, with error −12040. If the statement had already
  ended, nothing is sent. A ping afterwards tells the two apart.

## Values

| Type | Form |
| --- | --- |
| `NUMBER` | one byte with sign and exponent to the base 100, then two digits in each byte; negative numbers are complemented and end with `F0` |
| `CHAR`, `VARCHAR` | character set of the database |
| `NCHAR`, `NVARCHAR` | national character set |
| `DATE` | century + 100, year + 100, month, day, hour, minute, second, 0 |
| `TIMESTAMP` | the same, then nanoseconds in four bytes |
| `TIMESTAMP WITH TIME ZONE` | the time in UTC, then offset and number of the zone; 582 is "only an offset" |
| intervals | parts in excess of 2³⁰, so that they sort |
| `BINARY_FLOAT`, `BINARY_DOUBLE` | IEEE 754 with the sign bit changed, negative ones complemented |
| `ROWID` | 12 bytes in the byte order of the server |
| `CLOB`, `NCLOB` | a locator; the text is UTF-16, big-endian, whatever the character set of the database is |
| `BLOB` | a locator |
| `LONG`, `LONG RAW` | a locator, read piece by piece |

Small large objects are inside their locator. Others are read with kinds 33 → 34 (length) and 35 → 36
(a piece); `LONG` with 52 → 53.

Only the server knows the numbers of its time zones. The crate asks it to write such a time as text.

`N'…'` literals are sent in UTF-8 when the character set of the database is another one.

## Errors

Kind 76 has flags, then a list. Each entry has a number, a SQLSTATE in 6 bytes and a text in 712 bytes, each
ended by a zero. The highest bit of the flags says that the server has ended the session.

## How well this is checked

| Part | Checked |
| --- | --- |
| Login, reading, all types above, parameters, large objects, blocks, cancellation, errors | against a real Tibero 7 server with a UTF-8 database, protocol 2.22, on macOS arm64, Linux x86_64 and Linux arm64 |
| Same results as with the vendor client | same server, same checks, Linux x86_64 |
| Inserted and changed rows, large objects, transactions, savepoints, definitions, triggers, locks, deadlocks, refused changes and commits, lost connections and unknown outcomes | same server, on macOS arm64, in [`tests/writes.rs`](../crates/tibero/tests/writes.rs) |
| Refused logins, other servers of a cluster | against an invented server in [`tests/direct.rs`](../crates/tibero/tests/direct.rs) |
| TLS | against an invented server; not against a real one |
| Databases with another character set, big-endian servers, Tibero 6 | not checked |
