//! The GS stream: a push-only TCP server that sends the displayed frame to
//! every subscriber as JPEG, beside PINE (which reports its port).
//!
//! Follows the PCSX2 fork Code Designer uses (`GSStreamServer.cpp`): the
//! listener binds `127.0.0.1` on a port the OS picks; each frame is
//!
//! ```text
//! u32 size       bytes after this field (header + payload)
//! u8  type       1 = frame
//! u32 frame      frame number, from 0
//! u16 width
//! u16 height
//! u8  codec      1 = MJPEG (a complete JPEG)
//! u8  flags      0
//! payload
//! ```
//!
//! all little-endian, JPEG quality 80. Frames go through a single slot to
//! an encoder thread: a frame waiting when the next arrives is replaced
//! (and counted as dropped), so a slow subscriber never stalls emulation.
//! A subscriber whose writes fail or stall past 250 ms is disconnected.

use std::{
    io::{self, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};

use jpeg_encoder::{ColorType, Encoder};

const MSG_FRAME: u8 = 1;
const CODEC_MJPEG: u8 = 1;
const JPEG_QUALITY: u8 = 80;
/// Header bytes after the size field.
const HEADER_AFTER_SIZE: usize = 1 + 4 + 2 + 2 + 1 + 1;
const SEND_TIMEOUT: Duration = Duration::from_millis(250);

/// Counters reported by `MsgGSStreamGetStatus`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GsStreamStats {
    /// Connected subscribers.
    pub subscribers: u32,
    /// Frames sent.
    pub delivered: u32,
    /// Frames replaced before they could be encoded.
    pub dropped: u32,
}

/// A frame waiting for the encoder.
struct Pending {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

#[derive(Default)]
struct Shared {
    subscribers: Mutex<Vec<TcpStream>>,
    count: AtomicU32,
    delivered: AtomicU32,
    dropped: AtomicU32,
    pending: Mutex<Option<Pending>>,
    wake: Condvar,
}

/// A running GS stream server.
pub struct GsStream {
    port: u16,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for GsStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GsStream").field("port", &self.port).field("stats", &self.stats()).finish()
    }
}

impl GsStream {
    /// Starts listening on `127.0.0.1:port` (0: a free port).
    pub fn start(port: u16) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        let port = listener.local_addr()?.port();
        let shared = Arc::new(Shared::default());
        let accepting = Arc::clone(&shared);
        thread::Builder::new().name("gs-stream-accept".into()).spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_write_timeout(Some(SEND_TIMEOUT));
                let mut subscribers = accepting.subscribers.lock().expect("not poisoned");
                subscribers.push(stream);
                accepting.count.store(subscribers.len() as u32, Ordering::Release);
            }
        })?;
        let encoding = Arc::clone(&shared);
        thread::Builder::new()
            .name("gs-stream-encode".into())
            .spawn(move || encode_loop(&encoding))?;
        Ok(Self { port, shared })
    }

    /// The port subscribers connect to.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Whether anyone is subscribed (cheap; frames are only worth building
    /// when this is true).
    pub fn has_subscribers(&self) -> bool {
        self.shared.count.load(Ordering::Acquire) > 0
    }

    /// Current counters.
    pub fn stats(&self) -> GsStreamStats {
        GsStreamStats {
            subscribers: self.shared.count.load(Ordering::Acquire),
            delivered: self.shared.delivered.load(Ordering::Acquire),
            dropped: self.shared.dropped.load(Ordering::Acquire),
        }
    }

    /// Queues a frame of `width` × `height` RGBA pixels (row-major) for the
    /// subscribers, replacing one still waiting.
    pub fn deliver(&self, width: u32, height: u32, rgba: Vec<u8>) {
        let valid = width > 0 && height > 0 && width <= 0xffff && height <= 0xffff;
        if !valid || rgba.len() != (width * height * 4) as usize {
            return;
        }
        let mut pending = self.shared.pending.lock().expect("not poisoned");
        if pending.replace(Pending { width, height, rgba }).is_some() {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.shared.wake.notify_one();
    }
}

