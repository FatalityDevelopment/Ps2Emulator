//! The TLS server the PS2's DNAS client talks to: TLS 1.0 with
//! `TLS_RSA_WITH_3DES_EDE_CBC_SHA`, after an SSLv2-format ClientHello.
//!
//! Modern TLS libraries refuse TLS 1.0 and 3DES, so this is a small
//! implementation of exactly that: RSA key exchange, the TLS 1.0 PRF,
//! HMAC-SHA1 records with implicit CBC IVs, no extensions, no resumption.
//! The retail client (an SSLv23-method OpenSSL) hashes the SSLv2 hello's
//! bytes into the Finished transcript, not a converted TLS hello, so that
//! is what the transcript gets.
//!
//! TLS 1.0 and 3DES are obsolete: this server is only for consoles on a
//! private network or inside the emulator.

use std::{fs, path::Path};

use md5::Md5;
use num_bigint::BigUint;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::crypto::{des_decrypt, des_encrypt, fill_random, random, same};

/// `TLS_RSA_WITH_3DES_EDE_CBC_SHA`.
pub(crate) const SUITE_3DES_SHA: u16 = 0x000A;
const VERSION: [u8; 2] = [3, 1];
const CHANGE_CIPHER_SPEC: u8 = 20;
const ALERT: u8 = 21;
const HANDSHAKE: u8 = 22;
const APPLICATION_DATA: u8 = 23;
const CLIENT_HELLO: u8 = 1;
const SERVER_HELLO: u8 = 2;
const CERTIFICATE: u8 = 11;
const SERVER_HELLO_DONE: u8 = 14;
const CLIENT_KEY_EXCHANGE: u8 = 16;
const FINISHED: u8 = 20;
const ALERT_HANDSHAKE_FAILURE: u8 = 40;
const MAX_RECORD: usize = 16384 + 2048;

/// A TLS failure.
#[derive(Debug)]
pub(crate) enum TlsError {
    /// The peer closed or the socket failed.
    Io(std::io::Error),
    /// The peer sent something this server does not accept.
    Protocol(String),
    /// The peer sent an alert (level, description).
    Alert(u8, u8),
}

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Protocol(text) => f.write_str(text),
            Self::Alert(_, 42..=46 | 48) => {
                f.write_str("the console rejected the certificate (check the CA and region)")
            }
            Self::Alert(level, description) => {
                write!(f, "the console sent alert {description} (level {level})")
            }
        }
    }
}

impl From<std::io::Error> for TlsError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

fn protocol(text: impl Into<String>) -> TlsError {
    TlsError::Protocol(text.into())
}

/// The gateway's certificate chain and RSA private key.
#[derive(Debug, Clone)]
pub(crate) struct Identity {
    /// DER certificates, the leaf first, then its issuer.
    pub(crate) chain: Vec<Vec<u8>>,
    key: RsaKey,
}

#[derive(Debug, Clone)]
struct RsaKey {
    n: BigUint,
    d: BigUint,
    size: usize,
}

impl Identity {
    /// Loads a PEM certificate and its PEM RSA key (PKCS#1 or PKCS#8),
    /// and the issuer's PEM certificate if there is one.
    pub(crate) fn load(cert: &Path, key: &Path, ca: Option<&Path>) -> Result<Self, String> {
        let read = |path: &Path| {
            fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
        };
        let mut chain = vec![
            pem(&read(cert)?, "CERTIFICATE")
                .ok_or_else(|| format!("{} holds no certificate", cert.display()))?,
        ];
        if let Some(ca) = ca {
            chain.push(
                pem(&read(ca)?, "CERTIFICATE")
                    .ok_or_else(|| format!("{} holds no certificate", ca.display()))?,
            );
        }
        let text = read(key)?;
        let der = pem(&text, "RSA PRIVATE KEY")
            .or_else(|| pem(&text, "PRIVATE KEY").and_then(|pkcs8| pkcs8_inner(&pkcs8)))
            .ok_or_else(|| format!("{} holds no unencrypted RSA private key", key.display()))?;
        let key = rsa_private_key(&der)
            .ok_or_else(|| format!("{} is not an RSA private key", key.display()))?;
        Ok(Self { chain, key })
    }

