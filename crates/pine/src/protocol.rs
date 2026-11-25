//! PINE messages: decoding a packet's commands, running them against the
//! emulator and encoding the reply.
//!
//! A request is `[size: u32][opcode: u8][arguments]...`: several commands
//! may share one packet, and their results are concatenated in the reply
//! `[size: u32][status: u8][results]...`. If any command fails, the whole
//! reply is the five-byte `IPC_FAIL`. All values are little-endian.
//!
//! Opcodes 0x00..0x10 are upstream PINE; 0x10..0x47 are the debugger
//! extensions of the PCSX2 fork Code Designer drives (`pcsx2/PINE.cpp` in
//! FatalityDevelopment/pcsx2), with the same argument and reply layouts.
//! Commands this emulator has no equivalent for (save states, OS thread
//! and module lists, symbols, watchpoints) fail like an unrecognised
//! opcode.

use ps2_dev9::{CaptureFilter, DirectionFilter, Protocol};
use ps2_ee::{EeError, Instruction, disassemble};
use ps2_sio2::{Button, PadInput, STICK_CENTER};
use ps2_system::{System, bus::IOP_RAM_SIZE};

use crate::{
    GsStream,
    debugger::{Debugger, Limiter, normalize},
};

/// Largest request accepted (as PCSX2: 50,000 `MsgWrite64`).
pub const MAX_REQUEST: usize = 650_000;
/// Largest reply produced (as PCSX2: 50,000 `MsgRead64`).
const MAX_REPLY: usize = 450_000;

const IPC_OK: u8 = 0x00;
const IPC_FAIL: u8 = 0xff;

/// Opcodes.
#[allow(missing_docs)]
pub mod op {
    pub const READ8: u8 = 0x00;
    pub const READ16: u8 = 0x01;
    pub const READ32: u8 = 0x02;
    pub const READ64: u8 = 0x03;
    pub const WRITE8: u8 = 0x04;
    pub const WRITE16: u8 = 0x05;
    pub const WRITE32: u8 = 0x06;
    pub const WRITE64: u8 = 0x07;
    pub const VERSION: u8 = 0x08;
    pub const TITLE: u8 = 0x0b;
    pub const ID: u8 = 0x0c;
    pub const UUID: u8 = 0x0d;
    pub const GAME_VERSION: u8 = 0x0e;
    pub const STATUS: u8 = 0x0f;
    pub const GET_PROGRAM_COUNTER: u8 = 0x10;
    pub const PAUSE: u8 = 0x11;
    pub const RESUME: u8 = 0x12;
    pub const STEP: u8 = 0x13;
    pub const SET_BREAKPOINT: u8 = 0x14;
    pub const CLEAR_BREAKPOINT: u8 = 0x15;
    pub const CLEAR_ALL_BREAKPOINTS: u8 = 0x16;
    pub const GET_REGISTERS: u8 = 0x17;
    pub const GET_REGISTER: u8 = 0x18;
    pub const SET_REGISTER: u8 = 0x19;
    pub const STEP_INTO: u8 = 0x1e;
    pub const STEP_OVER: u8 = 0x1f;
    pub const STEP_OUT: u8 = 0x20;
    pub const FRAME_ADVANCE: u8 = 0x25;
    pub const GET_FPS: u8 = 0x26;
    pub const SET_LIMITER_MODE: u8 = 0x27;
    pub const LIST_BREAKPOINTS: u8 = 0x28;
    pub const DISASSEMBLE: u8 = 0x29;
    pub const PAD_GET_STATE: u8 = 0x33;
    pub const PAD_SET_BUTTON: u8 = 0x34;
    pub const PAD_SET_ANALOG: u8 = 0x35;
    pub const PAD_SET_STATE: u8 = 0x36;
    pub const PAD_GET_TYPE: u8 = 0x37;
    pub const NET_GET_STATUS: u8 = 0x38;
    pub const NET_CAPTURE: u8 = 0x39;
    pub const NET_RECV_CAPTURE: u8 = 0x3a;
    pub const NET_INJECT: u8 = 0x3b;
    pub const NET_INJECT_TX: u8 = 0x3c;
    pub const NET_DISASSEMBLE: u8 = 0x3d;
    pub const NET_SET_FILTER: u8 = 0x3e;
    pub const NET_GET_STATS: u8 = 0x3f;
    pub const GS_STREAM_GET_PORT: u8 = 0x40;
    pub const GS_STREAM_GET_STATUS: u8 = 0x41;
    pub const GS_STREAM_PING: u8 = 0x42;
    pub const READ_MEM_BATCH: u8 = 0x43;
    pub const WRITE_MEM_BATCH: u8 = 0x44;
    pub const SET_AUDIO_MUTED: u8 = 0x45;
    pub const GET_AUDIO_STATE: u8 = 0x46;
}

