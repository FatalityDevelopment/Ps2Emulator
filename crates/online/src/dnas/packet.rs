//! DNAS binary messages: the 40-byte header, the operation codes and the
//! body lengths each operation has.
//!
//! Every message starts with a 40-byte header, big-endian:
//!
//! | Offset | Size | Field |
//! |---|---:|---|
//! | `0x00` | 4 | Operation: version `01`, mode, command (16 bits) |
//! | `0x04` | 23 | Session metadata (kept verbatim) |
//! | `0x1B` | 8 | Session ID (binds C2/C3 to the S1 that issued it) |
//! | `0x23` | 1 | Header suffix |
//! | `0x24` | 4 | Body length |

use super::Error;

/// The header's size.
pub(crate) const HEADER: usize = 40;

/// C1, the client's first request (canonical `0108` form).
pub(crate) const CLIENT_CONNECT: u32 = 0x0108_0000;
/// S1, the server's challenge.
pub(crate) const SERVER_CONNECT: u32 = 0x0108_0005;
/// C2, the client's answer.
pub(crate) const CLIENT_PROOF: u32 = 0x0108_0001;
/// S2.
pub(crate) const SERVER_PROOF: u32 = 0x0108_0006;
/// C3, the client's final request.
pub(crate) const CLIENT_FINAL: u32 = 0x0108_8008;
/// S3, the result.
pub(crate) const SERVER_FINAL: u32 = 0x0108_800D;
/// The `0122` family's own final request and reply.
pub(crate) const DISC_FINAL_REQUEST: u32 = 0x0122_8003;
pub(crate) const DISC_FINAL_REPLY: u32 = 0x0122_8007;

/// The 8 bytes that end a decrypted C1 envelope.
pub(crate) const FIXED_TRAILER: [u8; 8] = [0x5A, 0x06, 0x98, 0x77, 0x4D, 0xEA, 0xE6, 0x38];

/// The mode byte of an operation (`08`, `10`, `18`, `22`, ...).
pub(crate) fn mode(operation: u32) -> u8 {
    (operation >> 16) as u8
}

fn command(operation: u32) -> u16 {
    operation as u16
}

/// Modes whose messages share the common cryptography.
pub(crate) fn is_normal_mode(mode: u8) -> bool {
    matches!(mode, 0x08 | 0x10 | 0x18 | 0x22)
}

/// The canonical `0108` operation for `operation` of any normal mode, or
/// `operation` itself when it has none.
pub(crate) fn canonical(operation: u32) -> u32 {
    if operation >> 24 != 1 {
        return operation;
    }
    let (mode, command) = (mode(operation), command(operation));
    match mode {
        0x08 | 0x22 => match command {
            0x0000 => CLIENT_CONNECT,
            0x0005 => SERVER_CONNECT,
            0x0001 => CLIENT_PROOF,
            0x0006 => SERVER_PROOF,
            0x8008 => CLIENT_FINAL,
            0x800D => SERVER_FINAL,
            _ => operation,
        },
        0x10 | 0x18 | 0x90 | 0x98 => match command {
            0x0000 => CLIENT_CONNECT,
            0x0005 => SERVER_CONNECT,
            0x8001 => CLIENT_PROOF,
            0x8006 => SERVER_PROOF,
            _ => operation,
        },
        _ => operation,
    }
}

/// The operation of `mode` that canonical `operation` stands for.
pub(crate) fn in_mode(operation: u32, mode: u8) -> Result<u32, Error> {
    let mut command = command(operation);
    match mode {
        0x10 | 0x18 | 0x90 | 0x98 => match operation {
            CLIENT_CONNECT | SERVER_CONNECT => {}
            CLIENT_PROOF => command = 0x8001,
            SERVER_PROOF => command = 0x8006,
            _ => return Err(Error::format(format!("mode {mode:02X} has no {operation:08X}"))),
        },
        0x08 | 0x22 => {}
        _ => return Err(Error::format(format!("unsupported DNAS mode {mode:02X}"))),
    }
    Ok(1 << 24 | u32::from(mode) << 16 | u32::from(command))
}

/// The body length `operation` has.
pub(crate) fn body_length(operation: u32) -> Result<usize, Error> {
    if operation >> 24 != 1 {
        return Err(Error::format(format!("unknown DNAS version in {operation:08X}")));
    }
    let (mode, command) = (mode(operation), command(operation));
    match (mode, command) {
        (0x22, 0x8003) | (0xA2, 0x8003) => return Ok(4),
        (0x22, 0x8007) => return Ok(1),
        (0xA2, 0x8007) => return Ok(339),
        (0xA2, 0x0001) => return Ok(144),
        (0xA2, 0x0006) => return Ok(130),
        _ => {}
    }
    Ok(match canonical(operation) {
        CLIENT_CONNECT => 268,
        SERVER_CONNECT if matches!(mode, 0x90 | 0x98) => 289,
        SERVER_CONNECT => 288,
        CLIENT_PROOF => 144,
        SERVER_PROOF => 130,
        CLIENT_FINAL => 4,
        SERVER_FINAL => 37,
        _ => {
            return Err(Error::format(format!(
                "unmapped DNAS mode {mode:02X} command {command:04X}"
            )));
        }
    })
}

/// One DNAS message, checked against its operation's layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Packet {
    raw: Vec<u8>,
}

