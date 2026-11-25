//! The MCP tools, called by an MCP client over an in-memory pipe, driving
//! a running emulator through its debug server.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

use ps2_debug_server::Session;
use ps2_mcp::Ps2Tools;
use ps2_system::{BIOS_SIZE, Bios, System};
use rmcp::{
    ServiceExt,
    model::CallToolRequestParams,
    service::{RoleClient, RunningService},
};
use serde_json::{Value, json};

const MAIN: u32 = 0x8001_0000;
/// `addiu t0, t0, 1`, then `b .-4` with a NOP in its delay slot.
const PROGRAM: [u32; 3] = [0x2508_0001, 0x1000_fffe, 0];

struct Emulator {
    addr: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Emulator {
    fn start() -> Self {
        let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
        for (k, word) in PROGRAM.iter().enumerate() {
            let at = (MAIN & 0x1fff_ffff) as usize + 4 * k;
            system.bus.ram.as_mut_slice()[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
        system.ee.cop0_mut().write(12, 0x7000_0000);
        system.ee.set_pc(MAIN);
        let mut session = Session::start("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = session.server.local_addr().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let field = system.timing().field_cycles;
                while !stop.load(Ordering::Relaxed) {
                    session.run_field(&mut system, field, &stop).unwrap();
                }
            })
        };
        Self { addr, stop, thread: Some(thread) }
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

async fn client(addr: &str, readonly: bool) -> RunningService<RoleClient, ()> {
    let (server_io, client_io) = tokio::io::duplex(1 << 20);
    let tools = Ps2Tools::new(addr, readonly).unwrap();
    tokio::spawn(async move {
        let running = tools.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    ().serve(client_io).await.unwrap()
}

/// Calls `tool`; returns its text and whether it reported an error.
async fn call(client: &RunningService<RoleClient, ()>, tool: &str, args: Value) -> (String, bool) {
    let Value::Object(args) = args else { panic!("arguments are an object") };
    let result = client
        .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(args))
        .await
        .unwrap();
    let text = result.content.iter().filter_map(|c| c.as_text()).map(|t| t.text.clone()).collect();
    (text, result.is_error == Some(true))
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_drive_the_emulator() {
    let emulator = Emulator::start();
    let client = client(&emulator.addr, false).await;

    let names: Vec<String> =
        client.list_all_tools().await.unwrap().into_iter().map(|t| t.name.into_owned()).collect();
    for name in ["ps2_status", "ps2_read_memory", "ps2_write_memory", "ps2_set_breakpoint"] {
        assert!(names.iter().any(|n| n == name), "{name} listed");
    }

    let (status, _) = call(&client, "ps2_status", json!({})).await;
    assert!(status.starts_with("running"), "{status}");

    let (text, error) =
        call(&client, "ps2_disassemble", json!({ "address": "0x80010000", "count": 2 })).await;
    assert!(!error && text.contains("80010000: 25080001  addiu"), "{text}");

    let (text, error) = call(
        &client,
        "ps2_write_memory",
        json!({ "space": "ee_ram", "address": "0x30000", "hex": "50 53 32 00" }),
    )
    .await;
    assert!(!error, "{text}");
    let (dump, _) =
        call(&client, "ps2_read_memory", json!({ "address": "0xa0030000", "length": 4 })).await;
    assert!(dump.contains("50 53 32 00") && dump.contains("|PS2.|"), "{dump}");
    let (values, _) = call(
        &client,
        "ps2_read_values",
        json!({ "space": "ee_ram", "addresses": ["0x30000", "0x1fffffe"], "size": 4 }),
    )
    .await;
    assert!(
        values.contains("00030000: 00325350") && values.contains("01fffffe: unmapped"),
        "{values}"
    );

    let (text, _) = call(&client, "ps2_set_breakpoint", json!({ "address": "0x80010000" })).await;
    assert!(text.starts_with("breakpoint "), "{text}");
    let (stop, _) = call(&client, "ps2_wait_for_pause", json!({})).await;
    assert!(stop.contains("pc 80010000"), "{stop}");

    let (regs, _) = call(&client, "ps2_registers", json!({})).await;
    assert!(regs.starts_with("pc 80010000") && regs.contains("  t0 "), "{regs}");
    let (text, error) =
        call(&client, "ps2_set_register", json!({ "register": "t0", "value": "41" })).await;
    assert!(!error, "{text}");
    let (stepped, _) = call(&client, "ps2_step", json!({ "kind": "into" })).await;
    assert!(stepped.starts_with("stepped; pc 80010004"), "{stepped}");
    let (regs, _) = call(&client, "ps2_registers", json!({})).await;
    assert!(regs.contains("  t0 000000000000002a"), "t0 counted from 41: {regs}");

    let (list, _) = call(&client, "ps2_list_points", json!({})).await;
    let id: u32 = list.split_whitespace().nth(1).unwrap().parse().unwrap();
    call(&client, "ps2_remove_point", json!({ "id": id })).await;
    let (list, _) = call(&client, "ps2_list_points", json!({})).await;
    assert_eq!(list, "no breakpoints or watchpoints");
    call(&client, "ps2_resume", json!({})).await;

    let (text, error) = call(&client, "ps2_read_memory", json!({ "address": "nowhere" })).await;
    assert!(error && text.contains("not a number"), "bad arguments are tool errors: {text}");
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn readonly_leaves_out_writes() {
    let emulator = Emulator::start();
    let client = client(&emulator.addr, true).await;
    let names: Vec<String> =
        client.list_all_tools().await.unwrap().into_iter().map(|t| t.name.into_owned()).collect();
    assert!(names.iter().any(|n| n == "ps2_read_memory"));
    assert!(!names.iter().any(|n| n == "ps2_write_memory" || n == "ps2_set_register"));
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_absent_emulator_is_explained() {
    let client = client("127.0.0.1:1", false).await;
    let (text, error) = call(&client, "ps2_status", json!({})).await;
    assert!(error && text.contains("--debug-server"), "{text}");
    client.cancel().await.unwrap();
}
