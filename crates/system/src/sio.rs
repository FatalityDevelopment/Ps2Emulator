//! EE serial port (SIO, `0x1000_f100..0x1000_f200`): a debug UART.
//!
//! Retail consoles have nothing attached. Transmitted bytes (`TXFIFO`,
//! the `KPUTCHAR` register) go to the debug console in the bus; the
//! receive FIFO is always empty, so `ISR` and `RXFIFO` read 0. The
//! configuration registers hold what is written. Follows PCSX2's
//! `HwRead.cpp` (`SIO_ISR`).

const BASE: u32 = 0x1000_f100;
/// Interrupt status: no received data.
const ISR: u32 = 0x1000_f130;
/// Receive FIFO (empty).
const RXFIFO: u32 = 0x1000_f1c0;
/// End of `LCR`, `LSR`, `IER`, `ISR`, `FCR`, `BGR`.
const CONFIG_END: u32 = 0x1000_f160;

/// SIO register state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sio {
    config: [u32; 6],
}

ps2_state::fields!(Sio { config });

impl Sio {
    pub(crate) fn read(&self, addr: u32) -> Option<u32> {
        match addr {
            ISR | RXFIFO => Some(0),
            BASE..CONFIG_END if addr & 0xf == 0 => Some(self.config[index(addr)]),
            _ => None,
        }
    }

    pub(crate) fn write(&mut self, addr: u32, value: u32) -> bool {
        match addr {
            ISR => {}
            BASE..CONFIG_END if addr & 0xf == 0 => self.config[index(addr)] = value,
            _ => return false,
        }
        true
    }
}

fn index(addr: u32) -> usize {
    ((addr - BASE) >> 4) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isr_reports_no_data_and_config_reads_back() {
        let mut sio = Sio::default();
        assert!(sio.write(0x1000_f140, 0x47));
        assert!(sio.write(ISR, 0xff));
        assert_eq!(sio.read(0x1000_f140), Some(0x47));
        assert_eq!(sio.read(ISR), Some(0));
        assert_eq!(sio.read(RXFIFO), Some(0));
        assert_eq!(sio.read(0x1000_f170), None);
    }
}