impl Packet {
    /// Checks `raw` and wraps it.
    pub(crate) fn parse(raw: &[u8]) -> Result<Self, Error> {
        if raw.len() < HEADER {
            return Err(Error::format("a DNAS message has a 40-byte header"));
        }
        let operation = u32::from_be_bytes(raw[0..4].try_into().expect("4 bytes"));
        let declared = u32::from_be_bytes(raw[36..40].try_into().expect("4 bytes")) as usize;
        let expected = body_length(operation)?;
        let extended_a2 = operation == 0x01A2_8007 && matches!(declared, 339 | 560);
        let disc_final = operation == DISC_FINAL_REQUEST && declared <= 1024;
        if raw.len() != HEADER + declared || (!extended_a2 && !disc_final && declared != expected) {
            return Err(Error::format(format!(
                "DNAS operation {operation:08X}: body of {declared} bytes, expected {expected}"
            )));
        }
        let body = &raw[HEADER..];
        match canonical(operation) {
            CLIENT_CONNECT if body[..4] != [0, 2, 0, 5] => {
                return Err(Error::format("unexpected C1 parameter at 0x28"));
            }
            SERVER_PROOF if body[..2] != [2, 1] => {
                return Err(Error::format("unexpected S2 marker"));
            }
            SERVER_FINAL if body[1..5] != [0, 0, 0, 32] => {
                return Err(Error::format("unexpected S3 result length"));
            }
            _ => {}
        }
        Ok(Self { raw: raw.to_vec() })
    }

    /// A message with `header`'s metadata, `operation` and `body`.
    pub(crate) fn make(header: &[u8], operation: u32, body: &[u8]) -> Result<Self, Error> {
        let mut raw = Vec::with_capacity(HEADER + body.len());
        raw.extend_from_slice(&header[..HEADER]);
        raw[0..4].copy_from_slice(&operation.to_be_bytes());
        raw[36..40].copy_from_slice(&(body.len() as u32).to_be_bytes());
        raw.extend_from_slice(body);
        Self::parse(&raw)
    }

    pub(crate) fn raw(&self) -> &[u8] {
        &self.raw
    }

    pub(crate) fn into_raw(self) -> Vec<u8> {
        self.raw
    }

    pub(crate) fn operation(&self) -> u32 {
        u32::from_be_bytes(self.raw[0..4].try_into().expect("4 bytes"))
    }

    pub(crate) fn header(&self) -> &[u8] {
        &self.raw[..HEADER]
    }

    pub(crate) fn body(&self) -> &[u8] {
        &self.raw[HEADER..]
    }

    pub(crate) fn session_id(&self) -> [u8; 8] {
        self.raw[27..35].try_into().expect("8 bytes")
    }

    /// The same message with its operation replaced (to move between a
    /// mode's operations and the canonical ones).
    pub(crate) fn with_operation(&self, operation: u32) -> Result<Self, Error> {
        let mut raw = self.raw.clone();
        raw[0..4].copy_from_slice(&operation.to_be_bytes());
        Self::parse(&raw)
    }

    /// Fails unless this is `operation` with a body of `length` bytes.
    pub(crate) fn expect(&self, operation: u32, length: usize) -> Result<(), Error> {
        if self.operation() != operation || self.body().len() != length {
            return Err(Error::format(format!(
                "expected DNAS operation {operation:08X} with {length} body bytes, got {:08X} with {}",
                self.operation(),
                self.body().len()
            )));
        }
        Ok(())
    }
}

/// Fails unless `later` belongs to the same session as `earlier`.
pub(crate) fn same_session(earlier: &Packet, later: &Packet) -> Result<(), Error> {
    if earlier.session_id() != later.session_id() {
        return Err(Error::format("the DNAS session ID changed"));
    }
    if earlier.header()[4..27] != later.header()[4..27]
        || earlier.header()[35] != later.header()[35]
    {
        return Err(Error::format("the DNAS session metadata changed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_map_to_the_canonical_operations() {
        assert_eq!(canonical(0x0118_8001), CLIENT_PROOF);
        assert_eq!(canonical(0x0122_0005), SERVER_CONNECT);
        assert_eq!(in_mode(SERVER_PROOF, 0x18).unwrap(), 0x0118_8006);
        assert_eq!(in_mode(SERVER_CONNECT, 0x22).unwrap(), 0x0122_0005);
        assert!(in_mode(CLIENT_FINAL, 0x10).is_err());
    }

    #[test]
    fn lengths_are_checked() {
        assert_eq!(body_length(CLIENT_CONNECT).unwrap(), 268);
        assert_eq!(body_length(SERVER_FINAL).unwrap(), 37);
        let header = [0u8; HEADER];
        assert!(Packet::make(&header, CLIENT_FINAL, &[1, 2, 3, 4]).is_ok());
        assert!(Packet::make(&header, CLIENT_FINAL, &[1, 2, 3]).is_err());
        let mut s2 = vec![0u8; 130];
        assert!(Packet::make(&header, SERVER_PROOF, &s2).is_err(), "S2 starts 02 01");
        s2[..2].copy_from_slice(&[2, 1]);
        let packet = Packet::make(&header, SERVER_PROOF, &s2).unwrap();
        assert_eq!(packet.raw()[36..40], [0, 0, 0, 130]);
    }
}
