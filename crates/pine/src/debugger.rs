//! Debugger state driven by PINE and honoured by the run loop: pause,
//! breakpoints, single steps, frame advance and controller overrides.

use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use ps2_ee::EeError;
use ps2_sio2::{PadInput, STICK_CENTER};
use ps2_system::System;

use crate::GsStream;

/// How often [`Debugger::fps`] is refreshed.
const FPS_WINDOW: Duration = Duration::from_millis(500);

/// What the running game is, for `MsgTitle`/`MsgID`/`MsgUUID`/
/// `MsgGameVersion` (empty when unknown).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameInfo {
    /// Game title (PCSX2 uses its database; here typically the image name).
    pub title: String,
    /// Disc serial such as `SLUS-21234`.
    pub serial: String,
    /// PCSX2's game UUID (its executable CRC).
    pub uuid: String,
    /// Game version (`SYSTEM.CNF` `VER`).
    pub version: String,
}

impl GameInfo {
    /// The serial PCSX2 reports (`SLUS-21234`) from a `SYSTEM.CNF` boot path
    /// such as `cdrom0:\SLUS_212.34;1`, or `None` for other names.
    pub fn serial_from_boot_path(path: &str) -> Option<String> {
        let name = path.rsplit(['\\', '/', ':']).next()?;
        let name = name.split(';').next()?;
        let (prefix, number) = name.split_once('_')?;
        let digits: String = number.chars().filter(char::is_ascii_digit).collect();
        let valid = prefix.len() == 4 && prefix.chars().all(|c| c.is_ascii_alphabetic());
        (valid && digits.len() == 5).then(|| format!("{}-{digits}", prefix.to_ascii_uppercase()))
    }
}

/// Speed limiter modes (`MsgSetLimiterMode`): PCSX2's Nominal, Turbo,
/// Slomo and Unlimited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Limiter {
    /// Console speed.
    #[default]
    Nominal,
    /// PCSX2's turbo speed.
    Turbo,
    /// PCSX2's slow motion.
    Slomo,
    /// As fast as possible.
    Unlimited,
}

impl Limiter {
    pub(crate) fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Nominal,
            1 => Self::Turbo,
            2 => Self::Slomo,
            3 => Self::Unlimited,
            _ => return None,
        })
    }
}

/// State a PINE client controls.
#[derive(Debug)]
pub struct Debugger {
    paused: bool,
    breakpoints: BTreeSet<u32>,
    /// One-shot breakpoints set by step over/out.
    temporary: BTreeSet<u32>,
    /// A PC not to stop at on the first instruction after resuming, so a
    /// breakpoint does not hit again where execution stopped.
    skip: Option<u32>,
    /// Fields to run before pausing again (frame advance).
    advance: Option<u8>,
    /// Controller state set by the client, per port (`None`: host only).
    pads: [Option<PadInput>; 2],
    /// The host's input per port, and what was last applied on top of it
    /// (a pad holding something else has new host input).
    host_pads: [PadInput; 2],
    applied: [Option<PadInput>; 2],
    /// Game metadata reported to clients.
    pub game: GameInfo,
    /// Speed limiter mode requested by the client.
    pub limiter: Limiter,
    /// Audio output muted by the client.
    pub muted: bool,
    /// The GS stream server PINE advertises, if one runs.
    pub gs_stream: Option<GsStream>,
    fps: f32,
    window: (Instant, u32),
}

impl Default for Debugger {
    fn default() -> Self {
        Self {
            paused: false,
            breakpoints: BTreeSet::new(),
            temporary: BTreeSet::new(),
            skip: None,
            advance: None,
            pads: [None; 2],
            host_pads: [PadInput::default(); 2],
            applied: [None; 2],
            game: GameInfo::default(),
            limiter: Limiter::default(),
            muted: false,
            gs_stream: None,
            fps: 0.0,
            window: (Instant::now(), 0),
        }
    }
}

/// PCSX2 reports KSEG1 addresses through their KSEG0 alias.
pub(crate) fn normalize(addr: u32) -> u32 {
    if addr & 0xe000_0000 == 0xa000_0000 { (addr & 0x1fff_ffff) | 0x8000_0000 } else { addr }
}

impl Debugger {
    /// Whether execution is paused.
    pub fn paused(&self) -> bool {
        self.paused
    }

    pub(crate) fn pause(&mut self) {
        self.paused = true;
        self.advance = None;
    }

    pub(crate) fn resume(&mut self, system: &System) {
        if self.paused {
            self.skip = Some(normalize(system.ee.pc()));
        }
        self.paused = false;
    }

    /// Emulated fields per second over the last half second or so.
    pub fn fps(&self) -> f32 {
        self.fps
    }

