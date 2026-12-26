//! Reads only from `DUAL` and prints only step names, type names and error codes.
//!
//! `TIBERO_ENV_FILE` names a file with `TIBERO_HOST`, `TIBERO_PORT`, `TIBERO_DATABASE`,
//! `TIBERO_USER` and `TIBERO_PASSWORD`, one `NAME=value` per line. It is read here, so that no
//! password appears in the environment or in a command line.

use std::collections::HashMap;
use std::fmt::Display;
use std::time::{Duration, Instant};
use tibero::{Blob, Clob, ConnectOptions, Decimal, Error, Limits, Pool, PoolOptions, Result, Timestamp, Value, query};

#[derive(Default)]
struct Report {
    failed: Vec<String>,
}
impl Report {
    fn record<T, E: Display>(&mut self, step: &str, result: std::result::Result<T, E>) -> Option<T> {
        match result {
            Ok(value) => {
                println!("PASS  {step}");
                Some(value)
            }
            Err(error) => {
                println!("FAIL  {step}: {error}");
                self.failed.push(step.to_owned());
                None
            }
        }
    }
    fn expect(&mut self, step: &str, result: Result<bool>) {
        let result = match result {
            Ok(true) => Ok(()),
            Ok(false) => Err("unexpected value".to_owned()),
            Err(error) => Err(error.to_string()),
        };
        self.record(step, result);
    }
}

fn options() -> ConnectOptions {
    let path = std::env::var_os("TIBERO_ENV_FILE").expect("TIBERO_ENV_FILE is not set");
    let text = std::fs::read_to_string(path).unwrap_or_else(|_| panic!("TIBERO_ENV_FILE cannot be read"));
    let values: HashMap<_, _> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("export ").unwrap_or(line.trim()).split_once('='))
        .map(|(name, value)| (name.trim(), value.trim().trim_matches(['"', '\''])))
        .collect();
    let get = |name: &str| *values.get(name).unwrap_or_else(|| panic!("{name} is missing"));
    let port = get("TIBERO_PORT").parse().unwrap_or_else(|_| panic!("TIBERO_PORT is invalid"));
    ConnectOptions::direct(get("TIBERO_HOST"), port, get("TIBERO_DATABASE"), get("TIBERO_USER"), get("TIBERO_PASSWORD"))
        .unwrap_or_else(|_| panic!("the connection settings are invalid"))
}

async fn text(pool: &Pool, sql: &str) -> Result<String> {
    query(sql).fetch_one(pool).await?.try_get_at(0)
}

const ENDLESS: &str = "SELECT COUNT(*) FROM (SELECT LEVEL L FROM DUAL CONNECT BY LEVEL<=60000) A, \
                       (SELECT LEVEL L FROM DUAL CONNECT BY LEVEL<=60000) B WHERE MOD(A.L*B.L,7)=3";

