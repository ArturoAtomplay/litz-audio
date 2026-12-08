//! A client for the phone's own adbd over wireless debugging: pairing with the
//! code Android shows, then running a command as the shell user, which the app
//! needs to start its capture helper.
mod key;
mod spake2;

use crate::failure::Failure;
use key::Key;
use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, Salt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use spake2::{Role, Spake2};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// What wireless debugging lists this phone's key as.
const NAME: &str = "Litz";
const TIMEOUT: Duration = Duration::from_secs(10);

/// Pairs this phone's `key`, a PKCS#8 RSA key, with the pairing service at
/// `address` using the six-digit `code` wireless debugging shows.
#[uniffi::export]
pub fn debugging_pair(address: SocketAddr, code: String, key: Vec<u8>) -> Result<(), Failure> {
    let key = Key::new(key, NAME).ok_or_else(|| internal("the debugging key is unusable"))?;
    let mut stream = secure(connect(address)?, &key, address)?;
    let mut exported = [0; 64];
    // adbd passes the label's terminating NUL as part of it.
    stream
        .conn
        .export_keying_material(&mut exported, b"adb-label\0", None)
        .map_err(|error| internal(&error.to_string()))?;
    let password = [code.as_bytes(), &exported].concat();
    let spake = Spake2::new(
        Role::Alice,
        b"adb pair client\0",
        b"adb pair server\0",
        &password,
    );
    write_pairing(&mut stream, SPAKE2_MESSAGE, &spake.message()).map_err(unreachable)?;
    let theirs = read_pairing(&mut stream, SPAKE2_MESSAGE).map_err(unreachable)?;
    let shared = theirs
        .try_into()
        .ok()
        .and_then(|theirs| spake.finish(&theirs))
        .ok_or(Failure::UnexpectedReply)?;
    let cipher = PairingCipher::new(&shared);

    let mut info = vec![0; PEER_INFO_SIZE];
    info[0] = PEER_RSA_PUBLIC_KEY;
    info[1..=key.public.len()].copy_from_slice(key.public.as_bytes());
    write_pairing(&mut stream, PEER_INFO, &cipher.seal(info)).map_err(unreachable)?;
    // With a wrong code adbd cannot read this phone's info and hangs up; its own
    // info would not decrypt either.
    let reply = read_pairing(&mut stream, PEER_INFO).map_err(|_| Failure::DebuggingCodeRejected)?;
    let device = cipher.open(reply).ok_or(Failure::DebuggingCodeRejected)?;
    if device.len() != PEER_INFO_SIZE || device[0] != PEER_DEVICE_GUID {
        return Err(Failure::UnexpectedReply);
    }
    Ok(())
}

/// Runs `command` as the shell user through wireless debugging at `address`,
/// with the paired `key`, and returns what it printed.
#[uniffi::export]
pub fn debugging_run(
    address: SocketAddr,
    key: Vec<u8>,
    command: String,
) -> Result<String, Failure> {
    let key = Key::new(key, NAME).ok_or_else(|| internal("the debugging key is unusable"))?;
    let mut socket = connect(address)?;
    let banner = b"host::features=";
    send(&mut socket, CONNECT, VERSION, MAX_PAYLOAD, banner).map_err(unreachable)?;
    let offer = receive(&mut socket).map_err(unreachable)?;
    if offer.command != START_TLS {
        return Err(Failure::UnexpectedReply);
    }
    send(&mut socket, START_TLS, TLS_VERSION, 0, &[]).map_err(unreachable)?;
    let mut stream = secure(socket, &key, address)?;
    // adbd checks the certificate after the handshake and closes when it does
    // not know the key, so its answer is the first sign of pairing.
    let device = receive(&mut stream).map_err(|_| Failure::DebuggingNotPaired)?;
    if device.command != CONNECT {
        return Err(Failure::UnexpectedReply);
    }
    let local = 1;
    let service = format!("exec:{command}\0");
    send(&mut stream, OPEN, local, 0, service.as_bytes()).map_err(unreachable)?;
    let mut output = Vec::new();
    loop {
        let packet = receive(&mut stream).map_err(unreachable)?;
        match packet.command {
            OKAY => (),
            WRITE => {
                if output.len() + packet.data.len() > MAX_OUTPUT {
                    return Err(Failure::UnexpectedReply);
                }
                output.extend(packet.data);
                send(&mut stream, OKAY, local, packet.arg0, &[]).map_err(unreachable)?;
            }
            CLOSE => break,
            _ => return Err(Failure::UnexpectedReply),
        }
    }
    let _ = send(&mut stream, CLOSE, local, 0, &[]);
    Ok(String::from_utf8_lossy(&output).into_owned())
}

