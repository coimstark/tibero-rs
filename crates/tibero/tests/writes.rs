//! Changes on a real server, in objects that this test creates and drops. See `docs/testing.md`.
//!
//! What was stored is read back through a second pool. Output has step names, error numbers and
//! the names of the test's own objects, never connection details or the server's messages.

mod server;

use server::owned::{self, Owned};
use server::proxy::Proxy;
use server::{Report, address, options, options_at};
use std::time::{Duration, Instant};
use tibero::{
    Blob, Clob, Decimal, Error, ErrorKind, Execution, Limits, Pool, PoolOptions, Result, Row, Timestamp, Value, query,
};

const EXECUTE_DIRECT: u32 = 6;
const EXECUTE: u32 = 7;
const COMMIT: u32 = 23;

fn pool_options() -> PoolOptions {
    PoolOptions { operation_timeout: Duration::from_secs(30), ..PoolOptions::default() }
}
fn large() -> Limits {
    Limits::unlimited()
}

struct Server {
    /// Makes the changes.
    pool: Pool,
    /// Looks at what was stored.
    outside: Pool,
    owned: Owned,
}
impl Server {
    async fn number(&self, sql: &str) -> Result<i64> {
        query(sql).fetch_one(&self.outside).await?.try_get_at(0)
    }
    async fn row(&self, sql: &str) -> Result<Row> {
        query(sql).limits(large()).fetch_one(&self.outside).await
    }
    async fn run(&self, sql: &str) -> Result<Execution> {
        query(sql).execute(&self.pool).await
    }
}

/// The kind and number of an expected error.
fn refused<T>(what: &str, result: Result<T>, kind: Option<ErrorKind>) -> bool {
    match result {
        Ok(_) => {
            println!("      {what}: not refused");
            false
        }
        Err(error) => {
            println!("      {what}: {}; {:?}", server::said(&error), error.kind());
            error.message().is_some_and(|text| !text.is_empty())
                && error.native_code().is_some()
                && kind.is_none_or(|kind| kind == error.kind())
        }
    }
}

async fn changes(report: &mut Report, s: &Server, t: &str) {
    let done = async {
        let one = s.run(&format!("INSERT INTO {t} (ID,CODE,NOTE) VALUES (1,'one','a')")).await?;
        let none = s.run(&format!("UPDATE {t} SET NOTE='x' WHERE ID=99")).await?;
        let many = s
            .run(&format!("INSERT INTO {t} (ID,CODE) SELECT LEVEL+100, 'bulk'||LEVEL FROM DUAL CONNECT BY LEVEL<=1000"))
            .await?;
        let changed = query(format!("UPDATE {t} SET NOTE=? WHERE ID BETWEEN ? AND ?"))
            .bind("changed")
            .bind(101)
            .bind(350)
            .execute(&s.pool)
            .await?;
        println!(
            "      rows: {:?} {:?} {:?} {:?}",
            one.rows_affected, none.rows_affected, many.rows_affected, changed.rows_affected
        );
        Ok((one.rows_affected, none.rows_affected, many.rows_affected, changed.rows_affected)
            == (Some(1), Some(0), Some(1000), Some(250))
            && s.number(&format!("SELECT COUNT(*) FROM {t} WHERE NOTE='changed'")).await? == 250)
    };
    report.expect("INSERT, INSERT from a query and UPDATE are counted and stored", done.await);
    let merged = async {
        let merged = s
            .run(&format!(
                "MERGE INTO {t} D USING (SELECT LEVEL+1090 AS ID FROM DUAL CONNECT BY LEVEL<=20) S ON (D.ID=S.ID) \
                 WHEN MATCHED THEN UPDATE SET D.NOTE='matched' \
                 WHEN NOT MATCHED THEN INSERT (ID,CODE,NOTE) VALUES (S.ID,'m'||S.ID,'merged')"
            ))
            .await?;
        let old = s.number(&format!("SELECT COUNT(*) FROM {t} WHERE NOTE='matched'")).await?;
        let new = s.number(&format!("SELECT COUNT(*) FROM {t} WHERE NOTE='merged'")).await?;
        println!("      rows {:?}, updated {old}, inserted {new}", merged.rows_affected);
        Ok(merged.rows_affected == Some(20) && (old, new) == (10, 10))
    };
    report.expect("MERGE updates and inserts", merged.await);
    let several = async {
        let sql = format!(
            "INSERT ALL INTO {t} (ID,CODE,NOTE) VALUES (2001,'a1','all') INTO {t} (ID,CODE,NOTE) VALUES (2002,'a2','all') \
             SELECT 1 FROM DUAL"
        );
        Ok(s.run(&sql).await?.rows_affected == Some(2)
            && s.number(&format!("SELECT COUNT(*) FROM {t} WHERE NOTE='all'")).await? == 2)
    };
    report.expect("INSERT ALL", several.await);
    let deleted = async {
        let gone = s.run(&format!("/* a comment */ DELETE FROM {t} -- and another\n WHERE ID>100")).await?;
        Ok(gone.rows_affected == Some(1012) && s.number(&format!("SELECT COUNT(*) FROM {t}")).await? == 1)
    };
    report.expect("DELETE", deleted.await);
}

