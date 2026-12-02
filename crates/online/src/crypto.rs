//! Block ciphers, digests and randomness shared by DNAS, its TLS
//! transport and the Medius servers.

use des::{
    Des, TdesEde3,
    cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt, BlockSizeUser, KeyInit},
};
use sha1::{Digest, Sha1};

/// DES (8-byte key) or 3DES-EDE (24-byte key) over 8-byte blocks, in ECB
/// mode without an IV and in CBC mode with one. No padding: the data must
/// be a whole number of blocks.
///
/// # Panics
///
/// If the key is not 8 or 24 bytes, the IV is not 8 bytes, or the data is
/// not a whole number of blocks — all of them programming errors here.
pub(crate) fn des_encrypt(data: &[u8], key: &[u8], iv: Option<&[u8; 8]>) -> Vec<u8> {
    match key.len() {
        8 => cbc_encrypt(&Des::new_from_slice(key).expect("8-byte DES key"), data, iv),
        24 => cbc_encrypt(&TdesEde3::new_from_slice(key).expect("24-byte 3DES key"), data, iv),
        n => panic!("DES keys are 8 or 24 bytes, not {n}"),
    }
}

/// The inverse of [`des_encrypt`].
///
/// # Panics
///
/// As [`des_encrypt`].
pub(crate) fn des_decrypt(data: &[u8], key: &[u8], iv: Option<&[u8; 8]>) -> Vec<u8> {
    match key.len() {
        8 => cbc_decrypt(&Des::new_from_slice(key).expect("8-byte DES key"), data, iv),
        24 => cbc_decrypt(&TdesEde3::new_from_slice(key).expect("24-byte 3DES key"), data, iv),
        n => panic!("DES keys are 8 or 24 bytes, not {n}"),
    }
}

fn block<C: BlockSizeUser>(bytes: &[u8]) -> Block<C> {
    Block::<C>::try_from(bytes).expect("a whole block")
}

fn cbc_encrypt<C: BlockCipherEncrypt>(cipher: &C, data: &[u8], iv: Option<&[u8; 8]>) -> Vec<u8> {
    assert!(data.len() % 8 == 0, "DES data is whole 8-byte blocks");
    let mut chain = iv.copied();
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks_exact(8) {
        let mut plain = [0u8; 8];
        plain.copy_from_slice(chunk);
        if let Some(previous) = chain {
            plain.iter_mut().zip(previous).for_each(|(b, p)| *b ^= p);
        }
        let mut b = block::<C>(&plain);
        cipher.encrypt_block(&mut b);
        out.extend_from_slice(&b);
        if chain.is_some() {
            chain = Some(b.as_slice().try_into().expect("8 bytes"));
        }
    }
    out
}

fn cbc_decrypt<C: BlockCipherDecrypt>(cipher: &C, data: &[u8], iv: Option<&[u8; 8]>) -> Vec<u8> {
    assert!(data.len() % 8 == 0, "DES data is whole 8-byte blocks");
    let mut chain = iv.copied();
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks_exact(8) {
        let mut b = block::<C>(chunk);
        cipher.decrypt_block(&mut b);
        let mut plain: [u8; 8] = b.as_slice().try_into().expect("8 bytes");
        if let Some(previous) = chain {
            plain.iter_mut().zip(previous).for_each(|(p, c)| *p ^= c);
            chain = Some(chunk.try_into().expect("8 bytes"));
        }
        out.extend_from_slice(&plain);
    }
    out
}

/// `key` with each byte's low bit set to give it odd parity, as DES keys
/// are conventionally written.
pub(crate) fn odd_parity(key: [u8; 8]) -> [u8; 8] {
    key.map(|byte| {
        let value = byte & 0xfe;
        value | u8::from(value.count_ones() % 2 == 0)
    })
}

/// The SHA-1 digest of `data`.
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    Sha1::digest(data).into()
}

/// `N` random bytes from the operating system.
pub(crate) fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    fill_random(&mut bytes);
    bytes
}

/// Fills `bytes` from the operating system's random source.
pub(crate) fn fill_random(bytes: &mut [u8]) {
    getrandom::fill(bytes).expect("the operating system's random source");
}

/// Bytes from base64 text (whitespace ignored, padding optional).
pub(crate) fn base64(text: &str) -> Option<Vec<u8>> {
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

/// Uppercase hex, as the logs write bytes.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02X}");
        s
    })
}

/// Bytes from hex text (whitespace, `-` and `:` ignored); `None` if it is
/// not whole hex bytes.
#[cfg(test)]
pub(crate) fn from_hex(text: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = text.bytes().filter(|b| !b" \t\r\n-:".contains(b)).collect();
    if digits.len() % 2 != 0 {
        return None;
    }
    digits
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

/// Constant-time equality of two byte strings of the same length.
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn des_matches_the_classic_vector() {
        // FIPS 81 / the "Now is the time for all " example.
        let key = from_hex("0123456789abcdef").unwrap();
        let plain = b"Now is t";
        let cipher = des_encrypt(plain, &key, None);
        assert_eq!(hex(&cipher), "3FA40E8A984D4815");
        assert_eq!(des_decrypt(&cipher, &key, None), plain);
    }

    #[test]
    fn cbc_round_trips_with_three_keys() {
        let key: Vec<u8> = (0..24).collect();
        let iv = [9u8; 8];
        let plain: Vec<u8> = (0..32).map(|i| i * 3).collect();
        let cipher = des_encrypt(&plain, &key, Some(&iv));
        assert_ne!(cipher, plain);
        assert_eq!(des_decrypt(&cipher, &key, Some(&iv)), plain);
        // CBC chains: the same block encrypts differently in each place.
        let same_blocks = des_encrypt(&[0u8; 16], &key, Some(&iv));
        assert_ne!(same_blocks[..8], same_blocks[8..]);
    }

    #[test]
    fn parity_is_odd() {
        for byte in odd_parity([0, 1, 2, 0xfe, 0xff, 0x80, 0x7f, 0x55]) {
            assert_eq!(byte.count_ones() % 2, 1);
        }
    }

    #[test]
    fn sha1_of_nothing() {
        assert_eq!(hex(&sha1(&[])), "DA39A3EE5E6B4B0D3255BFEF95601890AFD80709");
    }
}