    fn decrypt_premaster(&self, cipher: &[u8]) -> Option<[u8; 48]> {
        if cipher.len() != self.key.size {
            return None;
        }
        let m = BigUint::from_bytes_be(cipher).modpow(&self.key.d, &self.key.n);
        let bytes = m.to_bytes_be();
        let mut block = vec![0u8; self.key.size.saturating_sub(bytes.len())];
        block.extend_from_slice(&bytes);
        // PKCS #1 v1.5 type 2: 00 02 <nonzero padding> 00 <message>.
        if block.len() < 11 || block[0] != 0 || block[1] != 2 {
            return None;
        }
        let separator = block[2..].iter().position(|&b| b == 0)? + 2;
        block[separator + 1..].try_into().ok()
    }
}

/// The DER bytes of the first `label` block in PEM `text`.
fn pem(text: &str, label: &str) -> Option<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = text.find(&begin)? + begin.len();
    let stop = start + text[start..].find(&end)?;
    base64(&text[start..stop])
}

fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in text.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = acc << 6 | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// A DER element: its tag, and its contents and what follows.
fn der(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (length, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let length = rest[..count].iter().fold(0usize, |n, &b| n << 8 | usize::from(b));
        (length, &rest[count..])
    };
    (rest.len() >= length).then(|| (tag, &rest[..length], &rest[length..]))
}

fn rsa_private_key(der_bytes: &[u8]) -> Option<RsaKey> {
    let (0x30, mut fields, _) = der(der_bytes)? else { return None };
    let mut integers = Vec::new();
    while !fields.is_empty() && integers.len() < 4 {
        let (tag, value, rest) = der(fields)?;
        if tag != 0x02 {
            return None;
        }
        integers.push(BigUint::from_bytes_be(value));
        fields = rest;
    }
    let [_version, n, _e, d] = <[BigUint; 4]>::try_from(integers).ok()?;
    let size = n.bits().div_ceil(8) as usize;
    Some(RsaKey { n, d, size })
}

/// The PKCS #1 key inside a PKCS #8 `PrivateKeyInfo`.
fn pkcs8_inner(der_bytes: &[u8]) -> Option<Vec<u8>> {
    let (0x30, fields, _) = der(der_bytes)? else { return None };
    let (_, _version, rest) = der(fields)?;
    let (_, _algorithm, rest) = der(rest)?;
    let (0x04, key, _) = der(rest)? else { return None };
    Some(key.to_vec())
}

fn hmac<D: Digest>(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = D::digest(key);
        block[..digest.len()].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = D::new();
    inner.update(block.map(|b| b ^ 0x36));
    for part in parts {
        inner.update(part);
    }
    let mut outer = D::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().to_vec()
}

fn p_hash<D: Digest>(secret: &[u8], seed: &[u8], length: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(length + 20);
    let mut a = hmac::<D>(secret, &[seed]);
    while out.len() < length {
        out.extend(hmac::<D>(secret, &[&a, seed]));
        a = hmac::<D>(secret, &[&a]);
    }
    out.truncate(length);
    out
}

/// The TLS 1.0 PRF: P_MD5 over the secret's first half XOR P_SHA1 over its
/// second half.
pub(crate) fn prf(secret: &[u8], label: &[u8], seed: &[u8], length: usize) -> Vec<u8> {
    let half = secret.len().div_ceil(2);
    let mut labelled = label.to_vec();
    labelled.extend_from_slice(seed);
    let md5 = p_hash::<Md5>(&secret[..half], &labelled, length);
    let sha = p_hash::<Sha1>(&secret[secret.len() - half..], &labelled, length);
    md5.iter().zip(sha).map(|(a, b)| a ^ b).collect()
}