/// `MsgStatus` values.
const STATUS_RUNNING: u32 = 0;
const STATUS_PAUSED: u32 = 1;

/// Register categories (`MsgGetRegister`/`MsgSetRegister`), as PCSX2's
/// debug interface numbers them.
mod category {
    pub(super) const GPR: u8 = 0;
    pub(super) const CP0: u8 = 1;
    pub(super) const FPR: u8 = 2;
    pub(super) const FCR: u8 = 3;
    pub(super) const VU0F: u8 = 4;
    pub(super) const VU0I: u8 = 5;
    pub(super) const GSPRIV: u8 = 6;
}

/// GPR-category indices past the 32 GPRs.
const REG_PC: u8 = 32;
const REG_HI: u8 = 33;
const REG_LO: u8 = 34;
/// VU0 float category index of the accumulator.
const VU0_ACC: u8 = 32;

/// GS privileged register offsets in `GSPRIV` order (PCSX2's
/// `GS_REG_PRIV_ADDR`).
const GS_PRIVILEGED: [u32; 19] = [
    0x0000, 0x0010, 0x0020, 0x0030, 0x0040, 0x0050, 0x0060, 0x0070, 0x0080, 0x0090, 0x00a0, 0x00b0,
    0x00c0, 0x00d0, 0x00e0, 0x1000, 0x1010, 0x1040, 0x1080,
];

/// Batch limits (as PCSX2).
const MAX_BATCH_COUNT: u16 = 1024;
const MAX_BATCH_ITEM: u16 = 256;
const MAX_DISASSEMBLY_LINES: u16 = 1000;

/// Controller ports PINE can address.
const PAD_PORTS: usize = 2;
/// `PadDualshock2::Inputs` order of the 16 pressure-sensitive buttons.
const PCSX2_BUTTONS: [Button; 16] = [
    Button::Up,
    Button::Right,
    Button::Down,
    Button::Left,
    Button::Triangle,
    Button::Circle,
    Button::Cross,
    Button::Square,
    Button::Select,
    Button::Start,
    Button::L1,
    Button::L2,
    Button::R1,
    Button::R2,
    Button::L3,
    Button::R3,
];
/// `PadDualshock2::Inputs` indices past the buttons.
const PAD_ANALOG_TOGGLE: u8 = 16;
const PAD_PRESSURE_MODIFIER: u8 = 17;
const PAD_INPUTS: u8 = 26;
/// `Pad::ControllerType::DualShock2` (0 is not connected).
const CONTROLLER_DUALSHOCK2: u8 = 1;

/// Why a command failed. The reason is not sent (PINE only has
/// `IPC_FAIL`) but is kept for logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The packet ended inside a command's arguments.
    Truncated,
    /// The opcode is unknown or has no equivalent in this emulator.
    Unsupported(u8),
    /// The arguments are out of range, or the emulator state does not
    /// allow the command (for example stepping while running).
    Rejected(u8),
    /// The reply would exceed the reply size limit.
    TooLarge,
    /// Executing guest code failed.
    Emulation(String),
}

