# tibero-sys

The raw interface of tbCLI, the C client of the Tibero database. Use the
[`tibero`](https://crates.io/crates/tibero) crate unless you need these functions themselves.

Nothing is linked at build time. `load` finds the vendor's library and resolves its functions
while the program runs, so this crate builds everywhere and contains no vendor code. You need a
Tibero client from your own installation or from TmaxTibero.

`load` looks in the given directory, or in `TIBERO_NATIVE_LIB_DIR`, then in `TB_HOME`, then where
the system looks. On Linux it also finds the vendor's other libraries in that same directory,
without `LD_LIBRARY_PATH`.

The types follow the vendor's header `sqlcli.h`. In particular `SQLINTEGER` is a C `long`: 64 bits
on Linux x86_64, 32 bits on Windows. `tools/abi.c` in the repository checks the sizes against
your own headers.

The feature `checksums` adds `identify`, which recognises the client builds this was tested with.

This is an independent project. It is not affiliated with TmaxTibero. Licensed under
[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), as you prefer.