/// One direction's record protection.
struct Cipher {
    mac_key: [u8; 20],
    key: [u8; 24],
    iv: [u8; 8],
    sequence: u64,
}

impl Cipher {
    fn mac(&self, kind: u8, content: &[u8]) -> Vec<u8> {
        let mut header = [0u8; 13];
        header[..8].copy_from_slice(&self.sequence.to_be_bytes());
        header[8] = kind;
        header[9..11].copy_from_slice(&VERSION);
        header[11..13].copy_from_slice(&(content.len() as u16).to_be_bytes());
        hmac::<Sha1>(&self.mac_key, &[&header, content])
    }

    fn seal(&mut self, kind: u8, content: &[u8]) -> Vec<u8> {
        let mut plain = content.to_vec();
        plain.extend(self.mac(kind, content));
        let padding = 7 - plain.len() % 8;
        plain.extend(std::iter::repeat_n(padding as u8, padding + 1));
        let sealed = des_encrypt(&plain, &self.key, Some(&self.iv));
        self.iv.copy_from_slice(&sealed[sealed.len() - 8..]);
        self.sequence += 1;
        sealed
    }

    fn open(&mut self, kind: u8, sealed: &[u8]) -> Result<Vec<u8>, TlsError> {
        if sealed.is_empty() || sealed.len() % 8 != 0 {
            return Err(protocol("an encrypted record is not whole 3DES blocks"));
        }
        let mut plain = des_decrypt(sealed, &self.key, Some(&self.iv));
        self.iv.copy_from_slice(&sealed[sealed.len() - 8..]);
        let padding = usize::from(*plain.last().expect("not empty"));
        if padding + 1 + 20 > plain.len()
            || plain[plain.len() - padding - 1..].iter().any(|&b| usize::from(b) != padding)
        {
            return Err(protocol("bad record padding"));
        }
        plain.truncate(plain.len() - padding - 1);
        let mac = plain.split_off(plain.len() - 20);
        if !same(&mac, &self.mac(kind, &plain)) {
            return Err(protocol("bad record MAC"));
        }
        self.sequence += 1;
        Ok(plain)
    }
}

/// An established TLS connection.
pub(crate) struct TlsStream<S> {
    socket: S,
    read: Option<Cipher>,
    write: Option<Cipher>,
    /// Decrypted application data not yet read.
    pending: Vec<u8>,
}