impl From<EeError> for Failure {
    fn from(error: EeError) -> Self {
        Self::Emulation(error.to_string())
    }
}

/// Arguments of the commands in a packet.
struct Arguments<'a> {
    bytes: &'a [u8],
}

impl<'a> Arguments<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Failure> {
        if self.bytes.len() < n {
            return Err(Failure::Truncated);
        }
        let (head, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Failure> {
        Ok(self.take(N)?.try_into().expect("take returned N bytes"))
    }

    fn u8(&mut self) -> Result<u8, Failure> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, Failure> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, Failure> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, Failure> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn u128(&mut self) -> Result<u128, Failure> {
        Ok(u128::from_le_bytes(self.array()?))
    }

    fn f32(&mut self) -> Result<f32, Failure> {
        Ok(f32::from_le_bytes(self.array()?))
    }
}

/// The reply being built.
struct Reply {
    bytes: Vec<u8>,
}

impl Reply {
    fn push(&mut self, data: &[u8]) {
        self.bytes.extend_from_slice(data);
    }

    /// A length-prefixed, NUL-terminated string (`u32` length with the NUL).
    fn string(&mut self, text: &str) {
        self.push(&(text.len() as u32 + 1).to_le_bytes());
        self.push(text.as_bytes());
        self.push(&[0]);
    }
}

/// Runs a network command (`MsgNet*`) against the DEV9 adapter.
fn network(
    opcode: u8,
    args: &mut Arguments<'_>,
    reply: &mut Reply,
    system: &mut System,
) -> Result<(), Failure> {
    let dev9 = &mut system.bus.dev9;
    match opcode {
        op::NET_GET_STATUS => {
            reply.push(&[u8::from(dev9.enabled()), dev9.api()]);
            reply.push(&dev9.mac());
            reply.push(&dev9.ip());
        }
        op::NET_CAPTURE => {
            let enable = args.u8()? != 0;
            let direction = DirectionFilter::from_byte(args.u8()?);
            let limit = args.u16()?;
            if enable {
                dev9.capture.enable(direction, limit);
            } else {
                dev9.capture.disable();
            }
        }
        op::NET_RECV_CAPTURE => {
            let max = args.u16()?;
            let count_at = reply.bytes.len();
            reply.push(&[0, 0]);
            let mut count = 0u16;
            // Frames that would overflow the reply stay queued.
            while count < max {
                let Some(packet) = dev9.capture.oldest() else { break };
                if reply.bytes.len() + 11 + packet.data.len() > MAX_REPLY {
                    break;
                }
                let packet = dev9.capture.take_oldest().expect("just seen");
                reply.push(&[packet.direction as u8]);
                reply.push(&packet.timestamp_us.to_le_bytes());
                reply.push(&(packet.data.len() as u16).to_le_bytes());
                reply.push(&packet.data);
                count += 1;
            }
            reply.bytes[count_at..count_at + 2].copy_from_slice(&count.to_le_bytes());
        }
        op::NET_INJECT | op::NET_INJECT_TX | op::NET_DISASSEMBLE => {
            let length = args.u16()?;
            let frame = args.take(usize::from(length))?;
            match opcode {
                op::NET_INJECT => reply.push(&[u8::from(dev9.inject_rx(frame))]),
                op::NET_INJECT_TX => reply.push(&[u8::from(dev9.inject_tx(frame))]),
                _ => {
                    let text = ps2_dev9::dissect(frame);
                    let text = &text.as_bytes()[..text.len().min(0xffff)];
                    reply.push(&(text.len() as u16).to_le_bytes());
                    reply.push(text);
                }
            }
        }
        op::NET_SET_FILTER => {
            let filter = match args.u8()? {
                1 => CaptureFilter::Protocol(Protocol::from_byte(args.u8()?)),
                2 => CaptureFilter::Port(args.u16()?),
                3 => CaptureFilter::Ip(args.array()?),
                // Type 0 and unknown types: no filter.
                _ => CaptureFilter::None,
            };
            dev9.capture.set_filter(filter);
        }
        op::NET_GET_STATS => {
            let stats = dev9.capture.stats();
            reply.push(&stats.tx_packets.to_le_bytes());
            reply.push(&stats.rx_packets.to_le_bytes());
            reply.push(&stats.tx_bytes.to_le_bytes());
            reply.push(&stats.rx_bytes.to_le_bytes());
            reply.push(&stats.queued.to_le_bytes());
            reply.push(&stats.dropped.to_le_bytes());
        }
        _ => unreachable!("network opcodes only"),
    }
    Ok(())
}

