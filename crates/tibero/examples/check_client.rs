//! Tells whether the Tibero client on this computer can be used. Connects to nothing.
//!
//! ```text
//! cargo run --example check_client -- /path/to/tibero7/client/lib
//! ```

fn main() {
    let directory = std::env::args_os().nth(1).map(std::path::PathBuf::from);
    match tibero::client::check(directory.as_deref()) {
        Ok(()) => match tibero::client::loaded().and_then(|client| client.directory()) {
            Some(directory) => println!("The client in {} works.", directory.display()),
            None => println!("The client that the system found works."),
        },
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}
