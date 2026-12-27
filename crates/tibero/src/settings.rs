use crate::{Error, Result};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use zeroize::Zeroizing;

/// Which server to use, and as whom.
#[derive(Clone)]
pub struct ConnectOptions {
    server: Server,
    pub(crate) username: String,
    pub(crate) password: Zeroizing<String>,
    client_directory: Option<PathBuf>,
    vendor_client: bool,
    tls: Option<Tls>,
}

/// Whether the connection is encrypted, and how the server proves who it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Tls {
    /// No encryption, except for the password.
    #[default]
    Off,
    /// The certificate must be valid for the host name and come from an authority that this
    /// computer trusts.
    Verified,
    /// Like [`Tls::Verified`], but with the authorities in this PEM text.
    Authority(Vec<u8>),
    /// Encrypted, but any certificate is accepted. Whoever controls the network can then read
    /// and change everything.
    Unverified,
}

/// The servers of one database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Address {
    pub servers: Vec<(String, u16)>,
    pub database: String,
    pub tls: Tls,
}

/// How to reach the server.
pub(crate) enum Target {
    Direct(Address),
    Vendor(&'static tibero_sys::Client, String),
}

#[derive(Clone)]
enum Server {
    /// Name of an entry in the user's own `tbdsn.tbr`.
    Alias(String),
    /// The parenthesised definition of an entry.
    Definition(String),
}

impl ConnectOptions {
    /// Connects to `host` and `port`. Nothing has to be installed for this.
    pub fn direct(
        host: impl AsRef<str>,
        port: u16,
        database: impl AsRef<str>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self> {
        let (host, database) = (word(host.as_ref())?, word(database.as_ref())?);
        if port == 0 {
            return Err(Error::Input("The port must not be 0"));
        }
        let definition = format!("((INSTANCE=(HOST={host})(PORT={port})(DB_NAME={database})))");
        Self::with(Server::Definition(definition), username, password)
    }

    /// Uses the vendor's client library, which must be installed, instead of the network
    /// protocol of this crate.
    ///
    /// The vendor client takes its settings only from environment variables and a file. The
    /// first connection of this kind therefore sets `TB_DSN_FILE`, `TB_NLS_LANG`,
    /// `TB_CONN_TIMEOUT` and the `TB_NLS_*_FORMAT` variables of this process, once, and `TB_SID`
    /// if it has no value. The file
    /// also takes over the entries of the one that was configured before.
    ///
    /// Other threads that read the environment through C at that same moment could see a
    /// half-changed environment. If your program has such threads, call [`prepare`] before you
    /// start them.
    ///
    /// [`prepare`]: ConnectOptions::prepare
    pub fn vendor_client(mut self) -> Self {
        self.vendor_client = true;
        self
    }

    /// Encrypts the connection. Tibero listens for TLS two ports above its normal port; the
    /// port to give is still the normal one. A [`definition`](Self::definition) with
    /// `PROTOCOL=TCPS` sets [`Tls::Verified`] by itself.
    pub fn tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Connects with the definition of a `tbdsn.tbr` entry, that is the part after `name=`.
    /// Use it for clusters: the servers are tried in the order of the definition, or in any
    /// order with `LOAD_BALANCE=Y`. Without the vendor client, only new connections move to
    /// another server; one that is lost is not continued there.
    pub fn definition(
        definition: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self> {
        let definition = definition.into();
        let mut depth = 0i32;
        let complete = definition.trim().char_indices().all(|(index, ch)| {
            depth += i32::from(ch == '(') - i32::from(ch == ')');
            // One group: the outermost parenthesis closes at the end and not before.
            depth > 0 || (depth == 0 && index + 1 == definition.trim().len())
        });
        if !complete || depth != 0 || !definition.trim().starts_with('(') || definition.contains('\0') {
            return Err(Error::Input("The server definition must be one group in balanced parentheses"));
        }
        Self::with(Server::Definition(definition.trim().to_owned()), username, password)
    }

    /// Connects to an entry of the `tbdsn.tbr` file that `TB_DSN_FILE` or `TB_HOME` names,
    /// always through the [vendor client](Self::vendor_client).
    /// The environment stays as it is. `TB_NLS_LANG` must be `UTF8`. Statements can be canceled
    /// on the server only if `TB_SID` is set, to any value.
    pub fn alias(alias: impl Into<String>, username: impl Into<String>, password: impl Into<String>) -> Result<Self> {
        let alias = alias.into();
        check(&alias)?;
        Self::with(Server::Alias(alias), username, password)
    }

    /// [`ConnectOptions::alias`] with `TIBERO_DSN_ALIAS`, `TIBERO_USERNAME` and `TIBERO_PASSWORD`.
    pub fn from_env() -> Result<Self> {
        let get = |name| std::env::var(name).map_err(|_| Error::Input("Missing Tibero environment setting"));
        Self::alias(get("TIBERO_DSN_ALIAS")?, get("TIBERO_USERNAME")?, get("TIBERO_PASSWORD")?)
    }

    /// Uses the [vendor client](Self::vendor_client) in this directory instead of searching
    /// for one. A process can use one client only.
    pub fn client_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.client_directory = Some(directory.into());
        self
    }

    /// Sets the environment that the [vendor client](Self::vendor_client) needs. Connecting
    /// does this by itself.
    pub fn prepare() -> Result<()> {
        with_file(|_| Ok(()))
    }

    fn with(server: Server, username: impl Into<String>, password: impl Into<String>) -> Result<Self> {
        let (username, password) = (username.into(), Zeroizing::new(password.into()));
        check(&username)?;
        check(&password)?;
        Ok(Self { server, username, password, client_directory: None, vendor_client: false, tls: None })
    }

    /// Decides how to connect, and loads the vendor client if it is needed.
    pub(crate) fn resolve(&self) -> Result<Target> {
        let vendor = self.vendor_client || self.client_directory.is_some();
        let alias = match &self.server {
            Server::Definition(definition) if !vendor => {
                let mut address = parse(definition)?;
                if let Some(tls) = &self.tls {
                    address.tls = tls.clone();
                }
                return Ok(Target::Direct(address));
            }
            _ if self.tls.is_some() => {
                return Err(Error::Input("The vendor client takes its TLS settings from the server definition"));
            }
            Server::Alias(alias) => {
                if std::env::var("TB_NLS_LANG").as_deref() != Ok("UTF8") {
                    return Err(Error::Input("TB_NLS_LANG must be UTF8"));
                }
                alias.clone()
            }
            // Before the client is loaded, so that it never sees the older environment.
            Server::Definition(definition) => with_file(|file| file.alias(definition))?,
        };
        Ok(Target::Vendor(tibero_sys::load(self.client_directory.as_deref())?, alias))
    }
}

/// Reads the servers out of a definition: `((INSTANCE=(HOST=a)(PORT=8629)(DB_NAME=b))…)`.
/// A key that is not known could change where the connection goes, so it is an error.
fn parse(definition: &str) -> Result<Address> {
    let mut address = Address { servers: Vec::new(), database: String::new(), tls: Tls::Off };
    let mut balance = false;
    for (key, value) in groups(definition)? {
        match key.as_str() {
            "INSTANCE" => {
                let (mut host, mut port, mut database) = (None, None, None);
                for (key, value) in groups(value)? {
                    match key.as_str() {
                        "HOST" => host = Some(word(value)?),
                        "PORT" => port = value.parse().ok().filter(|port| *port != 0),
                        "DB_NAME" => database = Some(word(value)?),
                        "PROTOCOL" => protocol(value, &mut address.tls)?,
                        _ => return Err(UNKNOWN_KEY),
                    }
                }
                let (Some(host), Some(port), Some(database)) = (host, port, database) else {
                    return Err(Error::Input("An INSTANCE needs HOST, PORT and DB_NAME"));
                };
                if !address.database.is_empty() && address.database != database {
                    return Err(Error::Input("All servers of a definition must have the same DB_NAME"));
                }
                address.database = database.to_owned();
                address.servers.push((host.to_owned(), port));
            }
            "PROTOCOL" => protocol(value, &mut address.tls)?,
            "LOAD_BALANCE" => balance = ["Y", "YES", "ON", "TRUE"].contains(&value.to_ascii_uppercase().as_str()),
            // Every new connection tries the other servers in any case.
            "USE_FAILOVER" | "FAILOVER" => {}
            _ => return Err(UNKNOWN_KEY),
        }
    }
    if address.servers.is_empty() {
        return Err(Error::Input("The server definition names no server"));
    }
    if balance {
        // Any start does, as long as programs do not all choose the same one.
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        let start = now.subsec_micros() as usize % address.servers.len();
        address.servers.rotate_left(start);
    }
    Ok(address)
}

const UNKNOWN_KEY: Error =
    Error::Input("The server definition has a setting that is only supported with the vendor client");

fn protocol(value: &str, tls: &mut Tls) -> Result<()> {
    *tls = match value.to_ascii_uppercase().as_str() {
        "TCP" => Tls::Off,
        "TCPS" => Tls::Verified,
        _ => return Err(UNKNOWN_KEY),
    };
    Ok(())
}

/// Splits `(A=x)(B=(C=y))` into keys and values. Another pair of parentheses around all of it
/// is allowed.
fn groups(text: &str) -> Result<Vec<(String, &str)>> {
    const MALFORMED: Error = Error::Input("The server definition cannot be read");
    let (mut groups, mut rest) = (Vec::new(), text.trim());
    while !rest.is_empty() {
        let mut depth = 0i32;
        let end = rest.char_indices().find(|(_, ch)| {
            depth += i32::from(*ch == '(') - i32::from(*ch == ')');
            depth == 0
        });
        let end = end.map(|(end, _)| end).filter(|end| *end > 0).ok_or(MALFORMED)?;
        let inner = rest[1..end].trim();
        if inner.starts_with('(') && groups.is_empty() && rest[end + 1..].trim().is_empty() {
            rest = inner;
            continue;
        }
        let (key, value) = inner.split_once('=').ok_or(MALFORMED)?;
        groups.push((key.trim().to_ascii_uppercase(), value.trim()));
        rest = rest[end + 1..].trim();
    }
    Ok(groups)
}

/// Shows no password.
impl std::fmt::Debug for ConnectOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectOptions").finish_non_exhaustive()
    }
}

