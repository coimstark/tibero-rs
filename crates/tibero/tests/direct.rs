//! The network protocol against an invented server, for what cannot be provoked on a real one:
//! changes, lost connections, refused logins and TLS. No test here needs a database.

use base64::Engine;
use rsa::pkcs8::EncodePublicKey;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tibero::{Clob, ConnectOptions, Error, ErrorKind, Pool, PoolOptions, Tls, query};

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

fn u32s(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_be_bytes()).collect()
}
/// Length, bytes, one to four zeros.
fn field(bytes: &[u8]) -> Vec<u8> {
    [&u32s(&[bytes.len() as u32]), bytes, &vec![0; 4 - bytes.len() % 4]].concat()
}
fn message(kind: u32, body: &[u8]) -> Vec<u8> {
    [&u32s(&[kind, body.len() as u32, 0, 0]), body].concat()
}
fn failure(code: i32, state: &str, text: &str) -> Vec<u8> {
    let fixed = |text: &str, length: usize| [text.as_bytes(), &vec![0; length - text.len()]].concat();
    let entry = [u32s(&[0, 0, 0, code as u32]), vec![0; 9], fixed(state, 6), fixed(text, 712), vec![0; 193]];
    message(76, &[u32s(&[0, 1, 0, 0, 1, 0]), entry.concat()].concat())
}
fn count(rows: u32) -> Vec<u8> {
    message(13, &u32s(&[0, 0, 0, rows]))
}
fn ok() -> Vec<u8> {
    message(75, &field(b""))
}
/// A statement without rows.
fn prepared(parameters: u32) -> Vec<u8> {
    let parameter = [u32s(&[3]), field(b"?")].concat().repeat(parameters as usize);
    message(4, &[u32s(&[0, 0, 0, parameters, 0, 0]), field(b""), u32s(&[0, parameters]), parameter].concat())
}

fn receive(stream: &mut dyn Stream) -> Option<(u32, Vec<u8>)> {
    let mut header = [0; 16];
    stream.read_exact(&mut header).ok()?;
    let mut body = vec![0; number(&header, 4) as usize];
    stream.read_exact(&mut body).ok()?;
    Some((number(&header, 0), body))
}
fn number(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn key() -> &'static rsa::RsaPrivateKey {
    static KEY: OnceLock<rsa::RsaPrivateKey> = OnceLock::new();
    KEY.get_or_init(|| rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 1024).unwrap())
}

/// Requests other than pings, in the order in which they arrived.
type Seen = Sender<(u32, Vec<u8>)>;
/// The bytes to answer a request with, or `None` to hang up.
type Answer = fn(u32, &[u8]) -> Option<Vec<u8>>;

fn serve(stream: &mut dyn Stream, protocol: u32, seen: &Seen, answer: Answer) -> Option<()> {
    let names = [field(b"Tibero"), field(b"7")].concat();
    let hello = [u32s(&[2, protocol, 3, 0, 0, 7, 0]), names, u32s(&[1, 0, 4, 0])].concat();
    stream.write_all(&message(0, &hello)).ok()?;
    while let Some((kind, body)) = receive(stream) {
        let reply = match kind {
            129 => ok(),
            282 => {
                let pem = key().to_public_key().to_public_key_pem(rsa::pkcs8::LineEnding::LF).unwrap();
                message(283, &field(base64::engine::general_purpose::STANDARD.encode(pem).as_bytes()))
            }
            _ => {
                let reply = answer(kind, &body);
                seen.send((kind, body)).ok()?;
                match kind {
                    137 => reply.unwrap_or_else(|| message(2, &u32s(&[7, 8, 0]))),
                    _ => reply?,
                }
            }
        };
        stream.write_all(&reply).ok()?;
    }
    Some(())
}

/// Starts a server that treats every connection in the same way.
fn server(protocol: u32, answer: Answer) -> (u16, Receiver<(u32, Vec<u8>)>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen, requests) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (seen, mut stream) = (seen.clone(), stream.unwrap());
            std::thread::spawn(move || serve(&mut stream, protocol, &seen, answer));
        }
    });
    (port, requests)
}

fn options(port: u16) -> ConnectOptions {
    ConnectOptions::direct("127.0.0.1", port, "db", "app", "secret").unwrap()
}
async fn connect(options: ConnectOptions) -> Result<Pool, Error> {
    let seconds = Duration::from_secs(5);
    let limits = PoolOptions { max_connections: 1, connect_timeout: seconds, ..PoolOptions::default() };
    Pool::connect(options, limits).await
}
fn kinds(requests: &Receiver<(u32, Vec<u8>)>) -> Vec<u32> {
    requests.try_iter().map(|(kind, _)| kind).collect()
}