/// Encodes waiting frames and sends them to every subscriber.
fn encode_loop(shared: &Shared) {
    let mut index = 0u32;
    loop {
        let frame = {
            let mut pending = shared.pending.lock().expect("not poisoned");
            loop {
                if let Some(frame) = pending.take() {
                    break frame;
                }
                pending = shared.wake.wait(pending).expect("not poisoned");
            }
        };
        let Some(message) = encode_frame(&frame, index) else { continue };
        index = index.wrapping_add(1);
        let mut subscribers = shared.subscribers.lock().expect("not poisoned");
        subscribers.retain_mut(|stream| stream.write_all(&message).is_ok());
        shared.count.store(subscribers.len() as u32, Ordering::Release);
        shared.delivered.fetch_add(1, Ordering::Relaxed);
    }
}

/// A complete stream message for `frame`, or `None` if encoding failed.
fn encode_frame(frame: &Pending, index: u32) -> Option<Vec<u8>> {
    let mut jpeg = Vec::new();
    let encoder = Encoder::new(&mut jpeg, JPEG_QUALITY);
    encoder.encode(&frame.rgba, frame.width as u16, frame.height as u16, ColorType::Rgba).ok()?;
    let mut message = Vec::with_capacity(4 + HEADER_AFTER_SIZE + jpeg.len());
    message.extend_from_slice(&((HEADER_AFTER_SIZE + jpeg.len()) as u32).to_le_bytes());
    message.push(MSG_FRAME);
    message.extend_from_slice(&index.to_le_bytes());
    message.extend_from_slice(&(frame.width as u16).to_le_bytes());
    message.extend_from_slice(&(frame.height as u16).to_le_bytes());
    message.push(CODEC_MJPEG);
    message.push(0);
    message.extend_from_slice(&jpeg);
    Some(message)
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn subscribers_receive_framed_jpegs() {
        let stream = GsStream::start(0).unwrap();
        assert!(stream.port() > 0 && !stream.has_subscribers());
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, stream.port())).unwrap();
        while !stream.has_subscribers() {
            thread::sleep(Duration::from_millis(5));
        }
        let (width, height) = (32, 16);
        let rgba: Vec<u8> = (0..width * height).flat_map(|n| [n as u8, 0x80, 0x40, 0xff]).collect();
        stream.deliver(width, height, rgba);

        let mut header = [0u8; 15];
        client.read_exact(&mut header).unwrap();
        let size = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
        assert_eq!(header[4], MSG_FRAME);
        assert_eq!(u32::from_le_bytes(header[5..9].try_into().unwrap()), 0, "first frame");
        assert_eq!(u16::from_le_bytes([header[9], header[10]]), 32);
        assert_eq!(u16::from_le_bytes([header[11], header[12]]), 16);
        assert_eq!((header[13], header[14]), (CODEC_MJPEG, 0));
        let mut jpeg = vec![0u8; size - HEADER_AFTER_SIZE];
        client.read_exact(&mut jpeg).unwrap();
        assert_eq!(&jpeg[..2], &[0xff, 0xd8], "SOI");
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xff, 0xd9], "EOI");
        while stream.stats().delivered == 0 {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(stream.stats().subscribers, 1);
    }

    #[test]
    fn a_waiting_frame_is_replaced_and_counted() {
        // No encoder thread: frames stay in the slot.
        let stream = GsStream { port: 0, shared: Arc::new(Shared::default()) };
        stream.deliver(1, 1, vec![0; 4]);
        stream.deliver(1, 1, vec![1; 4]);
        assert_eq!(stream.stats().dropped, 1);
        stream.deliver(2, 2, vec![0; 4]); // wrong size: ignored
        stream.deliver(0, 1, Vec::new());
        assert_eq!(stream.stats().dropped, 1);
        let waiting = stream.shared.pending.lock().unwrap().take().unwrap();
        assert_eq!(waiting.rgba, [1; 4], "the newest frame wins");
    }
}