/// What the console offered in its hello.
#[derive(Debug, Clone)]
pub(crate) struct Hello {
    /// Whether it came in SSLv2 format.
    pub(crate) ssl2: bool,
    /// The cipher suites offered.
    pub(crate) suites: Vec<u16>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream<S> {
    async fn read_record(&mut self) -> Result<(u8, Vec<u8>), TlsError> {
        let mut header = [0u8; 5];
        self.socket.read_exact(&mut header).await?;
        let length = usize::from(u16::from_be_bytes([header[3], header[4]]));
        if length > MAX_RECORD {
            return Err(protocol("record too long"));
        }
        let mut body = vec![0u8; length];
        self.socket.read_exact(&mut body).await?;
        let kind = header[0];
        let body = match self.read.as_mut() {
            Some(cipher) => cipher.open(kind, &body)?,
            None => body,
        };
        if kind == ALERT && body.len() >= 2 {
            return Err(TlsError::Alert(body[0], body[1]));
        }
        Ok((kind, body))
    }

    async fn write_record(&mut self, kind: u8, content: &[u8]) -> Result<(), TlsError> {
        for chunk in content.chunks(16384) {
            let body = match self.write.as_mut() {
                Some(cipher) => cipher.seal(kind, chunk),
                None => chunk.to_vec(),
            };
            let mut record = vec![kind, VERSION[0], VERSION[1]];
            record.extend_from_slice(&(body.len() as u16).to_be_bytes());
            record.extend(body);
            self.socket.write_all(&record).await?;
        }
        Ok(())
    }

    /// The next whole handshake message (type, then body) from records.
    async fn read_handshake(&mut self, buffer: &mut Vec<u8>) -> Result<Vec<u8>, TlsError> {
        loop {
            if buffer.len() >= 4 {
                let length = usize::from(buffer[1]) << 16
                    | usize::from(buffer[2]) << 8
                    | usize::from(buffer[3]);
                if buffer.len() >= 4 + length {
                    let rest = buffer.split_off(4 + length);
                    return Ok(std::mem::replace(buffer, rest));
                }
            }
            let (kind, body) = self.read_record().await?;
            if kind != HANDSHAKE {
                return Err(protocol(format!("expected a handshake record, got type {kind}")));
            }
            buffer.extend(body);
        }
    }

    /// Reads application data into `out`; 0 at the end of the stream.
    pub(crate) async fn read(&mut self, out: &mut [u8]) -> Result<usize, TlsError> {
        while self.pending.is_empty() {
            match self.read_record().await {
                Ok((APPLICATION_DATA, body)) => self.pending = body,
                Ok(_) => {}
                Err(TlsError::Alert(_, 0)) => return Ok(0), // close_notify
                Err(TlsError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(0);
                }
                Err(error) => return Err(error),
            }
        }
        let n = out.len().min(self.pending.len());
        out[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }

    /// Writes application data.
    pub(crate) async fn write_all(&mut self, data: &[u8]) -> Result<(), TlsError> {
        self.write_record(APPLICATION_DATA, data).await?;
        self.socket.flush().await?;
        Ok(())
    }

    /// Sends close_notify.
    pub(crate) async fn close(&mut self) {
        let _ = self.write_record(ALERT, &[1, 0]).await;
        let _ = self.socket.flush().await;
    }
}

/// Reads the ClientHello: its client random, the suites and the bytes
/// the Finished transcript starts with.
async fn client_hello<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut TlsStream<S>,
) -> Result<([u8; 32], Hello, Vec<u8>), TlsError> {
    let mut first = [0u8; 2];
    stream.socket.read_exact(&mut first).await?;
    if first[0] & 0x80 != 0 {
        // SSLv2 record: a two-byte header, then CLIENT-HELLO.
        let length = usize::from(first[0] & 0x7f) << 8 | usize::from(first[1]);
        if !(9..=16384).contains(&length) {
            return Err(protocol(format!("bad SSLv2 hello length {length}")));
        }
        let mut payload = vec![0u8; length];
        stream.socket.read_exact(&mut payload).await?;
        if payload[0] != CLIENT_HELLO {
            return Err(protocol("the SSLv2 record is not a CLIENT-HELLO"));
        }
        let field = |at: usize| usize::from(u16::from_be_bytes([payload[at], payload[at + 1]]));
        let (specs, session, challenge) = (field(3), field(5), field(7));
        if specs % 3 != 0 || 9 + specs + session + challenge != length {
            return Err(protocol("bad SSLv2 hello field lengths"));
        }
        if !(16..=32).contains(&challenge) {
            return Err(protocol("the SSLv2 challenge is not 16 to 32 bytes"));
        }
        let suites = payload[9..9 + specs]
            .chunks_exact(3)
            .filter(|spec| spec[0] == 0)
            .map(|spec| u16::from_be_bytes([spec[1], spec[2]]))
            .collect();
        let mut client_random = [0u8; 32];
        client_random[32 - challenge..].copy_from_slice(&payload[9 + specs + session..]);
        return Ok((client_random, Hello { ssl2: true, suites }, payload));
    }
    // A TLS record: put back the two bytes read.
    let mut rest = [0u8; 3];
    stream.socket.read_exact(&mut rest).await?;
    if first[0] != HANDSHAKE {
        return Err(protocol(format!("expected a ClientHello, got record type {}", first[0])));
    }
    let length = usize::from(u16::from_be_bytes([rest[1], rest[2]]));
    let mut buffer = vec![0u8; length];
    stream.socket.read_exact(&mut buffer).await?;
    let hello = stream.read_handshake(&mut buffer).await?;
    if hello[0] != CLIENT_HELLO || hello.len() < 4 + 2 + 32 + 1 {
        return Err(protocol("the first handshake message is not a ClientHello"));
    }
    let body = &hello[4..];
    let client_random: [u8; 32] = body[2..34].try_into().expect("32 bytes");
    let mut at = 34;
    at += 1 + usize::from(*body.get(at).ok_or_else(|| protocol("short ClientHello"))?);
    let count = body
        .get(at..at + 2)
        .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])))
        .ok_or_else(|| protocol("short ClientHello"))?;
    let suites = body
        .get(at + 2..at + 2 + count)
        .ok_or_else(|| protocol("short ClientHello"))?
        .chunks_exact(2)
        .map(|s| u16::from_be_bytes([s[0], s[1]]))
        .collect();
    Ok((client_random, Hello { ssl2: false, suites }, hello))
}