fn accept_all(kind: u32, body: &[u8]) -> Option<Vec<u8>> {
    match kind {
        3 => Some(prepared(body.iter().filter(|byte| **byte == b'?').count() as u32)),
        6 | 7 => Some(count(3)),
        137 => None,
        _ => Some(ok()),
    }
}

#[tokio::test]
async fn changes_are_counted_and_committed_only_when_told() {
    let (port, requests) = server(17, accept_all);
    let pool = connect(options(port)).await.unwrap();
    let login = requests.recv().unwrap().1;
    assert!(login.windows(3).any(|part| part == b"APP"));
    assert!(!login.windows(6).any(|part| part == b"secret"));

    let done = query("DELETE FROM T").execute(&pool).await.unwrap();
    assert_eq!(done.rows_affected, Some(3));
    let sent: Vec<_> = requests.try_iter().collect();
    // One preparation, one execution that commits by itself.
    assert_eq!((sent.len(), sent[1].0, number(&sent[1].1, 0)), (2, 6, 1));

    let mut transaction = pool.begin().await.unwrap();
    query("DELETE FROM T WHERE A=?").bind(1).execute(&mut transaction).await.unwrap();
    let sent: Vec<_> = requests.try_iter().collect();
    let text = 4 + 23 + 1;
    assert_eq!((sent.len(), sent[1].0, number(&sent[1].1, text)), (2, 7, 0));
    transaction.commit().await.unwrap();
    assert_eq!(kinds(&requests), [23]);
    drop(pool.begin().await.unwrap());
    pool.health().await.unwrap_err();
    assert_eq!(kinds(&requests)[0], 24);
}

#[tokio::test]
async fn long_text_follows_the_statement() {
    let (port, requests) = server(17, |kind, body| match kind {
        7 => Some(message(16, &u32s(&[0, 5]))),
        // An empty piece ends the value.
        54 if number(body, 8) == 0 => Some(count(1)),
        54 => Some(Vec::new()),
        _ => accept_all(kind, body),
    });
    let pool = connect(options(port)).await.unwrap();
    let text = "é".repeat(50_000);
    let done = query("UPDATE T SET A=?").bind(Clob(text.clone())).execute(&pool).await.unwrap();
    assert_eq!(done.rows_affected, Some(1));
    let mut value = Vec::new();
    for (_, body) in requests.try_iter().filter(|(kind, _)| *kind == 54) {
        assert_eq!((number(&body, 0), number(&body, 4)), (0, 5));
        value.extend_from_slice(&body[12..12 + number(&body, 8) as usize]);
    }
    assert_eq!(value, text.as_bytes());
}

#[tokio::test]
async fn an_unanswered_change_is_never_repeated() {
    let (port, requests) = server(17, |kind, body| if kind == 6 { None } else { accept_all(kind, body) });
    let pool = connect(options(port)).await.unwrap();
    let lost = query("DELETE FROM T").execute(&pool).await;
    assert!(matches!(lost, Err(Error::OutcomeUnknown(_))), "{lost:?}");
    assert_eq!(kinds(&requests), [137, 3, 6]);
    // The next statement gets a new connection.
    query("BEGIN NULL; END;").execute(&pool).await.unwrap_err();
    assert_eq!(kinds(&requests), [137, 6]);
}

#[tokio::test]
async fn a_commit_without_an_answer_is_unknown() {
    let (port, _requests) = server(17, |kind, body| if kind == 23 { None } else { accept_all(kind, body) });
    let pool = connect(options(port)).await.unwrap();
    let mut transaction = pool.begin().await.unwrap();
    query("DELETE FROM T").execute(&mut transaction).await.unwrap();
    assert!(matches!(transaction.commit().await, Err(Error::OutcomeUnknown(_))));
}

#[tokio::test]
async fn a_refused_commit_says_why() {
    let (port, _requests) = server(17, |kind, body| match kind {
        23 => Some(failure(-12_120, "ERRFR", "Transaction rolled back.")),
        _ => accept_all(kind, body),
    });
    let pool = connect(options(port)).await.unwrap();
    let mut transaction = pool.begin().await.unwrap();
    query("DELETE FROM T").execute(&mut transaction).await.unwrap();
    let error = transaction.commit().await.unwrap_err();
    assert_eq!((error.native_code(), error.message()), (Some(-12_120), Some("Transaction rolled back.")));
    // The pool goes on with a new connection.
    query("DELETE FROM T").execute(&pool).await.unwrap();
}

