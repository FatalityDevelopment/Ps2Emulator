//! What `Target.Describe` says about the PS2: its CPUs and their registers,
//! its memory spaces, the screen and the controller ports.

use ps2_analysis::hardware::{self, Access};
use ps2_debug::{AddressSpace, EeRegisters, IopRegisters, Register as Engine};
use ps2_system::System;

use crate::cdp_proto::{
    self as cdp, Bitfield, InputControl, InputControlKind, InputDevice, InputPort, IoAccess,
    IoRegister, MemorySpace, Region, RegionKind, Register, RegisterGroup, RegisterKind, Screen,
    SpaceKind,
};

/// CPU ids.
pub(crate) const EE: &str = "ee";
pub(crate) const IOP: &str = "iop";

/// MIPS general-purpose register names, as the ids of `r0`-`r31`.
pub(crate) const GPR: [&str; 32] = [
    "zero", "at", "v0", "v1", "a0", "a1", "a2", "a3", "t0", "t1", "t2", "t3", "t4", "t5", "t6",
    "t7", "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "t8", "t9", "k0", "k1", "gp", "sp", "fp",
    "ra",
];

/// R5900 COP0 register names; reserved ones are named by number.
const EE_COP0: [&str; 32] = [
    "index", "random", "entrylo0", "entrylo1", "context", "pagemask", "wired", "", "badvaddr",
    "count", "entryhi", "compare", "status", "cause", "epc", "prid", "config", "", "", "", "", "",
    "", "badpaddr", "debug", "perf", "", "", "taglo", "taghi", "errorepc", "",
];

/// R3000A (IOP) COP0 register names.
const IOP_COP0: [&str; 32] = [
    "", "", "", "bpc", "", "bda", "jumpdest", "dcic", "badvaddr", "bdam", "", "bpcm", "sr",
    "cause", "epc", "prid", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "",
];

/// A COP0 register's id: its name, or `cop0-<n>` when reserved.
pub(crate) fn cop0_id(names: &[&str; 32], n: usize) -> String {
    if names[n].is_empty() { format!("cop0-{n}") } else { names[n].to_owned() }
}

pub(crate) fn ee_cop0_id(n: usize) -> String {
    cop0_id(&EE_COP0, n)
}

pub(crate) fn iop_cop0_id(n: usize) -> String {
    cop0_id(&IOP_COP0, n)
}

fn register(
    id: &str,
    aliases: Vec<String>,
    bits: u32,
    kind: RegisterKind,
    writable: bool,
) -> Register {
    Register {
        id: id.to_owned(),
        name: id.to_owned(),
        aliases,
        bits,
        kind: kind.into(),
        writable,
        fields: Vec::new(),
    }
}

fn group(id: &str, name: &str, registers: Vec<Register>) -> RegisterGroup {
    RegisterGroup { id: id.to_owned(), name: name.to_owned(), registers }
}

fn gprs(bits: u32) -> Vec<Register> {
    GPR.iter()
        .enumerate()
        .map(|(n, &name)| {
            let kind =
                if name == "sp" { RegisterKind::StackPointer } else { RegisterKind::General };
            register(name, vec![format!("r{n}"), format!("${n}")], bits, kind, n != 0)
        })
        .collect()
}

fn cop0(names: &[&str; 32]) -> Vec<Register> {
    (0..32)
        .map(|n| register(&cop0_id(names, n), Vec::new(), 32, RegisterKind::Control, true))
        .collect()
}

fn ee_groups() -> Vec<RegisterGroup> {
    let special = vec![
        register("pc", Vec::new(), 32, RegisterKind::ProgramCounter, true),
        register("hi", Vec::new(), 128, RegisterKind::General, true),
        register("lo", Vec::new(), 128, RegisterKind::General, true),
        register("sa", Vec::new(), 32, RegisterKind::General, false),
    ];
    let fpu = (0..32)
        .map(|n| register(&format!("f{n}"), Vec::new(), 32, RegisterKind::Float, true))
        .chain([
            register("fpu-acc", Vec::new(), 32, RegisterKind::Float, false),
            register("fcr0", Vec::new(), 32, RegisterKind::Control, false),
            register("fcr31", Vec::new(), 32, RegisterKind::Control, true),
        ])
        .collect();
    let vu0 =
        (0..32)
            .map(|n| register(&format!("vf{n:02}"), Vec::new(), 128, RegisterKind::Vector, true))
            .chain((0..16).map(|n| {
                register(&format!("vi{n:02}"), Vec::new(), 16, RegisterKind::General, true)
            }))
            .chain([register("vu0-acc", Vec::new(), 128, RegisterKind::Vector, false)])
            .collect();
    vec![
        group("gpr", "General", gprs(128)),
        group("special", "PC, HI, LO, SA", special),
        group("cop0", "COP0", cop0(&EE_COP0)),
        group("fpu", "FPU (COP1)", fpu),
        group("vu0", "VU0 (COP2)", vu0),
    ]
}