    pub(crate) fn breakpoints(&self) -> impl Iterator<Item = u32> + '_ {
        self.breakpoints.iter().copied()
    }

    pub(crate) fn add_breakpoint(&mut self, addr: u32) {
        self.breakpoints.insert(normalize(addr));
    }

    pub(crate) fn remove_breakpoint(&mut self, addr: u32) -> bool {
        self.breakpoints.remove(&normalize(addr))
    }

    pub(crate) fn clear_breakpoints(&mut self) {
        self.breakpoints.clear();
        self.temporary.clear();
    }

    /// Resumes until `addr` (step over/out).
    pub(crate) fn run_to(&mut self, addr: u32, system: &System) {
        self.temporary.insert(normalize(addr));
        self.resume(system);
    }

    pub(crate) fn frame_advance(&mut self, fields: u8, system: &System) {
        self.resume(system);
        self.advance = Some(fields);
    }

    /// The client's override of `port`'s controller, created on first use.
    pub(crate) fn pad_mut(&mut self, port: usize) -> &mut PadInput {
        self.pads[port].get_or_insert_with(PadInput::default)
    }

    /// Sets each pad to the host's input combined with the client's (see
    /// [`Debugger::pad_input`]). The host's input is whatever the frontend
    /// last put in the pad; the combination applied here is not mistaken
    /// for it.
    pub fn apply_pads(&mut self, system: &mut System) {
        for port in 0..self.pads.len() {
            let Some(pad) = system.bus.sio2.pad_mut(port) else { continue };
            if self.applied[port] != Some(pad.input) {
                self.host_pads[port] = pad.input;
            }
            pad.input = self.pad_input(port, self.host_pads[port]);
            self.applied[port] = Some(pad.input);
        }
    }

    /// The controller state the game sees on `port`: the host's input
    /// combined with the client's (buttons held by either, the larger
    /// pressure, client sticks where they are off centre).
    pub fn pad_input(&self, port: usize, host: PadInput) -> PadInput {
        let Some(client) = self.pads.get(port).copied().flatten() else { return host };
        let stick = |client: (u8, u8), host: (u8, u8)| {
            if client == (STICK_CENTER, STICK_CENTER) { host } else { client }
        };
        PadInput {
            buttons: host.buttons & client.buttons,
            left_stick: stick(client.left_stick, host.left_stick),
            right_stick: stick(client.right_stick, host.right_stick),
            pressure: std::array::from_fn(|k| host.pressure[k].max(client.pressure[k])),
        }
    }

    /// Runs up to `cycles` EE cycles unless paused, stopping (and pausing)
    /// at a breakpoint. Without breakpoints this is [`System::run`];
    /// with them, instructions are interpreted one at a time so every PC
    /// is checked.
    pub fn run(&mut self, system: &mut System, cycles: u64) -> Result<(), EeError> {
        self.apply_pads(system);
        if self.paused {
            return Ok(());
        }
        if self.breakpoints.is_empty() && self.temporary.is_empty() {
            self.skip = None;
            return system.run(cycles);
        }
        let end = system.ee.cycles().saturating_add(cycles);
        while system.ee.cycles() < end {
            let pc = normalize(system.ee.pc());
            let hit = self.breakpoints.contains(&pc) || self.temporary.contains(&pc);
            if hit && self.skip != Some(pc) {
                self.temporary.clear();
                self.pause();
                return Ok(());
            }
            self.skip = None;
            system.step()?;
        }
        Ok(())
    }

    /// Notes that a field has been emulated: counts down a frame advance
    /// and updates [`Debugger::fps`].
    pub fn field_done(&mut self) {
        if let Some(left) = self.advance {
            if left <= 1 {
                self.pause();
            } else {
                self.advance = Some(left - 1);
            }
        }
        let (start, fields) = &mut self.window;
        *fields += 1;
        let elapsed = start.elapsed();
        if elapsed >= FPS_WINDOW {
            self.fps = *fields as f32 / elapsed.as_secs_f32();
            self.window = (Instant::now(), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serials_come_from_boot_paths() {
        let serial = GameInfo::serial_from_boot_path;
        assert_eq!(serial("cdrom0:\\SLUS_212.34;1").as_deref(), Some("SLUS-21234"));
        assert_eq!(serial("cdrom0:\\scus_974.81;1").as_deref(), Some("SCUS-97481"));
        assert_eq!(serial("cdrom0:\\GAME.ELF;1"), None);
    }

    #[test]
    fn client_pad_state_combines_with_the_host() {
        let mut debugger = Debugger::default();
        let mut host = PadInput::default();
        host.set(ps2_sio2::Button::Cross, true);
        assert_eq!(debugger.pad_input(0, host), host, "no override yet");
        debugger.pad_mut(0).set(ps2_sio2::Button::Start, true);
        debugger.pad_mut(0).left_stick = (0, STICK_CENTER);
        let seen = debugger.pad_input(0, host);
        let mut both = host;
        both.set(ps2_sio2::Button::Start, true);
        assert_eq!(seen.buttons, both.buttons);
        assert_eq!(seen.left_stick, (0, STICK_CENTER));
        assert_eq!(seen.right_stick, host.right_stick);
    }

    #[test]
    fn frame_advance_pauses_after_its_fields() {
        let mut debugger = Debugger { advance: Some(2), ..Debugger::default() };
        debugger.field_done();
        assert!(!debugger.paused());
        debugger.field_done();
        assert!(debugger.paused());
    }
}
