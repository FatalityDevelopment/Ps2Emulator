//! The memory card tools, with no emulator: they read and change the card
//! files themselves.

use ps2_mcp::Ps2Tools;
use ps2_sio2::{
    MemoryCard,
    mcfs::{self, DIR_MODE, Entry, FILE_MODE, Save, Tod},
    savefile,
};
use rmcp::{
    ServiceExt,
    model::CallToolRequestParams,
    service::{RoleClient, RunningService},
};
use serde_json::{Value, json};

const NOW: Tod = Tod { second: 0, minute: 2, hour: 14, day: 30, month: 11, year: 2026 };

/// Tools whose debug server is not there (nothing listens on port 9).
async fn client(readonly: bool) -> RunningService<RoleClient, ()> {
    let (server_io, client_io) = tokio::io::duplex(1 << 20);
    let tools = Ps2Tools::new("127.0.0.1:9", readonly).unwrap();
    tokio::spawn(async move {
        let running = tools.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    ().serve(client_io).await.unwrap()
}

async fn call(client: &RunningService<RoleClient, ()>, tool: &str, args: Value) -> (String, bool) {
    let Value::Object(args) = args else { panic!("arguments are an object") };
    let result = client
        .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(args))
        .await
        .unwrap();
    let text = result.content.iter().filter_map(|c| c.as_text()).map(|t| t.text.clone()).collect();
    (text, result.is_error == Some(true))
}

fn entry(name: &str, mode: u16) -> Entry {
    Entry {
        mode,
        length: 0,
        created: NOW,
        cluster: 0,
        parent_entry: 0,
        modified: NOW,
        attr: 0,
        name: name.into(),
    }
}

/// A save with a text file and a binary one, as a .psu.
fn psu() -> Vec<u8> {
    savefile::write_psu(&Save {
        entry: entry("BASCUS-97275TEST", DIR_MODE),
        files: vec![
            (entry("notes.txt", FILE_MODE), b"ammo 30\n".to_vec()),
            (entry("data.bin", FILE_MODE), (0..3000).map(|i| i as u8).collect()),
        ],
    })
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ps2-mcp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test(flavor = "multi_thread")]
async fn cards_are_listed_extracted_and_changed_without_an_emulator() {
    let dir = temp_dir("cards");
    let image = dir.join("card.ps2");
    std::fs::write(&image, mcfs::format(NOW)).unwrap();
    let from = dir.join("test.psu");
    std::fs::write(&from, psu()).unwrap();
    let tools = client(false).await;
    let card = image.display().to_string();

    let (text, error) = call(&tools, "ps2_card_list", json!({ "card": card })).await;
    assert!(
        !error && text.contains("card image, 0 saves") && text.contains("(no saves)"),
        "{text}"
    );

    let args = json!({ "card": card, "from": from.display().to_string() });
    let (text, error) = call(&tools, "ps2_card_import", args.clone()).await;
    assert!(!error && text.starts_with("put BASCUS-97275TEST on"), "{text}");
    let (text, error) = call(&tools, "ps2_card_import", args).await;
    assert!(error && text.contains("already on the card"), "{text}");

    let (text, _) = call(&tools, "ps2_card_list", json!({ "card": card })).await;
    assert!(text.contains("1 saves") && text.contains("BASCUS-97275TEST"), "{text}");
    assert!(text.contains("2 files, 2.9 KiB, 2026-11-30 14:02"), "{text}");
    let (text, _) =
        call(&tools, "ps2_card_list", json!({ "card": card, "save": "bascus-97275test" })).await;
    assert!(text.contains("notes.txt  8 bytes") && text.contains("data.bin  2.9 KiB"), "{text}");

    // Small text in place; binary needs somewhere to go; a whole save is a .psu.
    let save = json!({ "card": card, "save": "BASCUS-97275TEST", "file": "notes.txt" });
    let (text, error) = call(&tools, "ps2_card_extract", save).await;
    assert!(!error && text.ends_with("ammo 30\n"), "{text}");
    let save = json!({ "card": card, "save": "BASCUS-97275TEST", "file": "data.bin" });
    let (text, error) = call(&tools, "ps2_card_extract", save).await;
    assert!(error && text.contains("give `to`"), "{text}");
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let save = json!({ "card": card, "save": "BASCUS-97275TEST", "to": out.display().to_string() });
    let (text, error) = call(&tools, "ps2_card_extract", save).await;
    assert!(!error, "{text}");
    let copied = std::fs::read(out.join("BASCUS-97275TEST.psu")).unwrap();
    assert_eq!(savefile::read(&copied).unwrap().files.len(), 2);

    let delete = json!({ "card": card, "save": "BASCUS-97275TEST" });
    let (text, error) = call(&tools, "ps2_card_delete", delete.clone()).await;
    assert!(!error, "{text}");
    let (text, _) = call(&tools, "ps2_card_list", json!({ "card": card })).await;
    assert!(text.contains("0 saves"), "{text}");
    let (text, error) = call(&tools, "ps2_card_delete", delete).await;
    assert!(error && text.contains("no save"), "{text}");
    MemoryCard::from_image(std::fs::read(&image).unwrap()).unwrap();

    // A folder card gets a folder per save, and loses it again.
    let folder = dir.join("Mcd002.ps2");
    std::fs::create_dir_all(&folder).unwrap();
    let card = folder.display().to_string();
    let args = json!({ "card": card, "from": from.display().to_string() });
    let (text, error) = call(&tools, "ps2_card_import", args).await;
    assert!(!error, "{text}");
    assert_eq!(std::fs::read(folder.join("BASCUS-97275TEST/notes.txt")).unwrap(), b"ammo 30\n");
    let (text, _) = call(&tools, "ps2_card_list", json!({ "card": card })).await;
    assert!(text.contains("folder card, 1 saves"), "{text}");
    let delete = json!({ "card": card, "save": "BASCUS-97275TEST" });
    let (text, error) = call(&tools, "ps2_card_delete", delete).await;
    assert!(!error, "{text}");
    assert!(!folder.join("BASCUS-97275TEST").exists());

    let (text, error) =
        call(&tools, "ps2_hdd_list", json!({ "disk": image.display().to_string() })).await;
    assert!(error && text.contains("no APA partition table"), "{text}");
    tools.cancel().await.unwrap();

    // Read-only leaves out the tools that change cards.
    let readonly = client(true).await;
    let names: Vec<String> =
        readonly.list_all_tools().await.unwrap().into_iter().map(|t| t.name.into_owned()).collect();
    for name in ["ps2_card_list", "ps2_card_extract", "ps2_hdd_list", "ps2_hdd_extract"] {
        assert!(names.iter().any(|n| n == name), "{name} listed");
    }
    assert!(!names.iter().any(|n| n == "ps2_card_import" || n == "ps2_card_delete"));
    readonly.cancel().await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}