fn iop_groups() -> Vec<RegisterGroup> {
    let special = vec![
        register("pc", Vec::new(), 32, RegisterKind::ProgramCounter, true),
        register("hi", Vec::new(), 32, RegisterKind::General, false),
        register("lo", Vec::new(), 32, RegisterKind::General, false),
    ];
    vec![
        group("gpr", "General", gprs(32)),
        group("special", "PC, HI, LO", special),
        group("cop0", "COP0", cop0(&IOP_COP0)),
    ]
}

/// The CPU-scoped capabilities each CPU has. A CPU that lists capabilities has only those of the CPU-scoped
/// ones: breakpoints, stepping and hints are the EE's; both CPUs disassemble.
const EE_CAPABILITIES: [&str; 12] = [
    "breakpoints.exec",
    "breakpoints.memory",
    "breakpoints.log",
    "execution.step-over",
    "execution.step-out",
    "execution.run-to",
    "code.disassemble",
    "code.assemble",
    "code.hints",
    "code.search",
    "threads",
    "call-stack",
];
const IOP_CAPABILITIES: [&str; 8] = [
    "breakpoints.exec",
    "breakpoints.memory",
    "breakpoints.log",
    "code.disassemble",
    "code.assemble",
    "code.search",
    "threads",
    "call-stack",
];

/// The game a disc with this serial holds. The title is not on the disc and
/// the image is not hashed (gigabytes, read again on every Describe), so
/// clients name and key it by serial.
pub(crate) fn game(serial: String) -> cdp::Game {
    // The third letter of Sony's prefixes says where the disc was sold:
    // SCUS/SLUS, SCES/SLES, SCPS/SLPS/SLPM, SCKA/SLKA, SCAJ/SLAJ.
    let region = match serial.as_bytes().get(2) {
        Some(b'U') => "NTSC-U",
        Some(b'E') => "PAL",
        Some(b'P') => "NTSC-J",
        Some(b'K') => "NTSC-K",
        Some(b'A') => "NTSC-A",
        _ => "",
    };
    cdp::Game {
        title: String::new(),
        serial,
        sha1: String::new(),
        path: String::new(),
        region: region.into(),
    }
}

pub(crate) fn cpus() -> Vec<cdp::Cpu> {
    vec![
        cdp::Cpu {
            id: EE.into(),
            name: "Emotion Engine (R5900)".into(),
            isa: "mips-r5900".into(),
            alternate_isas: Vec::new(),
            big_endian: false,
            address_bits: 32,
            code_space: space_id(AddressSpace::EeVirtual).into(),
            register_groups: ee_groups(),
            independently_steppable: true,
            capabilities: EE_CAPABILITIES.iter().map(|&c| c.into()).collect(),
        },
        cdp::Cpu {
            id: IOP.into(),
            name: "I/O Processor (R3000A)".into(),
            isa: "mips-r3000".into(),
            alternate_isas: Vec::new(),
            big_endian: false,
            address_bits: 32,
            code_space: space_id(AddressSpace::IopRam).into(),
            register_groups: iop_groups(),
            independently_steppable: false,
            capabilities: IOP_CAPABILITIES.iter().map(|&c| c.into()).collect(),
        },
    ]
}

/// The CDP id of an address space.
pub(crate) fn space_id(space: AddressSpace) -> &'static str {
    match space {
        AddressSpace::EeVirtual => "ee",
        AddressSpace::EeRam => "ee-ram",
        AddressSpace::Scratchpad => "scratchpad",
        AddressSpace::Bios => "bios",
        AddressSpace::IopRam => "iop-ram",
        AddressSpace::Vu0Code => "vu0-code",
        AddressSpace::Vu0Data => "vu0-data",
        AddressSpace::Vu1Code => "vu1-code",
        AddressSpace::Vu1Data => "vu1-data",
        AddressSpace::GsLocal => "gs-vram",
        AddressSpace::IopBus => "iop",
    }
}