async fn prepared(report: &mut Report, s: &Server, t: &str) {
    let result = async {
        let mut connection = s.pool.acquire().await?;
        let insert = connection.prepare(format!("INSERT INTO {t} (ID,CODE,NOTE,AMOUNT) VALUES (?,?,?,?)")).await?;
        let described = insert.parameters() == 4 && insert.columns().is_empty();
        for id in 3001..=3020i64 {
            let amount = Decimal::parse(&format!("{id}.0000000001"))?;
            // The type of a parameter may differ from one run to the next.
            let query = insert.query().bind(id).bind(format!("p{id}"));
            let query = if id % 2 == 0 { query.bind(id) } else { query.bind(None::<String>) };
            query.bind(amount).execute(&mut connection).await?;
        }
        let sum: Decimal =
            s.row(&format!("SELECT SUM(AMOUNT) FROM {t} WHERE ID BETWEEN 3001 AND 3020")).await?.try_get_at(0)?;
        let numbers = s.number(&format!("SELECT COUNT(*) FROM {t} WHERE NOTE=TO_CHAR(ID)")).await?;
        Ok(described && sum.as_str() == "60210.000000002" && numbers == 10)
    };
    report.expect("a prepared INSERT runs 20 times with other values", result.await);
    let result = async {
        let start = Instant::now();
        let mut tx = s.pool.begin().await?;
        for id in 4001..=4300i64 {
            query(format!("INSERT INTO {t} (ID,CODE) VALUES (?,?)"))
                .bind(id)
                .bind(format!("b{id}"))
                .execute(&mut tx)
                .await?;
        }
        let hidden = s.number(&format!("SELECT COUNT(*) FROM {t} WHERE ID>4000")).await?;
        tx.commit().await?;
        println!("      300 rows in {} ms", start.elapsed().as_millis());
        Ok(hidden == 0 && s.number(&format!("SELECT COUNT(*) FROM {t} WHERE ID>4000")).await? == 300)
    };
    report.expect("300 single rows in one transaction", result.await);
    let result = async {
        let block = format!(
            "DECLARE N NUMBER := ?; BEGIN FOR I IN 1..N LOOP INSERT INTO {t} (ID,CODE,NOTE) VALUES (5000+I,'k'||I,?); END LOOP; END;"
        );
        query(&block).bind(50).bind("block").execute(&s.pool).await?;
        let stored = s.number(&format!("SELECT COUNT(*) FROM {t} WHERE NOTE='block'")).await?;
        let mut tx = s.pool.begin().await?;
        query(format!("BEGIN DELETE FROM {t} WHERE NOTE='block'; END;")).execute(&mut tx).await?;
        tx.rollback().await?;
        let kept = s.number(&format!("SELECT COUNT(*) FROM {t} WHERE NOTE='block'")).await?;
        println!("      stored {stored}, after a rollback {kept}");
        Ok((stored, kept) == (50, 50))
    };
    report.expect("a block with parameters is committed alone and rolled back in a transaction", result.await);
    let lock = async {
        let mut connection = s.pool.acquire().await?;
        let sql = format!("SELECT ID FROM {t} WHERE ID=1 FOR UPDATE");
        query(&sql).fetch_one(&mut connection).await?;
        // Without a transaction nothing may stay locked.
        let free = query(format!("SELECT ID FROM {t} WHERE ID=1 FOR UPDATE NOWAIT")).fetch_one(&s.outside).await;
        println!("      {:?}", free.as_ref().err().map(ToString::to_string));
        Ok(free.is_ok())
    };
    report.expect("SELECT FOR UPDATE without a transaction leaves no lock", lock.await);
    let _ = s.run(&format!("DELETE FROM {t} WHERE ID>100")).await;
}

async fn numbers(report: &mut Report, s: &Server, v: &str) {
    let nines = "9".repeat(38);
    let long = format!("1.{}", "2".repeat(37));
    let small = format!("0.{}7", "0".repeat(100));
    let huge = format!("7{}", "0".repeat(120));
    let texts = [
        "0",
        "1",
        "-1",
        "0.1",
        "-0.1",
        "100",
        "1000000",
        "12345678901234567890.123456789",
        "9007199254740993",
        &nines,
        &long,
        &small,
        &huge,
        "-99999999999999999999999999999999999999",
    ];
    let result = async {
        for (id, text) in texts.iter().enumerate() {
            let sql = format!("INSERT INTO {v} (ID,N) VALUES (?,?)");
            query(sql).bind(id as i64).bind(Decimal::parse(text)?).execute(&s.pool).await?;
        }
        let mut same = true;
        for (id, text) in texts.iter().enumerate() {
            // Read as text, and compared by the server with the literal.
            let row = s.row(&format!("SELECT N, CASE WHEN N={text} THEN 1 ELSE 0 END FROM {v} WHERE ID={id}")).await?;
            let read: String = row.try_get_at(0)?;
            if read != *text || row.try_get_at::<i64>(1)? != 1 {
                println!("      number {id} differs");
                same = false;
            }
        }
        Ok(same)
    };
    report.expect("14 numbers keep every digit", result.await);
    let result = async {
        let values = [0.1f64, -1.5e-7, 123456.789, 1e15, 2.0 / 3.0];
        for (id, value) in values.iter().enumerate() {
            let sql = format!("INSERT INTO {v} (ID,BD) VALUES (?,?)");
            query(sql).bind(100 + id as i64).bind(*value).execute(&s.pool).await?;
        }
        query(format!("INSERT INTO {v} (ID,BD) VALUES (110,?)")).bind(1e300f64).execute(&s.pool).await?;
        let mut same = s.row(&format!("SELECT BD FROM {v} WHERE ID=110")).await?.try_get_at::<f64>(0)? == 1e300;
        for (id, value) in values.iter().enumerate() {
            let read: f64 = s.row(&format!("SELECT BD FROM {v} WHERE ID={}", 100 + id)).await?.try_get_at(0)?;
            same &= read == *value;
        }
        Ok(same)
    };
    report.expect("BINARY_DOUBLE keeps the exact value", result.await);
    let result = async {
        for (id, value) in [(120, i64::MIN), (121, i64::MAX)] {
            query(format!("INSERT INTO {v} (ID,N) VALUES (?,?)")).bind(id).bind(value).execute(&s.pool).await?;
        }
        Ok(s.row(&format!("SELECT N FROM {v} WHERE ID=120")).await?.try_get_at::<i64>(0)? == i64::MIN
            && s.row(&format!("SELECT N FROM {v} WHERE ID=121")).await?.try_get_at::<i64>(0)? == i64::MAX)
    };
    report.expect("the smallest and the largest i64", result.await);
    let many = Decimal::parse(&"9".repeat(41))
        .map(|value| query(format!("INSERT INTO {v} (ID,N) VALUES (130,?)")).bind(value));
    let many = match many {
        Ok(query) => query.execute(&s.pool).await.map(drop),
        Err(error) => Err(error),
    };
    report.expect("41 digits are refused, not rounded", Ok(matches!(many, Err(Error::Decode(_)))));
}

/// What is left of a text in a `CLOB`: the server itself replaces characters of more than 16 bits,
/// also those of a literal.
fn in_clob(text: &str) -> String {
    text.chars().map(|ch| if ch > '\u{FFFF}' { '\u{FFFD}' } else { ch }).collect()
}

