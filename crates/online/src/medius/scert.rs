//! SCERT, the transport under Medius: `[type][length:2 LE][payload]`,
//! with the type's top bit set and a 4-byte hash before the payload when
//! the payload is encrypted with the PS2's RC4 variant. The session's RC4
//! key travels after an RSA-512 exchange.

use std::sync::LazyLock;

use num_bigint::BigUint;

use super::types::rt;
use crate::crypto::{fill_random, sha1};

pub(crate) const HEADER: usize = 3;
pub(crate) const HASH: usize = 4;

/// Cipher contexts, kept in the top 3 bits of a hash's last byte.
pub(crate) mod context {
    /// Server traffic under the session key.
    pub(crate) const SERVER_SESSION: u8 = 1;
    /// Client traffic under the session key.
    pub(crate) const CLIENT_SESSION: u8 = 3;
}

/// One SCERT message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Packet {
    /// The message type (without the encrypted bit).
    pub(crate) kind: u8,
    pub(crate) payload: Vec<u8>,
    /// The hash, when the payload is encrypted.
    pub(crate) hash: Option<[u8; HASH]>,
}

impl Packet {
    pub(crate) fn new(kind: u8, payload: Vec<u8>) -> Self {
        Self { kind, payload, hash: None }
    }

    /// The wire bytes.
    pub(crate) fn serialize(&self) -> Vec<u8> {
        let length = (self.payload.len() as u16).to_le_bytes();
        match self.hash {
            // Encrypted but empty: the flag, no hash (as the PS2 sends `8F 00 00`).
            Some(_) if self.payload.is_empty() => vec![self.kind | 0x80, 0, 0],
            Some(hash) => {
                let mut out = vec![self.kind | 0x80, length[0], length[1]];
                out.extend_from_slice(&hash);
                out.extend_from_slice(&self.payload);
                out
            }
            None => {
                let mut out = vec![self.kind, length[0], length[1]];
                out.extend_from_slice(&self.payload);
                out
            }
        }
    }

    /// Reads one message from the front of `buffer`: the message and the
    /// bytes it took, or `None` until all of it has arrived.
    pub(crate) fn read(buffer: &[u8]) -> Option<(Self, usize)> {
        if buffer.len() < HEADER {
            return None;
        }
        let length = usize::from(u16::from_le_bytes([buffer[1], buffer[2]]));
        // An empty encrypted message has no hash (`8F 00 00`).
        let encrypted = buffer[0] & 0x80 != 0 && length > 0;
        let total = HEADER + length + if encrypted { HASH } else { 0 };
        if buffer.len() < total {
            return None;
        }
        let (hash, start) = if encrypted {
            (Some(buffer[HEADER..HEADER + HASH].try_into().expect("4 bytes")), HEADER + HASH)
        } else {
            (None, HEADER)
        };
        let packet = Self { kind: buffer[0] & 0x7f, payload: buffer[start..total].to_vec(), hash };
        Some((packet, total))
    }
}

/// Bytes at the front of a payload that travel in the clear:
/// CLIENT_APP_SINGLE keeps its 2-byte target index outside the cipher, and
/// a newer (v > 108) client's CLIENT_APP_LIST its target mask
/// (`[mask length:1][mask]`).
pub(crate) fn clear_prefix(kind: u8, payload: &[u8], newer: bool) -> usize {
    match kind {
        rt::CLIENT_APP_SINGLE if payload.len() >= 2 => 2,
        rt::CLIENT_APP_LIST if newer => app_list_mask(payload).map_or(0, |mask| 1 + mask.len()),
        _ => 0,
    }
}

/// A newer client's CLIENT_APP_LIST target mask: bit `i` (of byte `i / 8`)
/// is player `i`.
pub(crate) fn app_list_mask(payload: &[u8]) -> Option<&[u8]> {
    let length = usize::from(*payload.first()?);
    (length <= 8 && length < payload.len()).then(|| &payload[1..1 + length])
}

/// The PS2's RC4 variant: a reversed initial table scrambled by the
/// message hash, then keyed; feedback from the plaintext into the state.
/// Each message is ciphered on its own (no state between messages).
pub(crate) mod rc4 {
    use super::*;

