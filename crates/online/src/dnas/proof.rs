//! The DNAS cryptography: the C1 envelope and its four native proofs, the
//! S1 challenge with its two encryption layers, and the C2 check.
//!
//! See DnaSDK's README (`F:\Projects\CodeDesigner\CodeDesigner.Ps2.Multiplayer\Dnas\README.md`)
//! for how the exchange was recovered; the constants here are the ones it
//! documents.

use super::{
    Error,
    packet::{self, CLIENT_CONNECT, CLIENT_PROOF, Packet, SERVER_CONNECT},
};
use crate::crypto::{des_decrypt, des_encrypt, odd_parity, same, sha1};

/// Keys that wrap the C1 envelope's tail.
const K2: [u8; 8] = [0xF2, 0x97, 0xDC, 0xF8, 0x07, 0xF7, 0xFE, 0xF8];
const K2_INPUT: [u8; 16] = [
    0x27, 0xDC, 0xA0, 0xBD, 0x20, 0x1B, 0xCD, 0x63, 0xBF, 0x63, 0x05, 0x99, 0x31, 0x63, 0x38, 0x54,
];
const K4: [u8; 8] = [0xCD, 0x86, 0x2C, 0x02, 0x97, 0x37, 0x2A, 0xEF];
const K4_INPUT: [u8; 16] = [
    0xC8, 0x96, 0xCC, 0xDA, 0x1D, 0x89, 0xFC, 0x65, 0x00, 0x98, 0xA2, 0xB0, 0xD7, 0xAE, 0xDF, 0x8E,
];
/// The S1 body's outer 3DES envelope.
const ENVELOPE_KEY: [u8; 24] = [
    0xEB, 0x71, 0x14, 0x16, 0xCB, 0x0A, 0xB0, 0x16, 0xAE, 0x19, 0x01, 0x74, 0xB5, 0xCE, 0x63, 0x39,
    0x7B, 0x01, 0xB9, 0x18, 0x80, 0x14, 0x5E, 0x34,
];
const ENVELOPE_IV: [u8; 8] = [0xC5, 0x10, 0xA6, 0x40, 0x0A, 0x9B, 0x02, 0x2F];

/// The plaintext of S1's nested 32-byte field: the same in all 138 decoded
/// standard S1 captures (modes `08`, `10`, `18`). Its ciphertext differs
/// per session, because its key and IV come from the C1.
pub(crate) const S1_INNER_PLAINTEXT: [u8; 32] = [
    0xE0, 0x80, 0x76, 0x4E, 0xF5, 0xC1, 0x0C, 0x97, 0x36, 0xD6, 0xE3, 0xE9, 0x4C, 0x23, 0x02, 0x2F,
    0x4F, 0x09, 0xE0, 0xB7, 0xC6, 0x14, 0xC2, 0x40, 0x9A, 0x79, 0xA3, 0x5C, 0xD7, 0xC4, 0xB7, 0xB7,
];

/// The native proof engine's tables, from the DNAS module.
const PROOF_SOURCES: [[u8; 32]; 4] = [
    hex32("45FE2794D89B48ED608502DD2FF7E0FFF283FFE046B488680D06C1211B3259D4"),
    hex32("D23395E071E22179932EF2D8C03603BB0FA10C0FC228D8A56E95DFD2226AFFDC"),
    hex32("1D8F6B07E857E4D2513B08A6BEEA990590D4984FC2395E9F5585ABF4CA109B46"),
    hex32("0CAEDC67DEA75417633933766BB23292033815F0CF738DDFD72E57D037B44E8F"),
];
const FIRST_PAIR_KEY_IV: [u8; 32] =
    hex32("CE803ACA095A09864EA7C1D9FDD4B5EC23CEC571069FB6FDE1244E50AA7D8CB1");
const SECOND_PAIR_KEY_IV: [u8; 32] =
    hex32("8948594D383CB87FFCCC795764A93E1A9C50E120FB59EA3F7FF82C09D60F9139");