/// The reply to a failed packet.
fn failure_reply() -> Vec<u8> {
    let mut reply = 5u32.to_le_bytes().to_vec();
    reply.push(IPC_FAIL);
    reply
}

/// Handles the commands of one packet (without its size prefix) and
/// returns the full reply, or the failure that turned it into `IPC_FAIL`.
pub fn handle(
    body: &[u8],
    system: &mut System,
    debugger: &mut Debugger,
) -> (Vec<u8>, Option<Failure>) {
    let mut reply = Reply { bytes: vec![0, 0, 0, 0, IPC_OK] };
    let mut args = Arguments { bytes: body };
    while !args.bytes.is_empty() {
        let opcode = args.u8().expect("not empty");
        let mut result = command(opcode, &mut args, &mut reply, system, debugger);
        if result.is_ok() && reply.bytes.len() > MAX_REPLY {
            result = Err(Failure::TooLarge);
        }
        if let Err(failure) = result {
            return (failure_reply(), Some(failure));
        }
    }
    let size = reply.bytes.len() as u32;
    reply.bytes[..4].copy_from_slice(&size.to_le_bytes());
    (reply.bytes, None)
}

/// Runs one command.
fn command(
    opcode: u8,
    args: &mut Arguments<'_>,
    reply: &mut Reply,
    system: &mut System,
    debugger: &mut Debugger,
) -> Result<(), Failure> {
    let reject = || Err(Failure::Rejected(opcode));
    match opcode {
        op::READ8 => reply.push(&system.ee.debug_read8(&mut system.bus, args.u32()?).to_le_bytes()),
        op::READ16 => {
            reply.push(&system.ee.debug_read16(&mut system.bus, args.u32()?).to_le_bytes());
        }
        op::READ32 => {
            reply.push(&system.ee.debug_read32(&mut system.bus, args.u32()?).to_le_bytes());
        }
        op::READ64 => {
            reply.push(&system.ee.debug_read64(&mut system.bus, args.u32()?).to_le_bytes());
        }
        op::WRITE8 => {
            let addr = args.u32()?;
            system.ee.debug_write8(&mut system.bus, addr, args.u8()?);
        }
        op::WRITE16 => {
            let addr = args.u32()?;
            system.ee.debug_write16(&mut system.bus, addr, args.u16()?);
        }
        op::WRITE32 => {
            let addr = args.u32()?;
            system.ee.debug_write32(&mut system.bus, addr, args.u32()?);
        }
        op::WRITE64 => {
            let addr = args.u32()?;
            system.ee.debug_write64(&mut system.bus, addr, args.u64()?);
        }
        op::READ_MEM_BATCH | op::WRITE_MEM_BATCH => {
            batch(opcode == op::WRITE_MEM_BATCH, args, reply, system)?;
        }
        op::VERSION => reply.string(concat!("Ps2Emulator ", env!("CARGO_PKG_VERSION"))),
        op::TITLE => reply.string(&debugger.game.title),
        op::ID => reply.string(&debugger.game.serial),
        op::UUID => reply.string(&debugger.game.uuid),
        op::GAME_VERSION => reply.string(&debugger.game.version),
        op::STATUS => {
            let status = if debugger.paused() { STATUS_PAUSED } else { STATUS_RUNNING };
            reply.push(&status.to_le_bytes());
        }
        op::GET_PROGRAM_COUNTER => {
            reply.push(&normalize(system.ee.pc()).to_le_bytes());
            reply.push(&[u8::from(debugger.paused())]);
        }
        op::PAUSE => debugger.pause(),
        op::RESUME => debugger.resume(system),
        op::STEP => {
            if !debugger.paused() {
                return reject();
            }
            system.step()?;
            reply.push(&normalize(system.ee.pc()).to_le_bytes());
        }
        op::STEP_INTO | op::STEP_OVER | op::STEP_OUT => {
            if !debugger.paused() {
                return reject();
            }
            step(opcode, system, debugger)?;
        }
        op::SET_BREAKPOINT => debugger.add_breakpoint(args.u32()?),
        op::CLEAR_BREAKPOINT => {
            if !debugger.remove_breakpoint(args.u32()?) {
                return reject();
            }
        }
        op::CLEAR_ALL_BREAKPOINTS => debugger.clear_breakpoints(),
        op::LIST_BREAKPOINTS => {
            let cpu = args.u8()?;
            let listed: Vec<u32> =
                if matches!(cpu, 0 | 0xff) { debugger.breakpoints().collect() } else { Vec::new() };
            reply.push(&(listed.len() as u32).to_le_bytes());
            for addr in listed {
                reply.push(&addr.to_le_bytes());
                reply.push(&[1, 0]); // enabled, EE
            }
        }
        op::GET_REGISTERS => {
            for index in 0..32 {
                reply.push(&(system.ee.gpr(index) as u32).to_le_bytes());
            }
            reply.push(&normalize(system.ee.pc()).to_le_bytes());
            reply.push(&(system.ee.hi() as u32).to_le_bytes());
            reply.push(&(system.ee.lo() as u32).to_le_bytes());
        }
        op::GET_REGISTER => {
            let (cpu, category, index) = (args.u8()?, args.u8()?, args.u8()?);
            let value =
                read_register(system, cpu, category, index).ok_or(Failure::Rejected(opcode))?;
            reply.push(&value.to_le_bytes());
        }
        op::SET_REGISTER => {
            let (cpu, category, index, value) = (args.u8()?, args.u8()?, args.u8()?, args.u128()?);
            if !debugger.paused() || !write_register(system, cpu, category, index, value) {
                return reject();
            }
        }
        op::FRAME_ADVANCE => {
            let fields = args.u8()?;
            if fields == 0 {
                return reject();
            }
            debugger.frame_advance(fields, system);
        }
        op::GET_FPS => reply.push(&debugger.fps().to_le_bytes()),
        op::SET_LIMITER_MODE => {
            debugger.limiter = Limiter::from_code(args.u8()?).ok_or(Failure::Rejected(opcode))?;
        }
        op::DISASSEMBLE => {
            let (cpu, addr, count) = (args.u8()?, args.u32()?, args.u16()?);
            let count = count.min(MAX_DISASSEMBLY_LINES);
            reply.push(&count.to_le_bytes());
            for n in 0..u32::from(count) {
                let at = addr.wrapping_add(4 * n);
                let word = if cpu == 0 {
                    system.ee.debug_read32(&mut system.bus, at)
                } else {
                    iop_read32(system, at)
                };
                let text = disassemble(Instruction(word), at);
                let text = &text.as_bytes()[..text.len().min(255)];
                reply.push(&at.to_le_bytes());
                reply.push(&[text.len() as u8]);
                reply.push(text);
            }
        }
        op::PAD_GET_STATE => {
            let input = pad(system, args.u8()?).ok_or(Failure::Rejected(opcode))?.input;
            reply.push(&(0xffff_0000 | u32::from(input.buttons)).to_le_bytes());
            let (lx, ly) = input.left_stick;
            let (rx, ry) = input.right_stick;
            reply.push(&[lx, ly, rx, ry]);
            for button in PCSX2_BUTTONS {
                reply.push(&[input.pressure[button as usize]]);
            }
        }
        op::PAD_SET_BUTTON => {
            let (port, input, value) = (args.u8()?, args.u8()?, args.f32()?);
            if pad(system, port).is_none() || input >= PAD_INPUTS {
                return reject();
            }
            set_input(debugger.pad_mut(usize::from(port)), input, value.clamp(0.0, 1.0));
            debugger.apply_pads(system);
        }
        op::PAD_SET_ANALOG => {
            let port = args.u8()?;
            let [lx, ly, rx, ry] = args.array()?;
            if pad(system, port).is_none() {
                return reject();
            }
            let client = debugger.pad_mut(usize::from(port));
            (client.left_stick, client.right_stick) = ((lx, ly), (rx, ry));
            debugger.apply_pads(system);
        }
        op::PAD_SET_STATE => {
            let port = args.u8()?;
            let _buttons = args.u32()?; // pressures decide, as in PCSX2
            let [lx, ly, rx, ry] = args.array()?;
            let pressures: [u8; 16] = args.array()?;
            if pad(system, port).is_none() {
                return reject();
            }
            let client = debugger.pad_mut(usize::from(port));
            (client.left_stick, client.right_stick) = ((lx, ly), (rx, ry));
            for (button, pressure) in PCSX2_BUTTONS.into_iter().zip(pressures) {
                client.set(button, pressure > 0);
                client.pressure[button as usize] = pressure;
            }
            debugger.apply_pads(system);
        }
        op::PAD_GET_TYPE => {
            let port = args.u8()?;
            if usize::from(port) >= PAD_PORTS {
                return reject();
            }
            reply.push(&[if pad(system, port).is_some() { CONTROLLER_DUALSHOCK2 } else { 0 }]);
        }
        op::NET_GET_STATUS..=op::NET_GET_STATS => network(opcode, args, reply, system)?,
        // Port 0 and an inactive status when no stream server runs.
        op::GS_STREAM_GET_PORT => {
            let port = debugger.gs_stream.as_ref().map_or(0, GsStream::port);
            reply.push(&port.to_le_bytes());
        }
        op::GS_STREAM_GET_STATUS => {
            let stream = debugger.gs_stream.as_ref();
            let stats = stream.map(GsStream::stats).unwrap_or_default();
            reply.push(&[u8::from(stream.is_some())]);
            reply.push(&stream.map_or(0, GsStream::port).to_le_bytes());
            for value in [stats.subscribers, stats.delivered, stats.dropped] {
                reply.push(&value.to_le_bytes());
            }
        }
        op::GS_STREAM_PING => {}
        op::SET_AUDIO_MUTED | op::GET_AUDIO_STATE => {
            if opcode == op::SET_AUDIO_MUTED {
                debugger.muted = args.u8()? != 0;
            }
            reply.push(&[u8::from(debugger.muted), 0]);
        }
        _ => return Err(Failure::Unsupported(opcode)),
    }
    Ok(())
}