async fn texts(report: &mut Report, s: &Server, v: &str) {
    let samples = [
        "plain",
        "Ünï çödé ß",
        "日本語 한국어 中文",
        "😀 👩‍👩‍👧 𝄞",
        "e\u{301} \u{202b}עברית العربية",
        "it's \"quoted\" -- /* no */ ? : &",
        "tab\tline\nreturn\r\nend ",
        " leading and trailing  ",
        "\u{1}\u{7f}\u{a0}\u{feff}",
    ];
    let result = async {
        let mut same = true;
        for (id, text) in samples.iter().enumerate() {
            let id = 200 + id as i64;
            let sql = format!("INSERT INTO {v} (ID,S,W,C,NC) VALUES (?,?,?,?,?)");
            query(sql).bind(id).bind(*text).bind(*text).bind(*text).bind(*text).execute(&s.pool).await?;
            let row = s.row(&format!("SELECT S,W,C,NC,LENGTHB(S) FROM {v} WHERE ID={id}")).await?;
            for column in 0..4 {
                let expected = if column == 2 { in_clob(text) } else { (*text).to_owned() };
                if row.try_get_at::<String>(column)? != expected {
                    println!("      sample {id} differs in column {column}");
                    same = false;
                }
            }
            same &= row.try_get_at::<i64>(4)? == text.len() as i64;
        }
        Ok(same)
    };
    report.expect("Unicode in VARCHAR, NVARCHAR, CLOB and NCLOB", result.await);
    let result = async {
        let literal = samples[1..4].join("|");
        s.run(&format!("INSERT INTO {v} (ID,S,W,C) VALUES (220,'{literal}',N'{literal}','{literal}')")).await?;
        let row = s.row(&format!("SELECT S,W,C FROM {v} WHERE ID=220")).await?;
        Ok(row.try_get_at::<String>(0)? == literal
            && row.try_get_at::<String>(1)? == literal
            && row.try_get_at::<String>(2)? == in_clob(&literal))
    };
    report.expect("Unicode in literals", result.await);
    let result = async {
        query(format!("INSERT INTO {v} (ID,S,C) VALUES (221,?,?)")).bind("").bind("").execute(&s.pool).await?;
        let row = s.row(&format!("SELECT S,C FROM {v} WHERE ID=221")).await?;
        Ok(row.try_get_at::<Option<String>>(0)?.is_none() && row.try_get_at::<Option<String>>(1)?.is_none())
    };
    report.expect("an empty text is NULL, as the server defines it", result.await);
    let result = async {
        let mut same = true;
        for (id, length) in [(222, 3999), (223, 4000), (224, 4001), (225, 8000), (226, 8000)] {
            let text = if id == 226 { "x".repeat(length - 4) + "😀" } else { "x".repeat(length - 2) + "é" };
            query(format!("INSERT INTO {v} (ID,L) VALUES (?,?)")).bind(id).bind(text.clone()).execute(&s.pool).await?;
            same &= s.row(&format!("SELECT L FROM {v} WHERE ID={id}")).await?.try_get_at::<String>(0)? == text;
        }
        Ok(same)
    };
    report.expect("VARCHAR with 3999, 4000, 4001 and 8000 bytes", result.await);
}

async fn times(report: &mut Report, s: &Server, v: &str) {
    let result = async {
        let moments = [
            Timestamp::new(2024, 2, 29, 23, 59, 58, 0)?,
            Timestamp::new(1, 1, 1, 0, 0, 0, 0)?,
            Timestamp::new(9999, 12, 31, 23, 59, 59, 0)?,
            Timestamp::new(1582, 10, 15, 12, 0, 0, 0)?,
            Timestamp::new(1970, 1, 1, 0, 0, 1, 0)?,
        ];
        let mut same = true;
        for (id, moment) in moments.iter().enumerate() {
            let id = 300 + id as i64;
            query(format!("INSERT INTO {v} (ID,D,T) VALUES (?,?,?)"))
                .bind(id)
                .bind(*moment)
                .bind(*moment)
                .execute(&s.pool)
                .await?;
            let row = s.row(&format!("SELECT D,T,TO_CHAR(D,'YYYY-MM-DD HH24:MI:SS') FROM {v} WHERE ID={id}")).await?;
            let text = format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                moment.year(),
                moment.month(),
                moment.day(),
                moment.hour(),
                moment.minute(),
                moment.second()
            );
            let fits = row.try_get_at::<Timestamp>(0)? == *moment
                && row.try_get_at::<Timestamp>(1)? == *moment
                && row.try_get_at::<String>(2)? == text;
            if !fits {
                println!("      moment {id} differs");
            }
            same &= fits;
        }
        Ok(same)
    };
    report.expect("DATE and TIMESTAMP from year 1 to 9999", result.await);
    let result = async {
        let exact = Timestamp::new(2026, 12, 28, 1, 2, 3, 123_456_789)?;
        query(format!(
            "INSERT INTO {v} (ID,T,Z) VALUES (310,?,TO_TIMESTAMP_TZ(?,'YYYY-MM-DD HH24:MI:SS.FF6 TZH:TZM'))"
        ))
        .bind(exact)
        .bind("2026-12-28 01:02:03.500000 +07:00")
        .execute(&s.pool)
        .await?;
        let row = s.row(&format!("SELECT T,Z,TO_CHAR(T,'FF9') FROM {v} WHERE ID=310")).await?;
        Ok(row.try_get_at::<Timestamp>(0)? == exact
            && row.try_get_at::<String>(1)? == "2026-12-28 01:02:03.500000 +07:00"
            && row.try_get_at::<String>(2)? == "123456789")
    };
    report.expect("nanoseconds and time zones", result.await);
}

fn noise(length: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9u32;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state as u8
    };
    (0..length).map(|_| next()).collect()
}