fn check(field: &str) -> Result<()> {
    if field.is_empty() || field.len() > i16::MAX as usize || field.contains('\0') {
        return Err(Error::Input("A connection field is empty, too long or contains NUL"));
    }
    Ok(())
}

/// A value inside a definition, where parentheses and `=` would change its meaning.
fn word(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 256
        || value.chars().any(|ch| ch.is_control() || ch.is_whitespace() || "()=#".contains(ch))
    {
        return Err(Error::Input("The host or database name is empty or contains invalid characters"));
    }
    Ok(value)
}

/// Without these the server format decides, and its default drops the time of a `DATE`.
const FORMATS: [(&str, &str); 3] = [
    ("TB_NLS_DATE_FORMAT", "YYYY-MM-DD HH24:MI:SS"),
    ("TB_NLS_TIMESTAMP_FORMAT", "YYYY-MM-DD HH24:MI:SS.FF"),
    ("TB_NLS_TIMESTAMP_TZ_FORMAT", "YYYY-MM-DD HH24:MI:SS.FF TZR"),
];

/// The `tbdsn.tbr` file of this process.
struct DsnFile {
    file: std::fs::File,
    definitions: Vec<String>,
    modified: SystemTime,
}

static FILE: Mutex<Option<DsnFile>> = Mutex::new(None);