fn connect(address: SocketAddr) -> Result<TcpStream, Failure> {
    let socket = TcpStream::connect_timeout(&address, TIMEOUT).map_err(unreachable)?;
    socket
        .set_read_timeout(Some(TIMEOUT))
        .map_err(unreachable)?;
    socket
        .set_write_timeout(Some(TIMEOUT))
        .map_err(unreachable)?;
    Ok(socket)
}

/// TLS 1.3 presenting `key`, as adbd requires for both pairing and commands.
fn secure(
    socket: TcpStream,
    key: &Key,
    address: SocketAddr,
) -> Result<StreamOwned<ClientConnection, TcpStream>, Failure> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| internal(&error.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Adbd(provider)))
        .with_client_auth_cert(
            vec![CertificateDer::from(key.certificate.clone())],
            PrivateKeyDer::Pkcs8(key.pkcs8.clone().into()),
        )
        .map_err(|error| internal(&error.to_string()))?;
    let connection = ClientConnection::new(Arc::new(config), ServerName::from(address.ip()))
        .map_err(|error| internal(&error.to_string()))?;
    let mut stream = StreamOwned::new(connection, socket);
    while stream.conn.is_handshaking() {
        stream
            .conn
            .complete_io(&mut stream.sock)
            .map_err(unreachable)?;
    }
    Ok(stream)
}

/// adbd's certificate is self-signed and nothing can pin it. Pairing proves
/// the peer through SPAKE2 bound to this TLS session, and the app only reaches
/// adbd at this phone's own address.
#[derive(Debug)]
struct Adbd(Arc<CryptoProvider>);

impl ServerCertVerifier for Adbd {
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
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(
            rustls::PeerIncompatible::Tls12NotOffered,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, certificate, signature, self.algorithms())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms().supported_schemes()
    }
}

impl Adbd {
    fn algorithms(&self) -> &WebPkiSupportedAlgorithms {
        &self.0.signature_verification_algorithms
    }
}

// Pairing packets: a version, a type and a big-endian payload length.
const PAIRING_VERSION: u8 = 1;
const SPAKE2_MESSAGE: u8 = 0;
const PEER_INFO: u8 = 1;
const PEER_INFO_SIZE: usize = 8192;
const PEER_RSA_PUBLIC_KEY: u8 = 0;
const PEER_DEVICE_GUID: u8 = 1;

fn write_pairing(stream: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    let length = u32::try_from(payload.len()).map_err(io::Error::other)?;
    let mut packet = vec![PAIRING_VERSION, kind];
    packet.extend(length.to_be_bytes());
    packet.extend(payload);
    stream.write_all(&packet)?;
    stream.flush()
}

fn read_pairing(stream: &mut impl Read, kind: u8) -> io::Result<Vec<u8>> {
    let mut header = [0; 6];
    stream.read_exact(&mut header)?;
    let length = u32::from_be_bytes(header[2..].try_into().expect("four bytes")) as usize;
    if header[0] != PAIRING_VERSION
        || header[1] != kind
        || !(1..=2 * PEER_INFO_SIZE).contains(&length)
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "pairing packet"));
    }
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload)?;
    Ok(payload)
}

/// AES-128-GCM keyed from the SPAKE2 key, with each direction counting its
/// own messages as the nonce.
struct PairingCipher(LessSafeKey);

impl PairingCipher {
    fn new(shared: &[u8; 64]) -> Self {
        let secret = Salt::new(HKDF_SHA256, &[]).extract(shared);
        let key = secret
            .expand(&[b"adb pairing_auth aes-128-gcm key"], &AES_128_GCM)
            .expect("16 bytes fit HKDF-SHA256");
        Self(LessSafeKey::new(UnboundKey::from(key)))
    }

