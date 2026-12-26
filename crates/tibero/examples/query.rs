//! Runs one query and prints the result.
//!
//! ```text
//! TIBERO_HOST=db.example.com TIBERO_DATABASE=tibero TIBERO_USER=scott TIBERO_PASSWORD=... \
//!     cargo run --example query -- "SELECT TABLE_NAME FROM USER_TABLES"
//! ```

use tibero::{ConnectOptions, Limits, Pool, PoolOptions, Value, query};

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        // `error` itself is safe to log; the server's text may quote the statement.
        eprintln!("{error}\n{}", error.message().unwrap_or_default());
        std::process::exit(1);
    }
}

async fn run() -> tibero::Result<()> {
    let setting = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
    let port = std::env::var("TIBERO_PORT").map_or(8629, |port| port.parse().expect("TIBERO_PORT is a number"));
    let options = ConnectOptions::direct(
        setting("TIBERO_HOST"),
        port,
        setting("TIBERO_DATABASE"),
        setting("TIBERO_USER"),
        setting("TIBERO_PASSWORD"),
    )?;
    let pool = Pool::connect(options, PoolOptions { max_connections: 1, ..PoolOptions::default() }).await?;
    let sql = std::env::args().nth(1).unwrap_or_else(|| "SELECT SYSDATE FROM DUAL".into());

    let mut rows = query(sql).limits(Limits::unlimited()).no_timeout().fetch(&pool).await?;
    let names: Vec<_> = rows.columns().await?.iter().map(|column| column.name.clone()).collect();
    println!("{}", names.join("\t"));
    while let Some(row) = rows.next().await {
        let cells = row?.into_values().into_iter().map(|value| match value {
            Value::Text(text) => text,
            Value::Binary(bytes) => format!("<{} bytes>", bytes.len()),
            _ => "NULL".into(),
        });
        println!("{}", cells.collect::<Vec<_>>().join("\t"));
    }
    Ok(())
}
