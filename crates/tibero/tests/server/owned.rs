//! Objects that a test creates on a server which also has objects of others.
//!
//! Every object is written to the file `TIBERO_TEST_INVENTORY` before it is created, and only after
//! its name was found unused. Cleaning up drops exactly those objects, compares their numbers in the
//! catalog first, and asks the catalog afterwards. A name alone is never a reason to drop anything.

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tibero::{Error, Pool, Result, query};

pub struct Owned {
    pool: Pool,
    file: PathBuf,
    run: String,
}

struct Entry {
    kind: String,
    name: String,
    id: Option<i64>,
}

fn inventory() -> PathBuf {
    assert_eq!(
        std::env::var("TIBERO_TEST_WRITES").as_deref(),
        Ok("1"),
        "set TIBERO_TEST_WRITES=1 only for a server on which you may create objects"
    );
    PathBuf::from(std::env::var_os("TIBERO_TEST_INVENTORY").expect("TIBERO_TEST_INVENTORY must name a file"))
}

impl Owned {
    /// Refuses to start while an earlier run is not cleaned up.
    pub fn start(pool: &Pool) -> Self {
        let file = inventory();
        assert!(!file.exists(), "the inventory of an earlier run exists; run `cleans_up_an_interrupted_run` first");
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
        let run = format!("{:08X}", (now ^ u64::from(std::process::id()) << 20) as u32);
        println!("      run {run}");
        Self { pool: pool.clone(), file, run }
    }

    /// The name of an object of this run. At most 11 characters are left for `suffix`.
    pub fn name(&self, suffix: &str) -> String {
        let name = format!("COIM_TEST_{}_{suffix}", self.run);
        assert!(name.len() <= 30, "{suffix} is too long");
        name
    }

    fn write(&self, line: &str) {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&self.file).expect("inventory");
        writeln!(file, "{line}").and_then(|()| file.sync_all()).expect("inventory");
    }

    /// Announces an object that the next statement creates.
    pub async fn announce(&self, kind: &str, suffix: &str) -> Result<String> {
        let name = self.name(suffix);
        if find(&self.pool, &name).await?.is_some() {
            return Err(Error::Input("a test name is already in use; nothing was created"));
        }
        self.write(&format!("{kind} {name}"));
        Ok(name)
    }

    /// Creates an object. `$` in `sql` stands for its name.
    pub async fn create(&self, kind: &str, suffix: &str, sql: &str) -> Result<String> {
        let name = self.announce(kind, suffix).await?;
        query(sql.replace('$', &name)).execute(&self.pool).await?;
        self.confirm(kind, &name).await?;
        Ok(name)
    }

    /// Remembers the number of an object, so that cleaning up recognises it.
    pub async fn confirm(&self, kind: &str, name: &str) -> Result<()> {
        // Constraints without an index are not objects.
        if let Some((_, id)) = find(&self.pool, name).await? {
            self.write(&format!("{kind} {name} {id}"));
        }
        Ok(())
    }

    pub async fn clean(&self) -> Result<()> {
        clean(&self.pool, &self.file).await
    }
}

/// Kind and number of an object of the login.
async fn find(pool: &Pool, name: &str) -> Result<Option<(String, i64)>> {
    let sql = "SELECT OBJECT_TYPE, OBJECT_ID FROM USER_OBJECTS WHERE OBJECT_NAME=? ORDER BY OBJECT_ID";
    let rows = query(sql).bind(name).fetch_all(pool).await?;
    rows.first().map(|row| Ok((row.try_get_at(0)?, row.try_get_at(1)?))).transpose()
}

/// How many objects of the login the catalog has. Compared before and after a run.
pub async fn objects(pool: &Pool) -> Result<Vec<i64>> {
    let rows = query("SELECT OBJECT_ID FROM USER_OBJECTS WHERE OBJECT_ID IS NOT NULL").fetch_all(pool).await?;
    rows.iter().map(|row| row.try_get_at(0)).collect()
}

async fn clean(pool: &Pool, file: &PathBuf) -> Result<()> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(Error::Input("the inventory cannot be read")),
    };
    let mut entries: Vec<Entry> = Vec::new();
    for line in text.lines() {
        let words: Vec<_> = line.split(' ').collect();
        let [kind, name, id @ ..] = &words[..] else { continue };
        let id = id.first().and_then(|id| id.parse().ok());
        match entries.iter_mut().find(|entry| entry.name == *name) {
            Some(entry) => entry.id = id.or(entry.id),
            None => entries.push(Entry { kind: kind.to_string(), name: name.to_string(), id }),
        }
    }
    // The newest first. What went away with its table is not found any more.
    for entry in entries.iter().rev() {
        let Some((_, id)) = find(pool, &entry.name).await? else { continue };
        if entry.id.is_some_and(|expected| expected != id) {
            println!("LEFT  {} {}: the catalog has another object of this name", entry.kind, entry.name);
            continue;
        }
        let more = match entry.kind.as_str() {
            "TABLE" => " CASCADE CONSTRAINTS PURGE",
            "INDEX" | "VIEW" | "SEQUENCE" | "TRIGGER" | "PROCEDURE" => "",
            // Goes away with its table.
            _ => continue,
        };
        // A transaction of a lost connection can hold the table for a moment.
        for attempt in 0.. {
            match query(format!("DROP {} {}{more}", entry.kind, entry.name)).execute(pool).await {
                Ok(_) => break,
                Err(_) if attempt < 10 => tokio::time::sleep(Duration::from_secs(2)).await,
                Err(error) => {
                    println!("LEFT  {} {}: {error}", entry.kind, entry.name);
                    break;
                }
            }
        }
    }
    let mut left = 0;
    for entry in &entries {
        if find(pool, &entry.name).await?.is_some() {
            println!("LEFT  {} {}", entry.kind, entry.name);
            left += 1;
        }
    }
    println!("      cleaned up: {} names created, {left} left", entries.len());
    if left > 0 {
        return Err(Error::Input("objects of the test are left on the server"));
    }
    std::fs::remove_file(file).map_err(|_| Error::Input("the inventory cannot be removed"))
}

/// Cleans up after a run that was killed.
pub async fn clean_interrupted(pool: &Pool) -> Result<()> {
    clean(pool, &inventory()).await
}