/// What the server calls the common types, and what a cell of each looks like.
async fn types(report: &mut Report, pool: &Pool) {
    let cases = [
        ("NUMBER", "CAST(12345678901234567890123456789012345678 AS NUMBER)", "12345678901234567890123456789012345678"),
        ("NUMBER(10,2)", "CAST(-0.05 AS NUMBER(10,2))", "-.05|-0.05"),
        ("NUMBER 1E125", "1E125", "+"),
        ("NUMBER 1E-120", "1E-120", "+"),
        ("BINARY_FLOAT", "CAST(1.5 AS BINARY_FLOAT)", ""),
        ("BINARY_DOUBLE", "CAST(0.1 AS BINARY_DOUBLE)", ""),
        ("CHAR(5)", "CAST('ab' AS CHAR(5))", "ab   "),
        ("VARCHAR(20)", "CAST('日本 é' AS VARCHAR(20))", "日本 é"),
        ("NCHAR(5)", "CAST('ab' AS NCHAR(5))", "ab   "),
        ("NVARCHAR2(20)", "CAST('日本 é' AS NVARCHAR2(20))", "日本 é"),
        ("DATE", "TO_DATE('2024-02-29 13:14:15','YYYY-MM-DD HH24:MI:SS')", "2024-02-29 13:14:15"),
        ("TIMESTAMP", "TO_TIMESTAMP('2024-02-29 13:14:15.123456','YYYY-MM-DD HH24:MI:SS.FF')", ""),
        (
            "TIMESTAMP WITH TIME ZONE",
            "TO_TIMESTAMP_TZ('2024-02-29 13:14:15.5 +07:00','YYYY-MM-DD HH24:MI:SS.FF TZH:TZM')",
            "",
        ),
        ("INTERVAL YEAR TO MONTH", "INTERVAL '1-2' YEAR TO MONTH", ""),
        ("INTERVAL DAY TO SECOND", "INTERVAL '1 02:03:04.5' DAY TO SECOND", ""),
        ("CLOB", "TO_CLOB('clob')", "clob"),
        ("NCLOB", "TO_NCLOB('日本 é')", "日本 é"),
    ];
    for (name, expression, expected) in cases {
        let result = async {
            let row = query(format!("SELECT {expression} AS V FROM DUAL")).fetch_one(pool).await?;
            let column = &row.columns()[0];
            let value: String = row.try_get("V")?;
            println!(
                "      {name}: type {} code {} size {} scale {} nullable {:?} value {value}",
                column.type_name.as_deref().unwrap_or("?"),
                column.sql_type,
                column.size,
                column.scale,
                column.nullable,
            );
            // Numbers of extreme size arrive with all their zeros.
            if expected == "+" {
                let digits = Decimal::parse(&value)?;
                return Ok(digits.as_str().trim_matches(['0', '.']) == "1" && value.len() >= 121);
            }
            Ok(expected.is_empty() || expected.split('|').any(|expected| expected == value))
        };
        report.expect(&format!("type {name}"), result.await);
    }
    let raw = query("SELECT HEXTORAW('00FF10') AS R, TO_BLOB(HEXTORAW('00FF10')) AS B FROM DUAL").fetch_one(pool).await;
    report.expect(
        "RAW and BLOB",
        raw.map(|row| {
            for column in row.columns() {
                println!("      type {:?} code {} size {}", column.type_name, column.sql_type, column.size);
            }
            row.values().iter().all(|value| matches!(value, Value::Binary(bytes) if bytes == &[0, 255, 16]))
        }),
    );
}

async fn parameters(report: &mut Report, pool: &Pool) {
    let instant = Timestamp::new(2024, 2, 29, 23, 59, 58, 123_456_000).unwrap();
    let result = query("SELECT TO_CHAR(?,'YYYY-MM-DD HH24:MI:SS.FF6') AS V FROM DUAL").bind(instant).fetch_one(pool);
    let expected = "2024-02-29 23:59:58.123456";
    report.expect("bind timestamp", result.await.and_then(|r| r.try_get::<String>("V")).map(|v| v == expected));
    let result = query("SELECT CAST(? AS TIMESTAMP) AS V FROM DUAL").bind(instant).fetch_one(pool).await;
    report.expect("timestamp round trip", result.and_then(|r| r.try_get::<Timestamp>("V")).map(|v| v == instant));
    let result = query("SELECT COUNT(*) AS N FROM DUAL WHERE TO_DATE('2024-02-29','YYYY-MM-DD')=?")
        .bind(Timestamp::date(2024, 2, 29).unwrap())
        .fetch_one(pool);
    report.expect("bind date in a comparison", result.await.and_then(|r| r.try_get::<i64>("N")).map(|n| n == 1));
    for number in ["99999999999999999999999999999999999999", "-0.00000000000000000000000000000000000001", "0", "1.50"] {
        let decimal = Decimal::parse(number).unwrap();
        let result = query("SELECT COUNT(*) AS N FROM DUAL WHERE ?=TO_NUMBER(?)").bind(decimal).bind(number);
        let result = result.fetch_one(pool).await.and_then(|r| r.try_get::<i64>("N"));
        report.expect(&format!("bind decimal {number}"), result.map(|n| n == 1));
    }
    for number in [i64::MIN, -1, i64::MAX] {
        let result = query("SELECT ? AS V FROM DUAL").bind(number).fetch_one(pool).await;
        report.expect(&format!("bind integer {number}"), result.and_then(|r| r.try_get("V")).map(|v: i64| v == number));
    }
    let result = query("SELECT ? AS V FROM DUAL").bind(0.1f64).fetch_one(pool).await;
    report.expect("bind float", result.and_then(|r| r.try_get("V")).map(|v: f64| v == 0.1));
    let nulls = query("SELECT ? AS A, ? AS B, ? AS C, ? AS D, ? AS E FROM DUAL")
        .bind(None::<String>)
        .bind(None::<i64>)
        .bind(None::<Decimal>)
        .bind(None::<Vec<u8>>)
        .bind(None::<Timestamp>)
        .fetch_one(pool)
        .await;
    report.expect("bind NULL", nulls.map(|row| row.values().iter().all(|value| matches!(value, Value::Null(_)))));
    for size in [1usize, 4000, 4001, 70_000, 3_000_000] {
        let clob = "é".repeat(size);
        let result = query("SELECT DBMS_LOB.GETLENGTH(?) AS N FROM DUAL").bind(Clob(clob)).fetch_one(pool).await;
        report.expect(
            &format!("bind CLOB of {size} characters"),
            result.and_then(|r| r.try_get::<i64>("N")).map(|n| n == size as i64),
        );
        let result = query("SELECT DBMS_LOB.GETLENGTH(?) AS N FROM DUAL").bind(Blob(vec![7; size])).fetch_one(pool);
        report.expect(
            &format!("bind BLOB of {size} bytes"),
            result.await.and_then(|r| r.try_get::<i64>("N")).map(|n| n == size as i64),
        );
    }
}