/// The address space a CDP id names.
pub(crate) fn space_from_id(id: &str) -> Option<AddressSpace> {
    AddressSpace::ALL.into_iter().find(|&space| space_id(space) == id)
}

fn space_name(space: AddressSpace) -> &'static str {
    match space {
        AddressSpace::EeVirtual => "EE (virtual addresses)",
        AddressSpace::EeRam => "EE RAM",
        AddressSpace::Scratchpad => "EE scratchpad",
        AddressSpace::Bios => "Boot ROM (BIOS)",
        AddressSpace::IopRam => "IOP RAM",
        AddressSpace::Vu0Code => "VU0 micro memory",
        AddressSpace::Vu0Data => "VU0 data memory",
        AddressSpace::Vu1Code => "VU1 micro memory",
        AddressSpace::Vu1Data => "VU1 data memory",
        AddressSpace::GsLocal => "GS local memory",
        AddressSpace::IopBus => "IOP (physical addresses)",
    }
}

fn region(id: &str, name: &str, start: u64, length: u64, kind: RegionKind, view: &str) -> Region {
    Region {
        id: id.into(),
        name: name.into(),
        start,
        length,
        kind: kind.into(),
        view: view.into(),
        ..Default::default()
    }
}

/// A hardware block's registers, as CDP describes them.
fn io_registers(block: &hardware::Block) -> Vec<IoRegister> {
    block
        .registers
        .iter()
        .map(|r| IoRegister {
            name: r.name.into(),
            address: r.address.into(),
            bits: r.bits.into(),
            access: match r.access {
                Access::ReadWrite => IoAccess::ReadWrite,
                Access::ReadOnly => IoAccess::ReadOnly,
                Access::WriteOnly => IoAccess::WriteOnly,
            }
            .into(),
            reset_value: None,
            description: r.description.into(),
            fields: r
                .fields
                .iter()
                .map(|f| Bitfield {
                    name: f.name.into(),
                    lsb: f.lsb.into(),
                    width: f.width.into(),
                    description: f.description.into(),
                    values: f.values.iter().map(|&(v, name)| (v, name.into())).collect(),
                })
                .collect(),
        })
        .collect()
}

/// The EE's device registers, by physical address: its I/O window and the GS's privileged registers,
/// each holding its hardware blocks.
/// A hardware block as a region holding its registers.
fn block_region(b: &hardware::Block) -> Region {
    Region {
        description: b.description.into(),
        io_registers: io_registers(b),
        ..region(b.id, b.name, b.start.into(), b.length.into(), RegionKind::Io, "physical")
    }
}

fn ee_hardware() -> Vec<Region> {
    let window = |id: &str, name: &str, start: u64, length: u64, description: &str| Region {
        description: description.into(),
        children: hardware::EE_BLOCKS
            .iter()
            .filter(|b| (start..start + length).contains(&u64::from(b.start)))
            .map(block_region)
            .collect(),
        ..region(id, name, start, length, RegionKind::Io, "physical")
    };
    vec![
        window("ee-io", "EE hardware", 0x1000_0000, 0x1_0000, "EE device registers"),
        window(
            "gs-priv",
            "GS privileged registers",
            0x1200_0000,
            0x2000,
            "GS registers the EE reaches",
        ),
    ]
}