/// `MsgStepInto`/`MsgStepOver`/`MsgStepOut`. Into steps one instruction
/// (with its delay slot) and stays paused; over runs calls to their
/// return; out runs to `$ra`. PCSX2 walks the stack for step out; `$ra`
/// is right in leaf functions and after a call returns.
fn step(opcode: u8, system: &mut System, debugger: &mut Debugger) -> Result<(), Failure> {
    let pc = system.ee.pc();
    match opcode {
        op::STEP_OUT => {
            let ra = system.ee.gpr(31) as u32;
            debugger.run_to(ra, system);
        }
        op::STEP_OVER if is_call(system.ee.debug_read32(&mut system.bus, pc)) => {
            debugger.run_to(pc.wrapping_add(8), system);
        }
        _ => {
            system.step()?;
            if system.ee.in_branch_delay() {
                system.step()?;
            }
        }
    }
    Ok(())
}

/// Whether `word` is a call: `JAL`, `JALR` or a linking `REGIMM` branch.
fn is_call(word: u32) -> bool {
    let opcode = word >> 26;
    let regimm_link = opcode == 0x01 && matches!((word >> 16) & 0x1f, 0x10..=0x13);
    opcode == 0x03 || (opcode == 0 && word & 0x3f == 0x09) || regimm_link
}

