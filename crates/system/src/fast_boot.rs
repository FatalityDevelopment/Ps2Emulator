//! Fast boot: start the disc's game without the BIOS's logo and browser.
//!
//! The BIOS boots the kernels as usual (EE and IOP); its first `ExecPS2`
//! syscall is the one that starts OSDSYS (the logo, then the browser). With
//! fast boot armed, the EE stops on that `SYSCALL`
//! ([`EeError::SyscallTrap`]) and, in its place:
//!
//! 1. the game's executable (`SYSTEM.CNF`'s `BOOT2`) is read from the disc
//!    and loaded into RAM;
//! 2. a few instructions are written at the top of RAM that call the
//!    kernel's own `SetOsdConfigParam` (0x4A) and, with OSD version 2,
//!    `SetOsdConfigParam2` (0x6E) with the console's settings from NVRAM
//!    (OSDSYS would have: without them some games read the wrong language
//!    or region, look for a language pack the disc lacks, and crash), then
//!    `ExecPS2` (0x07) of the game with `argv[0]` its disc path;
//! 3. the EE goes on there.
//!
//! Everything still runs through the real kernel, as on hardware. PCSX2
//! does the same job by writing the game's name over EELOAD's
//! `"rom0:OSDSYS"` and emulating the OSD config syscalls; this follows the
//! approach of calling the kernel instead. With no PS2 disc, or a disc
//! whose executable cannot be read, the trapped `ExecPS2` just runs and
//! the BIOS boots as usual.

use ps2_cdvd::DiscType;
use ps2_ee::EeError;

use crate::{System, bus::RAM_SIZE, elf::Elf};

/// The kernel's `ExecPS2` syscall.
pub(crate) const EXEC_PS2: i32 = 0x07;
const SET_OSD_CONFIG_PARAM: u16 = 0x4a;
const SET_OSD_CONFIG_PARAM_2: u16 = 0x6e;

/// The stub, its argument block and the config words, at the top of RAM
/// (user addresses: the kernel maps the first 32 MiB for user threads).
const STUB: u32 = RAM_SIZE as u32 - 0x200;
const CONFIG: u32 = RAM_SIZE as u32 - 0x10;
const CONFIG2: u32 = CONFIG + 4;
const ARGV: u32 = RAM_SIZE as u32 - 0x100;
const ARG0: u32 = ARGV + 0x10;

// Registers.
const ZERO: u32 = 0;
const V1: u32 = 3;
const A0: u32 = 4;
const A1: u32 = 5;
const A2: u32 = 6;
const A3: u32 = 7;

fn lui(rt: u32, imm: u32) -> u32 {
    0x0f << 26 | rt << 16 | (imm & 0xffff)
}
fn ori(rt: u32, rs: u32, imm: u32) -> u32 {
    0x0d << 26 | rs << 21 | rt << 16 | (imm & 0xffff)
}
fn addiu(rt: u32, rs: u32, imm: u16) -> u32 {
    0x09 << 26 | rs << 21 | rt << 16 | u32::from(imm)
}
const SYSCALL: u32 = 0x0000_000c;
/// `beq zero, zero, -1`: stay here (`ExecPS2` does not return).
const HANG: u32 = 0x1000_ffff;
const NOP: u32 = 0;

fn load_address(reg: u32, value: u32, out: &mut Vec<u32>) {
    out.push(lui(reg, value >> 16));
    out.push(ori(reg, reg, value));
}

