//! The settings of a real server, from the file that `TIBERO_ENV_FILE` names.
#![allow(dead_code)]

pub mod owned;
pub mod proxy;

use std::collections::HashMap;
use std::fmt::Display;
use tibero::{ConnectOptions, Result};

fn values() -> HashMap<String, String> {
    let path = std::env::var_os("TIBERO_ENV_FILE").expect("TIBERO_ENV_FILE is not set");
    let text = std::fs::read_to_string(path).unwrap_or_else(|_| panic!("TIBERO_ENV_FILE cannot be read"));
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("export ").unwrap_or(line.trim()).split_once('='))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().trim_matches(['"', '\'']).to_owned()))
        .collect()
}
fn get<'a>(values: &'a HashMap<String, String>, name: &str) -> &'a str {
    values.get(name).unwrap_or_else(|| panic!("{name} is missing"))
}

/// Host and port.
pub fn address() -> (String, u16) {
    let values = values();
    let port = get(&values, "TIBERO_PORT").parse().unwrap_or_else(|_| panic!("TIBERO_PORT is invalid"));
    (get(&values, "TIBERO_HOST").to_owned(), port)
}

pub fn options() -> ConnectOptions {
    let (host, port) = address();
    options_at(host, port)
}

/// The same account and database, reached through another address.
pub fn options_at(host: impl AsRef<str>, port: u16) -> ConnectOptions {
    let values = values();
    let of = |name| get(&values, name);
    let options = ConnectOptions::direct(host, port, of("TIBERO_DATABASE"), of("TIBERO_USER"), of("TIBERO_PASSWORD"))
        .unwrap_or_else(|_| panic!("the connection settings are invalid"));
    if std::env::var_os("TIBERO_VENDOR_CLIENT").is_some() { options.vendor_client() } else { options }
}

/// Runs every check and remembers which ones failed.
#[derive(Default)]
pub struct Report {
    pub failed: Vec<String>,
}
impl Report {
    pub fn record<T, E: Display>(&mut self, step: &str, result: std::result::Result<T, E>) -> Option<T> {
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
    pub fn expect(&mut self, step: &str, result: Result<bool>) {
        let result = match result {
            Ok(true) => Ok(()),
            Ok(false) => Err("unexpected value".to_owned()),
            Err(error) => Err(said(&error)),
        };
        self.record(step, result);
    }
}

/// An error for the test's output. The server's own words are added only on request: they can name
/// objects of the server.
pub fn said(error: &tibero::Error) -> String {
    match error.message().filter(|_| std::env::var_os("TIBERO_TEST_MESSAGES").is_some()) {
        Some(message) => {
            format!("{error}: {}", message.replace(&get(&values(), "TIBERO_USER").to_uppercase(), "<login>"))
        }
        None => error.to_string(),
    }
}