/// `MsgReadMemBatch`/`MsgWriteMemBatch`: `cpu` (0 EE, 1 IOP), item size,
/// count, then per item an address (and its data for writes). The reply
/// is a status (always success here), the item count, and per item the
/// address, an OK byte and (for reads) the size and data.
fn batch(
    write: bool,
    args: &mut Arguments<'_>,
    reply: &mut Reply,
    system: &mut System,
) -> Result<(), Failure> {
    let opcode = if write { op::WRITE_MEM_BATCH } else { op::READ_MEM_BATCH };
    let (cpu, size, count) = (args.u8()?, args.u16()?, args.u16()?);
    if count == 0 || count > MAX_BATCH_COUNT || size == 0 || size > MAX_BATCH_ITEM {
        return Err(Failure::Rejected(opcode));
    }
    reply.push(&[0]);
    reply.push(&count.to_le_bytes());
    for _ in 0..count {
        let addr = args.u32()?;
        reply.push(&addr.to_le_bytes());
        reply.push(&[0]);
        if write {
            for (k, &byte) in args.take(usize::from(size))?.iter().enumerate() {
                let at = addr.wrapping_add(k as u32);
                if cpu == 1 {
                    iop_write8(system, at, byte);
                } else {
                    system.ee.debug_write8(&mut system.bus, at, byte);
                }
            }
        } else {
            reply.push(&size.to_le_bytes());
            for k in 0..u32::from(size) {
                let at = addr.wrapping_add(k);
                let byte = if cpu == 1 {
                    iop_read8(system, at)
                } else {
                    system.ee.debug_read8(&mut system.bus, at)
                };
                reply.push(&[byte]);
            }
        }
    }
    Ok(())
}