const FIRST_PAIR_DES_KEY: [u8; 8] = [0x50, 0xA7, 0x76, 0x87, 0x0F, 0xD1, 0xEA, 0x94];
const SECOND_PAIR_DES_KEY: [u8; 8] = [0xE8, 0xEC, 0xB3, 0x02, 0x7B, 0x1A, 0x7A, 0xC5];
const FINAL_SOURCE: [u8; 32] =
    hex32("4B1D507828F5273BD5BE93CE8C5D3AD88BB27470A0EB31712C1D02459E40397F");
const FINAL_DES_KEY: [u8; 8] = [0x82, 0x70, 0x2B, 0x87, 0x2D, 0x16, 0xB8, 0xF8];

const fn hex32(text: &str) -> [u8; 32] {
    const fn digit(c: u8) -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'A'..=b'F' => c - b'A' + 10,
            _ => panic!("hex digit"),
        }
    }
    let text = text.as_bytes();
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = digit(text[2 * i]) << 4 | digit(text[2 * i + 1]);
        i += 1;
    }
    out
}

/// One proof's tables (A, B, C or D, in the producer's order).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Material {
    initial_source: [u8; 32],
    initial_key: [u8; 8],
    first_block_key_iv: [u8; 32],
}

/// The four proofs' tables, A/B/C/D.
pub(crate) fn materials() -> [Material; 4] {
    let pairs = [
        (FIRST_PAIR_DES_KEY, FIRST_PAIR_KEY_IV),
        (FIRST_PAIR_DES_KEY, FIRST_PAIR_KEY_IV),
        (SECOND_PAIR_DES_KEY, SECOND_PAIR_KEY_IV),
        (SECOND_PAIR_DES_KEY, SECOND_PAIR_KEY_IV),
    ];
    std::array::from_fn(|i| Material {
        initial_source: PROOF_SOURCES[i],
        initial_key: pairs[i].0,
        first_block_key_iv: pairs[i].1,
    })
}

fn join(a: &[u8], b: &[u8], c: &[u8]) -> [u8; 24] {
    let mut key = [0u8; 24];
    key[..8].copy_from_slice(&a[..8]);
    key[8..16].copy_from_slice(&b[..8]);
    key[16..].copy_from_slice(&c[..8]);
    key
}

fn iv(bytes: &[u8]) -> [u8; 8] {
    bytes[..8].try_into().expect("8 bytes")
}

/// A decoded proof.
#[derive(Debug, Clone)]
pub(crate) struct Decoded {
    /// The logical input, padded to 8 bytes.
    pub(crate) plain: Vec<u8>,
    /// The 8-byte block the producer derived from its per-request source.
    pub(crate) first_block: [u8; 8],
    /// Whether the work area's parameter bits are right.
    pub(crate) parameter_valid: bool,
}

/// Inverts the native proof producer for a proof of `logical` input bytes.
pub(crate) fn decode(
    ciphertext: &[u8],
    logical: usize,
    parameter: u8,
    material: &Material,
) -> Result<Decoded, Error> {
    let padded = (logical + 7) & !7;
    let length = ciphertext.len();
    if length != padded + 24 {
        return Err(Error::crypto("unexpected proof ciphertext length"));
    }
    let mut output = ciphertext.to_vec();
    // The final pass: K1=frame+0, K2=frame+16, K3=frame+8, IV=frame+24.
    let frame = des_encrypt(&FINAL_SOURCE, &FINAL_DES_KEY, None);
    let key = join(&frame[0..], &frame[16..], &frame[8..]);
    let plain = des_decrypt(&output[8..], &key, Some(&iv(&frame[24..])));
    output[8..].copy_from_slice(&plain);
    // The middle pass, keyed by the bytes it left alone.
    let key = join(&output[0..], &output[16..], &output[0..]);
    let plain = des_decrypt(&output[24..], &key, Some(&iv(&output[8..])));
    output[24..].copy_from_slice(&plain);
    // Undo the reassembly: [0..8], [len-8..len], [8..len-8].
    let mut scratch = vec![0u8; length];
    scratch[..8].copy_from_slice(&output[..8]);
    scratch[8..16].copy_from_slice(&output[length - 8..]);
    scratch[16..].copy_from_slice(&output[8..length - 8]);
    // The long pass: K1=frame+24, K2=frame+8, K3=frame+16, IV=frame+0.
    let frame = des_encrypt(&material.initial_source, &material.initial_key, None);
    let key = join(&frame[24..], &frame[8..], &frame[16..]);
    let plain = des_decrypt(&scratch[8..], &key, Some(&iv(&frame[0..])));
    scratch[8..].copy_from_slice(&plain);
    Ok(Decoded {
        plain: scratch[24..24 + padded].to_vec(),
        first_block: scratch[16..24].try_into().expect("8 bytes"),
        parameter_valid: scratch[0] & 3 == parameter & 3,
    })
}