async fn objects(report: &mut Report, s: &Server, v: &str) {
    for (id, size) in
        [(400i64, 1usize), (401, 2000), (402, 2001), (403, 65_532), (404, 65_533), (405, 300_000), (406, 3_000_000)]
    {
        let result = async {
            let bytes = noise(size);
            let text: String = "añ日😀\n".chars().cycle().take(size).collect();
            let sql = format!("INSERT INTO {v} (ID,B,S,C,NC) VALUES (?,?,?,?,?)");
            query(sql)
                .bind(id)
                .bind(Blob(bytes.clone()))
                .bind("between")
                .bind(Clob(text.clone()))
                .bind(Clob(text.clone()))
                .timeout(Duration::from_secs(60))
                .execute(&s.pool)
                .await?;
            let row = s.row(&format!("SELECT B,C,NC,S,DBMS_LOB.GETLENGTH(B) FROM {v} WHERE ID={id}")).await?;
            Ok(row.try_get_at::<Vec<u8>>(0)? == bytes
                && row.try_get_at::<String>(1)? == in_clob(&text)
                && row.try_get_at::<String>(2)? == text
                && row.try_get_at::<String>(3)? == "between"
                && row.try_get_at::<i64>(4)? == size as i64)
        };
        report.expect(&format!("BLOB, CLOB and NCLOB of {size}"), result.await);
    }
    let result = async {
        let (old, new) = (noise(300_000), noise(150_000));
        let update = format!("UPDATE {v} SET B=?,C=? WHERE ID=405");
        let mut tx = s.pool.begin().await?;
        query(&update).bind(Blob(new.clone())).bind(None::<Clob>).execute(&mut tx).await?;
        tx.rollback().await?;
        let read = format!("SELECT B,C FROM {v} WHERE ID=405");
        let kept = s.row(&read).await?.try_get_at::<Vec<u8>>(0)? == old;
        query(&update).bind(Blob(new.clone())).bind(None::<Clob>).execute(&s.pool).await?;
        let row = s.row(&read).await?;
        Ok(kept && row.try_get_at::<Vec<u8>>(0)? == new && row.try_get_at::<Option<String>>(1)?.is_none())
    };
    report.expect("a changed BLOB is rolled back and stored", result.await);
    let result = async {
        let raw = noise(2000);
        query(format!("INSERT INTO {v} (ID,R) VALUES (410,?)")).bind(raw.clone()).execute(&s.pool).await?;
        Ok(s.row(&format!("SELECT R FROM {v} WHERE ID=410")).await?.try_get_at::<Vec<u8>>(0)? == raw)
    };
    report.expect("RAW of 2000 bytes", result.await);
}

async fn transactions(report: &mut Report, s: &Server, t: &str) {
    let count =
        async |from: i64| s.number(&format!("SELECT COUNT(*) FROM {t} WHERE ID>={from} AND ID<{}", from + 100)).await;
    let insert = |id: i64| query(format!("INSERT INTO {t} (ID,CODE) VALUES (?,?)")).bind(id).bind(format!("t{id}"));
    let result = async {
        let mut tx = s.pool.begin().await?;
        insert(6000).execute(&mut tx).await?;
        query("SAVEPOINT FIRST_POINT").execute(&mut tx).await?;
        insert(6001).execute(&mut tx).await?;
        query("SAVEPOINT SECOND_POINT").execute(&mut tx).await?;
        insert(6002).execute(&mut tx).await?;
        query("ROLLBACK TO SAVEPOINT SECOND_POINT").execute(&mut tx).await?;
        let two: i64 = query(format!("SELECT COUNT(*) FROM {t} WHERE ID>=6000 AND ID<6100"))
            .fetch_one(&mut tx)
            .await?
            .try_get_at(0)?;
        query("ROLLBACK TO FIRST_POINT").execute(&mut tx).await?;
        insert(6003).execute(&mut tx).await?;
        let hidden = count(6000).await?;
        tx.commit().await?;
        let ids = s.row(&format!("SELECT MIN(ID),MAX(ID),COUNT(*) FROM {t} WHERE ID>=6000 AND ID<6100")).await?;
        let ids: Vec<i64> = (0..3).map(|at| ids.try_get_at(at)).collect::<Result<_>>()?;
        println!("      in the transaction {two}, outside {hidden}, stored {ids:?}");
        Ok(two == 2 && hidden == 0 && ids == [6000, 6003, 2])
    };
    report.expect("savepoints", result.await);
    let result = async {
        let mut tx = s.pool.begin().await?;
        insert(6100).execute(&mut tx).await?;
        tx.rollback().await?;
        let mut tx = s.pool.begin().await?;
        insert(6101).execute(&mut tx).await?;
        drop(tx);
        // All connections were used again, so the dropped one was rolled back.
        let mut leases = Vec::new();
        for _ in 0..4 {
            leases.push(s.pool.acquire().await?);
        }
        Ok(count(6100).await? == 0)
    };
    report.expect("a rollback, and a transaction that is dropped", result.await);
    let result = async {
        let mut tx = s.pool.begin().await?;
        insert(6200).execute(&mut tx).await?;
        query("COMMIT").execute(&mut tx).await?;
        let first = count(6200).await?;
        insert(6201).execute(&mut tx).await?;
        query("ROLLBACK").execute(&mut tx).await?;
        insert(6202).execute(&mut tx).await?;
        tx.commit().await?;
        Ok(first == 1 && count(6200).await? == 2)
    };
    report.expect("COMMIT and ROLLBACK as statements", result.await);
    let result = async {
        let mut tx = s.pool.begin().await?;
        insert(6300).execute(&mut tx).await?;
        let failed = insert(6300).execute(&mut tx).await;
        let failed = refused("duplicate in a transaction", failed, Some(ErrorKind::Constraint));
        insert(6301).execute(&mut tx).await?;
        tx.commit().await?;
        Ok(failed && count(6300).await? == 2)
    };
    report.expect("a refused statement leaves the rest of its transaction", result.await);
    let result = async {
        let mut tx = s.pool.begin().await?;
        query("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE").execute(&mut tx).await?;
        let before: i64 = query(format!("SELECT COUNT(*) FROM {t}")).fetch_one(&mut tx).await?.try_get_at(0)?;
        insert(6400).execute(&s.outside).await?;
        let after: i64 = query(format!("SELECT COUNT(*) FROM {t}")).fetch_one(&mut tx).await?.try_get_at(0)?;
        tx.rollback().await?;
        Ok(before == after && count(6400).await? == 1)
    };
    report.expect("a serializable transaction does not see what others commit", result.await);
}