/// IOP main RAM (mirrored over the first 8 MiB of KUSEG/KSEG0/KSEG1);
/// other IOP addresses read as zero and ignore writes.
fn iop_ram_offset(addr: u32) -> Option<u32> {
    let physical = addr & 0x1fff_ffff;
    (physical < 0x0080_0000).then_some(physical & (IOP_RAM_SIZE as u32 - 1))
}

fn iop_read8(system: &System, addr: u32) -> u8 {
    iop_ram_offset(addr).map_or(0, |offset| system.bus.iop_ram.read::<1>(offset)[0])
}

fn iop_write8(system: &mut System, addr: u32, value: u8) {
    if let Some(offset) = iop_ram_offset(addr) {
        system.bus.iop_ram.write(offset, [value]);
    }
}

fn iop_read32(system: &System, addr: u32) -> u32 {
    u32::from_le_bytes(std::array::from_fn(|k| iop_read8(system, addr.wrapping_add(k as u32))))
}

/// The DualShock 2 on PINE pad slot `port`, if one is plugged in.
fn pad(system: &mut System, port: u8) -> Option<&mut ps2_sio2::DualShock2> {
    if usize::from(port) >= PAD_PORTS {
        return None;
    }
    system.bus.sio2.pad_mut(usize::from(port))
}

/// `MsgPadSetButton`: input `input` (PCSX2's `PadDualshock2::Inputs`) to
/// `value` in 0..=1. Buttons take it as pressure; stick directions move
/// the stick from the centre.
fn set_input(pad: &mut PadInput, input: u8, value: f32) {
    if let Some(&button) = PCSX2_BUTTONS.get(usize::from(input)) {
        pad.set(button, value > 0.0);
        pad.pressure[button as usize] = (value * 255.0) as u8;
        return;
    }
    if matches!(input, PAD_ANALOG_TOGGLE | PAD_PRESSURE_MODIFIER) {
        return;
    }
    let below = (f32::from(STICK_CENTER) * (1.0 - value)) as u8;
    let above = STICK_CENTER + (f32::from(0xff - STICK_CENTER) * value) as u8;
    match input {
        18 => pad.left_stick.1 = below,
        19 => pad.left_stick.0 = above,
        20 => pad.left_stick.1 = above,
        21 => pad.left_stick.0 = below,
        22 => pad.right_stick.1 = below,
        23 => pad.right_stick.0 = above,
        24 => pad.right_stick.1 = above,
        _ => pad.right_stick.0 = below,
    }
}

