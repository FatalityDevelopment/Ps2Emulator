//! Conditions and log messages of breakpoints and watchpoints, written as
//! expressions (see [`crate::expr`] for the language).
//!
//! A rule belongs to a breakpoint or watchpoint: a hit counts only when its
//! condition holds. Watchpoint rules also see the access as `address`,
//! `value` and `size`, with the registers as they are after the instruction
//! that made it.

use ps2_system::System;

use crate::{
    AddressSpace, Processor, WatchHit,
    expr::{Env, Expr},
    registers, space,
};

/// What an expression of a watchpoint may name besides registers.
const ACCESS_NAMES: [&str; 3] = ["address", "value", "size"];

/// A condition, a log message and, for a watchpoint, a hit count.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rule {
    text: String,
    condition: Option<Expr>,
    log_format: String,
    /// Watchpoints: act only from the `n`th hit (0 and 1: every one).
    /// Breakpoints have [`crate::BreakpointSpec::hit_count`].
    pub hit_count: u32,
}

impl Rule {
    /// A rule for a point of `cpu`, on memory accesses if `watch`: hits
    /// count when `condition` is not 0 (empty: always), and a logged one
    /// says `log_format`, each `{expression}` in it replaced by its value.
    /// An error says what is wrong with the condition.
    pub fn new(
        cpu: Processor,
        watch: bool,
        condition: &str,
        log_format: &str,
    ) -> Result<Self, String> {
        let text = condition.trim();
        let condition = match text {
            "" => None,
            text => {
                Some(compile(cpu, watch, text).map_err(|e| format!("condition `{text}`: {e}"))?)
            }
        };
        Ok(Self { text: text.into(), condition, log_format: log_format.into(), hit_count: 0 })
    }

    /// The condition as written.
    pub fn condition(&self) -> &str {
        &self.text
    }

    /// The log message as written.
    pub fn log_format(&self) -> &str {
        &self.log_format
    }

    /// Whether a hit counts: `None` when the condition does not hold, else a
    /// note, empty unless the condition could not be evaluated. It then
    /// counts, so that the problem is seen.
    pub(crate) fn holds(&self, scope: &mut Scope<'_>) -> Option<String> {
        match self.condition.as_ref().map(|c| c.eval(scope)) {
            Some(Ok(0)) => None,
            None | Some(Ok(_)) => Some(String::new()),
            Some(Err(error)) => Some(format!("its condition failed: {error}")),
        }
    }

    /// The log message in `scope`: each `{expression}` becomes its value (8
    /// hex digits, or 16 when it needs them). Text that does not parse stays
    /// as written, and a failed evaluation shows as `{?}`.
    pub(crate) fn message(&self, scope: &mut Scope<'_>) -> String {
        let mut out = String::with_capacity(self.log_format.len());
        let mut rest = self.log_format.as_str();
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            rest = &rest[open..];
            let Some(close) = rest.find('}') else { break };
            match Expr::parse(&rest[1..close]).map(|e| e.eval(scope)) {
                Ok(Ok(value)) => out.push_str(&hex(value)),
                Ok(Err(_)) => out.push_str("{?}"),
                Err(_) => out.push_str(&rest[..=close]),
            }
            rest = &rest[close + 1..];
        }
        out.push_str(rest);
        out
    }
}

/// Parses `text`, checking its names.
fn compile(cpu: Processor, watch: bool, text: &str) -> Result<Expr, String> {
    let expr = Expr::parse(text)?;
    let (names, spaces) = expr.names();
    let known = |name: &str| {
        registers::find(cpu, name).is_some() || (watch && ACCESS_NAMES.contains(&name))
    };
    if let Some(name) = names.into_iter().find(|name| !known(name)) {
        return Err(format!("no register `{name}`"));
    }
    if let Some(space) = spaces.into_iter().find(|s| AddressSpace::from_id(s).is_none()) {
        return Err(format!("no memory space `{space}`"));
    }
    Ok(expr)
}