    /// The 4-byte hash of `plain`: SHA-1's first 4 bytes, the context in
    /// the top 3 bits of the last.
    pub(crate) fn hash(plain: &[u8], context: u8) -> [u8; HASH] {
        let digest = sha1(plain);
        let mut hash: [u8; HASH] = digest[..HASH].try_into().expect("4 bytes");
        hash[3] = (hash[3] & 0x1f) | ((context & 7) << 5);
        hash
    }

    /// Whether `hash` marks an encrypted payload (zero means plaintext).
    pub(crate) fn hash_valid(hash: &[u8; HASH]) -> bool {
        !(hash[0] == 0 && hash[1] == 0 && hash[2] == 0 && hash[3] & 0x1f == 0)
    }

    fn schedule(key: &[u8; 64], hash: &[u8; HASH]) -> [u8; 256] {
        let mut s: [u8; 256] = std::array::from_fn(|i| 255 - i as u8);
        let (mut li, mut ci, mut hi) = (0usize, 0usize, 0usize);
        loop {
            let v = usize::from(hash[hi]) + li;
            hi = (hi + 1) & 3;
            let temp = s[ci];
            li = (usize::from(temp) + v) & 0xff;
            s[ci] = s[li];
            s[li] = temp;
            ci = (ci + 5) & 0xff;
            if ci == 0 {
                break;
            }
        }
        let (mut li, mut ci, mut ki) = (0usize, 0usize, 0usize);
        loop {
            let k = usize::from(key[ki]) + li;
            ki = (ki + 1) & 0x3f;
            let value = s[ci];
            li = (usize::from(value) + k) & 0xff;
            s[ci] = s[li];
            s[li] = value;
            ci = (ci + 3) & 0xff;
            if ci == 0 {
                break;
            }
        }
        s
    }

    /// Encrypts `plain`: the ciphertext and its hash.
    pub(crate) fn encrypt(key: &[u8; 64], context: u8, plain: &[u8]) -> (Vec<u8>, [u8; HASH]) {
        let hash = hash(plain, context);
        let mut s = schedule(key, &hash);
        let (mut x, mut y) = (0usize, 0usize);
        let cipher = plain
            .iter()
            .map(|&p| {
                x = (x + 5) & 0xff;
                y = (y + usize::from(s[x])) & 0xff;
                s.swap(x, y);
                let c = p ^ s[(usize::from(s[x]) + usize::from(s[y])) & 0xff];
                y = (usize::from(s[usize::from(p)]) + y) & 0xff;
                c
            })
            .collect();
        (cipher, hash)
    }

    /// Decrypts `data` in place (left alone when `hash` marks plaintext).
    pub(crate) fn decrypt(key: &[u8; 64], hash: &[u8; HASH], data: &mut [u8]) {
        if !hash_valid(hash) {
            return;
        }
        let mut s = schedule(key, hash);
        let (mut x, mut y) = (0usize, 0usize);
        for byte in data {
            y = (y + 5) & 0xff;
            let a = s[y];
            x = (usize::from(a) + x) & 0xff;
            s[y] = s[x];
            s[x] = a;
            let plain = *byte ^ s[(usize::from(s[y]) + usize::from(a)) & 0xff];
            *byte = plain;
            x = (usize::from(s[usize::from(plain)]) + x) & 0xff;
        }
    }
}

/// The PS2's RSA-512 (exponent 17), little-endian.
pub(crate) mod rsa {
    use super::*;

    /// The servers' fixed key pair (the modulus is built into the games).
    pub(crate) struct ServerKey {
        pub(crate) n: BigUint,
        d: BigUint,
    }

    pub(crate) static SERVER: LazyLock<ServerKey> = LazyLock::new(|| {
        ServerKey {
        n: BigUint::parse_bytes(
            b"10315955513017997681600210131013411322695824559688299373570246338038100843097466504032586443986679280716603540690692615875074465586629501752500179100369237",
            10,
        )
        .expect("decimal"),
        d: BigUint::parse_bytes(
            b"4854567300243763614870687120476899445974505675147434999327174747312047455575182761195687859800492317495944895566174677168271650454805328075020357360662513",
            10,
        )
        .expect("decimal"),
    }
    });

    fn to_le(value: &BigUint, length: usize) -> Vec<u8> {
        let mut bytes = value.to_bytes_le();
        bytes.resize(length, 0);
        bytes.truncate(length);
        bytes
    }

    impl ServerKey {
        /// The modulus, 64 bytes little-endian.
        pub(crate) fn public(&self) -> Vec<u8> {
            to_le(&self.n, 64)
        }

