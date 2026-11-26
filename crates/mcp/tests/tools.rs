//! The MCP tools, called by an MCP client over an in-memory pipe, driving
//! a running emulator through its debug server.

mod common;

use common::Emulator;
use ps2_mcp::Ps2Tools;
use rmcp::{
    ServiceExt,
    model::CallToolRequestParams,
    service::{RoleClient, RunningService},
};
use serde_json::{Value, json};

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
    let (text, _) = call(&client, "ps2_disassemble", json!({ "count": 2 })).await;
    assert!(text.contains("; → 0x80010000 [TAKEN] [loop]"), "hints from the paused CPU: {text}");
    let (text, _) = call(&client, "ps2_disassemble", json!({ "count": 2, "hints": "none" })).await;
    assert!(!text.contains("TAKEN"), "{text}");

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

#[tokio::test(flavor = "multi_thread")]
async fn index_and_symbol_tools() {
    let emulator = Emulator::start();
    let client = client(&emulator.addr, true).await;

    let (text, error) = call(&client, "ps2_xrefs", json!({ "address": "0x80010000" })).await;
    assert!(error && text.contains("ps2_build_index"), "{text}");

    let (text, error) = call(
        &client,
        "ps2_set_labels",
        json!({ "labels": [{ "address": "0x80010000", "name": "count_loop", "kind": "function" }] }),
    )
    .await;
    assert!(!error, "labels are allowed read-only: {text}");
    let (text, _) = call(&client, "ps2_build_index", json!({})).await;
    assert!(text.starts_with("indexed 0x2000000 bytes"), "{text}");

    let (text, _) = call(&client, "ps2_xrefs", json!({ "address": "count_loop" })).await;
    assert!(
        text.starts_with("1 references to 00010000") && text.contains("00010004 jump"),
        "{text}"
    );
    let (text, _) =
        call(&client, "ps2_disassemble", json!({ "address": "count_loop", "count": 2 })).await;
    assert!(text.starts_with("count_loop:\n00010000"), "names resolve normalized: {text}");
    assert!(text.contains("-> count_loop"), "{text}");
    let (text, _) =
        call(&client, "ps2_symbols", json!({ "addresses": ["0x80010004"], "names": ["nope"] }))
            .await;
    assert_eq!(text, "80010004: no symbol\nnope: not found");
    let (text, _) = call(&client, "ps2_functions", json!({ "containing": "0x80010004" })).await;
    assert_eq!(text, "no function holds 80010004", "a loop nobody calls is no function");
    client.cancel().await.unwrap();
}
