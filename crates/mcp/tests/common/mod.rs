//! A running emulator under a debug server, for the MCP tests.

#![allow(dead_code, unreachable_pub)]

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

use ps2_debug_server::{ExtraRoutes, Session};
use ps2_system::{BIOS_SIZE, Bios, System};

const MAIN: u32 = 0x8001_0000;
/// `addiu t0, t0, 1`, then `b .-4` with a NOP in its delay slot.
const PROGRAM: [u32; 3] = [0x2508_0001, 0x1000_fffe, 0];

pub struct Emulator {
    pub addr: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Emulator {
    pub fn start() -> Self {
        Self::start_with(None)
    }

    /// Like [`Emulator::start`], serving `extra` routes beside gRPC.
    pub fn start_with(extra: Option<ExtraRoutes>) -> Self {
        Self::start_setup(extra, |_| {})
    }

    /// Like [`Emulator::start_with`], with `setup` run on the system first.
    pub fn start_setup(extra: Option<ExtraRoutes>, setup: impl FnOnce(&mut System)) -> Self {
        let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
        for (k, word) in PROGRAM.iter().enumerate() {
            let at = (MAIN & 0x1fff_ffff) as usize + 4 * k;
            system.bus.ram.as_mut_slice()[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
        system.ee.cop0_mut().write(12, 0x7000_0000);
        system.ee.set_pc(MAIN);
        setup(&mut system);
        let mut session = Session::start_with("127.0.0.1:0".parse().unwrap(), extra).unwrap();
        let addr = session.server.local_addr().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let field = system.timing().field_cycles;
                while !stop.load(Ordering::Relaxed) {
                    session.run_field(&mut system, field, &stop).unwrap();
                }
            })
        };
        Self { addr, stop, thread: Some(thread) }
    }
}

impl Drop for Emulator {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}
