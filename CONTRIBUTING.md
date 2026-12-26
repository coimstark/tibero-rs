# Contributing

Questions and ideas go to [Discussions](https://github.com/coimstark/tibero-rs/discussions), defects
to [Issues](https://github.com/coimstark/tibero-rs/issues). For a defect, give the crate version, the
platform, the server version, and `Error::kind` with `native_code`. Leave out credentials, host names
and real data.

Before a pull request, run what CI runs. It needs neither a server nor the vendor's client:

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
```

[docs/testing.md](docs/testing.md) describes the checks against a server. Say in the pull request
which of them you ran, and on what.

- Results are never shortened or rounded silently, and no statement is sent twice.
- SQL, values, credentials and the server's text never appear in `Display` or `Debug` of an error.
- No vendor library, header or licence file goes into the repository.

Contributions are licensed under MIT or Apache-2.0, like the crates.