/// The IOP's physical address space: its memories, then each hardware block with its registers (peeked).
fn iop_regions(system: &System) -> Vec<Region> {
    let ram = AddressSpace::IopRam.size(system);
    let bios = AddressSpace::Bios.size(system);
    let mirror_of =
        |of: AddressSpace| Some(cdp::Address { space: space_id(of).into(), address: 0 });
    let memories = [
        Region {
            mirror_of: mirror_of(AddressSpace::IopRam),
            ..region("iop-ram", "IOP RAM", 0, ram, RegionKind::Mirror, "physical")
        },
        Region {
            description: "IOP RAM again, every 2 MiB".into(),
            mirror_of: mirror_of(AddressSpace::IopRam),
            ..region(
                "iop-ram-mirrors",
                "IOP RAM (mirrors)",
                ram,
                0x80_0000 - ram,
                RegionKind::Mirror,
                "physical",
            )
        },
        region("iop-scratchpad", "IOP scratchpad", 0x1f80_0000, 0x400, RegionKind::Ram, "physical"),
        Region {
            mirror_of: mirror_of(AddressSpace::Bios),
            ..region("iop-bios", "Boot ROM", 0x1fc0_0000, bios, RegionKind::Mirror, "physical")
        },
    ];
    let mut regions: Vec<Region> =
        memories.into_iter().chain(hardware::IOP_BLOCKS.iter().map(block_region)).collect();
    regions.sort_by_key(|r| r.start);
    regions
}

/// The parts of the EE's virtual address space the debugger reaches: memories, and device registers
/// (peeked).
fn ee_regions(system: &System) -> Vec<Region> {
    let ram = AddressSpace::EeRam.size(system);
    let bios = AddressSpace::Bios.size(system);
    let scratchpad = AddressSpace::Scratchpad.size(system);
    let mirror =
        |id: &str, name: &str, start: u64, length: u64, view: &str, of: AddressSpace| Region {
            mirror_of: Some(cdp::Address { space: space_id(of).into(), address: 0 }),
            ..region(id, name, start, length, RegionKind::Mirror, view)
        };
    vec![
        mirror("kuseg-ram", "EE RAM", 0, ram, "kuseg", AddressSpace::EeRam),
        mirror(
            "uncached-ram",
            "EE RAM (uncached)",
            0x2000_0000,
            ram,
            "uncached",
            AddressSpace::EeRam,
        ),
        mirror(
            "accelerated-ram",
            "EE RAM (uncached, accelerated)",
            0x3000_0000,
            ram,
            "uncached accelerated",
            AddressSpace::EeRam,
        ),
        mirror(
            "scratchpad",
            "Scratchpad",
            0x7000_0000,
            scratchpad,
            "scratchpad",
            AddressSpace::Scratchpad,
        ),
        mirror(
            "kseg0-ram",
            "EE RAM (kseg0)",
            0x8000_0000,
            ram,
            "kseg0, cached",
            AddressSpace::EeRam,
        ),
        mirror(
            "kseg1-ram",
            "EE RAM (kseg1)",
            0xA000_0000,
            ram,
            "kseg1, uncached",
            AddressSpace::EeRam,
        ),
        mirror("bios", "Boot ROM", 0x1FC0_0000, bios, "physical", AddressSpace::Bios),
        mirror("kseg0-bios", "Boot ROM (kseg0)", 0x9FC0_0000, bios, "kseg0", AddressSpace::Bios),
        mirror(
            "kseg1-bios",
            "Boot ROM (kseg1)",
            0xBFC0_0000,
            bios,
            "kseg1, reset vector",
            AddressSpace::Bios,
        ),
    ]
    .into_iter()
    .chain(ee_hardware())
    .collect()
}

pub(crate) fn spaces(system: &System) -> Vec<MemorySpace> {
    AddressSpace::ALL
        .into_iter()
        .map(|space| {
            let (kind, cpus, regions) = match space {
                AddressSpace::EeVirtual => (SpaceKind::CpuBus, vec![EE.into()], ee_regions(system)),
                AddressSpace::IopRam => (SpaceKind::Memory, vec![IOP.into()], Vec::new()),
                AddressSpace::IopBus => (SpaceKind::CpuBus, vec![IOP.into()], iop_regions(system)),
                AddressSpace::GsLocal => (SpaceKind::Memory, Vec::new(), Vec::new()),
                _ => (SpaceKind::Memory, vec![EE.into()], Vec::new()),
            };
            MemorySpace {
                id: space_id(space).into(),
                name: space_name(space).into(),
                kind: kind.into(),
                size: space.size(system),
                base: 0,
                writable: !matches!(space, AddressSpace::Bios | AddressSpace::GsLocal),
                big_endian: false,
                cpus,
                regions,
                watchable: false,
            }
        })
        .collect()
}