fn handshake_message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut message = vec![kind];
    message.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
    message.extend_from_slice(body);
    message
}

/// MD5 and SHA-1 of the transcript, as the TLS 1.0 Finished uses them.
fn transcript_hash(transcript: &[u8]) -> Vec<u8> {
    let mut hash = Md5::digest(transcript).to_vec();
    hash.extend(Sha1::digest(transcript));
    hash
}

/// Runs the server side of the handshake on `socket`.
pub(crate) async fn accept<S: AsyncRead + AsyncWrite + Unpin>(
    socket: S,
    identity: &Identity,
) -> Result<(TlsStream<S>, Hello), TlsError> {
    let mut stream = TlsStream { socket, read: None, write: None, pending: Vec::new() };
    let (client_random, hello, mut transcript) = client_hello(&mut stream).await?;
    if !hello.suites.contains(&SUITE_3DES_SHA) {
        let _ = stream.write_record(ALERT, &[2, ALERT_HANDSHAKE_FAILURE]).await;
        return Err(protocol(format!(
            "the console does not offer TLS_RSA_WITH_3DES_EDE_CBC_SHA (offered {:04X?})",
            hello.suites
        )));
    }

    let mut server_random: [u8; 32] = random();
    let now = crate::log::now_ms() / 1000;
    server_random[..4].copy_from_slice(&(now as u32).to_be_bytes());
    let mut body = VERSION.to_vec();
    body.extend_from_slice(&server_random);
    body.push(0); // no session ID: no resumption
    body.extend_from_slice(&SUITE_3DES_SHA.to_be_bytes());
    body.push(0); // no compression; no extensions
    let mut flight = handshake_message(SERVER_HELLO, &body);
    let total: usize = identity.chain.iter().map(|c| 3 + c.len()).sum();
    let mut certificates = (total as u32).to_be_bytes()[1..].to_vec();
    for certificate in &identity.chain {
        certificates.extend_from_slice(&(certificate.len() as u32).to_be_bytes()[1..]);
        certificates.extend_from_slice(certificate);
    }
    flight.extend(handshake_message(CERTIFICATE, &certificates));
    flight.extend(handshake_message(SERVER_HELLO_DONE, &[]));
    transcript.extend_from_slice(&flight);
    stream.write_record(HANDSHAKE, &flight).await?;
    stream.socket.flush().await?;

    let mut buffer = Vec::new();
    let exchange = stream.read_handshake(&mut buffer).await?;
    if exchange[0] != CLIENT_KEY_EXCHANGE {
        return Err(protocol(format!("expected ClientKeyExchange, got message {}", exchange[0])));
    }
    transcript.extend_from_slice(&exchange);
    let encrypted = &exchange[4..];
    // TLS 1.0 prefixes the encrypted premaster with its length; SSLv3 did not.
    let encrypted = match encrypted {
        [high, low, rest @ ..] if usize::from(u16::from_be_bytes([*high, *low])) == rest.len() => {
            rest
        }
        whole => whole,
    };
    // A premaster that does not decrypt becomes a random one, so the
    // failure shows at Finished and not earlier (Bleichenbacher).
    let premaster = identity.decrypt_premaster(encrypted).unwrap_or_else(|| {
        let mut fake = [0u8; 48];
        fill_random(&mut fake);
        fake
    });
    let mut seed = client_random.to_vec();
    seed.extend_from_slice(&server_random);
    let master = prf(&premaster, b"master secret", &seed, 48);
    let mut seed = server_random.to_vec();
    seed.extend_from_slice(&client_random);
    let block = prf(&master, b"key expansion", &seed, 2 * (20 + 24 + 8));
    let cipher = |mac: usize, key: usize, iv: usize| Cipher {
        mac_key: block[mac..mac + 20].try_into().expect("20 bytes"),
        key: block[key..key + 24].try_into().expect("24 bytes"),
        iv: block[iv..iv + 8].try_into().expect("8 bytes"),
        sequence: 0,
    };
    let (client, server) = (cipher(0, 40, 88), cipher(20, 64, 96));

    let (kind, body) = stream.read_record().await?;
    if kind != CHANGE_CIPHER_SPEC || body != [1] {
        return Err(protocol("expected the console's ChangeCipherSpec"));
    }
    stream.read = Some(client);
    let finished = stream.read_handshake(&mut buffer).await?;
    let expected = prf(&master, b"client finished", &transcript_hash(&transcript), 12);
    if finished[0] != FINISHED || !same(&finished[4..], &expected) {
        let _ = stream.write_record(ALERT, &[2, 51]).await; // decrypt_error
        return Err(protocol(
            "the console's Finished does not match (wrong key, or a transcript mismatch)",
        ));
    }
    transcript.extend_from_slice(&finished);

    stream.write_record(CHANGE_CIPHER_SPEC, &[1]).await?;
    stream.write = Some(server);
    let verify = prf(&master, b"server finished", &transcript_hash(&transcript), 12);
    stream.write_record(HANDSHAKE, &handshake_message(FINISHED, &verify)).await?;
    stream.socket.flush().await?;
    Ok((stream, hello))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prf_matches_a_known_tls10_vector() {
        // From the TLS 1.0 PRF test vectors (secret 48 x 0xAB, seed 64 x 0xCD).
        let out = prf(&[0xAB; 48], b"PRF Testvector", &[0xCD; 64], 104);
        assert_eq!(crate::crypto::hex(&out[..16]), "D3D4D1E349B5D515044666D51DE32BAB");
    }

    #[test]
    fn hmac_sha1_matches_rfc2202() {
        let mac = hmac::<Sha1>(b"Jefe", &[b"what do ya want ", b"for nothing?"]);
        assert_eq!(crate::crypto::hex(&mac), "EFFCDF6AE5EB2FA2D27416D5F184DF9C259A7C79");
    }

    #[test]
    fn records_round_trip() {
        let make = || Cipher { mac_key: [1; 20], key: [2; 24], iv: [3; 8], sequence: 0 };
        let (mut seal, mut open) = (make(), make());
        for message in [&b"GET / HTTP/1.0\r\n\r\n"[..], b"", &[0u8; 300]] {
            let sealed = seal.seal(APPLICATION_DATA, message);
            assert_eq!(open.open(APPLICATION_DATA, &sealed).unwrap(), message);
        }
        let mut sealed = seal.seal(APPLICATION_DATA, b"tamper");
        sealed[0] ^= 1;
        assert!(open.open(APPLICATION_DATA, &sealed).is_err());
    }

    #[test]
    fn base64_and_der_read_a_key_header() {
        assert_eq!(base64("TWFu").unwrap(), b"Man");
        assert_eq!(base64("TWE=").unwrap(), b"Ma");
        let (tag, value, rest) = der(&[0x30, 0x03, 0x02, 0x01, 0x05, 0xff]).unwrap();
        assert_eq!((tag, value, rest), (0x30, &[0x02, 0x01, 0x05][..], &[0xff][..]));
    }
}
