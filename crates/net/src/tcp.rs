//! A TCP connection from the PS2, terminated here and continued over a
//! host socket.
//!
//! The PS2 side is a small TCP endpoint: it acknowledges every segment it
//! receives in order (and repeats its acknowledgement otherwise), sends at
//! most the PS2's advertised window, and retransmits the oldest
//! unacknowledged segment when nothing is acknowledged for a while.

use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::{Ipv4Addr, Shutdown, TcpStream},
    time::{Duration, Instant},
};

use crate::packet::{TCP_ACK, TCP_FIN, TCP_PSH, TCP_RST, TCP_SYN, Tcp, TcpHeader, tcp};

/// Our MSS: a full Ethernet frame.
pub(crate) const MSS: u16 = 1460;
/// The window we advertise.
const WINDOW: u16 = 0xffff;
/// The PS2's MSS when it sends none (RFC 1122).
const DEFAULT_MSS: u16 = 536;
/// Unacknowledged data kept for the PS2 at most.
const MAX_IN_FLIGHT: usize = 64 * 1024;
const RETRANSMIT_AFTER: Duration = Duration::from_millis(300);
const MAX_RETRANSMITS: u32 = 12;

/// Whether sequence number `a` is after `b`.
fn after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// One end of the conversation as the PS2 sees it.
pub(crate) type Endpoint = (Ipv4Addr, u16);

/// A proxied connection.
#[derive(Debug)]
pub(crate) struct Session {
    /// The PS2's address and port.
    pub(crate) ps2: Endpoint,
    /// The address and port the PS2 connected to.
    pub(crate) remote: Endpoint,
    /// The host connection, once made.
    stream: Option<TcpStream>,
    /// The next sequence number expected from the PS2.
    ps2_next: u32,
    /// Our oldest unacknowledged sequence number.
    send_base: u32,
    /// Our next sequence number.
    send_next: u32,
    /// Whether our SYN is unacknowledged.
    syn_pending: bool,
    /// Host data sent to the PS2 and not yet acknowledged.
    unacked: VecDeque<u8>,
    ps2_window: usize,
    ps2_mss: usize,
    /// PS2 data the host socket has not taken yet.
    to_host: Vec<u8>,
    host_eof: bool,
    fin_sent: bool,
    fin_acked: bool,
    ps2_fin: bool,
    host_shut: bool,
    last_progress: Instant,
    retransmits: u32,
    /// Set once the connection is over (closed or reset).
    pub(crate) done: bool,
}

impl Session {
    /// A connection for the PS2's `syn`; the host connection follows with
    /// [`connected`](Self::connected).
    pub(crate) fn new(ps2: Endpoint, remote: Endpoint, syn: &Tcp<'_>, isn: u32) -> Self {
        Self {
            ps2,
            remote,
            stream: None,
            ps2_next: syn.seq.wrapping_add(1),
            send_base: isn,
            send_next: isn,
            syn_pending: false,
            unacked: VecDeque::new(),
            ps2_window: usize::from(syn.window),
            ps2_mss: usize::from(syn.mss.unwrap_or(DEFAULT_MSS).clamp(64, MSS)),
            to_host: Vec::new(),
            host_eof: false,
            fin_sent: false,
            fin_acked: false,
            ps2_fin: false,
            host_shut: false,
            last_progress: Instant::now(),
            retransmits: 0,
            done: false,
        }
    }

    /// A segment to the PS2.
    fn segment(&self, seq: u32, flags: u8, mss: Option<u16>, data: &[u8]) -> Vec<u8> {
        let header = TcpHeader {
            source: self.remote,
            destination: self.ps2,
            seq,
            ack: self.ps2_next,
            flags,
            window: WINDOW,
            mss,
        };
        tcp(&header, data)
    }