/// The TV. Its size is the usual 640x448; games change it, and each frame carries its own (finding the
/// current one would mean rendering a frame).
pub(crate) fn screens() -> Vec<Screen> {
    vec![Screen {
        id: "main".into(),
        name: "TV".into(),
        width: 640,
        height: 448,
        aspect_x: 4,
        aspect_y: 3,
        touch: false,
        layout_group: String::new(),
        placement: cdp::ScreenPlacement::Unspecified.into(),
    }]
}

/// DualShock 2 buttons in `ps2debug`'s `PadButton` order (the bit each sets).
pub(crate) const BUTTONS: [(&str, &str); 16] = [
    ("l2", "L2"),
    ("r2", "R2"),
    ("l1", "L1"),
    ("r1", "R1"),
    ("triangle", "Triangle"),
    ("circle", "Circle"),
    ("cross", "Cross"),
    ("square", "Square"),
    ("select", "Select"),
    ("l3", "L3"),
    ("r3", "R3"),
    ("start", "Start"),
    ("up", "Up"),
    ("right", "Right"),
    ("down", "Down"),
    ("left", "Left"),
];

/// Analog stick axes, 0-255 with 127 at rest (y grows downwards), in `ps2debug`'s `Sticks` order.
pub(crate) const AXES: [(&str, &str); 4] = [
    ("l-stick-x", "Left stick X"),
    ("l-stick-y", "Left stick Y"),
    ("r-stick-x", "Right stick X"),
    ("r-stick-y", "Right stick Y"),
];

pub(crate) const DUALSHOCK2: &str = "dualshock2";

fn dualshock2() -> InputDevice {
    let control = |id: &str, name: &str, kind: InputControlKind, max: f64| InputControl {
        id: id.into(),
        name: name.into(),
        kind: kind.into(),
        min: 0.0,
        max,
        pressure: false,
    };
    InputDevice {
        id: DUALSHOCK2.into(),
        name: "DualShock 2".into(),
        controls: BUTTONS
            .iter()
            .map(|&(id, name)| control(id, name, InputControlKind::Button, 1.0))
            .chain(AXES.iter().map(|&(id, name)| control(id, name, InputControlKind::Axis, 255.0)))
            .collect(),
    }
}

pub(crate) fn input_ports() -> Vec<InputPort> {
    (1..=2)
        .map(|n| InputPort {
            id: format!("port-{n}"),
            name: format!("Controller port {n}"),
            devices: vec![dualshock2()],
            current_device: DUALSHOCK2.into(),
            accessory_slots: Vec::new(),
        })
        .collect()
}

/// A register's value as CDP sends it: little-endian bytes of its width, and `u64` when it fits.
pub(crate) fn value(v: u128, bits: u32) -> cdp::Value {
    let bytes = v.to_le_bytes()[..(bits as usize).div_ceil(8)].to_vec();
    cdp::Value { bytes, u64: (bits <= 64).then_some(v as u64) }
}

/// A CDP value as a number (at most 128 bits).
pub(crate) fn value_to_u128(value: &cdp::Value) -> u128 {
    if value.bytes.is_empty() {
        return u128::from(value.u64.unwrap_or(0));
    }
    let mut bytes = [0; 16];
    let n = value.bytes.len().min(16);
    bytes[..n].copy_from_slice(&value.bytes[..n]);
    u128::from_le_bytes(bytes)
}

fn vector(v: [u32; 4]) -> u128 {
    v.iter().rev().fold(0, |acc, &lane| acc << 32 | u128::from(lane))
}

/// Every EE register by id, as `Registers.Read` returns them.
pub(crate) fn ee_values(r: &EeRegisters) -> Vec<(String, cdp::Value)> {
    let mut out = vec![
        ("pc".into(), value(u128::from(r.pc), 32)),
        ("hi".into(), value(r.hi, 128)),
        ("lo".into(), value(r.lo, 128)),
        ("sa".into(), value(u128::from(r.sa), 32)),
        ("fpu-acc".into(), value(u128::from(r.fpu_acc), 32)),
        ("fcr0".into(), value(u128::from(r.fcr[0]), 32)),
        ("fcr31".into(), value(u128::from(r.fcr[1]), 32)),
        ("vu0-acc".into(), value(vector(r.vu0_acc), 128)),
    ];
    out.extend(GPR.iter().zip(r.gpr).map(|(&name, v)| (name.to_owned(), value(v, 128))));
    out.extend(r.cop0.iter().enumerate().map(|(n, &v)| (ee_cop0_id(n), value(u128::from(v), 32))));
    out.extend(r.fpr.iter().enumerate().map(|(n, &v)| (format!("f{n}"), value(u128::from(v), 32))));
    out.extend(
        r.vu0_vf.iter().enumerate().map(|(n, &v)| (format!("vf{n:02}"), value(vector(v), 128))),
    );
    out.extend(
        r.vu0_vi.iter().enumerate().map(|(n, &v)| (format!("vi{n:02}"), value(u128::from(v), 16))),
    );
    out
}

