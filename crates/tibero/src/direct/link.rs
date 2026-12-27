//! The network connection, plain or with TLS, which another thread can use to send a
//! cancellation while the worker waits for an answer.

use super::wire::{HEADER, MALFORMED, MAX_BYTES, Request, kind};
use crate::Error;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[cfg(feature = "tls")]
use super::tls::Encryption;

/// One read asks for at most this much, so that a wrong length cannot reserve memory.
const PIECE: usize = 256 * 1024;
/// A server that takes no data for so long is gone.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct Link {
    socket: TcpStream,
    /// Held while a message is written, so that two never mix.
    channel: Mutex<Channel>,
}

pub(super) enum Channel {
    Plain,
    #[cfg(feature = "tls")]
    Encrypted(Box<Encryption>),
}

pub(super) fn connection_error(operation: &'static str, error: &io::Error) -> Error {
    let message = match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "the server did not answer in time".to_owned(),
        io::ErrorKind::UnexpectedEof => "the server closed the connection".to_owned(),
        _ => error.to_string(),
    };
    failure(operation, "08S01", message)
}

pub(super) fn failure(operation: &'static str, sqlstate: &str, message: String) -> Error {
    Error::Driver {
        operation,
        result: -1,
        sqlstate: Some(sqlstate.to_owned()),
        native_code: None,
        message: Some(crate::Diagnostic(message)),
    }
}

/// Connects to the first address of `host` that answers.
pub(super) fn open(host: &str, port: u16, deadline: Instant) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "the host name has no address");
    for address in (host, port).to_socket_addrs()? {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match TcpStream::connect_timeout(&address, remaining) {
            Ok(socket) => {
                socket.set_nodelay(true)?;
                socket.set_write_timeout(Some(WRITE_TIMEOUT))?;
                return Ok(socket);
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// Reads what has arrived, waiting for it until `deadline`.
pub(super) fn read_socket(mut socket: &TcpStream, buffer: &mut [u8], deadline: Instant) -> io::Result<usize> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // Less than a millisecond could be rounded to "no limit".
        socket.set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        match socket.read(buffer) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            // Which of the two it is differs by platform.
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Err(io::ErrorKind::TimedOut.into()),
            result => return result,
        }
    }
}

impl Link {
    pub(super) fn new(socket: TcpStream, channel: Channel) -> Self {
        Self { socket, channel: Mutex::new(channel) }
    }
    fn channel(&self) -> MutexGuard<'_, Channel> {
        self.channel.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    fn write(&self, channel: &mut Channel, bytes: &[u8]) -> io::Result<()> {
        match channel {
            Channel::Plain => (&self.socket).write_all(bytes),
            #[cfg(feature = "tls")]
            Channel::Encrypted(encryption) => encryption.write(&self.socket, bytes),
        }
    }
    pub(super) fn send(&self, bytes: &[u8]) -> io::Result<()> {
        self.write(&mut self.channel(), bytes)
    }
    /// Sends the cancellation, unless the worker is just writing.
    pub(crate) fn cancel(&self, session: u32, serial: u32) -> bool {
        let Ok(message) = Request::new(kind::CANCEL_STATEMENT).u32(session).u32(serial).u32(0).finish() else {
            return false;
        };
        match self.channel.try_lock() {
            Ok(mut channel) => self.write(&mut channel, &message).is_ok(),
            Err(_) => false,
        }
    }
    fn read(&self, buffer: &mut [u8], deadline: Instant) -> io::Result<usize> {
        #[cfg(feature = "tls")]
        if let Channel::Encrypted(encryption) = &mut *self.channel()
            && let Some(length) = encryption.read(buffer)?
        {
            return Ok(length);
        }
        #[cfg(feature = "tls")]
        while matches!(&*self.channel(), Channel::Encrypted(_)) {
            // The lock is free while this waits, so that a cancellation can be sent.
            let mut received = [0; 16 * 1024];
            let length = read_socket(&self.socket, &mut received, deadline)?;
            if let Channel::Encrypted(encryption) = &mut *self.channel() {
                encryption.receive(&self.socket, &received[..length])?;
                if let Some(length) = encryption.read(buffer)? {
                    return Ok(length);
                }
            }
        }
        read_socket(&self.socket, buffer, deadline)
    }
    pub(super) fn close(&self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

/// An answer of the server.
pub(super) struct Message {
    pub kind: u32,
    pub body: Vec<u8>,
}

/// The receiving side, which only the worker uses.
pub(super) struct Input {
    buffer: Box<[u8]>,
    start: usize,
    end: usize,
}

impl Input {
    pub fn new() -> Self {
        Self { buffer: vec![0; 64 * 1024].into(), start: 0, end: 0 }
    }
    /// Waits until something has arrived. This can be tried again after a timeout.
    pub fn wait(&mut self, link: &Link, deadline: Instant) -> io::Result<()> {
        if self.start == self.end {
            (self.start, self.end) = (0, 0);
            self.end = link.read(&mut self.buffer, deadline)?;
        }
        Ok(())
    }
    pub fn bytes(&mut self, link: &Link, length: usize, deadline: Instant) -> io::Result<Vec<u8>> {
        if length > MAX_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, MALFORMED));
        }
        let mut bytes = Vec::with_capacity(length.min(PIECE));
        while bytes.len() < length {
            self.wait(link, deadline)?;
            let taken = (self.end - self.start).min(length - bytes.len());
            bytes.extend(&self.buffer[self.start..self.start + taken]);
            self.start += taken;
        }
        Ok(bytes)
    }
    pub fn message(&mut self, link: &Link, deadline: Instant) -> io::Result<Message> {
        let header = self.bytes(link, HEADER, deadline)?;
        let field = |at: usize| u32::from_be_bytes(header[at..at + 4].try_into().expect("four bytes"));
        Ok(Message { kind: field(0), body: self.bytes(link, field(4) as usize, deadline)? })
    }
}
