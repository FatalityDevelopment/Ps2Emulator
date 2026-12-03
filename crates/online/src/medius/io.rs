//! Medius message fields: little-endian integers and fixed-width,
//! NUL-padded ASCII strings.

/// Reads fields from a message. A field that runs past the end reads as
/// zeros (the cursor still moves by its width), so a short or unexpected
/// message never ends a connection.
#[derive(Debug, Clone)]
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.at)
    }

    pub(crate) fn bytes(&mut self, count: usize) -> Vec<u8> {
        let mut out = vec![0u8; count];
        let available = self.remaining().min(count);
        if available > 0 {
            out[..available].copy_from_slice(&self.data[self.at..self.at + available]);
        }
        self.at += count;
        out
    }

    fn array<const N: usize>(&mut self) -> [u8; N] {
        self.bytes(N).try_into().expect("N bytes")
    }

    pub(crate) fn i32(&mut self) -> i32 {
        i32::from_le_bytes(self.array())
    }

    pub(crate) fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.array())
    }

    /// A string field `width` bytes wide, up to its first NUL.
    pub(crate) fn string(&mut self, width: usize) -> String {
        let field = self.bytes(width);
        let end = field.iter().position(|&b| b == 0).unwrap_or(width);
        String::from_utf8_lossy(&field[..end]).into_owned()
    }

    pub(crate) fn skip(&mut self, count: usize) {
        self.at += count;
    }
}

/// Builds a message from fields.
#[derive(Debug, Clone, Default)]
pub(crate) struct Writer {
    data: Vec<u8>,
}

impl Writer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn u8(&mut self, value: u8) -> &mut Self {
        self.data.push(value);
        self
    }

    pub(crate) fn u16(&mut self, value: u16) -> &mut Self {
        self.data.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub(crate) fn i32(&mut self, value: i32) -> &mut Self {
        self.data.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub(crate) fn u32(&mut self, value: u32) -> &mut Self {
        self.data.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub(crate) fn bytes(&mut self, value: &[u8]) -> &mut Self {
        self.data.extend_from_slice(value);
        self
    }

    /// `value` in a field `width` bytes wide, cut to leave a NUL.
    pub(crate) fn string(&mut self, value: &str, width: usize) -> &mut Self {
        let bytes: Vec<u8> =
            value.chars().map(|c| if c.is_ascii() { c as u8 } else { b'?' }).collect();
        let length = bytes.len().min(width.saturating_sub(1));
        self.data.extend_from_slice(&bytes[..length]);
        self.pad(width - length)
    }

    pub(crate) fn pad(&mut self, count: usize) -> &mut Self {
        self.data.resize(self.data.len() + count, 0);
        self
    }

    pub(crate) fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.data)
    }
}

/// Field widths of the old (v108) Medius protocol.
pub(crate) mod width {
    pub(crate) const MESSAGE_ID: usize = 21;
    pub(crate) const SESSION_KEY: usize = 17;
    pub(crate) const ACCESS_KEY: usize = 17;
    pub(crate) const ACCOUNT_NAME: usize = 32;
    pub(crate) const ACCOUNT_STATS: usize = 256;
    pub(crate) const PASSWORD: usize = 32;
    pub(crate) const PLAYER_NAME: usize = 32;
    pub(crate) const APP_NAME: usize = 32;
    pub(crate) const CLAN_NAME: usize = 32;
    pub(crate) const CLAN_MESSAGE: usize = 200;
    pub(crate) const WORLD_PASSWORD: usize = 32;
    pub(crate) const GAME_NAME: usize = 64;
    pub(crate) const GAME_PASSWORD: usize = 32;
    pub(crate) const CHAT_MESSAGE: usize = 64;
    pub(crate) const POLICY: usize = 256;
    pub(crate) const IP: usize = 20;
    pub(crate) const NET_ADDRESS: usize = 16;
    pub(crate) const VERSION_SERVER: usize = 56;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_fixed_width_and_nul_terminated() {
        let data = Writer::new().string("ABC", 5).string("TOOLONG", 4).u32(7).finish();
        assert_eq!(data, b"ABC\0\0TOO\0\x07\0\0\0");
        let mut r = Reader::new(&data);
        assert_eq!(r.string(5), "ABC");
        assert_eq!(r.string(4), "TOO");
        assert_eq!(r.u32(), 7);
    }

    #[test]
    fn short_messages_read_as_zeros() {
        let mut r = Reader::new(&[1, 2]);
        assert_eq!(r.u32(), 0x0201);
        assert_eq!(r.u32(), 0);
        assert_eq!(r.string(8), "");
        assert_eq!(r.remaining(), 0);
    }
}
