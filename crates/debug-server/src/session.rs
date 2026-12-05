//! Running the emulator under the debug server: the loop a frontend calls
//! instead of [`System::run`] when `--debug-server` is given.

use std::{
    io,
    net::SocketAddr,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use ps2_debug::Debugger;
use ps2_ee::EeError;
use ps2_system::System;

use crate::{Server, transport::ExtraRoutes};

/// Slices per field while a client is active: its requests wait at most
/// this fraction of a field of emulated time to be served.
const SLICES_PER_FIELD: u64 = 1024;
/// A client counts as active this long after its last request. Without an
/// active client a field runs in one slice (as without a server), so a
/// listening server costs nothing; the first request after a quiet spell
/// waits for the field to end.
const ACTIVE_WINDOW: Duration = Duration::from_millis(250);
/// How long a paused emulator waits for a request before checking whether
/// it should stop.
const PAUSED_WAIT: Duration = Duration::from_millis(20);

/// A debug server and the debugger it drives.
#[derive(Debug)]
pub struct Session {
    /// The server.
    pub server: Server,
    /// The debugger state clients control.
    pub debugger: Debugger,
}

impl Session {
    /// Starts a server on `addr`, not paused.
    pub fn start(addr: SocketAddr) -> io::Result<Self> {
        Self::start_with(addr, None)
    }

    /// Like [`Session::start`], also serving the HTTP routes `extra` builds
    /// (see [`Server::start_with`]).
    pub fn start_with(addr: SocketAddr, extra: Option<ExtraRoutes>) -> io::Result<Self> {
        Ok(Self { server: Server::start_with(addr, extra)?, debugger: Debugger::new() })
    }

    /// Emulates `cycles` EE cycles (a field), serving requests between
    /// slices: the whole field while no client is active, a 1024th of it
    /// while one is (see [`ACTIVE_WINDOW`]). While paused it waits for requests instead,
    /// until resumed or `stop` is set; the field then continues. Counts the
    /// field when done (frame advance, `Frames` subscribers). An emulation
    /// error pauses and is returned.
    pub fn run_field(
        &mut self,
        system: &mut System,
        cycles: u64,
        stop: &AtomicBool,
    ) -> Result<(), EeError> {
        let short = (cycles / SLICES_PER_FIELD).max(1);
        self.server.field_start(system);
        // The field is counted in cycles run, not up to a cycle count: a
        // save state loaded between slices moves the EE's clock (back, to
        // when it was saved), and the field must still end on time.
        let mut left = cycles;
        loop {
            self.server.serve(system, &mut self.debugger);
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            if self.debugger.paused() {
                self.server.serve_waiting(system, &mut self.debugger, PAUSED_WAIT);
                continue;
            }
            if left == 0 {
                break;
            }
            let slice = if self.server.active(ACTIVE_WINDOW) { short } else { left };
            let before = system.ee.cycles();
            let result = self.debugger.run(system, slice.min(left));
            left -= system.ee.cycles().saturating_sub(before).min(left);
            if let Err(error) = result {
                self.server.publish_events(&mut self.debugger);
                return Err(error);
            }
        }
        self.debugger.field_done(system);
        self.server.field_done(system);
        self.server.publish_events(&mut self.debugger);
        Ok(())
    }

    /// Sends console text to subscribers (the frontend still prints it).
    pub fn console(&self, ee: &[u8], iop: &[u8]) {
        self.server.console(false, ee);
        self.server.console(true, iop);
    }
}
