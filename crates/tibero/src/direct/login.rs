//! Opening a session.

use super::charset::Charset;
use super::link::{self, Channel, Input, Link, Message, connection_error, failure};
use super::wire::{Reader, Request, kind};
use super::{Connection, server_error};
use crate::native::Running;
use crate::settings::{Address, Tls};
use crate::{Error, error::ErrorKind};
use base64::{Engine, engine::general_purpose::STANDARD};
use rsa::pkcs8::DecodePublicKey;
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const OPERATION: &str = "connect";
/// The protocol version that this client speaks.
const VERSION: (u32, u32) = (2, 17);
/// The error number of a busy server that wants the client to use another one.
const ELSEWHERE: i64 = -12_060;
/// The first minor version that encrypts the password.
const ENCRYPTED_PASSWORD: u32 = 9;

/// The same formats that the connections with the vendor client use.
const SETTINGS: [(u32, &str); 5] = [
    (0, "YYYY-MM-DD HH24:MI:SS"),
    (2, "YYYY-MM-DD HH24:MI:SS.FF"),
    (6, "YYYY-MM-DD HH24:MI:SS.FF TZR"),
    (3, "AMERICAN"),
    (12, "AMERICA"),
];
const TIME_ZONE: u32 = 7;

/// Tries the servers in turn until one answers. A refused login is final: trying it again
/// could lock the account.
pub(super) fn connect(
    address: &Address,
    user: &str,
    password: &str,
    timeout: Duration,
    running: &Arc<Running>,
) -> Result<Connection, Error> {
    let deadline = Instant::now() + timeout;
    let mut last = Error::Input("The server definition names no server");
    for (index, (host, port)) in address.servers.iter().enumerate() {
        // Each of the remaining servers gets its share of the time.
        let now = Instant::now();
        let share = deadline.saturating_duration_since(now) / (address.servers.len() - index) as u32;
        match login(address, host, *port, user, password, now + share, running) {
            Err(error)
                if error.kind() == ErrorKind::Connection && matches!(error.native_code(), None | Some(ELSEWHERE)) =>
            {
                last = error;
            }
            result => return result,
        }
    }
    Err(last)
}

fn login(
    address: &Address,
    host: &str,
    port: u16,
    user: &str,
    password: &str,
    deadline: Instant,
    running: &Arc<Running>,
) -> Result<Connection, Error> {
    let failed = |error: std::io::Error| connection_error(OPERATION, &error);
    // Tibero listens for TLS at a fixed distance from its normal port.
    let port = if address.tls == Tls::Off { Some(port) } else { port.checked_add(2) };
    let port = port.ok_or(Error::Input("The port is too large for TLS"))?;
    let socket = link::open(host, port, deadline).map_err(failed)?;
    let channel = match &address.tls {
        Tls::Off => Channel::Plain,
        #[cfg(feature = "tls")]
        tls => {
            Channel::Encrypted(Box::new(super::tls::Encryption::open(&socket, host, tls, deadline).map_err(failed)?))
        }
        #[cfg(not(feature = "tls"))]
        _ => return Err(Error::Input("This build of the client has no TLS")),
    };
    let link = Link::new(socket, channel);
    let mut input = Input::new();
    let receive = |input: &mut Input| loop {
        match input.message(&link, deadline) {
            Ok(message) if message.kind == kind::READY_FOR_TLS => {}
            result => return result.map_err(failed),
        }
    };
    let send = |request: Request| link.send(&request.finish()?).map_err(failed);

    // The server speaks first.
    let hello = receive(&mut input)?;
    let hello = match hello {
        Message { kind: kind::CONNECT_REPLY, body } => body,
        Message { kind: kind::FAILED, body } => return Err(server_error(OPERATION, &body, Charset::Utf8).0),
        _ => return Err(not_tibero()),
    };
    let mut reader = Reader::new(&hello);
    let mut next = || reader.u32().map_err(|_| not_tibero());
    let (major, minor, charset) = (next()?, next()?, next()?);
    let big_endian = next()? != 0;
    let _ = (next()?, next()?, next()?);
    let _ = (reader.bytes().map_err(|_| not_tibero())?, reader.bytes().map_err(|_| not_tibero())?);
    let mut next = || reader.u32().map_err(|_| not_tibero());
    let _ = (next()?, next()?);
    let national = next()?;
    let (charset, national) = (Charset::from_number(charset)?, Charset::from_number(national)?);
    if major != VERSION.0 || minor < ENCRYPTED_PASSWORD {
        return Err(Error::Input("This server is too old: it would receive the password without encryption"));
    }

    send(Request::new(kind::REQUEST_KEY))?;
    let key = receive(&mut input)?;
    let secret = match key.kind {
        kind::KEY => encrypt(Reader::new(&key.body).bytes()?, &charset.encode(password)?)?,
        kind::FAILED => return Err(server_error(OPERATION, &key.body, charset).0),
        _ => return Err(not_tibero()),
    };

    let mut request = Request::new(kind::LOGIN).u32(VERSION.0).u32(VERSION.1).u32(0);
    for field in [&account(user), &address.database] {
        request = request.bytes(&charset.encode(field)?);
    }
    request = request.bytes(secret.as_bytes());
    // What administrators see in the list of sessions.
    let program = std::env::current_exe().ok();
    let program = program.as_deref().and_then(|path| path.file_name()).map(|name| name.to_string_lossy());
    let person = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default();
    let machine = gethostname::gethostname();
    let client =
        [(0, "-1".into()), (1, program.unwrap_or_default()), (3, person.into()), (4, machine.to_string_lossy())];
    request = request.u32(client.len() as u32);
    for (number, text) in client {
        // A name that the database cannot store is not worth a failed login.
        request = request.u32(number).bytes(&charset.encode(&text).unwrap_or_default());
    }
    let zone = iana_time_zone::get_timezone().unwrap_or_default();
    request = request.u32(SETTINGS.len() as u32 + 1);
    for (number, text) in SETTINGS.into_iter().chain([(TIME_ZONE, zone.as_str())]) {
        request = request.u32(number).bytes(&charset.encode(text)?);
    }
    send(request.u32(1))?;

    let reply = receive(&mut input)?;
    let (session, serial) = match reply.kind {
        kind::SESSION_INFO => {
            let mut reader = Reader::new(&reply.body);
            (reader.u32()?, reader.u32()?)
        }
        kind::FAILED => return Err(server_error(OPERATION, &reply.body, charset).0),
        _ => return Err(not_tibero()),
    };
    let link = Arc::new(link);
    running.set_link(Some((link.clone(), session, serial)));
    Ok(Connection {
        link,
        input: RefCell::new(input),
        running: running.clone(),
        charset,
        national,
        big_endian,
        answers_twice: minor >= 17,
        autocommit: Cell::new(true),
        broken: Cell::new(false),
    })
}