async fn results(report: &mut Report, pool: &Pool) {
    let empty = async {
        let mut stream = query("SELECT 1 AS A, 'x' AS A, SYSDATE AS C FROM DUAL WHERE 1=0").fetch(pool).await?;
        let columns = stream.columns().await?;
        Ok(columns.iter().map(|c| c.name.as_str()).eq(["A", "A", "C"]) && stream.next().await.is_none())
    };
    report.expect("columns of an empty result", empty.await);
    let peek = async {
        let mut stream = query("SELECT LEVEL AS N FROM DUAL CONNECT BY LEVEL<=3").fetch(pool).await?;
        let columns = stream.columns().await?;
        let mut rows = Vec::new();
        while let Some(row) = stream.next().await {
            rows.push(row?.try_get_at::<i64>(0)?);
        }
        Ok(columns.len() == 1 && rows == [1, 2, 3])
    };
    report.expect("asking for columns loses no row", peek.await);
    let prepared = async {
        let mut connection = pool.acquire().await?;
        let select = connection.prepare("SELECT ? AS A, 'x' AS B FROM DUAL").await?;
        let empty = connection.prepare("BEGIN NULL; END;").await?;
        Ok(select.parameters() == 1 && select.columns().len() == 2 && empty.columns().is_empty())
    };
    report.expect("prepare describes the statement", prepared.await);
    let many = async {
        let start = Instant::now();
        let mut stream = query("SELECT LEVEL AS N, RPAD('x',100,'x') AS T FROM DUAL CONNECT BY LEVEL<=200000")
            .limits(Limits::unlimited())
            .timeout(Duration::from_secs(60))
            .fetch(pool)
            .await?;
        let (mut count, mut sum) = (0i64, 0i64);
        while let Some(batch) = stream.next_batch().await? {
            for row in batch {
                count += 1;
                sum += row.try_get_at::<i64>(0)?;
            }
        }
        println!("      200000 rows in {} ms", start.elapsed().as_millis());
        Ok(count == 200_000 && sum == 200_000 * 200_001 / 2)
    };
    report.expect("200000 rows arrive complete", many.await);
    let wide = async {
        let columns = (0..200).map(|i| format!("RPAD('y',4000,'y') AS C{i}")).collect::<Vec<_>>().join(",");
        let sql = format!("SELECT {columns} FROM DUAL CONNECT BY LEVEL<=30");
        let rows = query(sql).limits(Limits::unlimited()).timeout(Duration::from_secs(60)).fetch_all(pool).await?;
        Ok(rows.len() == 30
            && rows.iter().all(|row| row.values().iter().all(|v| matches!(v, Value::Text(t) if t.len() == 4000))))
    };
    report.expect("200 columns of 4000 bytes", wide.await);
    let limit = query("SELECT LEVEL AS N FROM DUAL CONNECT BY LEVEL<=100")
        .limits(Limits { rows: 3, ..Limits::default() })
        .fetch_all(pool)
        .await;
    report.expect("a limit is an error, not a shorter result", Ok(matches!(limit, Err(Error::Input(_)))));
    let no_rows = query("BEGIN NULL; END;").fetch_all(pool).await;
    report.expect("fetching from a block is refused", Ok(matches!(no_rows, Err(Error::Input(_)))));
    let block = query("BEGIN NULL; END;").execute(pool).await;
    report.expect("a block runs", block.map(|execution| execution.warning.is_none()));
}