        /// Decrypts `cipher`. With a hash, the plaintext must match it
        /// (also trying `+ N`, for values the client sent above `N`).
        pub(crate) fn decrypt(&self, cipher: &[u8], hash: Option<&[u8; HASH]>) -> (Vec<u8>, bool) {
            let plain = BigUint::from_bytes_le(cipher).modpow(&self.d, &self.n);
            let bytes = to_le(&plain, cipher.len());
            let Some(hash) = hash.filter(|h| rc4::hash_valid(h)) else { return (bytes, true) };
            let context = hash[3] >> 5;
            if rc4::hash(&bytes, context) == *hash {
                return (bytes, true);
            }
            let above = to_le(&(plain + &self.n), cipher.len());
            if rc4::hash(&above, context) == *hash {
                return (above, true);
            }
            (bytes, false)
        }
    }

    /// `m^17 mod n`, little-endian at `m`'s length (what a client does).
    #[cfg(test)]
    pub(crate) fn encrypt(n: &BigUint, m: &[u8]) -> Vec<u8> {
        to_le(&BigUint::from_bytes_le(m).modpow(&BigUint::from(17u32), n), m.len())
    }

    /// 64 random bytes whose little-endian value is below `n`.
    pub(crate) fn random_below(n: &BigUint) -> [u8; 64] {
        let mut key = [0u8; 64];
        loop {
            fill_random(&mut key);
            if BigUint::from_bytes_le(&key) < *n {
                return key;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_newer_app_list_keeps_its_target_mask_in_the_clear() {
        let list = [1, 0b10, 0xAA, 0xBB];
        assert_eq!(app_list_mask(&list), Some(&[0b10][..]));
        assert_eq!(clear_prefix(rt::CLIENT_APP_LIST, &list, true), 2);
        assert_eq!(clear_prefix(rt::CLIENT_APP_LIST, &list, false), 0);
        assert_eq!(clear_prefix(rt::CLIENT_APP_LIST, &[9, 1, 2], true), 0);
        assert_eq!(clear_prefix(rt::CLIENT_APP_SINGLE, &[1, 0, 5], false), 2);
    }

    use super::*;

    #[test]
    fn rc4_round_trips_and_echo_hash_matches_retail() {
        let key: [u8; 64] = std::array::from_fn(|i| (i * 7) as u8);
        let (cipher, hash) = rc4::encrypt(&key, context::CLIENT_SESSION, b"hello medius");
        assert_ne!(cipher, b"hello medius");
        let mut plain = cipher.clone();
        rc4::decrypt(&key, &hash, &mut plain);
        assert_eq!(plain, b"hello medius");
        // The retail keepalive: CLIENT_ECHO A5 under context 3 hashes to 4F B8 CF 6A.
        assert_eq!(rc4::hash(&[0xA5], context::CLIENT_SESSION), [0x4F, 0xB8, 0xCF, 0x6A]);
    }

    #[test]
    fn packets_frame_and_unframe() {
        let plain = Packet::new(rt::SERVER_APP, vec![1, 2, 3]);
        let bytes = plain.serialize();
        assert_eq!(bytes, [0x0A, 3, 0, 1, 2, 3]);
        assert_eq!(Packet::read(&bytes[..5]), None);
        assert_eq!(Packet::read(&bytes), Some((plain, 6)));
        let encrypted = Packet { kind: rt::SERVER_APP, payload: vec![9], hash: Some([1, 2, 3, 4]) };
        let bytes = encrypted.serialize();
        assert_eq!(bytes, [0x8A, 1, 0, 1, 2, 3, 4, 9]);
        assert_eq!(Packet::read(&bytes), Some((encrypted, 8)));
        // An empty encrypted message carries no hash.
        let (flush, used) = Packet::read(&[0x8F, 0, 0, 0x0A]).unwrap();
        assert_eq!((flush.kind, flush.hash, used), (0x0F, None, 3));
    }

    #[test]
    fn rsa_round_trips_through_the_server_key() {
        let key = &rsa::SERVER;
        let message = rsa::random_below(&key.n);
        let cipher = rsa::encrypt(&key.n, &message);
        let hash = rc4::hash(&message, 7);
        let (plain, verified) = key.decrypt(&cipher, Some(&hash));
        assert!(verified);
        assert_eq!(plain, message);
    }
}