fn with_file<T>(action: impl FnOnce(&mut DsnFile) -> std::io::Result<T>) -> Result<T> {
    const FAILED: Error = Error::Input("The connection file for the Tibero client cannot be written");
    let mut file = FILE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if file.is_none() {
        *file = Some(DsnFile::install().map_err(|_| FAILED)?);
    }
    action(file.as_mut().expect("installed above")).map_err(|_| FAILED)
}

impl DsnFile {
    fn install() -> std::io::Result<Self> {
        let set = |name| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
        let earlier = set("TB_DSN_FILE").or_else(|| Some(set("TB_HOME")?.join("client/config/tbdsn.tbr")));
        let (mut file, path) = private_file()?;
        // Entries of the user's file stay usable by name.
        if let Some(entries) = earlier.and_then(|path| std::fs::read(path).ok()) {
            file.write_all(&entries)?;
            file.write_all(b"\n")?;
        }
        let settings = [
            ("TB_DSN_FILE", path.as_os_str()),
            ("TB_NLS_LANG", "UTF8".as_ref()),
            // Seconds until an unreachable server is given up. `PoolOptions` can be stricter.
            ("TB_CONN_TIMEOUT", "30".as_ref()),
        ];
        let formats = FORMATS.map(|(name, format)| (name, std::ffi::OsStr::new(format)));
        // Needed to cancel statements, see `Running::cancel`. Any name will do; an existing one stays.
        let sid = set("TB_SID").is_none().then_some(("TB_SID", "tibero_rs".as_ref()));
        for (name, value) in settings.into_iter().chain(formats).chain(sid) {
            // Once per process and before the client is loaded. Rust serialises its own access;
            // `ConnectOptions::direct` documents what remains for C code in other threads.
            unsafe { std::env::set_var(name, value) };
        }
        Ok(Self { file, definitions: Vec::new(), modified: SystemTime::now() })
    }