/// The OSD settings as `SetOsdConfigParam` and `SetOsdConfigParam2` take
/// them, from NVRAM's config block 1 (`params` = its 16 bytes from offset
/// 0xF, as PCSX2's `cdvdReadLanguageParams` reads them). Returns the two
/// words and the OSD version.
pub(crate) fn osd_config(params: &[u8; 16]) -> (u32, u32, u32) {
    let ps1 = u32::from(params[0]);
    let n = u32::from_le_bytes([params[1], params[2], params[3], params[4]]);
    let language = (n >> 8) & 0x1f;
    let version = (n >> 13) & 7;
    let timezone = (n >> 24) | (((n >> 16) & 7) << 8);
    // Spdif, screen type, video output, Japanese switch; PS1 settings;
    // version; language (the first word holds the first eight); time zone.
    let config = (n & 0x1f)
        | ps1 << 5
        | version << 13
        | (if language < 8 { language } else { 1 }) << 16
        | timezone << 21;
    // Format 2, daylight saving / 24-hour clock / date format, version 2,
    // the full language.
    let config2 = 2 | ((n >> 16) & 0x78) << 9 | 2 << 16 | language << 24;
    (config, config2, version)
}

/// The instructions that set the OSD config and start the game.
fn stub(entry: u32, version: u32) -> Vec<u32> {
    let mut code = Vec::new();
    load_address(A0, CONFIG, &mut code);
    code.extend([addiu(V1, ZERO, SET_OSD_CONFIG_PARAM), SYSCALL]);
    if version == 2 {
        load_address(A0, CONFIG2, &mut code);
        code.extend([addiu(A1, ZERO, 4), addiu(A2, ZERO, 0)]);
        code.extend([addiu(V1, ZERO, SET_OSD_CONFIG_PARAM_2), SYSCALL]);
    }
    // ExecPS2(entry, gp = 0 (crt0 sets it), argc = 1, argv).
    load_address(A0, entry, &mut code);
    code.extend([addiu(A1, ZERO, 0), addiu(A2, ZERO, 1)]);
    load_address(A3, ARGV, &mut code);
    code.extend([addiu(V1, ZERO, EXEC_PS2 as u16), SYSCALL, HANG, NOP]);
    code
}

/// The executable's file name on the disc ("cdrom0:\SCUS_972.75;1" → "SCUS_972.75").
fn file_of(boot_path: &str) -> &str {
    let name = boot_path.rsplit(['\\', '/', ':']).next().unwrap_or(boot_path);
    name.split(';').next().unwrap_or(name)
}

impl System {
    /// Arms fast boot: the BIOS's first `ExecPS2` (of OSDSYS) starts the
    /// disc's game instead (see the module docs). Does nothing without a
    /// PS2 disc in the drive.
    pub fn enable_fast_boot(&mut self) -> bool {
        let ps2 = self.bus.cdvd.disc().is_some_and(|d| {
            matches!(d.kind(), DiscType::Ps2Cd | DiscType::Ps2Dvd) && d.boot_path().is_some()
        });
        self.ee.trap_syscall(ps2.then_some(EXEC_PS2));
        ps2
    }

    /// Handles a syscall the EE stopped on; `Err` passes other errors on.
    pub(crate) fn on_ee_error(&mut self, error: EeError) -> Result<(), EeError> {
        match error {
            EeError::SyscallTrap { number: EXEC_PS2, .. } => {
                // Once: the game's own ExecPS2 runs as it is.
                self.ee.trap_syscall(None);
                if let Err(why) = self.boot_game() {
                    eprintln!("fast boot: {why}; the BIOS boots as usual");
                }
                Ok(())
            }
            EeError::SyscallTrap { .. } => {
                self.ee.trap_syscall(None);
                Ok(())
            }
            other => Err(other),
        }
    }

