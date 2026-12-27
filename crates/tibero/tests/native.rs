//! Writes to a table that it creates and drops. See `docs/testing.md`.

mod server;

use std::time::{Duration, Instant};
use tibero::{Clob, ConnectOptions, Decimal, Error, FromRow, Limits, Pool, PoolOptions, Result, Row, query, query_as};

/// `TIBERO_ENV_FILE`, or an entry in `tbdsn.tbr` through the vendor client.
fn options() -> ConnectOptions {
    match std::env::var_os("TIBERO_ENV_FILE") {
        Some(_) => server::options(),
        None => ConnectOptions::from_env().expect("real Tibero credentials/configuration required"),
    }
}

static TEST_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Item {
    id: i64,
    note: String,
    amount: Decimal,
    payload: Vec<u8>,
    optional: Option<String>,
}
impl FromRow for Item {
    fn from_row(row: &Row) -> Result<Self> {
        Ok(Self {
            id: row.try_get("ID")?,
            note: row.try_get("NOTE")?,
            amount: row.try_get("AMOUNT")?,
            payload: row.try_get("PAYLOAD")?,
            optional: row.try_get("OPTIONAL_VALUE")?,
        })
    }
}

async fn count(pool: &Pool, table: &str) -> Result<i64> {
    query(format!("SELECT COUNT(*) AS N FROM {table}")).fetch_one(pool).await?.try_get("N")
}
async fn contract(pool: &Pool, table: &str) -> Result<()> {
    pool.health().await?;
    let statement = pool.acquire().await?.prepare("SELECT ? AS V FROM DUAL").await?;
    assert_eq!(statement.parameters(), 1);
    assert_eq!(
        statement.query().bind(9007199254740993i64).fetch_one(pool).await?.try_get::<i64>("V")?,
        9007199254740993i64
    );
    let text = "Ünï 日本語 é\n".repeat(32_768);
    assert!(text.len() > 65_536);
    let mut tx = pool.begin().await?;
    query(format!("INSERT INTO {table} (ID,LARGE_NOTE) VALUES (?,?)"))
        .bind(999i64)
        .bind(Clob(text.clone()))
        .execute(&mut tx)
        .await?;
    let row = query(format!("SELECT LARGE_NOTE AS V FROM {table} WHERE ID=999"))
        .limits(Limits { rows: 1, batch_size: 1, cell_bytes: 1024 * 1024, ..Limits::default() })
        .fetch_one(&mut tx)
        .await?;
    assert_eq!(row.try_get::<String>("V")?, text);
    query(format!("INSERT INTO {table} (ID,LARGE_NOTE) VALUES (?,?)"))
        .bind(998i64)
        .bind(None::<Clob>)
        .execute(&mut tx)
        .await?;
    assert_eq!(
        query(format!("SELECT LARGE_NOTE AS V FROM {table} WHERE ID=998"))
            .fetch_one(&mut tx)
            .await?
            .try_get::<Option<String>>("V")?,
        None
    );
    tx.rollback().await?;
    assert_eq!(count(pool, table).await?, 0, "CLOB rollback failed");
    let note = "Ünï 日本語 ' OR 1=1 --";
    let amount = Decimal::parse("12345678901234567890.12345678")?;
    let mut tx = pool.begin().await?;
    let insert = format!("INSERT INTO {table} (ID,NOTE,AMOUNT,PAYLOAD,OPTIONAL_VALUE) VALUES (?,?,?,?,?)");
    for id in 1..=20i64 {
        assert_eq!(
            query(&insert)
                .bind(id)
                .bind(note)
                .bind(amount.clone())
                .bind(vec![0, 1, 255, 7])
                .bind(None::<String>)
                .execute(&mut tx)
                .await?
                .rows_affected,
            Some(1)
        );
    }
    assert_eq!(count(pool, table).await?, 0, "uncommitted writes leaked to another connection");
    tx.commit().await?;
    assert_eq!(count(pool, table).await?, 20);
    let item = query_as::<Item>(format!("SELECT ID,NOTE,AMOUNT,PAYLOAD,OPTIONAL_VALUE FROM {table} WHERE ID=?"))
        .bind(1i64)
        .fetch_one(pool)
        .await?;
    assert_eq!(item.id, 1);
    assert_eq!(item.note, note);
    assert_eq!(item.amount.as_str(), amount.as_str());
    assert_eq!(item.payload, vec![0, 1, 255, 7]);
    assert!(item.optional.is_none());
    let mut stream = query(format!("SELECT ID FROM {table} ORDER BY ID"))
        .limits(Limits { batch_size: 4, ..Limits::default() })
        .fetch(pool)
        .await?;
    let mut ids = Vec::new();
    let mut batches = 0;
    while let Some(batch) = stream.next_batch().await? {
        assert!(batch.len() <= 4);
        batches += 1;
        for row in batch {
            ids.push(row.try_get::<i64>("ID")?);
        }
    }
    assert_eq!(ids, (1..=20).collect::<Vec<_>>());
    assert_eq!(batches, 5, "vendor rowset fetching was not exercised");
    drop(stream);
    let mut tx = pool.begin().await?;
    query(&insert)
        .bind(21i64)
        .bind("rollback")
        .bind(amount.clone())
        .bind(vec![1u8])
        .bind(None::<String>)
        .execute(&mut tx)
        .await?;
    tx.rollback().await?;
    assert_eq!(count(pool, table).await?, 20);
    let mut tx = pool.begin().await?;
    query(&insert)
        .bind(22i64)
        .bind("drop rollback")
        .bind(amount.clone())
        .bind(vec![2u8])
        .bind(None::<String>)
        .execute(&mut tx)
        .await?;
    drop(tx);
    let mut leases = Vec::new();
    for _ in 0..4 {
        leases.push(pool.acquire().await?);
    }
    drop(leases);
    assert_eq!(count(pool, table).await?, 20);
    let duplicate = query(&insert)
        .bind(1i64)
        .bind("duplicate")
        .bind(amount)
        .bind(vec![0u8])
        .bind(None::<String>)
        .execute(pool)
        .await;
    assert!(matches!(duplicate,Err(Error::Driver {sqlstate:Some(ref code),..}) if code.starts_with("23")));
    pool.health().await?;
    let past = query("SELECT 1 FROM DUAL").deadline(Instant::now() - Duration::from_millis(1)).fetch_all(pool).await;
    assert!(matches!(past, Err(Error::Deadline)));
    // Only owned rows are locked. A second worker must release the lock while C is blocked.
    let update = format!("UPDATE {table} SET NOTE=? WHERE ID=1");
    let mut locker = pool.begin().await?;
    query(&update).bind("held").execute(&mut locker).await?;
    let mut waiter = pool.begin().await?;
    let uncertain = query(&update).bind("waiter").timeout(Duration::from_millis(50)).execute(&mut waiter).await;
    assert!(matches!(uncertain, Err(Error::OutcomeUnknown(_))));
    let release = Instant::now();
    locker.rollback().await?;
    assert!(release.elapsed() < Duration::from_millis(500), "another worker was blocked by the native call");
    assert!(matches!(waiter.commit().await, Err(Error::TransactionAborted)));
    let mut locker = pool.begin().await?;
    query(&update).bind("held again").execute(&mut locker).await?;
    let mut waiter = pool.begin().await?;
    let held = vec![pool.acquire().await?, pool.acquire().await?];
    assert!(matches!(
        query(&update).bind("still waiting").timeout(Duration::from_millis(50)).execute(&mut waiter).await,
        Err(Error::OutcomeUnknown(_))
    ));
    drop(waiter);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), pool.acquire()).await.is_err(),
        "unfinished native connection was returned to the pool"
    );
    locker.rollback().await?;
    drop(held);
    let mut drained = Vec::new();
    for _ in 0..4 {
        drained.push(pool.acquire().await?);
    }
    drop(drained);
    assert_eq!(
        query(format!("SELECT NOTE FROM {table} WHERE ID=1")).fetch_one(pool).await?.try_get::<String>("NOTE")?,
        note
    );
    println!(
        "Owned-row lock: caller timeout, concurrent rollback, aborted transaction and retained worker lease passed"
    );
    let mut limited = query("SELECT LEVEL AS N FROM DUAL CONNECT BY LEVEL<=100")
        .limits(Limits { rows: 3, ..Limits::default() })
        .fetch(pool)
        .await?;
    assert!(matches!(limited.next_batch().await, Err(Error::Input(_))));
    drop(limited);
    pool.health().await?;
    let mut stream = query("SELECT LEVEL AS N FROM DUAL CONNECT BY LEVEL<=2048").fetch(pool).await?;
    assert!(stream.next().await.transpose()?.is_some());
    stream.cancel();
    drop(stream);
    let mut leases = Vec::new();
    for _ in 0..4 {
        leases.push(pool.acquire().await?);
    }
    for lease in &mut leases {
        query("SELECT 1 AS V FROM DUAL").fetch_one(lease).await?;
    }
    drop(leases);
    // Holding every lease proves callers queue without moving a live C handle.
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(pool.acquire().await?);
    }
    let mut waiters = Vec::new();
    for _ in 0..32 {
        let p = pool.clone();
        waiters.push(tokio::spawn(async move {
            let lease = p.acquire().await?;
            drop(lease);
            Ok::<_, Error>(())
        }));
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(matches!(pool.acquire().await, Err(Error::Busy)));
    drop(held);
    for waiter in waiters {
        waiter.await.map_err(|_| Error::Closed)??;
    }
    let mut tasks = Vec::new();
    let start = Instant::now();
    for id in 0..16i64 {
        let p = pool.clone();
        tasks.push(tokio::spawn(async move {
            let start = Instant::now();
            let value = query("SELECT ? AS V FROM DUAL").bind(id).fetch_one(&p).await?.try_get::<i64>("V")?;
            if value != id {
                return Err(Error::Decode("Concurrent result crossed requests"));
            }
            Ok::<_, Error>(start.elapsed().as_micros())
        }));
    }
    let mut latencies = Vec::new();
    for task in tasks {
        latencies.push(task.await.map_err(|_| Error::Closed)??);
    }
    latencies.sort_unstable();
    println!(
        "Native contract: typed/null/binary/decimal, commit/rollback/drop, prepared, five rowsets, cancellation, backpressure and 16 concurrent queries passed; elapsed_us={} p50_us={} p95_us={}",
        start.elapsed().as_micros(),
        latencies[8],
        latencies[15]
    );
    assert!(pool.metrics().busy >= 1);
    Ok(())
}

