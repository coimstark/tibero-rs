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

Only for a server that you may write to. They create one table with the name you give, use it and
drop it. They refuse a name that already exists. The settings come from
`TIBERO_ENV_FILE` as above, or from `ConnectOptions::from_env` if that is not set; the second way needs an
entry in `tbdsn.tbr` and the vendor client.

```bash
export TIBERO_INTEGRATION_ALLOW_DDL=1
export TIBERO_INTEGRATION_TABLE=TRS_IT_0123456789ABCDEF   # 16 random hexadecimal digits
cargo test -p tibero --test native -- --ignored --exact actual_tibero_contract_and_cleanup
```

If that was interrupted, run the test `cleanup_owned_table` with the same table name.

## ABI

`tools/abi.c` checks the type sizes against the vendor's headers:

```bash
cc -I"$TB_HOME/client/include" tools/abi.c -L"$TIBERO_NATIVE_LIB_DIR" -ltbcli -o /tmp/abi
```
