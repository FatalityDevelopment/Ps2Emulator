//! An emulator thread running under a debug session, for protocol tests.

#![allow(dead_code)]

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

use ps2_debug_server::Session;
use ps2_system::{BIOS_SIZE, Bios, System};

/// Where the test program starts: a loop counting `t0` up.
pub(crate) const MAIN: u32 = 0x8001_0000;
/// `addiu t0, t0, 1`, then `b .-4` with a NOP in its delay slot.
pub(crate) const PROGRAM: [u32; 3] = [0x2508_0001, 0x1000_fffe, 0];

/// An emulator thread serving the protocol.
pub(crate) struct Emulator {
    pub(crate) addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Emulator {
    /// Runs the test program (or the BIOS at `PS2_BIOS`, if `bios` and
    /// set) under a session on a free port.
    pub(crate) fn start(bios: bool) -> Self {
        Self::start_with(bios, |_| {})
    }

    /// [`Emulator::start`], with `setup` run on the system first.
    pub(crate) fn start_with(bios: bool, setup: impl FnOnce(&mut System)) -> Self {
        Self::start_full(bios, setup, |_| {})
    }

    /// [`Emulator::start_with`], with `prepare` run on the session first.
    pub(crate) fn start_full(
        bios: bool,
        setup: impl FnOnce(&mut System),
        prepare: impl FnOnce(&Session),
    ) -> Self {
        let image = bios
            .then(|| std::env::var_os("PS2_BIOS"))
            .flatten()
            .map(|path| std::fs::read(path).expect("PS2_BIOS readable"));
        let real = image.is_some();
        let mut system =
            System::new(Bios::new(image.unwrap_or_else(|| vec![0; BIOS_SIZE])).unwrap());
        if !real {
            for (k, word) in PROGRAM.iter().enumerate() {
                let at = (MAIN & 0x1fff_ffff) as usize + 4 * k;
                system.bus.ram.as_mut_slice()[at..at + 4].copy_from_slice(&word.to_le_bytes());
            }
            system.ee.cop0_mut().write(12, 0x7000_0000);
            system.ee.set_pc(MAIN);
        }
        setup(&mut system);
        let mut session = Session::start("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = session.server.local_addr();
        prepare(&session);
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let field = system.timing().field_cycles;
                while !stop.load(Ordering::Relaxed) {
                    session.run_field(&mut system, field, &stop).unwrap();
                    // Console text goes to clients, as the frontend sends it.
                    let ee = system.bus.take_console_output();
                    let iop = system.bus.iop_console.take();
                    session.console(&ee, &iop);
                }
            })
        };
        Self { addr, stop, thread: Some(thread) }
    }

    pub(crate) fn url(&self) -> String {
        format!("http://{}", self.addr)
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
