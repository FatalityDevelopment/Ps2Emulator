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
    assert!(!names.iter().any(|n| n == "ps2_set_patch" || n == "ps2_press"));
    assert!(!names.iter().any(|n| n == "ps2_load_state"));
    assert!(names.iter().any(|n| n == "ps2_save_state"));
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn save_states_go_back_to_a_moment() {
    let emulator = Emulator::start();
    let client = client(&emulator.addr, false).await;
    let write =
        |address: &str, hex: &str| json!({ "space": "ee_ram", "address": address, "hex": hex });
    let read = json!({ "address": "0xa0030000", "length": 4 });
    call(&client, "ps2_write_memory", write("0x30000", "11 22 33 44")).await;
    let (text, error) = call(&client, "ps2_save_state", json!({ "slot": 2 })).await;
    assert!(!error && text.starts_with("saved to slot 2"), "{text}");
    let (text, _) = call(&client, "ps2_list_states", json!({})).await;
    assert!(text.starts_with("slot 2: "), "{text}");
    call(&client, "ps2_write_memory", write("0x30000", "00 00 00 00")).await;
    let (text, error) = call(&client, "ps2_load_state", json!({ "slot": 2 })).await;
    assert!(!error && text == "loaded slot 2", "{text}");
    let (dump, _) = call(&client, "ps2_read_memory", read).await;
    assert!(dump.contains("11 22 33 44"), "the state put memory back: {dump}");
    let (text, error) = call(&client, "ps2_load_state", json!({})).await;
    assert!(error && text.contains("a slot (0-9) or a path"), "{text}");
    let (text, error) = call(&client, "ps2_load_state", json!({ "slot": 5 })).await;
    assert!(error && text.contains("empty"), "{text}");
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

#[tokio::test(flavor = "multi_thread")]
async fn search_tools_find_a_value_and_a_chain_to_it() {
    let emulator = Emulator::start();
    let client = client(&emulator.addr, false).await;
    let write =
        |address: &str, hex: &str| json!({ "space": "ee_ram", "address": address, "hex": hex });
    call(&client, "ps2_write_memory", write("0x30000", "64 00 00 00")).await;
    call(&client, "ps2_write_memory", write("0x30100", "64 00 00 00")).await;
    let (text, error) = call(
        &client,
        "ps2_scan",
        json!({ "value": "100", "start": "0x80030000", "end": "0x80031000" }),
    )
    .await;
    assert!(!error && text.contains(": 2 candidates after 1 scan "), "{text}");
    let id: u32 = text.split([' ', ':']).nth(1).unwrap().parse().unwrap();

    call(&client, "ps2_write_memory", write("0x30000", "5a 00 00 00")).await;
    let (text, _) =
        call(&client, "ps2_scan", json!({ "scan": id, "compare": "decreased_by", "value": "10" }))
            .await;
    assert!(text.contains("1 candidates after 2 scans") && text.contains("00030000  90"), "{text}");
    let (text, _) = call(&client, "ps2_undo_scan", json!({ "scan": id })).await;
    assert!(text.contains("2 candidates"), "{text}");
    call(&client, "ps2_end_scan", json!({ "scan": id })).await;

    call(&client, "ps2_write_memory", write("0x100010", "00 00 18 80")).await;
    call(&client, "ps2_write_memory", write("0x180020", "00 00 19 00")).await;
    let (text, _) = call(
        &client,
        "ps2_find_pointers",
        json!({ "target": "0x80190008", "base_start": "0x100000", "base_end": "0x110000" }),
    )
    .await;
    assert!(
        text.ends_with(
            "
00100010 +20 +8"
        ),
        "{text}"
    );
    let (text, _) = call(
        &client,
        "ps2_check_pointers",
        json!({ "chains": ["00100010 +20 +8"], "target": "0x190008" }),
    )
    .await;
    assert_eq!(text, "00100010 +20 +8 -> 00190008");

    let (text, _) = call(&client, "ps2_snapshot", json!({ "name": "before" })).await;
    assert!(text.starts_with("snapshot "), "{text}");
    let before: u32 = text.split(' ').nth(1).unwrap().parse().unwrap();
    call(&client, "ps2_write_memory", write("0x30000", "01 00 00 00")).await;
    let (text, _) =
        call(&client, "ps2_diff", json!({ "before": before, "from": "0x30000", "limit": 1 })).await;
    assert!(text.starts_with("00030000 +4    5a 00 00 00 -> 01 00 00 00"), "{text}");
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn trace_and_os_tools() {
    let emulator = Emulator::start();
    let client = client(&emulator.addr, true).await;
    let (text, error) =
        call(&client, "ps2_trace_start", json!({ "branches": true, "limit": 2 })).await;
    assert!(!error && text.contains(": running"), "traces are allowed read-only: {text}");
    let id: u32 = text.split([' ', ':']).nth(1).unwrap().parse().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let (text, _) = call(&client, "ps2_trace_stop", json!({ "trace": id })).await;
    assert!(
        text.contains(": stopped")
            && text.contains(
                "
branch 80010004 -> 80010000"
            ),
        "{text}"
    );
    let (text, _) = call(&client, "ps2_coverage", json!({ "trace": id })).await;
    assert!(
        text.starts_with("3 instructions in 1 ranges") && text.ends_with("00010000-00010008"),
        "{text}"
    );
    let (text, _) = call(&client, "ps2_threads", json!({})).await;
    assert_eq!(text, "no threads (is the kernel up?)");
    let (text, _) = call(&client, "ps2_stack", json!({})).await;
    assert!(text.starts_with("#0  8001000"), "{text}");
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn patch_and_pad_tools() {
    let emulator = Emulator::start();
    let client = client(&emulator.addr, false).await;
    let (text, error) = call(
        &client,
        "ps2_set_patch",
        json!({ "name": "health", "codes": "20030000 000003E7
90000000 00000000" }),
    )
    .await;
    assert!(!error && text.starts_with("patch \"health\": on, 1 rows"), "{text}");
    assert!(text.contains("ignored: line 2"), "{text}");
    let (text, _) = call(&client, "ps2_patches", json!({})).await;
    assert!(text.starts_with("patch \"health\""), "{text}");
    call(&client, "ps2_remove_patch", json!({ "name": "health" })).await;
    let (text, _) = call(&client, "ps2_patches", json!({})).await;
    assert_eq!(text, "no patches");

    let (text, _) = call(&client, "ps2_hold", json!({ "buttons": ["cross", "R1"] })).await;
    assert_eq!(text, "port 0: r1 + cross");
    let (text, _) = call(&client, "ps2_press", json!({ "buttons": ["start"], "fields": 3 })).await;
    // The emulator runs on: a field may end before the answer is made.
    let left = text.strip_prefix("port 0: start for ").and_then(|rest| rest.split(' ').next());
    assert!(matches!(left, Some("1" | "2" | "3")), "{text}");
    let (text, _) = call(&client, "ps2_release", json!({})).await;
    assert_eq!(text, "port 0: nothing held");
    let (text, error) = call(&client, "ps2_press", json!({ "buttons": ["turbo"] })).await;
    assert!(error && text.contains("no button"), "{text}");
    let (text, _) = call(&client, "ps2_network", json!({})).await;
    assert_eq!(text, "no network adapter (start the emulator with --network)");
    let (text, error) =
        call(&client, "ps2_capture", json!({ "port": 53, "protocol": "udp" })).await;
    assert!(error && text.contains("one of protocol, port or ip"), "{text}");
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn media_tools() {
    let blank = Emulator::start();
    let blank_client = client(&blank.addr, false).await;
    let (text, error) = call(&blank_client, "ps2_screenshot", json!({})).await;
    assert!(error && text.contains("nothing is displayed"), "{text}");
    blank_client.cancel().await.unwrap();

    // Circuit 1 on: 64x32 pixels of the background colour.
    let emulator = Emulator::start_setup(None, |system| {
        system.bus.gs().write64(0x00, 1);
        system.bus.gs().write64(0x70, 10 << 9);
        system.bus.gs().write64(0x80, (63 << 32) | (31 << 44));
        system.bus.gs().write64(0xe0, 0x30_20_10);
    });
    let client = client(&emulator.addr, false).await;
    let (text, error) = call(&client, "ps2_console", json!({})).await;
    assert!(!error && text == "no console output", "{text}");
    let (text, error) = call(&client, "ps2_console", json!({ "source": "spu" })).await;
    assert!(error && text.contains("ee, iop or both"), "{text}");

    let (text, error) = call(&client, "ps2_frame_advance", json!({ "fields": 2 })).await;
    assert!(!error && text.starts_with("frame advance done"), "{text}");
    let Value::Object(args) = json!({ "half": true }) else { unreachable!() };
    let result = client
        .call_tool(CallToolRequestParams::new("ps2_screenshot").with_arguments(args))
        .await
        .unwrap();
    assert_ne!(result.is_error, Some(true), "{:?}", result.content);
    assert!(result.content[0].as_text().unwrap().text.starts_with("32×16"));
    let image = result.content[1].as_image().expect("an image");
    assert_eq!(image.mime_type, "image/png");
    assert!(image.data.starts_with("iVBORw0KGgo"), "PNG data in base64");
    client.cancel().await.unwrap();
}

/// Takes what the PS2 sends, and sends nothing back.
struct Sink;

impl ps2_dev9::NetBackend for Sink {
    fn send(&mut self, _: &[u8]) {}

    fn recv(&mut self) -> Option<Vec<u8>> {
        None
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_shows_frames_and_their_bytes() {
    let emulator = Emulator::start_setup(None, |system| system.bus.dev9.attach(Box::new(Sink)));
    let client = client(&emulator.addr, false).await;
    // A UDP frame from the PS2 to a DNS server, sent while the capture runs.
    let mut frame = vec![0xff; 6];
    frame.extend([0x00, 0x04, 0x1f, 0x82, 0x30, 0x31, 0x08, 0x00]);
    frame.extend([0x45, 0, 0, 28, 0, 0, 0, 0, 64, 17, 0, 0, 192, 0, 2, 100, 192, 0, 2, 1]);
    frame.extend([0x04, 0xd2, 0x00, 0x35, 0x00, 0x08, 0x00, 0x00]);
    let url = format!("http://{}", emulator.addr);
    let sent = frame.clone();
    let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
    // Sent again and again until the capture ends: under load the capture may start late, after a single
    // frame would have gone by. Only the first frame captured is checked.
    let inject = tokio::spawn(async move {
        let mut network =
            ps2_debug_server::proto::network_client::NetworkClient::connect(url).await.unwrap();
        loop {
            let request = ps2_debug_server::proto::InjectRequest {
                direction: ps2_debug_server::proto::NetDirection::NetTx.into(),
                frame: sent.clone(),
            };
            assert!(network.inject(request).await.unwrap().into_inner().accepted);
            tokio::select! {
                _ = &mut stopped => break,
                () = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
            }
        }
    });
    let (text, error) =
        call(&client, "ps2_capture", json!({ "seconds": 1.0, "bytes": true })).await;
    let _ = stop.send(());
    inject.await.unwrap();
    assert!(!error, "{text}");
    let mut lines = text.lines();
    let first = lines.next().unwrap();
    assert!(first.starts_with("-> 42 bytes") && first.contains("[UDP] src=1234 dst=53"), "{text}");
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD.encode(&frame);
    assert_eq!(lines.next().map(str::trim), Some(data.as_str()), "{text}");
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn assembling_and_scripts() {
    let emulator = Emulator::start();
    let client = client(&emulator.addr, false).await;
    let (text, error) = call(
        &client,
        "ps2_asm",
        json!({ "source": "addiu v0, zero, 5\nj 0x100000", "at": "0x100000" }),
    )
    .await;
    assert!(!error && text.starts_with("00100000  24020005  addiu"), "{text}");
    assert!(text.contains("00100004  08040000"), "{text}");

    let (text, error) =
        call(&client, "ps2_cds_compile", json!({ "source": "address $00100000\nli q9, 1" })).await;
    assert!(error && text.contains("2:4: error CDS0013: unrecognized GPR register 'q9'"), "{text}");

    let failing = "assert mem[$00100000] == $DEADBEEF\naddress $00100000\nnop\n";
    let (text, error) = call(&client, "ps2_cds_apply", json!({ "source": failing })).await;
    assert!(error && text.contains("failed (it holds"), "{text}");

    let script = "address $00100000\nli v0, 5\nfreeze $00100010 = $7\nlog \"on\"\n";
    let (text, error) =
        call(&client, "ps2_cds_apply", json!({ "source": script, "name": "t", "mode": "write" }))
            .await;
    assert!(!error, "{text}");
    assert!(text.contains("wrote 4 bytes at 00100000"), "{text}");
    assert!(text.contains("patch \"t\": on, 1 rows") && text.contains("line 4: on"), "{text}");
    let (text, _) =
        call(&client, "ps2_read_memory", json!({ "address": "0x100000", "length": 4 })).await;
    assert!(text.contains("05 00 02 24"), "{text}");
    call(&client, "ps2_remove_patch", json!({ "name": "t" })).await;
    client.cancel().await.unwrap();

    let readonly = self::client(&emulator.addr, true).await;
    let names: Vec<String> =
        readonly.list_all_tools().await.unwrap().into_iter().map(|t| t.name.into_owned()).collect();
    assert!(names.iter().any(|n| n == "ps2_cds_compile") && names.iter().any(|n| n == "ps2_asm"));
    assert!(!names.iter().any(|n| n == "ps2_cds_apply"));
    readonly.cancel().await.unwrap();
}