async fn definitions(report: &mut Report, s: &Server, t: &str) {
    let mut child = String::new();
    let result = async {
        child = s
            .owned
            .create(
                "TABLE",
                "CHILD",
                &format!(
                    "CREATE TABLE $ (ID NUMBER(10) CONSTRAINT $_PK PRIMARY KEY, PARENT NUMBER(19) CONSTRAINT $_FK REFERENCES \
                     {t} (ID), SIZE_ NUMBER(4,1) CONSTRAINT $_CK CHECK (SIZE_>0), NAME VARCHAR2(10) NOT NULL)"
                ),
            )
            .await?;
        s.run(&format!("COMMENT ON TABLE {child} IS 'Prüfung 日本'")).await?;
        s.run(&format!("COMMENT ON COLUMN {child}.NAME IS 'it''s a name'")).await?;
        let comment = s.row(&format!("SELECT COMMENTS FROM USER_TAB_COMMENTS WHERE TABLE_NAME='{child}'")).await?;
        let constraints =
            s.number(&format!("SELECT COUNT(*) FROM USER_CONSTRAINTS WHERE TABLE_NAME='{child}'")).await?;
        println!("      {constraints} constraints");
        Ok(comment.try_get_at::<String>(0)? == "Prüfung 日本" && constraints >= 4)
    };
    report.expect("a table with constraints and comments", result.await);
    let c = child.as_str();
    let result = async {
        s.run(&format!("INSERT INTO {c} VALUES (1,1,1.5,'ok')")).await?;
        let cases = [
            ("primary key", format!("INSERT INTO {c} VALUES (1,1,1,'x')"), Some(ErrorKind::Constraint)),
            ("missing parent", format!("INSERT INTO {c} VALUES (2,-5,1,'x')"), Some(ErrorKind::Constraint)),
            ("parent in use", format!("DELETE FROM {t} WHERE ID=1"), Some(ErrorKind::Constraint)),
            ("check", format!("INSERT INTO {c} VALUES (3,1,-1,'x')"), Some(ErrorKind::Constraint)),
            ("not null", format!("INSERT INTO {c} VALUES (4,1,1,NULL)"), Some(ErrorKind::Constraint)),
            ("text too long", format!("INSERT INTO {c} VALUES (5,1,1,'12345678901')"), None),
            ("number too large", format!("INSERT INTO {c} VALUES (6,1,12345,'x')"), None),
            ("not a number", format!("INSERT INTO {c} VALUES ('abc',1,1,'x')"), None),
            ("unknown column", format!("UPDATE {c} SET NOPE=1"), Some(ErrorKind::Statement)),
            ("syntax", format!("INSRT INTO {c} VALUES (7,1,1,'x')"), Some(ErrorKind::Statement)),
        ];
        let mut all = true;
        for (what, sql, kind) in cases {
            all &= refused(what, s.run(&sql).await, kind);
        }
        Ok(all && s.number(&format!("SELECT COUNT(*) FROM {c}")).await? == 1)
    };
    report.expect("refused changes are reported and change nothing", result.await);
    let result = async {
        s.run(&format!("ALTER TABLE {c} ADD (EXTRA VARCHAR2(20) DEFAULT 'new' NOT NULL)")).await?;
        s.run(&format!("ALTER TABLE {c} MODIFY (NAME VARCHAR2(30))")).await?;
        s.run(&format!("ALTER TABLE {c} RENAME COLUMN SIZE_ TO WEIGHT")).await?;
        s.run(&format!("ALTER TABLE {c} DROP CONSTRAINT {c}_CK")).await?;
        s.run(&format!("ALTER TABLE {c} ADD CONSTRAINT {c}_UQ UNIQUE (NAME)")).await?;
        let duplicate = s.run(&format!("INSERT INTO {c} (ID,PARENT,WEIGHT,NAME) VALUES (8,1,-1,'ok')")).await;
        let duplicate = refused("the new unique constraint", duplicate, Some(ErrorKind::Constraint));
        s.run(&format!("ALTER TABLE {c} DISABLE CONSTRAINT {c}_FK")).await?;
        s.run(&format!("INSERT INTO {c} (ID,PARENT,WEIGHT,NAME) VALUES (9,-9,-1,'orphan')")).await?;
        let enable = refused(
            "a constraint that the rows break",
            s.run(&format!("ALTER TABLE {c} ENABLE CONSTRAINT {c}_FK")).await,
            None,
        );
        s.run(&format!("DELETE FROM {c} WHERE ID=9")).await?;
        s.run(&format!("ALTER TABLE {c} ENABLE CONSTRAINT {c}_FK")).await?;
        s.run(&format!("ALTER TABLE {c} DROP COLUMN PARENT")).await?;
        let row = s.row(&format!("SELECT EXTRA FROM {c} WHERE ID=1")).await?.try_get_at::<String>(0)?;
        let columns =
            query(format!("SELECT COLUMN_NAME FROM USER_TAB_COLUMNS WHERE TABLE_NAME='{c}' ORDER BY COLUMN_ID"))
                .fetch_all(&s.outside)
                .await?;
        let columns: Vec<String> = columns.iter().map(|row| row.try_get_at(0)).collect::<Result<_>>()?;
        Ok(duplicate && enable && row == "new" && columns == ["ID", "WEIGHT", "NAME", "EXTRA"])
    };
    report.expect("columns and constraints are changed", result.await);
    let result = async {
        let index = s.owned.create("INDEX", "IX", &format!("CREATE INDEX $ ON {c} (WEIGHT DESC, EXTRA)")).await?;
        let view =
            s.owned.create("VIEW", "VIEW", &format!("CREATE VIEW $ AS SELECT ID, NAME FROM {c} WHERE ID<100")).await?;
        let through = s.run(&format!("UPDATE {view} SET NAME='by view' WHERE ID=1")).await?;
        let sequence =
            s.owned.create("SEQUENCE", "SEQ", "CREATE SEQUENCE $ START WITH 10 INCREMENT BY 5 NOCACHE").await?;
        let next = format!("SELECT {sequence}.NEXTVAL FROM DUAL");
        let numbers = [s.number(&next).await?, s.number(&next).await?];
        let columns = s.number(&format!("SELECT COUNT(*) FROM USER_IND_COLUMNS WHERE INDEX_NAME='{index}'")).await?;
        let name: String = s.row(&format!("SELECT NAME FROM {c} WHERE ID=1")).await?.try_get_at(0)?;
        Ok(through.rows_affected == Some(1) && numbers == [10, 15] && columns == 2 && name == "by view")
    };
    report.expect("index, view and sequence", result.await);
    let result = async {
        // Changes before a definition are committed with it.
        let mut tx = s.pool.begin().await?;
        query(format!("INSERT INTO {c} (ID,NAME) VALUES (50,'before')")).execute(&mut tx).await?;
        query(format!("ALTER TABLE {c} ADD (LATER NUMBER)")).execute(&mut tx).await?;
        query(format!("INSERT INTO {c} (ID,NAME) VALUES (51,'after')")).execute(&mut tx).await?;
        tx.rollback().await?;
        let kept = s.number(&format!("SELECT COUNT(*) FROM {c} WHERE ID IN (50,51)")).await?;
        s.run(&format!("TRUNCATE TABLE {c}")).await?;
        Ok(kept == 1 && s.number(&format!("SELECT COUNT(*) FROM {c}")).await? == 0)
    };
    report.expect("a definition commits what came before it, and TRUNCATE", result.await);
    let result = async {
        s.run(&format!("ALTER TABLE {c} ADD CONSTRAINT {c}_DF UNIQUE (LATER) DEFERRABLE INITIALLY DEFERRED")).await?;
        let mut tx = s.pool.begin().await?;
        for id in [60, 61] {
            query(format!("INSERT INTO {c} (ID,NAME,LATER) VALUES ({id},'n{id}',1)")).execute(&mut tx).await?;
        }
        let commit = refused("the commit", tx.commit().await, None);
        Ok(commit && s.number(&format!("SELECT COUNT(*) FROM {c}")).await? == 0)
    };
    report.expect("a commit that the server refuses is reported with its reason", result.await);
}