/// The per-request source the producer encrypted into `first_block`.
fn first_block_source(first_block: &[u8; 8], material: &Material) -> [u8; 8] {
    let key = &material.first_block_key_iv[..24];
    let plain = des_decrypt(first_block, key, Some(&iv(&material.first_block_key_iv[24..])));
    plain.try_into().expect("8 bytes")
}

/// The native proof producer (the inverse of [`decode`]), with the work
/// areas the client would draw from its generator.
#[cfg(test)]
pub(crate) fn encode(
    input: &[u8],
    parameter: u8,
    material: &Material,
    work: [[u8; 8]; 2],
    source: [u8; 8],
) -> Vec<u8> {
    let padded = (input.len() + 7) & !7;
    let length = padded + 24;
    let mut scratch = vec![0u8; length];
    scratch[..8].copy_from_slice(&work[0]);
    scratch[0] = (work[0][0] << 2).wrapping_add(parameter);
    scratch[8..16].copy_from_slice(&work[1]);
    let key = &material.first_block_key_iv[..24];
    let block = des_encrypt(&source, key, Some(&iv(&material.first_block_key_iv[24..])));
    scratch[16..24].copy_from_slice(&block);
    scratch[24..24 + input.len()].copy_from_slice(input);
    let frame = des_encrypt(&material.initial_source, &material.initial_key, None);
    let key = join(&frame[24..], &frame[8..], &frame[16..]);
    let cipher = des_encrypt(&scratch[8..], &key, Some(&iv(&frame[0..])));
    scratch[8..].copy_from_slice(&cipher);
    let mut output = vec![0u8; length];
    output[..8].copy_from_slice(&scratch[..8]);
    output[8..length - 8].copy_from_slice(&scratch[16..]);
    output[length - 8..].copy_from_slice(&scratch[8..16]);
    let key = join(&output[0..], &output[16..], &output[0..]);
    let cipher = des_encrypt(&output[24..], &key, Some(&iv(&output[8..])));
    output[24..].copy_from_slice(&cipher);
    let frame = des_encrypt(&FINAL_SOURCE, &FINAL_DES_KEY, None);
    let key = join(&frame[0..], &frame[16..], &frame[8..]);
    let cipher = des_encrypt(&output[8..], &key, Some(&iv(&frame[24..])));
    output[8..].copy_from_slice(&cipher);
    output
}

fn tail_keys() -> ([u8; 8], [u8; 8], [u8; 8], [u8; 8]) {
    let stage3 = des_encrypt(&K2_INPUT, &K2, None);
    let stage5 = des_encrypt(&K4_INPUT, &K4, None);
    (odd_parity(iv(&stage3[..8])), iv(&stage3[8..]), odd_parity(iv(&stage5[..8])), iv(&stage5[8..]))
}

/// The C1 envelope, decrypted.
#[derive(Debug, Clone)]
pub(crate) struct Envelope {
    /// The four proofs, as sent: A (40), B (56), D (40), C (32).
    pub(crate) a: Vec<u8>,
    pub(crate) b: Vec<u8>,
    pub(crate) d: Vec<u8>,
    pub(crate) c: Vec<u8>,
    /// Whether the 64 reserved bytes are zero and the trailer is right.
    pub(crate) valid: bool,
}