    /// The name of `definition` in the file. Names are generated, so two servers never share one.
    fn alias(&mut self, definition: &str) -> std::io::Result<String> {
        let known = self.definitions.iter().position(|known| known == definition);
        let alias = format!("TIBERO_RS_{}", known.unwrap_or(self.definitions.len()));
        if known.is_none() {
            self.file.write_all(format!("{alias}={definition}\n").as_bytes())?;
            self.file.flush()?;
            // The client reads the file again only when its modification time, in whole
            // seconds, has changed. Two servers added within a second would otherwise share
            // the older content, and the second one would not be found.
            self.modified += Duration::from_secs(2);
            self.file.set_modified(self.modified)?;
            self.definitions.push(definition.to_owned());
        }
        Ok(alias)
    }
}

/// A new file that only this user can read. It holds server addresses, never credentials.
fn private_file() -> std::io::Result<(std::fs::File, PathBuf)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut attempt = 0;
    let (file, path) = loop {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let path = std::env::temp_dir().join(format!("tibero-{}-{now}.tbr", std::process::id()));
        match options.open(&path) {
            Ok(file) => break (file, path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempt < 8 => attempt += 1,
            Err(error) => return Err(error),
        }
    };
    // Linux can still open an unlinked file through the process, so nothing stays behind.
    #[cfg(target_os = "linux")]
    let path = {
        use std::os::fd::AsRawFd;
        std::fs::remove_file(&path)?;
        PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
    };
    Ok((file, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_definition_cannot_be_extended_through_its_fields() {
        assert!(ConnectOptions::direct("db.example", 8629, "tibero", "u", "p").is_ok());
        assert!(ConnectOptions::direct("::1", 8629, "tibero", "u", "p").is_ok());
        for host in ["", " ", "a)(HOST=b", "a b", "a\nb", "a#"] {
            assert!(ConnectOptions::direct(host, 8629, "tibero", "u", "p").is_err(), "{host:?}");
        }
        assert!(ConnectOptions::direct("a", 0, "tibero", "u", "p").is_err());
        assert!(ConnectOptions::definition("((LOAD_BALANCE=Y)(INSTANCE=(HOST=a)))", "u", "p").is_ok());
        for definition in ["", "HOST=a", "((HOST=a)", "(HOST=a))", "(HOST=a)\nx=(HOST=b)", "(a)(b)"] {
            assert!(ConnectOptions::definition(definition, "u", "p").is_err(), "{definition:?}");
        }
        assert!(ConnectOptions::alias("a", "u", "").is_err());
        let options = ConnectOptions::direct("host-name", 1, "d", "user-name", "secret").unwrap();
        assert_eq!(format!("{options:?}"), "ConnectOptions { .. }");
    }

    #[test]
    fn definitions_name_their_servers() {
        let one = parse("(\n    (INSTANCE=(HOST=a.example)(PORT=8629)(DB_NAME=tibero))\n)").unwrap();
        assert_eq!(
            one,
            Address { servers: vec![("a.example".into(), 8629)], database: "tibero".into(), tls: Tls::Off }
        );
        let two = "((load_balance=N)(USE_FAILOVER=Y)(INSTANCE=(HOST=a)(PORT=1)(DB_NAME=d))\
                   (INSTANCE=(HOST=::1)(PORT=2)(DB_NAME=d)(PROTOCOL=tcps)))";
        let two = parse(two).unwrap();
        assert_eq!((two.servers, two.tls), (vec![("a".into(), 1), ("::1".into(), 2)], Tls::Verified));
        let mut balanced =
            parse("((LOAD_BALANCE=Y)(INSTANCE=(HOST=a)(PORT=1)(DB_NAME=d))(INSTANCE=(HOST=b)(PORT=1)(DB_NAME=d)))")
                .unwrap()
                .servers;
        balanced.sort();
        assert_eq!(balanced, [("a".into(), 1), ("b".into(), 1)]);
        for wrong in [
            "((LOAD_BALANCE=Y))",
            "((INSTANCE=(HOST=a)(DB_NAME=d)))",
            "((INSTANCE=(HOST=a)(PORT=0)(DB_NAME=d)))",
            "((INSTANCE=(HOST=a)(PORT=1)(DB_NAME=d))(INSTANCE=(HOST=b)(PORT=1)(DB_NAME=e)))",
            "((INSTANCE=(HOST=a)(PORT=1)(DB_NAME=d)(OTHER=1)))",
            "(INSTANCE)",
            "(a",
        ] {
            assert!(parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_vendor_client_is_used_only_on_request() {
        let options = || ConnectOptions::direct("a", 1, "d", "u", "p").unwrap();
        assert!(matches!(options().resolve(), Ok(Target::Direct(_))));
        let Ok(Target::Direct(address)) = options().tls(Tls::Unverified).resolve() else { panic!() };
        assert_eq!(address.tls, Tls::Unverified);
        assert!(matches!(options().tls(Tls::Verified).vendor_client().resolve(), Err(Error::Input(_))));
    }

    #[test]
    fn every_server_gets_its_own_name_and_the_file_looks_newer() {
        let (file, path) = private_file().unwrap();
        let mut dsn = DsnFile { file, definitions: Vec::new(), modified: SystemTime::now() };
        let (one, first) = (dsn.alias("(A)").unwrap(), dsn.modified);
        let two = dsn.alias("(B)").unwrap();
        assert_ne!(one, two);
        assert_eq!(dsn.alias("(A)").unwrap(), one);
        assert!(dsn.modified.duration_since(first).unwrap() >= Duration::from_secs(1));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, format!("{one}=(A)\n{two}=(B)\n"));
        let _ = std::fs::remove_file(path);
    }
}