async fn triggers(report: &mut Report, s: &Server) {
    let result = async {
        let main = s
            .owned
            .create("TABLE", "TR", "CREATE TABLE $ (ID NUMBER PRIMARY KEY, NAME VARCHAR2(50), STAMP DATE)")
            .await?;
        let log = s
            .owned
            .create("TABLE", "LOG", "CREATE TABLE $ (WHAT VARCHAR2(10), ID NUMBER, OLD VARCHAR2(50), NEW VARCHAR2(50))")
            .await?;
        let sequence = s.owned.create("SEQUENCE", "TRSEQ", "CREATE SEQUENCE $ NOCACHE").await?;
        let body = format!(
            "CREATE OR REPLACE TRIGGER $ BEFORE INSERT OR UPDATE ON {main} FOR EACH ROW\nBEGIN\n  IF INSERTING AND :NEW.ID IS NULL THEN \
             SELECT {sequence}.NEXTVAL INTO :NEW.ID FROM DUAL; END IF;\n  IF :NEW.NAME = 'refuse?' THEN \
             RAISE_APPLICATION_ERROR(-20017, 'Not this one'); END IF;\n  :NEW.STAMP := SYSDATE;\nEND;"
        );
        s.owned.create("TRIGGER", "BI", &body).await?;
        let body = format!(
            "CREATE OR REPLACE TRIGGER $ AFTER INSERT OR UPDATE OR DELETE ON {main} FOR EACH ROW\nBEGIN\n  INSERT INTO {log} VALUES \
             (CASE WHEN :OLD.ID IS NULL THEN 'I' WHEN :NEW.ID IS NULL THEN 'D' ELSE 'U' END, NVL(:NEW.ID,:OLD.ID), :OLD.NAME, :NEW.NAME);\nEND;"
        );
        s.owned.create("TRIGGER", "AF", &body).await?;
        query(format!("INSERT INTO {main} (NAME) VALUES (?)")).bind("first é").execute(&s.pool).await?;
        s.run(&format!("INSERT INTO {main} (NAME) SELECT 'n'||LEVEL FROM DUAL CONNECT BY LEVEL<=3")).await?;
        s.run(&format!("UPDATE {main} SET NAME='changed' WHERE ID=1")).await?;
        s.run(&format!("DELETE FROM {main} WHERE ID=2")).await?;
        let refusal = query(format!("INSERT INTO {main} (NAME) VALUES (?)")).bind("refuse?").execute(&s.pool).await;
        let code = refusal.as_ref().err().and_then(Error::native_code);
        let said = refusal.as_ref().err().and_then(Error::message).is_some_and(|text| text.contains("Not this one"));
        println!("      the trigger refuses with {code:?}");
        let logged = s
            .row(&format!(
                "SELECT COUNT(*), SUM(CASE WHEN WHAT='I' THEN 1 ELSE 0 END), \
                 SUM(CASE WHEN WHAT='U' AND OLD='first é' AND NEW='changed' THEN 1 ELSE 0 END) FROM {log}"
            ))
            .await?;
        let logged: Vec<i64> = (0..3).map(|at| logged.try_get_at(at)).collect::<Result<_>>()?;
        let stamped = s.number(&format!("SELECT COUNT(*) FROM {main} WHERE STAMP IS NOT NULL")).await?;
        println!("      logged {logged:?}, stamped {stamped}");
        Ok(code == Some(-20017) && said && logged == [6, 4, 1] && stamped == 3)
    };
    report.expect("triggers run, and refuse with their own error", result.await);
    let result = async {
        let name = s.owned.announce("PROCEDURE", "BAD").await?;
        let created = s.run(&format!("CREATE PROCEDURE {name} AS BEGIN NO_SUCH_THING; END;")).await?;
        s.owned.confirm("PROCEDURE", &name).await?;
        let status: String =
            s.row(&format!("SELECT STATUS FROM USER_OBJECTS WHERE OBJECT_NAME='{name}'")).await?.try_get_at(0)?;
        println!("      warning {:?}, status {status}", created.warning.is_some());
        let created = s.run(&format!("CREATE OR REPLACE PROCEDURE {name} (P IN NUMBER) AS BEGIN NULL; END;")).await?;
        s.owned.confirm("PROCEDURE", &name).await?;
        query(format!("BEGIN {name}(?); END;")).bind(5).execute(&s.pool).await?;
        Ok(status == "INVALID" && created.warning.is_none())
    };
    report.expect("a procedure with an error, then without", result.await);
}