#[ignore = "creates and drops its own table; needs a disposable Tibero server"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_tibero_contract_and_cleanup() {
    let _serial = TEST_SERIAL.lock().await;
    assert_eq!(
        std::env::var("TIBERO_INTEGRATION_ALLOW_DDL").as_deref(),
        Ok("1"),
        "explicit scoped integration DDL opt-in required"
    );
    let table = owned_table();
    let pool =
        Pool::connect(options(), PoolOptions { acquire_timeout: Duration::from_secs(10), ..PoolOptions::default() })
            .await
            .expect("real Tibero connection required");
    let exists = |table: String| {
        let pool = pool.clone();
        async move {
            query("SELECT COUNT(*) AS N FROM USER_TABLES WHERE TABLE_NAME=?")
                .bind(table)
                .fetch_one(&pool)
                .await?
                .try_get::<i64>("N")
        }
    };
    assert_eq!(exists(table.clone()).await.unwrap(), 0, "random test name already exists; no DDL performed");
    let created=query(format!("CREATE TABLE {table} (ID NUMBER(19) PRIMARY KEY,NOTE VARCHAR(200),AMOUNT NUMBER(28,8),PAYLOAD RAW(32),OPTIONAL_VALUE VARCHAR(20),LARGE_NOTE CLOB)")).execute(&pool).await;
    let result = match created {
        Ok(_) => {
            let p = pool.clone();
            let t = table.clone();
            match tokio::spawn(async move { contract(&p, &t).await }).await {
                Ok(r) => r,
                Err(_) => Err(Error::Input("Native contract assertion failed")),
            }
        }
        Err(e) => Err(e),
    };
    let cleanup = async {
        if exists(table.clone()).await? != 0 {
            query(format!("DROP TABLE {table} PURGE")).execute(&pool).await?;
        }
        if exists(table.clone()).await? != 0 {
            return Err(Error::Input("Owned test table cleanup not verified"));
        }
        Ok(())
    }
    .await;
    let drained = pool.close(Duration::from_secs(15)).await;
    cleanup.expect("owned integration table cleanup failed");
    result.expect("actual Tibero contract failed");
    drained.expect("native workers did not drain cleanly");
    println!("Owned integration table absence verified; native workers drained");
}

