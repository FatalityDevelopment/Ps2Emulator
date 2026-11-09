//! SIF (subsystem interface) registers shared between the EE and the IOP.
//!
//! Only the EE side exists so far. The IOP will use the same state with
//! mirrored semantics (`MSFLG`/`SMFLG` swap roles).

const MSCOM: u32 = 0x1000_f200;
const SMCOM: u32 = 0x1000_f210;
const MSFLG: u32 = 0x1000_f220;
const SMFLG: u32 = 0x1000_f230;
const CTRL: u32 = 0x1000_f240;
const BD6: u32 = 0x1000_f260;

/// SIF mailbox state.
#[derive(Debug, Clone, Default)]
pub struct Sif {
    /// Main (EE) to sub (IOP) command word.
    pub mscom: u32,
    /// Sub (IOP) to main (EE) command word.
    pub smcom: u32,
    /// Main to sub flags.
    pub msflg: u32,
    /// Sub to main flags.
    pub smflg: u32,
    /// Control register.
    pub ctrl: u32,
    /// BD6 register.
    pub bd6: u32,
}

impl Sif {
    pub(crate) fn read(&self, addr: u32) -> Option<u32> {
        Some(match addr {
            MSCOM => self.mscom,
            SMCOM => self.smcom,
            MSFLG => self.msflg,
            SMFLG => self.smflg,
            CTRL => self.ctrl,
            BD6 => self.bd6,
            _ => return None,
        })
    }

    /// EE-side writes: `MSFLG` bits are set, `SMFLG` bits are cleared.
    pub(crate) fn write(&mut self, addr: u32, value: u32) -> bool {
        match addr {
            MSCOM => self.mscom = value,
            MSFLG => self.msflg |= value,
            SMFLG => self.smflg &= !value,
            CTRL => self.ctrl = value,
            BD6 => self.bd6 = value,
            // SMCOM is written by the IOP only.
            _ => return false,
        }
        true
    }
}
