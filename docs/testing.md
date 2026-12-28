# Testing

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
```

These need no server and no vendor client. `tests/direct.rs` runs the network protocol against an
invented server, which can do what must not be tried on a real one: lose connections, refuse
logins, change rows. The other tests are marked as ignored and need a Tibero server.

## Read-only checks

They select from `DUAL`, create nothing and change nothing. They print step names, type names and
error codes, never connection details.

```bash
export TIBERO_ENV_FILE=/path/to/connection.env
cargo test --all-features -p tibero --test read_only -- --include-ignored --nocapture
```

The file has the lines `TIBERO_HOST`, `TIBERO_PORT`, `TIBERO_DATABASE`, `TIBERO_USER` and
`TIBERO_PASSWORD`, each as `NAME=value`.

Run them a second time through the vendor client, on Linux x86_64. Both must give the same results:

```bash
export TIBERO_NATIVE_LIB_DIR=/path/to/tibero7/client/lib
export TIBERO_VENDOR_CLIENT=1
```

## Checks that write

Only for a server that you may write to. They create objects with unused names, `COIM_TEST_`, eight random
hexadecimal digits and a suffix, in the schema of the login, and use nothing else. Each name is written to
an inventory file before the object is created. At the end, exactly these objects are dropped, and
the catalog of the server is asked whether they are gone. The file is removed only then.

```bash
export TIBERO_ENV_FILE=/path/to/connection.env
export TIBERO_TEST_WRITES=1
export TIBERO_TEST_INVENTORY=/path/to/a/new/file
cargo test -p tibero --test writes -- --ignored --nocapture --exact writes_to_a_real_server
cargo test -p tibero --test native -- --ignored --nocapture
```

If a run was interrupted, the file is still there, and the next run refuses to start. This drops what is left:

```bash
cargo test -p tibero --test writes -- --ignored --nocapture --exact cleans_up_an_interrupted_run
```

`TIBERO_TEST_MESSAGES=1` also prints what the server says about errors, without the name of the login.

`tests/native.rs` also runs through the vendor client: without `TIBERO_ENV_FILE`, its settings come from
`ConnectOptions::from_env`, which needs an entry in `tbdsn.tbr`.

## ABI

`tools/abi.c` checks the type sizes against the vendor's headers:

```bash
cc -I"$TB_HOME/client/include" tools/abi.c -L"$TIBERO_NATIVE_LIB_DIR" -ltbcli -o /tmp/abi
```