/// A value as 8 hex digits, or 16 when it does not fit 32 bits.
fn hex(value: i64) -> String {
    if (-(1 << 31)..1 << 32).contains(&value) {
        format!("{:08X}", value as u32)
    } else {
        format!("{:016X}", value as u64)
    }
}

/// What a rule's expressions see: a CPU's registers and memory, and for a
/// watchpoint the access.
pub(crate) struct Scope<'a> {
    pub(crate) system: &'a mut System,
    pub(crate) cpu: Processor,
    pub(crate) hit: Option<WatchHit>,
}

impl Env for Scope<'_> {
    fn name(&mut self, name: &str) -> Option<i64> {
        if let Some(hit) = &self.hit {
            match name {
                "address" => return Some(i64::from(hit.address)),
                "value" => return Some(hit.value as i64),
                "size" => return Some(i64::from(hit.size)),
                "pc" => return Some(i64::from(hit.pc)),
                _ => {}
            }
        }
        registers::find(self.cpu, name).map(|r| registers::value(self.system, r))
    }

    fn load(&mut self, space: Option<&str>, address: u64, size: u8) -> Result<u64, String> {
        let space = match space {
            Some(id) => {
                AddressSpace::from_id(id).ok_or_else(|| format!("no memory space `{id}`"))?
            }
            None if self.cpu == Processor::Iop => AddressSpace::IopBus,
            None => AddressSpace::EeVirtual,
        };
        let mut bytes = [0; 8];
        let unreadable =
            space::peek(self.system, space, address, &mut bytes[..usize::from(size).min(8)]);
        if !unreadable.is_empty() {
            return Err(format!("{}:{address:#x} cannot be read", space.id()));
        }
        Ok(u64::from_le_bytes(bytes))
    }
}

#[cfg(test)]
mod tests {
    use ps2_system::{BIOS_SIZE, Bios};

    use super::*;
    use crate::{Action, PointId};

    #[test]
    fn conditions_are_checked_when_written() {
        let rule = |watch, text| Rule::new(Processor::Ee, watch, text, "");
        assert!(rule(false, "a0 == 1 && u32[ee-ram:4] > 2 && f12 != 0").is_ok());
        assert!(rule(true, "value == 3 && size == 4").is_ok());
        for (watch, bad) in
            [(false, "value == 3"), (false, "a0 =="), (true, "u8[nope:0]"), (false, "r32")]
        {
            assert!(rule(watch, bad).unwrap_err().starts_with("condition `"), "{bad}");
        }
        assert!(Rule::new(Processor::Iop, false, "f12", "").is_err(), "the IOP has no FPU");
        assert_eq!(rule(false, "  ").unwrap(), Rule::default());
    }

    #[test]
    fn messages_show_values_as_the_debugger_does() {
        let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
        // As `lui a0, 0x8010` leaves it: sign-extended.
        system.ee.set_gpr(4, 0xffff_ffff_8010_0000);
        system.ee.set_gpr(5, 1 << 40);
        system.bus.ram.as_mut_slice()[0x10..0x12].copy_from_slice(&[0xfe, 0xff]);
        let mut scope = Scope { system: &mut system, cpu: Processor::Ee, hit: None };
        let rule = |format| Rule::new(Processor::Ee, true, "a0 == 0x80100000", format).unwrap();
        assert_eq!(rule("").holds(&mut scope), Some(String::new()));
        assert_eq!(
            rule("a0={a0} {a1} {s16[0x80000010]} {x} {1 +} {a0").message(&mut scope),
            "a0=80100000 0000010000000000 FFFFFFFE {?} {1 +} {a0"
        );
        scope.hit = Some(WatchHit {
            id: PointId(1),
            pc: 0x100,
            address: 0x20,
            cpu: Processor::Ee,
            size: 2,
            write: true,
            value: 7,
            action: Action::Log,
        });
        assert_eq!(rule("{pc}: {value} {size}").message(&mut scope), "00000100: 00000007 00000002");
        let failing = Rule::new(Processor::Ee, false, "u32[0x1_0000_0000]", "").unwrap();
        assert!(failing.holds(&mut scope).unwrap().contains("cannot be read"));
    }
}