/// Decrypts the 256-byte C1 envelope.
pub(crate) fn unwrap_envelope(encrypted: &[u8]) -> Envelope {
    let mut buf = encrypted[..256].to_vec();
    let (k3, iv3, k5, iv5) = tail_keys();
    let stage = des_decrypt(&buf[232..256], &k5, Some(&iv5));
    buf[232..256].copy_from_slice(&stage);
    let stage = des_decrypt(&buf[232..248], &k3, Some(&iv3));
    buf[232..248].copy_from_slice(&stage);
    let random: [u8; 16] = buf[232..248].try_into().expect("16 bytes");
    let key = odd_parity(iv(&random[..8]));
    let stage = des_decrypt(&buf[..232], &key, Some(&iv(&random[8..])));
    buf[..232].copy_from_slice(&stage);
    let valid = buf[168..232].iter().all(|&b| b == 0) && buf[248..256] == packet::FIXED_TRAILER;
    Envelope {
        a: buf[0..40].to_vec(),
        b: buf[40..96].to_vec(),
        d: buf[96..136].to_vec(),
        c: buf[136..168].to_vec(),
        valid,
    }
}

/// Encrypts a C1 envelope (what the client does).
#[cfg(test)]
pub(crate) fn wrap_envelope(proofs: &[u8; 168], random: [u8; 16]) -> [u8; 256] {
    let mut buf = [0u8; 256];
    buf[..168].copy_from_slice(proofs);
    buf[232..248].copy_from_slice(&random);
    buf[248..].copy_from_slice(&packet::FIXED_TRAILER);
    let key = odd_parity(iv(&random[..8]));
    let stage = des_encrypt(&buf[..232], &key, Some(&iv(&random[8..])));
    buf[..232].copy_from_slice(&stage);
    let (k3, iv3, k5, iv5) = tail_keys();
    let stage = des_encrypt(&buf[232..248], &k3, Some(&iv3));
    buf[232..248].copy_from_slice(&stage);
    let stage = des_encrypt(&buf[232..256], &k5, Some(&iv5));
    buf[232..256].copy_from_slice(&stage);
    buf
}

/// What a C1 says about the console, disc and game, and what is wrong
/// with it.
#[derive(Debug, Clone)]
pub(crate) struct C1Report {
    /// The game serial, `SCUS-97275`.
    pub(crate) serial: String,
    /// Proof C's 5 bytes (from the disc's ReadKey ID).
    pub(crate) disc: Vec<u8>,
    /// Problems found; empty when the C1 is valid.
    pub(crate) problems: Vec<String>,
}

/// Decodes and checks a canonical C1.
pub(crate) fn inspect_c1(c1: &Packet) -> Result<C1Report, Error> {
    c1.expect(CLIENT_CONNECT, 268)?;
    let envelope = unwrap_envelope(&c1.raw()[0x34..0x134]);
    let mut problems = Vec::new();
    if !envelope.valid {
        problems.push("C1 envelope: the zero padding or the fixed trailer is wrong".to_owned());
    }
    // Producer order A, B, C, D with their logical lengths.
    let proofs = [(&envelope.a, 16), (&envelope.b, 32), (&envelope.c, 5), (&envelope.d, 9)];
    let materials = materials();
    let mut actual: Vec<Vec<u8>> = Vec::with_capacity(4);
    for (i, ((cipher, length), material)) in proofs.iter().zip(&materials).enumerate() {
        let name = char::from(b"ABCD"[i]);
        let decoded = decode(cipher, *length, 2, material)?;
        if !decoded.parameter_valid {
            problems.push(format!("proof {name}: the parameter bits are not 2"));
        }
        // The first block must be what the producer derives from its source.
        let source = first_block_source(&decoded.first_block, material);
        let key = &material.first_block_key_iv[..24];
        let again = des_encrypt(&source, key, Some(&iv(&material.first_block_key_iv[24..])));
        if !same(&again, &decoded.first_block) {
            problems.push(format!("proof {name}: the first block does not invert"));
        }
        actual.push(decoded.plain[..*length].to_vec());
    }
    if actual[0][8..16].iter().any(|&b| b != 0) {
        problems.push("proof A: the producer leaves its last 8 bytes zero".to_owned());
    }
    if actual[1].iter().any(|&b| b != 0xFF) {
        problems.push("proof B: the producer fills it with FF".to_owned());
    }
    let serial = &actual[3];
    let serial_valid = serial.len() == 9
        && serial[..4].iter().all(u8::is_ascii_uppercase)
        && serial[4..].iter().all(u8::is_ascii_digit);
    if !serial_valid {
        problems.push("proof D: the game serial is not four capitals and five digits".to_owned());
    }
    let text = String::from_utf8_lossy(serial);
    let serial = if serial_valid { format!("{}-{}", &text[..4], &text[4..]) } else { text.into() };
    Ok(C1Report { serial, disc: actual[2].clone(), problems })
}