    /// The first message each way carries sequence number zero, the only one
    /// pairing sends.
    fn nonce() -> Nonce {
        Nonce::assume_unique_for_key([0; 12])
    }

    fn seal(&self, mut data: Vec<u8>) -> Vec<u8> {
        self.0
            .seal_in_place_append_tag(Self::nonce(), Aad::empty(), &mut data)
            .expect("one message fits AES-GCM");
        data
    }

    fn open(&self, mut data: Vec<u8>) -> Option<Vec<u8>> {
        let length = self
            .0
            .open_in_place(Self::nonce(), Aad::empty(), &mut data)
            .ok()?
            .len();
        data.truncate(length);
        Some(data)
    }
}

// adb transport messages: six little-endian words, the last the command's
// complement, then the payload.
const CONNECT: u32 = u32::from_le_bytes(*b"CNXN");
const START_TLS: u32 = u32::from_le_bytes(*b"STLS");
const OPEN: u32 = u32::from_le_bytes(*b"OPEN");
const OKAY: u32 = u32::from_le_bytes(*b"OKAY");
const WRITE: u32 = u32::from_le_bytes(*b"WRTE");
const CLOSE: u32 = u32::from_le_bytes(*b"CLSE");
const VERSION: u32 = 0x0100_0001;
const TLS_VERSION: u32 = 0x0100_0000;
const MAX_PAYLOAD: u32 = 256 * 1024;
const MAX_OUTPUT: usize = 64 * 1024;

struct Packet {
    command: u32,
    arg0: u32,
    data: Vec<u8>,
}

fn send(
    stream: &mut impl Write,
    command: u32,
    arg0: u32,
    arg1: u32,
    data: &[u8],
) -> io::Result<()> {
    let length = u32::try_from(data.len()).map_err(io::Error::other)?;
    let check = data.iter().map(|&byte| u32::from(byte)).sum::<u32>();
    let mut packet = Vec::with_capacity(24 + data.len());
    for word in [command, arg0, arg1, length, check, !command] {
        packet.extend(word.to_le_bytes());
    }
    packet.extend(data);
    stream.write_all(&packet)?;
    stream.flush()
}

fn receive(stream: &mut impl Read) -> io::Result<Packet> {
    let mut header = [0; 24];
    stream.read_exact(&mut header)?;
    let word =
        |i: usize| u32::from_le_bytes(header[i * 4..i * 4 + 4].try_into().expect("four bytes"));
    let (command, length) = (word(0), word(3));
    if word(5) != !command || length > MAX_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "adb message"));
    }
    let mut data = vec![0; length as usize];
    stream.read_exact(&mut data)?;
    Ok(Packet {
        command,
        arg0: word(1),
        data,
    })
}

fn unreachable(_: io::Error) -> Failure {
    Failure::DebuggingUnreachable
}

fn internal(detail: &str) -> Failure {
    Failure::Internal {
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_messages_round_trip_with_their_check_words() {
        let mut wire = Vec::new();
        send(&mut wire, OPEN, 1, 0, b"exec:id\0").unwrap();
        assert_eq!(&wire[..4], b"OPEN");
        assert_eq!(&wire[20..24], &(!OPEN).to_le_bytes());
        let packet = receive(&mut wire.as_slice()).unwrap();
        assert_eq!((packet.command, packet.arg0), (OPEN, 1));
        assert_eq!(packet.data, b"exec:id\0");
    }

    #[test]
    fn a_message_with_a_wrong_check_word_is_refused() {
        let mut wire = Vec::new();
        send(&mut wire, OKAY, 1, 2, &[]).unwrap();
        wire[20] ^= 1;
        assert!(receive(&mut wire.as_slice()).is_err());
    }

    #[test]
    fn pairing_sealed_info_opens_only_with_the_same_key() {
        let sealed = PairingCipher::new(&[7; 64]).seal(vec![1, 2, 3]);
        assert_eq!(
            PairingCipher::new(&[7; 64]).open(sealed.clone()),
            Some(vec![1, 2, 3])
        );
        assert_eq!(PairingCipher::new(&[8; 64]).open(sealed), None);
    }
}