    /// Loads the disc's executable and points the EE at the stub that
    /// sets the OSD config and `ExecPS2`s it.
    fn boot_game(&mut self) -> Result<(), String> {
        let disc = self.bus.cdvd.disc_mut().ok_or("no disc")?;
        let boot_path = disc.boot_path().ok_or("no SYSTEM.CNF")?.to_owned();
        let file = disc
            .read_root_file(file_of(&boot_path))
            .ok_or_else(|| format!("{boot_path} is not on the disc"))?;
        let elf = Elf::parse(&file).map_err(|e| format!("{boot_path}: {e}"))?;
        let ram = self.bus.ram.as_mut_slice();
        for segment in &elf.segments {
            let start = (segment.vaddr & 0x1fff_ffff) as usize;
            let end = start + segment.mem_size.max(segment.data.len() as u32) as usize;
            if end > STUB as usize {
                return Err(format!("{boot_path}: a segment is outside RAM"));
            }
            ram[start..start + segment.data.len()].copy_from_slice(segment.data);
            ram[start + segment.data.len()..end].fill(0);
        }

        let nvram = &self.bus.cdvd.nvram;
        let at = nvram.layout().config1 + 0xf;
        let params: [u8; 16] = nvram.data()[at..at + 16].try_into().expect("16 bytes");
        let (config, config2, version) = osd_config(&params);
        let mut put = |address: u32, bytes: &[u8]| {
            ram[address as usize..address as usize + bytes.len()].copy_from_slice(bytes);
        };
        put(CONFIG, &config.to_le_bytes());
        put(CONFIG2, &config2.to_le_bytes());
        // argv = { "cdrom0:\SCUS_972.75;1", NULL }.
        let mut arg0 = boot_path.into_bytes();
        arg0.push(0);
        put(ARG0, &arg0[..arg0.len().min(0xe0)]);
        put(ARGV, &ARG0.to_le_bytes());
        put(ARGV + 4, &0u32.to_le_bytes());
        for (k, word) in stub(elf.entry, version).into_iter().enumerate() {
            put(STUB + 4 * k as u32, &word.to_le_bytes());
        }
        // Code changed behind the bus: compiled blocks of what was there go.
        self.recompiler.flush(&mut self.ee);
        self.ee.set_pc(STUB);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osd_settings_come_from_nvram_as_osdsys_sets_them() {
        // PS1 byte, then: RGB/screen bits 0x05, language 1 (English) with
        // version 2, time zone offset 0x1e0 split over two bytes.
        let mut params = [0u8; 16];
        params[0] = 0x11;
        params[1] = 0x05;
        params[2] = 0x01 | 2 << 5;
        params[3] = 0x01 | 0x10;
        params[4] = 0xe0;
        let (config, config2, version) = osd_config(&params);
        assert_eq!(version, 2);
        assert_eq!(config & 0x1f, 0x05);
        assert_eq!((config >> 5) & 0xff, 0x11, "PS1 settings");
        assert_eq!((config >> 13) & 7, 2, "version");
        assert_eq!((config >> 16) & 0x1f, 1, "language");
        assert_eq!(config >> 21, 0x1e0, "time zone");
        assert_eq!(config2 & 0xff, 2);
        assert_eq!((config2 >> 8) & 0xff, 0x10 << 1, "daylight saving");
        assert_eq!(config2 >> 24, 1, "language");
        // Languages past the first eight go only in the second word.
        params[2] = 9 | 2 << 5;
        let (config, config2, _) = osd_config(&params);
        assert_eq!(((config >> 16) & 0x1f, config2 >> 24), (1, 9));
    }

    #[test]
    fn the_stub_sets_the_config_then_starts_the_game() {
        let code = stub(0x0010_0008, 2);
        let syscalls: Vec<u32> =
            code.windows(2).filter(|w| w[1] == SYSCALL).map(|w| w[0] & 0xffff).collect();
        assert_eq!(syscalls, [0x4a, 0x6e, 0x07]);
        assert!(code.contains(&lui(A0, 0x0010)) && code.contains(&ori(A0, A0, 0x0008)));
        assert_eq!(
            stub(0x0010_0008, 1).windows(2).filter(|w| w[1] == SYSCALL).count(),
            2,
            "no 0x6E before version 2"
        );
        assert_eq!(file_of("cdrom0:\\SCUS_972.75;1"), "SCUS_972.75");
        assert_eq!(file_of("cdrom0:\\DATA\\GAME.ELF;1"), "GAME.ELF");
    }
}
