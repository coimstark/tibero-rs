//! The settings of a real server, from the file that `TIBERO_ENV_FILE` names.

use std::collections::HashMap;
use tibero::ConnectOptions;

pub fn options() -> ConnectOptions {
    let path = std::env::var_os("TIBERO_ENV_FILE").expect("TIBERO_ENV_FILE is not set");
    let text = std::fs::read_to_string(path).unwrap_or_else(|_| panic!("TIBERO_ENV_FILE cannot be read"));
    let values: HashMap<_, _> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("export ").unwrap_or(line.trim()).split_once('='))
        .map(|(name, value)| (name.trim(), value.trim().trim_matches(['"', '\''])))
        .collect();
    let get = |name: &str| *values.get(name).unwrap_or_else(|| panic!("{name} is missing"));
    let port = get("TIBERO_PORT").parse().unwrap_or_else(|_| panic!("TIBERO_PORT is invalid"));
    let (database, user, password) = (get("TIBERO_DATABASE"), get("TIBERO_USER"), get("TIBERO_PASSWORD"));
    let options = ConnectOptions::direct(get("TIBERO_HOST"), port, database, user, password)
        .unwrap_or_else(|_| panic!("the connection settings are invalid"));
    if std::env::var_os("TIBERO_VENDOR_CLIENT").is_some() { options.vendor_client() } else { options }
}