/// Every IOP register by id.
pub(crate) fn iop_values(r: &IopRegisters) -> Vec<(String, cdp::Value)> {
    let mut out = vec![
        ("pc".into(), value(u128::from(r.pc), 32)),
        ("hi".into(), value(u128::from(r.hi), 32)),
        ("lo".into(), value(u128::from(r.lo), 32)),
    ];
    out.extend(GPR.iter().zip(r.gpr).map(|(&name, v)| (name.to_owned(), value(u128::from(v), 32))));
    out.extend(r.cop0.iter().enumerate().map(|(n, &v)| (iop_cop0_id(n), value(u128::from(v), 32))));
    out
}

/// The register group each EE register id is in, for reading only some groups.
pub(crate) fn ee_group_of(id: &str) -> &'static str {
    if GPR.contains(&id) {
        "gpr"
    } else if matches!(id, "pc" | "hi" | "lo" | "sa") {
        "special"
    } else if id.starts_with('f') && id != "fpu-acc" || matches!(id, "fpu-acc" | "fcr0" | "fcr31") {
        "fpu"
    } else if id.starts_with("vf") || id.starts_with("vi") || id == "vu0-acc" {
        "vu0"
    } else {
        "cop0"
    }
}

/// The IOP register group of an id.
pub(crate) fn iop_group_of(id: &str) -> &'static str {
    if GPR.contains(&id) {
        "gpr"
    } else if matches!(id, "pc" | "hi" | "lo") {
        "special"
    } else {
        "cop0"
    }
}