/// The 3DES key and IV of S1's nested field, from the C1 that asked.
fn request_keys(c1: &Packet) -> ([u8; 24], [u8; 8]) {
    let a = sha1(&c1.raw()[0x34..0x134]);
    let b = sha1(&c1.raw()[0x48..0x48 + 0xEC]);
    let mut material = [0u8; 32];
    material[..20].copy_from_slice(&b);
    material[20..].copy_from_slice(&a[..12]);
    (material[..24].try_into().expect("24 bytes"), iv(&material[24..]))
}

/// The DES key Challenge A selects. Only zero-length image ranges (the
/// first 4 bytes zero) are supported: the client then hashes nothing three
/// times, and the key is the same for every image.
pub(crate) fn challenge_key(challenge_a: &[u8; 8]) -> Result<[u8; 8], Error> {
    if challenge_a[..4] != [0; 4] {
        return Err(Error::crypto("Challenge A must select zero-length image ranges"));
    }
    let digest = sha1(&[]);
    Ok(std::array::from_fn(|i| digest[i] ^ digest[i + 8] ^ if i < 4 { digest[i + 16] } else { 0 }))
}

/// The S1 fields a session chooses.
#[derive(Debug, Clone)]
pub(crate) struct S1Fields {
    pub(crate) header: [u8; 40],
    pub(crate) challenge_a: [u8; 8],
    /// The 16-byte challenge, already DES-encrypted under Challenge A's key.
    pub(crate) challenge: [u8; 16],
    pub(crate) challenge_b: [u8; 8],
    pub(crate) ticket: [u8; 128],
    pub(crate) tail: [u8; 96],
}

/// Builds the S1 for `c1` (canonical) from `fields`, both layers encrypted.
pub(crate) fn build_s1(c1: &Packet, fields: &S1Fields) -> Result<Packet, Error> {
    let mut body = [0u8; 288];
    body[0..8].copy_from_slice(&fields.challenge_a);
    body[8..24].copy_from_slice(&fields.challenge);
    body[24..32].copy_from_slice(&fields.challenge_b);
    body[32..160].copy_from_slice(&fields.ticket);
    let (key, iv) = request_keys(c1);
    body[160..192].copy_from_slice(&des_encrypt(&S1_INNER_PLAINTEXT, &key, Some(&iv)));
    body[192..288].copy_from_slice(&fields.tail);
    let outer = des_encrypt(&body, &ENVELOPE_KEY, Some(&ENVELOPE_IV));
    Packet::make(&fields.header, SERVER_CONNECT, &outer)
}

/// S1 with its outer envelope removed.
pub(crate) fn open_s1(s1: &Packet) -> Result<Vec<u8>, Error> {
    s1.expect(SERVER_CONNECT, 288)?;
    Ok(des_decrypt(s1.body(), &ENVELOPE_KEY, Some(&ENVELOPE_IV)))
}

