//! TLS as the first thing on the connection, with the certificate checked unless the caller
//! explicitly turned that off.

use super::link::read_socket;
use crate::settings::Tls;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Instant;

pub(super) struct Encryption {
    connection: ClientConnection,
    /// Received but not yet given to `connection`, which holds a limited amount.
    pending: Vec<u8>,
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

impl Encryption {
    pub fn open(socket: &TcpStream, host: &str, tls: &Tls, deadline: Instant) -> io::Result<Self> {
        // Deprecated only because it has no post-quantum key exchange. The replacement needs a C
        // toolchain with CMake on several platforms.
        #[allow(deprecated)]
        let provider = Arc::new(ring::default_provider());
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(invalid)?;
        let config = match tls {
            Tls::Off => return Err(invalid("TLS is off")),
            Tls::Unverified => builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
                .with_no_client_auth(),
            Tls::Verified => {
                let mut roots = RootCertStore::empty();
                // Single unreadable entries of the system do not matter if others can be used.
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
                builder.with_root_certificates(roots).with_no_client_auth()
            }
            Tls::Authority(pem) => {
                let mut roots = RootCertStore::empty();
                for certificate in CertificateDer::pem_slice_iter(pem) {
                    roots
                        .add(certificate.map_err(|_| invalid("the CA certificate is not valid PEM"))?)
                        .map_err(invalid)?;
                }
                if roots.is_empty() {
                    return Err(invalid("the CA file contains no certificate"));
                }
                builder.with_root_certificates(roots).with_no_client_auth()
            }
        };
        let name = ServerName::try_from(host.to_owned()).map_err(invalid)?;
        let mut connection = ClientConnection::new(Arc::new(config), name).map_err(invalid)?;
        connection.set_buffer_limit(None);
        let mut encryption = Self { connection, pending: Vec::new() };
        while encryption.connection.is_handshaking() {
            encryption.flush(socket)?;
            if !encryption.connection.is_handshaking() {
                break;
            }
            let mut received = [0; 16 * 1024];
            let length = read_socket(socket, &mut received, deadline)?;
            encryption.receive(socket, &received[..length])?;
        }
        encryption.flush(socket)?;
        Ok(encryption)
    }
    fn flush(&mut self, mut socket: &TcpStream) -> io::Result<()> {
        while self.connection.wants_write() {
            self.connection.write_tls(&mut socket)?;
        }
        Ok(())
    }
    pub fn write(&mut self, socket: &TcpStream, bytes: &[u8]) -> io::Result<()> {
        self.connection.writer().write_all(bytes)?;
        self.flush(socket)
    }
    pub fn receive(&mut self, socket: &TcpStream, bytes: &[u8]) -> io::Result<()> {
        self.pending.extend(bytes);
        self.advance()?;
        self.flush(socket)
    }
    fn advance(&mut self) -> io::Result<()> {
        while !self.pending.is_empty() {
            let mut rest = self.pending.as_slice();
            let taken = match self.connection.read_tls(&mut rest) {
                Ok(taken) => taken,
                // Full: the rest follows when the decrypted bytes have been read.
                Err(error) if error.kind() == io::ErrorKind::Other => return Ok(()),
                Err(error) => return Err(error),
            };
            self.pending.drain(..taken);
            self.connection.process_new_packets().map_err(invalid)?;
        }
        Ok(())
    }
    /// Decrypted bytes, or `None` if more must be received first.
    pub fn read(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        loop {
            match self.connection.reader().read(buffer) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(length) => return Ok(Some(length)),
                Err(error) if error.kind() != io::ErrorKind::WouldBlock => return Err(error),
                Err(_) if self.pending.is_empty() => return Ok(None),
                Err(_) => {
                    let before = self.pending.len();
                    self.advance()?;
                    if self.pending.len() == before {
                        return Err(invalid("the TLS connection makes no progress"));
                    }
                }
            }
        }
    }
}

/// Accepts any certificate, but still checks that the server has its private key.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, certificate, signature, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, certificate, signature, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