/// The engine register a writable CDP register id names on a CPU.
pub(crate) fn engine_register(cpu: &str, id: &str) -> Option<Engine> {
    let index = |prefix: &str, max: usize| {
        id.strip_prefix(prefix).and_then(|n| n.parse::<usize>().ok()).filter(|&n| n < max)
    };
    let gpr = GPR
        .iter()
        .position(|&name| name == id)
        .or_else(|| index("r", 32))
        .or_else(|| index("$", 32));
    match cpu {
        EE => match id {
            "pc" => Some(Engine::EePc),
            "hi" => Some(Engine::EeHi),
            "lo" => Some(Engine::EeLo),
            "fcr31" => Some(Engine::EeFcr31),
            _ => gpr
                .map(|n| Engine::EeGpr(n as u8))
                .or_else(|| (0..32).find(|&n| ee_cop0_id(n) == id).map(|n| Engine::EeCop0(n as u8)))
                .or_else(|| index("f", 32).map(|n| Engine::EeFpr(n as u8)))
                .or_else(|| index("vf", 32).map(|n| Engine::Vu0Vf(n as u8)))
                .or_else(|| index("vi", 16).map(|n| Engine::Vu0Vi(n as u8))),
        },
        IOP => match id {
            "pc" => Some(Engine::IopPc),
            _ => gpr.map(|n| Engine::IopGpr(n as u8)).or_else(|| {
                (0..32).find(|&n| iop_cop0_id(n) == id).map(|n| Engine::IopCop0(n as u8))
            }),
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn games_are_keyed_by_serial_with_the_region_it_names() {
        let us = game("SCUS-97275".into());
        assert_eq!((us.serial.as_str(), us.region.as_str()), ("SCUS-97275", "NTSC-U"));
        assert_eq!(game("SLES-50330".into()).region, "PAL");
        assert_eq!(game("SLPM-65001".into()).region, "NTSC-J");
        assert_eq!(game("ABCD-1".into()).region, "");
    }

    #[test]
    fn values_are_little_endian_of_the_register_width() {
        assert_eq!(value(0x1234, 16), cdp::Value { bytes: vec![0x34, 0x12], u64: Some(0x1234) });
        let wide = value(1 << 100, 128);
        assert_eq!(wide.bytes.len(), 16);
        assert_eq!(wide.u64, None);
        assert_eq!(value_to_u128(&wide), 1 << 100);
        assert_eq!(value_to_u128(&cdp::Value { bytes: Vec::new(), u64: Some(7) }), 7);
    }

    #[test]
    fn register_ids_name_engine_registers() {
        assert_eq!(engine_register(EE, "a0"), Some(Engine::EeGpr(4)));
        assert_eq!(engine_register(EE, "r31"), Some(Engine::EeGpr(31)));
        assert_eq!(engine_register(EE, "status"), Some(Engine::EeCop0(12)));
        assert_eq!(engine_register(EE, "f12"), Some(Engine::EeFpr(12)));
        assert_eq!(engine_register(EE, "vf03"), Some(Engine::Vu0Vf(3)));
        assert_eq!(engine_register(EE, "vi15"), Some(Engine::Vu0Vi(15)));
        assert_eq!(engine_register(EE, "fpu-acc"), None);
        assert_eq!(engine_register(IOP, "sr"), Some(Engine::IopCop0(12)));
        assert_eq!(engine_register(IOP, "sp"), Some(Engine::IopGpr(29)));
        assert_eq!(engine_register("vu1", "pc"), None);
    }

    fn system() -> System {
        System::new(ps2_system::Bios::new(vec![0; ps2_system::BIOS_SIZE]).unwrap())
    }

    #[test]
    fn every_described_register_has_a_value_and_group() {
        let system = system();
        let ee = ee_values(&EeRegisters::capture(&system));
        for group in ee_groups() {
            for register in group.registers {
                assert!(
                    ee.iter().any(|(id, _)| *id == register.id),
                    "EE {} has no value",
                    register.id
                );
                assert_eq!(ee_group_of(&register.id), group.id, "EE {}", register.id);
                // $zero is shown read-only though the engine accepts (and ignores) writes.
                if register.id != "zero" {
                    let writable = engine_register(EE, &register.id).is_some();
                    assert_eq!(register.writable, writable, "EE {}", register.id);
                }
            }
        }
        let iop = iop_values(&IopRegisters::capture(&system));
        for group in iop_groups() {
            for register in group.registers {
                assert!(
                    iop.iter().any(|(id, _)| *id == register.id),
                    "IOP {} has no value",
                    register.id
                );
                assert_eq!(iop_group_of(&register.id), group.id, "IOP {}", register.id);
            }
        }
    }

    #[test]
    fn describes_the_ee_hardware_registers() {
        let spaces = spaces(&system());
        let ee = spaces.iter().find(|s| s.id == space_id(AddressSpace::EeVirtual)).unwrap();
        let io = ee.regions.iter().find(|r| r.id == "ee-io").unwrap();
        let dmac = io.children.iter().find(|r| r.id == "dmac").unwrap();
        let stat = dmac.io_registers.iter().find(|r| r.name == "D_STAT").unwrap();
        assert_eq!((stat.address, stat.bits), (0x1000_e010, 32));
        assert!(stat.fields.iter().any(|f| f.name == "CIM" && f.lsb == 16 && f.width == 10));
        let gs = ee.regions.iter().find(|r| r.id == "gs-priv").unwrap();
        let csr = gs.children.iter().flat_map(|b| &b.io_registers).find(|r| r.name == "GS_CSR");
        assert_eq!(csr.map(|r| r.bits), Some(64));

        let iop = spaces.iter().find(|s| s.id == "iop").unwrap();
        assert!(
            iop.regions.windows(2).all(|w| w[0].start + w[0].length <= w[1].start),
            "sorted, apart"
        );
        let cdvd = iop.regions.iter().find(|r| r.id == "cdvd").unwrap();
        let status = cdvd.io_registers.iter().find(|r| r.name == "CDVD_STATUS").unwrap();
        assert_eq!((status.address, status.bits), (0x1f40_200a, 8));
    }

    #[test]
    fn space_ids_round_trip() {
        for space in AddressSpace::ALL {
            assert_eq!(space_from_id(space_id(space)), Some(space));
        }
        assert_eq!(space_from_id("nope"), None);
    }
}