fn owned_table() -> String {
    let name = std::env::var("TIBERO_INTEGRATION_TABLE").expect("runner must provide a unique owned test table");
    assert!(
        name.starts_with("TRS_IT_")
            && name.len() == 23
            && name[7..].bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase()),
        "invalid owned test table identifier"
    );
    name
}

#[ignore = "drops the table of an interrupted run"]
#[tokio::test]
async fn cleanup_owned_table() {
    let _serial = TEST_SERIAL.lock().await;
    assert_eq!(std::env::var("TIBERO_INTEGRATION_ALLOW_DDL").as_deref(), Ok("1"));
    let table = owned_table();
    let pool = Pool::connect(options(), PoolOptions::default()).await.expect("real Tibero required for cleanup");
    let n = query("SELECT COUNT(*) AS N FROM USER_TABLES WHERE TABLE_NAME=?")
        .bind(table.clone())
        .fetch_one(&pool)
        .await
        .unwrap()
        .try_get::<i64>("N")
        .unwrap();
    if n != 0 {
        query(format!("DROP TABLE {table} PURGE")).execute(&pool).await.expect("owned table drop failed");
    }
    assert_eq!(
        query("SELECT COUNT(*) AS N FROM USER_TABLES WHERE TABLE_NAME=?")
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get::<i64>("N")
            .unwrap(),
        0
    );
    pool.close(Duration::from_secs(15)).await.unwrap();
    println!("Exact owned integration table absence verified");
}