async fn concurrency(report: &mut Report, s: &Server, t: &str) {
    let set = |note: &str, id: i64| query(format!("UPDATE {t} SET NOTE=? WHERE ID=?")).bind(note).bind(id);
    let result = async {
        for id in [7001i64, 7002] {
            query(format!("INSERT INTO {t} (ID,CODE,AMOUNT) VALUES (?,?,0)"))
                .bind(id)
                .bind(format!("c{id}"))
                .execute(&s.pool)
                .await?;
        }
        let mut first = s.pool.begin().await?;
        set("first", 7001).execute(&mut first).await?;
        let refusal = query(format!("SELECT ID FROM {t} WHERE ID=7001 FOR UPDATE NOWAIT")).fetch_one(&s.outside).await;
        let refusal = refused("NOWAIT on a locked row", refusal, None);
        let mut second = s.pool.begin().await?;
        let waiting = set("second", 7001).execute(&mut second);
        let (waited, ()) = tokio::join!(
            async {
                let start = Instant::now();
                waiting.await.map(|done| (done.rows_affected, start.elapsed()))
            },
            async {
                tokio::time::sleep(Duration::from_millis(700)).await;
                first.commit().await.expect("commit of the first transaction");
            }
        );
        let (rows, time) = waited?;
        second.commit().await?;
        let note: String = s.row(&format!("SELECT NOTE FROM {t} WHERE ID=7001")).await?.try_get_at(0)?;
        println!("      waited {} ms", time.as_millis());
        Ok(refusal && rows == Some(1) && time >= Duration::from_millis(500) && note == "second")
    };
    report.expect("a change waits for the lock of another transaction", result.await);
    let result = async {
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let (pool, sql) = (s.pool.clone(), format!("UPDATE {t} SET AMOUNT=AMOUNT+1 WHERE ID=7002"));
            tasks.push(tokio::spawn(async move {
                for _ in 0..10 {
                    let mut tx = pool.begin().await?;
                    query(&sql).execute(&mut tx).await?;
                    tx.commit().await?;
                }
                Ok::<_, Error>(())
            }));
        }
        for task in tasks {
            task.await.map_err(|_| Error::Closed)??;
        }
        Ok(s.number(&format!("SELECT AMOUNT FROM {t} WHERE ID=7002")).await? == 40)
    };
    report.expect("40 increments from 4 connections are all counted", result.await);
    let result = async {
        let (mut one, mut two) = (s.pool.begin().await?, s.pool.begin().await?);
        set("one", 7001).execute(&mut one).await?;
        set("two", 7002).execute(&mut two).await?;
        // Whoever is refused gives way, or the other one would wait for ever.
        let a = async {
            let result = set("one", 7002).execute(&mut one).await;
            if result.is_err() {
                one.rollback().await.expect("rollback")
            } else {
                one.commit().await.expect("commit")
            }
            result
        };
        let b = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let result = set("two", 7001).execute(&mut two).await;
            if result.is_err() {
                two.rollback().await.expect("rollback")
            } else {
                two.commit().await.expect("commit")
            }
            result
        };
        let (a, b) = tokio::join!(a, b);
        let (winner, loser) = if a.is_ok() { ("one", b) } else { ("two", a) };
        let refusal = refused("a deadlock", loser, None);
        let notes = s.number(&format!("SELECT COUNT(*) FROM {t} WHERE ID IN (7001,7002) AND NOTE='{winner}'")).await?;
        Ok(refusal && notes == 2)
    };
    report.expect("a deadlock ends one transaction, the other is complete", result.await);
    let result = async {
        let mut holder = s.outside.begin().await?;
        set("held", 7001).execute(&mut holder).await?;
        let mut waiter = s.pool.begin().await?;
        query(format!("UPDATE {t} SET AMOUNT=-1 WHERE ID=7002")).execute(&mut waiter).await?;
        let late = set("late", 7001).timeout(Duration::from_millis(300)).execute(&mut waiter).await;
        let late = matches!(late, Err(Error::OutcomeUnknown(_)));
        let ended = matches!(waiter.commit().await, Err(Error::TransactionAborted));
        holder.rollback().await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let stored = s.number(&format!("SELECT COUNT(*) FROM {t} WHERE NOTE IN ('late','held') OR AMOUNT=-1")).await?;
        Ok(late && ended && stored == 0)
    };
    report.expect("a change that waits too long ends its transaction, nothing is stored", result.await);
}