fn not_tibero() -> Error {
    failure(OPERATION, "08P01", "the server at this address does not answer like Tibero".to_owned())
}

/// The user name as the server knows it: in upper case, unless it is in quotation marks.
fn account(user: &str) -> String {
    match user.strip_prefix('"').and_then(|user| user.strip_suffix('"')) {
        Some(user) => user.to_owned(),
        None => user.to_uppercase(),
    }
}

/// Encrypts the password with the key of the server. The key is Base64 around PEM.
fn encrypt(key: &[u8], password: &[u8]) -> Result<Zeroizing<String>, Error> {
    const UNUSABLE: Error = Error::Input("The server sent no usable key, so the password was not sent");
    let end = key.iter().position(|byte| *byte == 0).unwrap_or(key.len());
    let key: Vec<u8> = key[..end].iter().copied().filter(|byte| !byte.is_ascii_whitespace()).collect();
    let pem = STANDARD.decode(key).ok().and_then(|pem| String::from_utf8(pem).ok()).ok_or(UNUSABLE)?;
    const END: &str = "-----END PUBLIC KEY-----";
    let pem = &pem[..pem.find(END).ok_or(UNUSABLE)? + END.len()];
    let key = rsa::RsaPublicKey::from_public_key_pem(pem).map_err(|_| UNUSABLE)?;
    let padding = rsa::Oaep::new::<sha1::Sha1>();
    let secret = key.encrypt(&mut rsa::rand_core::OsRng, padding, password);
    let secret = secret.map_err(|_| Error::Input("The password is too long"))?;
    Ok(Zeroizing::new(STANDARD.encode(secret)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::pkcs8::EncodePublicKey;

    #[test]
    fn user_names_are_folded_like_in_sql() {
        assert_eq!([account("app"), account("\"App\""), account("\"")], ["APP", "App", "\""]);
    }

    #[test]
    fn only_the_server_can_read_the_password() {
        let private = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 1024).unwrap();
        let pem = private.to_public_key().to_public_key_pem(rsa::pkcs8::LineEnding::LF).unwrap();
        // The server sends bytes after the end of the key.
        let key = STANDARD.encode(format!("{pem}\0junk"));
        let secret = encrypt(key.as_bytes(), "pässword".as_bytes()).unwrap();
        let secret = STANDARD.decode(secret.as_bytes()).unwrap();
        let read = private.decrypt(rsa::Oaep::new::<sha1::Sha1>(), &secret).unwrap();
        assert_eq!(read, "pässword".as_bytes());
        for key in ["", "AAAA", &STANDARD.encode("-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----")] {
            assert!(matches!(encrypt(key.as_bytes(), b"p"), Err(Error::Input(_))));
        }
    }
}
