//! CDP's `Code.Assemble`: source to machine code through the EE crate's
//! assembler (the inverse of its disassembler), for the R5900 or the
//! R3000A, with Code Designer's labels (`name:` and `:name`).

use std::collections::HashMap;

use ps2_ee::asm::{self, Cpu};
use tonic::{Request, Response, Status};

use super::{Cdp, Reply};
use crate::cdp_proto as cdp;

/// Lines a request may hold, at most.
const MAX_LINES: usize = 65_536;

impl Cdp {
    pub(super) async fn code_assemble(
        &self,
        request: Request<cdp::AssembleRequest>,
    ) -> Reply<cdp::AssembleReply> {
        let r = request.into_inner();
        let cpu = match r.isa.as_str() {
            "" | "mips-r5900" => Cpu::R5900,
            "mips-r3000" => Cpu::R3000,
            other => return Err(Status::unimplemented(format!("no {other} assembler here"))),
        };
        let start = u32::try_from(r.address)
            .map_err(|_| Status::invalid_argument("PS2 addresses are 32-bit"))?;
        if r.source.lines().count() > MAX_LINES {
            return Err(Status::invalid_argument(format!("at most {MAX_LINES} lines at once")));
        }
        let symbols: HashMap<String, u32> = r
            .symbols
            .into_iter()
            .filter_map(|(name, a)| Some((name, u32::try_from(a).ok()?)))
            .collect();
        let mut data = Vec::new();
        let mut errors = Vec::new();
        let mut line_addresses = HashMap::new();
        for line in asm::assemble_source(&r.source, start, cpu, &symbols) {
            line_addresses.insert(line.line, u64::from(line.address));
            match line.word {
                Ok(word) => data.extend_from_slice(&word.to_le_bytes()),
                Err(e) => {
                    // A zero word in its place keeps the addresses after it right.
                    data.extend_from_slice(&[0; 4]);
                    errors.push(cdp::AssembleError {
                        line: line.line,
                        column: e.column as u32,
                        message: e.message,
                    });
                }
            }
        }
        Ok(Response::new(cdp::AssembleReply { data, errors, line_addresses }))
    }
}
