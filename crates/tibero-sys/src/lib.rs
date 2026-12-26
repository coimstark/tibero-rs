//! Raw access to tbCLI, the C client of Tibero.
//!
//! The vendor client is loaded while the program runs. Nothing is linked at build time, so
//! this crate builds on every platform and without the client, and it contains no vendor
//! code. Use the `tibero` crate for a safe interface.

mod bindings;
#[cfg(feature = "checksums")]
mod checksums;
#[cfg(target_os = "linux")]
mod linux;

pub use bindings::*;
#[cfg(feature = "checksums")]
pub use checksums::identify;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Names of the client library, in the order in which they are tried.
#[cfg(windows)]
pub const LIBRARY_NAMES: &[&str] = &["libtbcli.dll", "tbcli.dll"];
#[cfg(target_os = "macos")]
pub const LIBRARY_NAMES: &[&str] = &["libtbcli.dylib"];
#[cfg(not(any(windows, target_os = "macos")))]
pub const LIBRARY_NAMES: &[&str] = &["libtbcli.so"];

/// Why the vendor client could not be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoadError {
    /// No client was found in any of these places.
    NotFound(Vec<PathBuf>),
    /// The system loader refused the library, for example because of its architecture.
    Refused { library: PathBuf, reason: String },
    /// The library does not have this function.
    MissingFunction(&'static str),
    /// A process can use one client. This one is already loaded.
    AlreadyLoaded(PathBuf),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(places) => {
                write!(f, "the Tibero client library ({}) was not found", LIBRARY_NAMES[0])?;
                for (index, place) in places.iter().enumerate() {
                    write!(f, "{} {}", if index == 0 { "; looked for" } else { "," }, place.display())?;
                }
                Ok(())
            }
            Self::Refused { library, reason } => {
                write!(f, "the Tibero client library {} cannot be loaded: {reason}", library.display())
            }
            Self::MissingFunction(name) => write!(f, "the Tibero client library has no function {name}"),
            Self::AlreadyLoaded(directory) => {
                write!(f, "another Tibero client is already in use: {}", directory.display())
            }
        }
    }
}

impl std::error::Error for LoadError {}

/// A loaded client. It is never unloaded, because its threads and exit handlers may outlive
/// every handle.
pub struct Client {
    api: Api,
    directory: Option<PathBuf>,
}

impl Client {
    pub fn api(&self) -> &Api {
        &self.api
    }

    /// Where the library was found. `None` when the system loader found it by name.
    pub fn directory(&self) -> Option<&Path> {
        self.directory.as_deref()
    }
}

static CLIENT: Mutex<Option<&'static Client>> = Mutex::new(None);

/// The client that this process already uses.
pub fn loaded() -> Option<&'static Client> {
    *CLIENT.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Loads the client, or returns the one that is already loaded.
///
/// With `directory`, only that directory is used. Without it the client is looked for in
/// `TIBERO_NATIVE_LIB_DIR`, then in `client/lib`, `client/bin`, `lib` and `bin` of `TB_HOME`,
/// and last where the system loader looks. A failure is not remembered: a later call tries again.
pub fn load(directory: Option<&Path>) -> Result<&'static Client, LoadError> {
    let mut client = CLIENT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(client) = *client {
        return match (directory, client.directory()) {
            (Some(wanted), Some(used)) if !same_directory(wanted, used) => {
                Err(LoadError::AlreadyLoaded(used.to_owned()))
            }
            _ => Ok(client),
        };
    }
    let loaded: &'static Client = Box::leak(Box::new(open(directory)?));
    *client = Some(loaded);
    Ok(loaded)
}

/// The library file that [`load`] would use, without loading it.
pub fn locate(directory: Option<&Path>) -> Result<PathBuf, LoadError> {
    let directories = directory.map_or_else(search_directories, |only| vec![only.to_owned()]);
    let places: Vec<_> =
        directories.iter().flat_map(|directory| LIBRARY_NAMES.iter().map(|name| directory.join(name))).collect();
    match places.iter().find(|place| place.is_file()) {
        Some(found) => Ok(found.clone()),
        None => Err(LoadError::NotFound(places)),
    }
}

fn same_directory(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn search_directories() -> Vec<PathBuf> {
    let setting = |name| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let mut directories: Vec<_> = setting("TIBERO_NATIVE_LIB_DIR").into_iter().collect();
    if let Some(home) = setting("TB_HOME") {
        directories.extend(["client/lib", "client/bin", "lib", "bin"].map(|part| home.join(part)));
    }
    directories
}

fn open(directory: Option<&Path>) -> Result<Client, LoadError> {
    let library = match locate(directory) {
        Ok(path) => path,
        Err(error) if directory.is_some() => return Err(error),
        Err(error) => {
            // Only the system loader is left, which takes a bare name.
            let found = LIBRARY_NAMES.iter().find_map(|name| open_library(Path::new(name)).ok());
            return found.map_or(Err(error), |library| finish(library, None));
        }
    };
    let directory = library.parent().map(Path::to_owned);
    #[cfg(target_os = "linux")]
    linux::preload(&library);
    let opened = open_library(&library).map_err(|error| LoadError::Refused { library, reason: error.to_string() })?;
    finish(opened, directory)
}

fn finish(library: libloading::Library, directory: Option<PathBuf>) -> Result<Client, LoadError> {
    // The library is the vendor's client by name and stays loaded, see `Client`.
    let api = unsafe { Api::resolve(&library) }.map_err(LoadError::MissingFunction)?;
    std::mem::forget(library);
    Ok(Client { api, directory })
}

#[cfg(unix)]
fn open_library(path: &Path) -> Result<libloading::Library, libloading::Error> {
    use libloading::os::unix::{Library, RTLD_LAZY, RTLD_LOCAL};
    // Local: the client brings its own OpenSSL, whose symbols must not reach other libraries.
    unsafe { Library::open(Some(path), RTLD_LAZY | RTLD_LOCAL) }.map(Into::into)
}

#[cfg(windows)]
fn open_library(path: &Path) -> Result<libloading::Library, libloading::Error> {
    use libloading::os::windows::{LOAD_WITH_ALTERED_SEARCH_PATH, Library};
    // With this flag Windows looks for the dependencies next to the library. It needs a full path.
    let flags = if path.is_absolute() { LOAD_WITH_ALTERED_SEARCH_PATH } else { 0 };
    unsafe { Library::load_with_flags(path, flags) }.map(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_client_names_the_places_and_can_be_retried() {
        let empty = std::env::temp_dir().join(format!("tibero-sys-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        let expected = LIBRARY_NAMES.iter().map(|name| empty.join(name)).collect::<Vec<_>>();
        for _ in 0..2 {
            assert_eq!(load(Some(&empty)).err(), Some(LoadError::NotFound(expected.clone())));
        }
        // Not a library: the loader's reason must reach the user.
        std::fs::write(&expected[0], b"not a library").unwrap();
        assert!(matches!(load(Some(&empty)), Err(LoadError::Refused { reason, .. }) if !reason.is_empty()));
        assert!(loaded().is_none());
        std::fs::remove_dir_all(&empty).unwrap();
    }
}
