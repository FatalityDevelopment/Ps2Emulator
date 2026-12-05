//! Save states: the whole machine at an instruction boundary.
//!
//! [`System::save_state`] encodes every component (see [`ps2_state`] for
//! what a state holds and what stays with the host); [`System::load_state`]
//! puts it back into a running system, which then runs on exactly as the
//! saved one would have. The host's parts stay as they are in the system
//! loaded into: the renderer (CPU or GPU) and its thread, the disc, memory
//! cards, the hard disk image, the network and debugger state.
//!
//! The format is a header (magic, version) followed by one named section
//! per component, so a state from another build fails with the name of the
//! part that no longer matches. A state saved with one BIOS does not load
//! with another: the BIOS is not in the state, and the kernel in RAM came
//! from it.

use ps2_ee::Recompiler;
use ps2_state::{Error, Reader, State, Writer};

use crate::{System, bus::SystemBus};

/// Identifies a save state file.
pub const MAGIC: &[u8; 8] = b"PS2STATE";
/// Format version, raised whenever a component's state changes shape.
pub const VERSION: u32 = 1;

/// A save state that cannot be loaded; the system is left as it was.
pub type StateError = Error;

/// 64-bit FNV-1a, identifying the BIOS a state was saved with.
fn fingerprint(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

impl System {
    /// Encodes the whole machine. Takes `&mut self` because the renderer
    /// finishes the work it was given (on its thread or the GPU) first.
    pub fn save_state(&mut self) -> Vec<u8> {
        let mut w = Writer::new();
        w.bytes(MAGIC);
        VERSION.save(&mut w);
        w.section("machine", |w| {
            fingerprint(self.bus.bios()).save(w);
            (self.timing.field_cycles, self.timing.vblank_cycles).save(w);
            self.int0.save(w);
        });
        w.section("ee", |w| self.ee.save(w));
        w.section("iop", |w| self.iop.save(w));
        self.bus.save_state(&mut w);
        w.into_bytes()
    }

    /// Replaces the machine with a state from [`System::save_state`]. On
    /// error nothing changes.
    pub fn load_state(&mut self, bytes: &[u8]) -> Result<(), StateError> {
        let body = state_body(bytes)?;
        // The BIOS first: nothing loads with another.
        Reader::new(body).section("machine", |r| {
            let mut bios = 0u64;
            bios.load(r)?;
            if bios != fingerprint(self.bus.bios()) {
                return Err(Error::invalid("the state was saved with another BIOS"));
            }
            r.bytes(r.remaining())?;
            Ok(())
        })?;
        // Anything else wrong shows part way (a corrupt state, another
        // disc): what was there is put back.
        let backup = self.save_state();
        if let Err(error) = self.load_body(body) {
            state_body(&backup)
                .and_then(|backup| self.load_body(backup))
                .expect("a state just saved loads");
            return Err(error);
        }
        Ok(())
    }

    fn load_body(&mut self, body: &[u8]) -> Result<(), StateError> {
        let mut r = Reader::new(body);
        r.section("machine", |r| {
            let mut bios = 0u64;
            bios.load(r)?;
            let mut timing = (0u64, 0u64);
            timing.load(r)?;
            (self.timing.field_cycles, self.timing.vblank_cycles) = timing;
            self.int0.load(r)
        })?;
        r.section("ee", |r| self.ee.load(r))?;
        r.section("iop", |r| self.iop.load(r))?;
        self.bus.load_state(&mut r)?;
        if r.remaining() != 0 {
            return Err(Error::invalid("data past the last part"));
        }
        // Code compiled from the old RAM is gone. Nothing else is touched:
        // the run goes on exactly as the saved one would have.
        self.recompiler =
            if self.recompiler.is_enabled() { Recompiler::new() } else { Recompiler::disabled() };
        Ok(())
    }
}

/// What follows the header of a state, if it is one this build reads.
fn state_body(bytes: &[u8]) -> Result<&[u8], StateError> {
    let mut r = Reader::new(bytes);
    if r.bytes(MAGIC.len()).ok() != Some(MAGIC.as_slice()) {
        return Err(Error::invalid("not a PS2 save state"));
    }
    let mut version = 0u32;
    version.load(&mut r)?;
    if version != VERSION {
        return Err(Error::invalid(format!(
            "a version {version} save state; this build reads version {VERSION}"
        )));
    }
    Ok(&bytes[MAGIC.len() + 4..])
}

impl SystemBus {
    /// Appends every device on the EE and IOP buses, each in its own part.
    fn save_state(&mut self, w: &mut Writer) {
        w.section("memory", |w| {
            self.ram.save(w);
            self.iop_ram.save(w);
            self.iop_scratchpad.save(w);
            self.iop_cache_control.save(w);
        });
        w.section("scheduler", |w| {
            self.scheduler.save(w);
            (self.now, self.last_events, self.idle, self.iop_lines_dirty).save(w);
        });
        w.section("intc", |w| {
            self.intc.save(w);
            self.iop_intc.save(w);
        });
        w.section("dmac", |w| {
            self.dmac.save(w);
            self.vif_dma.save(w);
            self.gif_dma.save(w);
            self.ipu_to_last_block.save(w);
        });
        w.section("timers", |w| {
            self.timers.save(w);
            self.iop_timers.save(w);
        });
        w.section("ee-devices", |w| {
            self.gif.save(w);
            self.sio.save(w);
            self.ssbus.save(w);
            self.sif.save(w);
            self.mch.save(w);
            self.dve.save(w);
        });
        let graphics = self.graphics.get();
        w.section("gs", |w| graphics.gs.save_state(w));
        // The order of the arrays the units were kept in.
        w.section("vu", |w| {
            self.vu0_memory.save(w);
            graphics.vu1_memory.save(w);
            self.vu0.save(w);
            graphics.vu1.save(w);
            self.vif.save(w);
        });
        w.section("ipu", |w| self.ipu.save(w));
        w.section("iop-dma", |w| {
            self.iop_dma.save(w);
            self.sif_dma.save(w);
        });
        w.section("cdvd", |w| self.cdvd.save(w));
        w.section("spu2", |w| self.spu2.save(w));
        w.section("sio2", |w| self.sio2.save(w));
        w.section("dev9", |w| self.dev9.save(w));
    }

    /// Reads what [`SystemBus::save_state`] wrote.
    fn load_state(&mut self, r: &mut Reader<'_>) -> Result<(), Error> {
        r.section("memory", |r| {
            self.ram.load(r)?;
            self.iop_ram.load(r)?;
            self.iop_scratchpad.load(r)?;
            self.iop_cache_control.load(r)
        })?;
        r.section("scheduler", |r| {
            self.scheduler.load(r)?;
            self.now.load(r)?;
            self.last_events.load(r)?;
            self.idle.load(r)?;
            self.iop_lines_dirty.load(r)
        })?;
        r.section("intc", |r| {
            self.intc.load(r)?;
            self.iop_intc.load(r)
        })?;
        r.section("dmac", |r| {
            self.dmac.load(r)?;
            self.vif_dma.load(r)?;
            self.gif_dma.load(r)?;
            self.ipu_to_last_block.load(r)
        })?;
        r.section("timers", |r| {
            self.timers.load(r)?;
            self.iop_timers.load(r)
        })?;
        r.section("ee-devices", |r| {
            self.gif.load(r)?;
            self.sio.load(r)?;
            self.ssbus.load(r)?;
            self.sif.load(r)?;
            self.mch.load(r)?;
            self.dve.load(r)
        })?;
        let graphics = self.graphics.get();
        r.section("gs", |r| graphics.gs.load_state(r))?;
        r.section("vu", |r| {
            self.vu0_memory.load(r)?;
            graphics.vu1_memory.load(r)?;
            self.vu0.load(r)?;
            graphics.vu1.load(r)?;
            self.vif.load(r)
        })?;
        self.graphics.resync();
        r.section("ipu", |r| self.ipu.load(r))?;
        r.section("iop-dma", |r| {
            self.iop_dma.load(r)?;
            self.sif_dma.load(r)
        })?;
        r.section("cdvd", |r| self.cdvd.load(r))?;
        r.section("spu2", |r| self.spu2.load(r))?;
        r.section("sio2", |r| self.sio2.load(r))?;
        r.section("dev9", |r| self.dev9.load(r))
    }
}