async fn interruptions(report: &mut Report, s: &Server, t: &str) {
    let proxy = Proxy::start(address()).await;
    let connected =
        Pool::connect(options_at("127.0.0.1", proxy.port), PoolOptions { max_connections: 2, ..pool_options() });
    let Some(pool) = report.record("connect through the proxy", connected.await) else { return };
    let insert = |id: i64| query(format!("INSERT INTO {t} (ID,CODE) VALUES (?,?)")).bind(id).bind(format!("n{id}"));
    let count = async |id: i64| s.number(&format!("SELECT COUNT(*) FROM {t} WHERE ID={id}")).await;
    let settle = || tokio::time::sleep(Duration::from_secs(2));

    let result = async {
        proxy.lose_answer(EXECUTE);
        let lost = insert(8001).execute(&pool).await;
        settle().await;
        println!("      {:?}", lost.as_ref().err().map(ToString::to_string));
        let stored = count(8001).await?;
        pool.health().await?;
        Ok(matches!(lost, Err(Error::OutcomeUnknown(_))) && stored == 1)
    };
    report.expect("an INSERT whose answer is lost: outcome unknown, stored exactly once", result.await);
    let result = async {
        proxy.lose_request(EXECUTE);
        let lost = insert(8002).execute(&pool).await;
        settle().await;
        pool.health().await?;
        Ok(matches!(lost, Err(Error::OutcomeUnknown(_))) && count(8002).await? == 0)
    };
    report.expect("an INSERT that never arrives: outcome unknown, never sent again", result.await);
    let result = async {
        proxy.lose_answer(EXECUTE_DIRECT);
        let lost =
            query(format!("BEGIN UPDATE {t} SET AMOUNT=NVL(AMOUNT,0)+1 WHERE ID=8001; END;")).execute(&pool).await;
        settle().await;
        pool.health().await?;
        let amount = s.number(&format!("SELECT AMOUNT FROM {t} WHERE ID=8001")).await?;
        Ok(matches!(lost, Err(Error::OutcomeUnknown(_))) && amount == 1)
    };
    report.expect("a block whose answer is lost ran once", result.await);
    let result = async {
        let mut tx = pool.begin().await?;
        insert(8003).execute(&mut tx).await?;
        proxy.lose_answer(COMMIT);
        let lost = tx.commit().await;
        settle().await;
        pool.health().await?;
        Ok(matches!(lost, Err(Error::OutcomeUnknown(_))) && count(8003).await? == 1)
    };
    report.expect("a COMMIT whose answer is lost: outcome unknown, stored", result.await);
    let result = async {
        let mut tx = pool.begin().await?;
        insert(8004).execute(&mut tx).await?;
        proxy.lose_request(COMMIT);
        let lost = tx.commit().await;
        settle().await;
        pool.health().await?;
        Ok(matches!(lost, Err(Error::OutcomeUnknown(_))) && count(8004).await? == 0)
    };
    report.expect("a COMMIT that never arrives: outcome unknown, rolled back", result.await);
    let result = async {
        let mut tx = pool.begin().await?;
        insert(8005).execute(&mut tx).await?;
        proxy.cut();
        settle().await;
        let next = insert(8006).execute(&mut tx).await;
        let later = insert(8007).execute(&mut tx).await;
        let commit = tx.commit().await;
        let start = Instant::now();
        pool.health().await?;
        println!(
            "      {:?}; connected again in {} ms",
            next.as_ref().err().map(ToString::to_string),
            start.elapsed().as_millis()
        );
        let stored = s.number(&format!("SELECT COUNT(*) FROM {t} WHERE ID BETWEEN 8005 AND 8007")).await?;
        // The server has given up the locks of the lost transaction.
        insert(8005).execute(&pool).await?;
        Ok(next.is_err()
            && matches!(later, Err(Error::TransactionAborted))
            && matches!(commit, Err(Error::TransactionAborted))
            && stored == 0
            && count(8005).await? == 1)
    };
    report.expect("a transaction that loses its connection is over, and the pool recovers", result.await);
    let result = async {
        let mut stream = query("SELECT LEVEL AS N, RPAD('x',200,'x') FROM DUAL CONNECT BY LEVEL<=100000")
            .limits(Limits::unlimited())
            .fetch(&pool)
            .await?;
        let _ = stream.next().await;
        proxy.cut();
        let mut rows = 1u32;
        let end = loop {
            match stream.next().await {
                Some(Ok(_)) => rows += 1,
                other => break other,
            }
        };
        drop(stream);
        pool.health().await?;
        println!("      after {rows} rows: {:?}", end.as_ref().map(|row| row.as_ref().err().map(ToString::to_string)));
        Ok(matches!(end, Some(Err(_))))
    };
    report.expect("a result that is cut off is an error, not a shorter result", result.await);
    let _ = pool.close(Duration::from_secs(10)).await;
}

async fn all(report: &mut Report, s: &Server) -> Result<()> {
    let t = &s
        .owned
        .create(
            "TABLE",
            "ITEM",
            "CREATE TABLE $ (ID NUMBER(19) CONSTRAINT $_PK PRIMARY KEY, CODE VARCHAR2(40) NOT NULL CONSTRAINT $_UQ UNIQUE, \
             NOTE VARCHAR2(400), AMOUNT NUMBER(38,10))",
        )
        .await?;
    let v = &s
        .owned
        .create(
            "TABLE",
            "VALS",
            "CREATE TABLE $ (ID NUMBER(10) PRIMARY KEY, N NUMBER, BD BINARY_DOUBLE, S VARCHAR2(400), W NVARCHAR2(200), \
             L VARCHAR2(8000), D DATE, T TIMESTAMP(9), Z TIMESTAMP(6) WITH TIME ZONE, R RAW(2000), B BLOB, C CLOB, NC NCLOB)",
        )
        .await?;
    changes(report, s, t).await;
    prepared(report, s, t).await;
    numbers(report, s, v).await;
    texts(report, s, v).await;
    times(report, s, v).await;
    objects(report, s, v).await;
    transactions(report, s, t).await;
    definitions(report, s, t).await;
    triggers(report, s).await;
    concurrency(report, s, t).await;
    interruptions(report, s, t).await;
    let values = query(format!("SELECT * FROM {v} WHERE ID=0")).fetch_one(&s.outside).await?;
    report
        .expect("unset columns are NULL", Ok(values.values()[2..].iter().all(|value| matches!(value, Value::Null(_)))));
    Ok(())
}

#[ignore = "creates and drops its own objects; needs a Tibero server that may be written to"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_to_a_real_server() {
    let outside = Pool::connect(options(), pool_options()).await.expect("connection");
    let pool = Pool::connect(options(), pool_options()).await.expect("connection");
    let rights =
        query("SELECT PRIVILEGE FROM SESSION_PRIVS WHERE PRIVILEGE LIKE 'CREATE%' ORDER BY 1").fetch_all(&outside);
    let rights = rights.await.expect("privileges").iter().map(|row| row.try_get_at(0)).collect::<Result<Vec<String>>>();
    println!("      may {}", rights.expect("privileges").join(", "));
    let before = owned::objects(&outside).await.expect("catalog");
    let server =
        std::sync::Arc::new(Server { owned: Owned::start(&outside), pool: pool.clone(), outside: outside.clone() });
    let shared = server.clone();
    // In a task of its own, so that a panic does not prevent the cleanup.
    let checks = tokio::spawn(async move {
        let mut report = Report::default();
        let ended = all(&mut report, &shared).await;
        report.record("all checks ran", ended);
        report.failed
    });
    let failed = checks.await;
    let _ = pool.close(Duration::from_secs(10)).await;
    server.owned.clean().await.expect("cleanup");
    // Others may have created something meanwhile, so this is only printed.
    let after = owned::objects(&outside).await.expect("catalog");
    println!(
        "      objects in the catalog that were not there before: {}",
        after.iter().filter(|id| !before.contains(id)).count()
    );
    assert_eq!(failed.expect("a check panicked"), Vec::<String>::new());
}

#[ignore = "drops the objects in the inventory of an interrupted run"]
#[tokio::test]
async fn cleans_up_an_interrupted_run() {
    let pool = Pool::connect(options(), PoolOptions::default()).await.expect("connection");
    owned::clean_interrupted(&pool).await.expect("cleanup");
}