/// What a client must answer the S1 `opened` (its outer envelope removed)
/// with: the challenge decrypted under Challenge A's key.
pub(crate) fn expected_answer(opened: &[u8]) -> Result<[u8; 16], Error> {
    let challenge_a: [u8; 8] = opened[0..8].try_into().expect("8 bytes");
    let key = odd_parity(challenge_key(&challenge_a)?);
    Ok(des_decrypt(&opened[8..24], &key, None).try_into().expect("16 bytes"))
}

/// Checks the client's C2 against the S1 this session issued.
pub(crate) fn verify_c2(s1: &Packet, c2: &Packet) -> Result<(), Error> {
    c2.expect(CLIENT_PROOF, 144)?;
    packet::same_session(s1, c2)?;
    let opened = open_s1(s1)?;
    let expected = expected_answer(&opened)?;
    let answer = &c2.body()[..16];
    if !same(answer, &expected) {
        return Err(Error::crypto(format!(
            "C2 does not answer the challenge: expected {}, got {}",
            crate::crypto::hex(&expected),
            crate::crypto::hex(answer)
        )));
    }
    if c2.body()[133..144].iter().any(|&b| b != 0) {
        return Err(Error::crypto("C2's last 11 bytes are not zero"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A C1 as SOCOM II would send it, for `serial` (`SCUS97275`).
    pub(crate) fn c1_for(serial: &[u8; 9], lookup: [u8; 8]) -> Packet {
        let inputs: [Vec<u8>; 4] = [
            vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0, 0, 0, 0, 0, 0, 0, 0],
            vec![0xFF; 32],
            vec![0x03, 0x0F, 0x04, 0x61, 0x30],
            serial.to_vec(),
        ];
        let materials = materials();
        let proofs: Vec<Vec<u8>> = (0..4)
            .map(|i| encode(&inputs[i], 2, &materials[i], [[i as u8 + 1; 8], [0x5a; 8]], [7; 8]))
            .collect();
        let mut joined = [0u8; 168];
        // Wire order A, B, D, C.
        joined[..40].copy_from_slice(&proofs[0]);
        joined[40..96].copy_from_slice(&proofs[1]);
        joined[96..136].copy_from_slice(&proofs[3]);
        joined[136..168].copy_from_slice(&proofs[2]);
        let mut body = vec![0, 2, 0, 5];
        body.extend_from_slice(&lookup);
        body.extend_from_slice(&wrap_envelope(&joined, [0x42; 16]));
        let mut header = [0u8; 40];
        header[4..36].fill(0x33);
        Packet::make(&header, CLIENT_CONNECT, &body).unwrap()
    }

    #[test]
    fn proofs_decode_what_the_producer_encodes() {
        let material = materials()[3];
        let cipher = encode(b"SCUS97275", 2, &material, [[1; 8], [2; 8]], [9; 8]);
        assert_eq!(cipher.len(), 40);
        let decoded = decode(&cipher, 9, 2, &material).unwrap();
        assert!(decoded.parameter_valid);
        assert_eq!(&decoded.plain[..9], b"SCUS97275");
        assert_eq!(first_block_source(&decoded.first_block, &material), [9; 8]);
    }

    #[test]
    fn a_c1_reports_its_serial_and_disc() {
        let report = inspect_c1(&c1_for(b"SCUS97275", [1; 8])).unwrap();
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        assert_eq!(report.serial, "SCUS-97275");
        assert_eq!(report.disc, [0x03, 0x0F, 0x04, 0x61, 0x30]);
    }

    #[test]
    fn a_bad_serial_is_a_problem() {
        let report = inspect_c1(&c1_for(b"scus97275", [1; 8])).unwrap();
        assert_eq!(report.problems.len(), 1);
    }

    #[test]
    fn the_challenge_key_is_image_independent() {
        let key = challenge_key(&[0; 8]).unwrap();
        // SHA1("") folded: DA39A3EE5E6B4B0D ^ 3255BFEF95601890 ^ AFD80709.
        assert_eq!(crate::crypto::hex(&key), "47B41B08CB0B539D");
        assert!(challenge_key(&[0, 0, 0, 1, 0, 0, 0, 0]).is_err());
    }
}
