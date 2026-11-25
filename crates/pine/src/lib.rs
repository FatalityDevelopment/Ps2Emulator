//! PINE: the IPC protocol PCSX2 exposes to tools, served by this emulator
//! so debuggers and cheat tools built for PCSX2 (Code Designer) can
//! control it.
//!
//! - [`Server`] listens where PCSX2 does and hands whole packets to the
//!   emulation thread;
//! - [`protocol::handle`] runs a packet's commands against the
//!   [`ps2_system::System`] and builds the reply;
//! - [`Debugger`] holds what clients control (pause, breakpoints, frame
//!   advance, controller overrides) and runs the system accordingly;
//! - [`GsStream`] pushes the displayed frame to subscribers as JPEG; PINE
//!   reports where it listens.
//!
//! The emulation thread calls [`Debugger::serve`] between slices of
//! emulation, and [`Debugger::run`] instead of [`ps2_system::System::run`].

mod debugger;
mod gs_stream;
pub mod protocol;
mod server;

use std::time::Duration;

pub use debugger::{Debugger, GameInfo, Limiter};
pub use gs_stream::{GsStream, GsStreamStats};
pub use server::{DEFAULT_SLOT, Endpoint, Request, Server};

use ps2_system::System;

impl Debugger {
    /// Answers every request waiting on `server`. While paused, also waits
    /// up to `idle` for one, so a paused emulator answers promptly without
    /// spinning.
    pub fn serve(&mut self, system: &mut System, server: &Server, idle: Duration) {
        let mut next = if self.paused() { server.next_timeout(idle) } else { server.try_next() };
        while let Some(request) = next {
            let (reply, _failure) = protocol::handle(&request.body, system, self);
            request.answer(reply);
            next = server.try_next();
        }
    }
}