#[tokio::test]
async fn a_locking_query_outside_a_transaction_leaves_no_lock() {
    let (port, requests) = server(17, accept_all);
    let pool = connect(options(port)).await.unwrap();
    query("SELECT A FROM T FOR UPDATE").execute(&pool).await.unwrap();
    assert_eq!(kinds(&requests), [137, 3, 6, 23]);
    let mut transaction = pool.begin().await.unwrap();
    query("SELECT A FROM T FOR UPDATE").execute(&mut transaction).await.unwrap();
    assert_eq!(kinds(&requests), [3, 6]);
}

#[tokio::test]
async fn an_error_keeps_number_state_and_text() {
    let (port, _requests) = server(17, |kind, body| match kind {
        6 => Some(failure(-10_007, "23000", "UNIQUE constraint violation.\n")),
        _ => accept_all(kind, body),
    });
    let pool = connect(options(port)).await.unwrap();
    let error = query("DELETE FROM T").execute(&pool).await.unwrap_err();
    assert_eq!((error.kind(), error.native_code()), (ErrorKind::Constraint, Some(-10_007)));
    assert_eq!(error.message(), Some("UNIQUE constraint violation."));
    assert!(!format!("{error} {error:?}").contains("UNIQUE"));
}

fn cluster(ports: [u16; 2]) -> ConnectOptions {
    let servers = ports.map(|port| format!("(INSTANCE=(HOST=127.0.0.1)(PORT={port})(DB_NAME=db))"));
    ConnectOptions::definition(format!("({}(USE_FAILOVER=Y))", servers.concat()), "app", "secret").unwrap()
}

#[tokio::test]
async fn a_refused_login_is_not_tried_on_the_next_server() {
    let refuse: Answer = |_, _| Some(failure(-17_001, "08001", "Login failed"));
    let ((first, _one), (second, two)) = (server(17, refuse), server(17, refuse));
    let error = connect(cluster([first, second])).await.err().unwrap();
    assert_eq!(error.kind(), ErrorKind::Authentication);
    assert!(two.try_recv().is_err());
}

#[tokio::test]
async fn an_unreachable_server_is_skipped() {
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
    let (port, _requests) = server(17, accept_all);
    connect(cluster([closed, port])).await.unwrap();
}

#[tokio::test]
async fn a_password_is_never_sent_without_encryption() {
    let (port, requests) = server(8, accept_all);
    assert!(matches!(connect(options(port)).await.err(), Some(Error::Input(_))));
    assert_eq!(kinds(&requests), []);
}

#[tokio::test]
async fn something_that_is_not_tibero_is_a_connection_error() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").unwrap();
    });
    assert_eq!(connect(options(port)).await.err().unwrap().kind(), ErrorKind::Connection);
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn tls_accepts_only_the_expected_server() {
    use rustls::pki_types::{PrivateKeyDer, pem::PemObject};
    let certificate = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let pem = certificate.cert.pem().into_bytes();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.cert.der().clone()],
            PrivateKeyDer::from_pem_slice(certificate.signing_key.serialize_pem().as_bytes()).unwrap(),
        );
    let config = Arc::new(config.unwrap());
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    // TLS is expected two ports above the one that is given.
    let port = listener.local_addr().unwrap().port() - 2;
    let (seen, requests) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let session = rustls::ServerConnection::new(config.clone()).unwrap();
            let mut stream = rustls::StreamOwned::new(session, stream.unwrap());
            serve(&mut stream, 17, &seen, accept_all);
        }
    });
    let attempt =
        |host: &str, tls: Tls| connect(ConnectOptions::direct(host, port, "db", "app", "secret").unwrap().tls(tls));
    let pool = attempt("localhost", Tls::Authority(pem.clone())).await.unwrap();
    assert_eq!(query("DELETE FROM T").execute(&pool).await.unwrap().rows_affected, Some(3));
    pool.close(Duration::from_secs(5)).await.unwrap();
    drop(attempt("localhost", Tls::Unverified).await.unwrap());
    requests.try_iter().for_each(drop);
    for (host, tls) in [("localhost", Tls::Verified), ("127.0.0.1", Tls::Authority(pem))] {
        assert_eq!(attempt(host, tls).await.err().unwrap().kind(), ErrorKind::Connection);
    }
    assert_eq!(kinds(&requests).iter().filter(|kind| **kind == 137).count(), 0);
}
