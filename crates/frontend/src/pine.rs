//! `--pine`: serves PINE (see `ps2-pine`) from the emulation thread, so
//! PCSX2 tools such as Code Designer can control the emulator.

use std::time::Duration;

use ps2_ee::EeError;
use ps2_pine::{Debugger, Endpoint, GameInfo, GsStream, Limiter, Server};
use ps2_system::System;

/// How long a paused emulator waits for a request before checking on the
/// rest of the frontend (window closed, stop requested).
const PAUSED_POLL: Duration = Duration::from_millis(10);

/// The PINE server and the debugger state it drives.
pub(crate) struct Pine {
    server: Server,
    debugger: Debugger,
}

impl Pine {
    /// Starts serving on `slot`. `title` names the game for clients; the
    /// serial comes from the inserted disc's `SYSTEM.CNF`.
    pub(crate) fn start(slot: u16, system: &System, title: &str) -> Result<Self, String> {
        let server = Server::start(Endpoint::for_slot(slot))
            .map_err(|e| format!("cannot serve PINE on {}: {e}", Endpoint::for_slot(slot)))?;
        println!("PINE: listening on {}", server.endpoint());
        let serial = system
            .bus
            .cdvd
            .disc()
            .and_then(|disc| disc.boot_path())
            .and_then(GameInfo::serial_from_boot_path)
            .unwrap_or_default();
        let mut debugger = Debugger::default();
        debugger.game = GameInfo { title: title.to_owned(), serial, ..GameInfo::default() };
        // As in PCSX2, the GS stream comes up with PINE, which advertises it.
        match GsStream::start(0) {
            Ok(stream) => {
                println!("GS stream: listening on 127.0.0.1:{}", stream.port());
                debugger.gs_stream = Some(stream);
            }
            Err(error) => println!("GS stream: not available ({error})"),
        }
        Ok(Self { server, debugger })
    }

    /// Answers waiting requests, then runs up to `cycles` EE cycles unless
    /// a client paused emulation (or a breakpoint did). Returns the run's
    /// result and the cycles actually run: 0 while paused.
    pub(crate) fn slice(&mut self, system: &mut System, cycles: u64) -> (Result<(), EeError>, u64) {
        self.debugger.serve(system, &self.server, PAUSED_POLL);
        let start = system.ee.cycles();
        let result = self.debugger.run(system, cycles);
        let ran = system.ee.cycles() - start;
        if ran >= cycles {
            self.debugger.field_done();
            self.stream_frame(system);
        }
        (result, ran)
    }

    /// Sends the displayed frame to GS stream subscribers, if there are any.
    fn stream_frame(&self, system: &mut System) {
        let Some(stream) = self.debugger.gs_stream.as_ref() else { return };
        if stream.has_subscribers() {
            if let Some(frame) = system.bus.gs.frame() {
                stream.deliver(frame.width, frame.height, frame.rgba);
            }
        }
    }

    /// Whether the client asked to run faster than the console.
    pub(crate) fn unthrottled(&self) -> bool {
        matches!(self.debugger.limiter, Limiter::Turbo | Limiter::Unlimited)
    }
}