async fn errors(report: &mut Report, pool: &Pool) {
    let unknown = query("SELECT 1 FROM TIBERO_RS_NO_SUCH_TABLE").fetch_all(pool).await;
    report.expect(
        "an unknown table is a syntax or access error",
        match unknown {
            Err(error) => {
                println!("      {error}; kind {:?}", error.kind());
                Ok(error.message().is_some_and(|text| !text.is_empty()) && error.native_code().is_some())
            }
            Ok(_) => Ok(false),
        },
    );
    let division = query("SELECT 1/0 AS V FROM DUAL").fetch_all(pool).await;
    report.expect(
        "a division by zero is reported",
        match division {
            Err(error) => {
                println!("      {error}; kind {:?}", error.kind());
                Ok(true)
            }
            Ok(_) => Ok(false),
        },
    );
    let count = query("SELECT ? FROM DUAL").fetch_all(pool).await;
    report.expect("a missing parameter is refused", Ok(matches!(count, Err(Error::Input(_)))));
    report.expect("the pool still works", pool.health().await.map(|()| true));
}

/// The pool has one connection here, so the next statement has to wait for the cancellation.
async fn cancellation(report: &mut Report, pool: &Pool) {
    let limit = Duration::from_secs(25);
    let reused = async |step: &str, report: &mut Report| {
        let start = Instant::now();
        let result = query("SELECT 1 AS V FROM DUAL").timeout(limit).fetch_one(pool).await;
        println!("      connection free after {} ms", start.elapsed().as_millis());
        let quick = start.elapsed() < Duration::from_secs(5);
        report.expect(step, result.and_then(|r| r.try_get::<i64>("V")).map(|v| v == 1 && quick));
    };
    let running = query(ENDLESS).timeout(limit).fetch_all(pool);
    let dropped = tokio::time::timeout(Duration::from_millis(700), running).await.is_err();
    report.expect("a long query is still running when it is dropped", Ok(dropped));
    reused("dropping a query cancels it on the server", report).await;

    let expired = query(ENDLESS).timeout(Duration::from_millis(700)).fetch_all(pool).await;
    report.expect("a deadline is reported", Ok(matches!(expired, Err(Error::Deadline))));
    reused("a deadline cancels the query on the server", report).await;

    let mut stream = query("SELECT LEVEL AS N FROM DUAL CONNECT BY LEVEL<=5000000")
        .limits(Limits::unlimited())
        .timeout(limit)
        .fetch(pool)
        .await
        .unwrap();
    let first = stream.next().await;
    drop(stream);
    report.expect("a large result starts", Ok(matches!(first, Some(Ok(_)))));
    reused("dropping a stream frees the connection", report).await;

    let result = async {
        let mut transaction = pool.begin().await?;
        let waiting = query(ENDLESS).timeout(limit).fetch_all(&mut transaction);
        let dropped = tokio::time::timeout(Duration::from_millis(700), waiting).await.is_err();
        let value: i64 = query("SELECT 2 AS V FROM DUAL").fetch_one(&mut transaction).await?.try_get("V")?;
        transaction.rollback().await?;
        Ok(dropped && value == 2)
    };
    report.expect("a transaction survives a canceled query", result.await);
    println!("      reconnections: {}", pool.metrics().reconnected);
}

#[ignore = "needs a Tibero server and TIBERO_ENV_FILE"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_from_a_real_server() {
    let mut report = Report::default();
    let start = Instant::now();
    let connected = Pool::connect(options(), PoolOptions::default()).await;
    let Some(pool) = report.record("connect", connected) else { panic!("no connection") };
    println!("      connected in {} ms", start.elapsed().as_millis());
    report.record("health", pool.health().await);
    let utf8 = text(&pool, "SELECT 'Ünï 日本語' FROM DUAL").await;
    report.expect("SQL text is UTF-8", utf8.map(|value| value == "Ünï 日本語"));
    types(&mut report, &pool).await;
    parameters(&mut report, &pool).await;
    results(&mut report, &pool).await;
    errors(&mut report, &pool).await;
    report.record("close", pool.close(Duration::from_secs(10)).await);
    assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
}

#[ignore = "needs a Tibero server and TIBERO_ENV_FILE"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stops_abandoned_statements() {
    let mut report = Report::default();
    let single = PoolOptions { max_connections: 1, acquire_timeout: Duration::from_secs(20), ..PoolOptions::default() };
    if let Some(pool) = report.record("connect a second pool", Pool::connect(options(), single).await) {
        cancellation(&mut report, &pool).await;
        report.record("close the second pool", pool.close(Duration::from_secs(10)).await);
    }
    assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
}