/// `MsgGetRegister`: register `index` of `category` on `cpu` (0 EE, 1 IOP).
fn read_register(system: &mut System, cpu: u8, category: u8, index: u8) -> Option<u128> {
    let i = usize::from(index);
    if cpu == 1 {
        let iop = &system.iop;
        return (category == category::GPR).then(|| {
            u128::from(match index {
                REG_PC => iop.pc(),
                REG_HI => iop.hi(),
                REG_LO => iop.lo(),
                0..32 => iop.gpr(i),
                _ => u32::MAX,
            })
        });
    }
    let ee = &system.ee;
    let vu0 = &system.bus.vu_core[0];
    let words = |w: [u32; 4]| w.iter().rev().fold(0u128, |q, &x| (q << 32) | u128::from(x));
    Some(match (category, index) {
        (category::GPR, REG_PC) => u128::from(ee.pc()),
        (category::GPR, REG_HI) => ee.hi(),
        (category::GPR, REG_LO) => ee.lo(),
        (category::GPR, 0..32) => ee.gpr(i),
        (category::CP0, 0..32) => u128::from(ee.cop0().read(i)),
        (category::FPR, 0..32) => u128::from(ee.fpu().reg(i)),
        (category::FCR, 0..32) => u128::from(ee.fpu().control(i)),
        (category::VU0F, VU0_ACC) => words(vu0.acc),
        (category::VU0F, 0..32) => words(vu0.vf[i]),
        (category::VU0I, 0..16) => u128::from(vu0.vi[i]),
        (category::GSPRIV, _) => u128::from(system.bus.gs.read64(*GS_PRIVILEGED.get(i)?)),
        _ => return None,
    })
}

/// `MsgSetRegister`. Returns whether the register exists and is writable.
fn write_register(system: &mut System, cpu: u8, category: u8, index: u8, value: u128) -> bool {
    let i = usize::from(index);
    let low = value as u32;
    if cpu == 1 {
        match (category, index) {
            (category::GPR, REG_PC) => system.iop.set_pc(low),
            (category::GPR, 1..32) => system.iop.set_gpr(i, low),
            _ => return false,
        }
        return true;
    }
    let words = |q: u128| std::array::from_fn::<u32, 4, _>(|k| (q >> (32 * k)) as u32);
    let ee = &mut system.ee;
    match (category, index) {
        (category::GPR, REG_PC) => ee.set_pc(low),
        (category::GPR, REG_HI) => ee.set_hi(value),
        (category::GPR, REG_LO) => ee.set_lo(value),
        (category::GPR, 1..32) => ee.set_gpr(i, value),
        (category::CP0, 0..32) => ee.cop0_mut().write(i, low),
        (category::FPR, 0..32) => ee.fpu_mut().set_reg(i, low),
        (category::FCR, 0..32) => ee.fpu_mut().set_control(i, low),
        (category::VU0F, VU0_ACC) => system.bus.vu_core[0].acc = words(value),
        (category::VU0F, 1..32) => system.bus.vu_core[0].vf[i] = words(value),
        (category::VU0I, 1..16) => system.bus.vu_core[0].vi[i] = value as u16,
        (category::GSPRIV, _) => match GS_PRIVILEGED.get(i) {
            Some(&offset) => system.bus.gs.write64(offset, value as u64),
            None => return false,
        },
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests;