    /// The host connection succeeded or failed; returns the segment for
    /// the PS2 (SYN-ACK or RST).
    pub(crate) fn connected(&mut self, stream: io::Result<TcpStream>) -> Vec<u8> {
        match stream.and_then(|stream| stream.set_nonblocking(true).map(|()| stream)) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                self.stream = Some(stream);
                self.syn_pending = true;
                self.send_next = self.send_base.wrapping_add(1);
                self.last_progress = Instant::now();
                self.segment(self.send_base, TCP_SYN | TCP_ACK, Some(MSS), &[])
            }
            Err(_) => {
                self.done = true;
                self.segment(0, TCP_RST | TCP_ACK, None, &[])
            }
        }
    }

    /// Handles a segment from the PS2; returns segments to send back.
    pub(crate) fn handle_ps2(&mut self, segment: &Tcp<'_>) -> Vec<Vec<u8>> {
        if segment.flags & TCP_RST != 0 {
            self.done = true;
            return Vec::new();
        }
        if self.stream.is_none() {
            return Vec::new(); // still connecting: the PS2 will retry
        }
        if segment.flags & TCP_ACK != 0 {
            self.acknowledged(segment.ack);
        }
        self.ps2_window = usize::from(segment.window);
        let mut reply = false;
        if segment.flags & TCP_SYN != 0 {
            reply = true; // a repeated SYN: our SYN-ACK was lost
            if self.syn_pending {
                return vec![self.segment(self.send_base, TCP_SYN | TCP_ACK, Some(MSS), &[])];
            }
        }
        if !segment.data.is_empty() {
            reply = true;
            if segment.seq == self.ps2_next && !self.ps2_fin {
                self.to_host.extend_from_slice(segment.data);
                self.ps2_next = self.ps2_next.wrapping_add(segment.data.len() as u32);
            }
        }
        if segment.flags & TCP_FIN != 0 {
            reply = true;
            let fin_seq = segment.seq.wrapping_add(segment.data.len() as u32);
            if fin_seq == self.ps2_next && !self.ps2_fin {
                self.ps2_fin = true;
                self.ps2_next = self.ps2_next.wrapping_add(1);
            }
        }
        if reply { vec![self.segment(self.send_next, TCP_ACK, None, &[])] } else { Vec::new() }
    }

    /// The PS2 acknowledged everything before `ack`.
    fn acknowledged(&mut self, ack: u32) {
        if !after(ack, self.send_base) || after(ack, self.send_next) {
            return;
        }
        let mut advance = ack.wrapping_sub(self.send_base) as usize;
        if self.syn_pending {
            self.syn_pending = false;
            advance -= 1;
        }
        let data = advance.min(self.unacked.len());
        self.unacked.drain(..data);
        advance -= data;
        if self.fin_sent && advance > 0 {
            self.fin_acked = true;
        }
        self.send_base = ack;
        self.last_progress = Instant::now();
        self.retransmits = 0;
    }

    /// Moves data both ways and retransmits; returns segments for the PS2.
    pub(crate) fn poll(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if self.done || self.stream.is_none() || self.syn_pending && !self.retransmit_due() {
            return out;
        }
        if self.syn_pending {
            self.retransmits += 1;
            self.last_progress = Instant::now();
            out.push(self.segment(self.send_base, TCP_SYN | TCP_ACK, Some(MSS), &[]));
            self.give_up_if_exhausted(&mut out);
            return out;
        }
        if self.flush_to_host().is_err() {
            return self.reset();
        }
        if let Err(()) = self.read_from_host(&mut out) {
            return self.reset();
        }
        // The FIN follows the host's last data.
        if self.host_eof && !self.fin_sent {
            self.fin_sent = true;
            out.push(self.segment(self.send_next, TCP_FIN | TCP_ACK, None, &[]));
            self.send_next = self.send_next.wrapping_add(1);
        }
        if self.send_next != self.send_base && self.retransmit_due() {
            self.retransmits += 1;
            self.last_progress = Instant::now();
            if self.unacked.is_empty() {
                out.push(self.segment(self.send_base, TCP_FIN | TCP_ACK, None, &[]));
            } else {
                let length = self.unacked.len().min(self.ps2_mss);
                let data: Vec<u8> = self.unacked.iter().take(length).copied().collect();
                out.push(self.segment(self.send_base, TCP_ACK | TCP_PSH, None, &data));
            }
            self.give_up_if_exhausted(&mut out);
        }
        if self.fin_acked && self.ps2_fin {
            self.done = true;
        }
        out
    }

    fn retransmit_due(&self) -> bool {
        self.last_progress.elapsed() >= RETRANSMIT_AFTER
    }

    fn give_up_if_exhausted(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.retransmits > MAX_RETRANSMITS {
            out.clear();
            out.extend(self.reset());
        }
    }

    /// Aborts the connection; returns the RST for the PS2.
    fn reset(&mut self) -> Vec<Vec<u8>> {
        self.done = true;
        if let Some(stream) = &self.stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
        vec![self.segment(self.send_next, TCP_RST | TCP_ACK, None, &[])]
    }

    /// Writes waiting PS2 data to the host; shuts down its write side once
    /// the PS2 has finished.
    fn flush_to_host(&mut self) -> io::Result<()> {
        let stream = self.stream.as_mut().expect("connected");
        while !self.to_host.is_empty() {
            match stream.write(&self.to_host) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.to_host.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if self.ps2_fin && !self.host_shut {
            self.host_shut = true;
            let _ = stream.shutdown(Shutdown::Write);
        }
        Ok(())
    }

    /// Reads host data the PS2 has room for and sends it on.
    fn read_from_host(&mut self, out: &mut Vec<Vec<u8>>) -> Result<(), ()> {
        let mut buffer = [0u8; MSS as usize];
        while !self.host_eof {
            let room = self.ps2_window.min(MAX_IN_FLIGHT).saturating_sub(self.unacked.len());
            if room == 0 {
                break;
            }
            let length = room.min(self.ps2_mss);
            let stream = self.stream.as_mut().expect("connected");
            match stream.read(&mut buffer[..length]) {
                Ok(0) => self.host_eof = true,
                Ok(n) => {
                    out.push(self.segment(self.send_next, TCP_ACK | TCP_PSH, None, &buffer[..n]));
                    if self.unacked.is_empty() {
                        self.last_progress = Instant::now();
                    }
                    self.unacked.extend(&buffer[..n]);
                    self.send_next = self.send_next.wrapping_add(n as u32);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(()),
            }
        }
        Ok(())
    }
}

/// The RST answering `segment`, which belongs to no connection.
pub(crate) fn reset_for(ps2: Endpoint, remote: Endpoint, segment: &Tcp<'_>) -> Vec<u8> {
    let length = segment.data.len() as u32
        + u32::from(segment.flags & TCP_SYN != 0)
        + u32::from(segment.flags & TCP_FIN != 0);
    let (seq, ack, flags) = if segment.flags & TCP_ACK != 0 {
        (segment.ack, 0, TCP_RST)
    } else {
        (0, segment.seq.wrapping_add(length), TCP_RST | TCP_ACK)
    };
    let header =
        TcpHeader { source: remote, destination: ps2, seq, ack, flags, window: 0, mss: None };
    tcp(&header, &[])
}
