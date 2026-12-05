//! The `Media` service: screenshots of the displayed frame, and console
//! text with its backlog.

mod common;

use std::time::Duration;

use common::Emulator;
use ps2_debug_server::proto::{
    ConsoleRequest, Empty, PauseRequest, console_text::Source, execution_client::ExecutionClient,
    media_client::MediaClient,
};
use ps2_ee::Bus;
use tokio_stream::StreamExt;

/// GS privileged registers (offsets from `0x1200_0000`).
const PMODE: u32 = 0x00;
const DISPFB1: u32 = 0x70;
const DISPLAY1: u32 = 0x80;
const BGCOLOR: u32 = 0xe0;
/// The debug console's output port.
const KPUTCHAR: u32 = 0x1000_f180;

#[tokio::test(flavor = "multi_thread")]
async fn a_screenshot_is_the_displayed_frame_also_while_paused() {
    let emulator = Emulator::start_with(false, |system| {
        // Circuit 1 on: 64x32 pixels of blank (transparent) memory over the
        // background colour.
        system.bus.gs().write64(PMODE, 1);
        system.bus.gs().write64(DISPFB1, 10 << 9);
        system.bus.gs().write64(DISPLAY1, (63 << 32) | (31 << 44));
        system.bus.gs().write64(BGCOLOR, 0x30_20_10);
    });
    let mut execution = ExecutionClient::connect(emulator.url()).await.unwrap();
    execution.pause(PauseRequest { client: 0 }).await.unwrap();
    let mut media = MediaClient::connect(emulator.url()).await.unwrap();
    let frame = media.screenshot(Empty {}).await.unwrap().into_inner();
    assert_eq!((frame.width, frame.height), (64, 32));
    assert_eq!(frame.rgba, [0x10, 0x20, 0x30, 0xff].repeat(64 * 32));
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_display_there_is_no_screenshot() {
    let emulator = Emulator::start(false);
    let mut media = MediaClient::connect(emulator.url()).await.unwrap();
    let status = media.screenshot(Empty {}).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
}

#[tokio::test(flavor = "multi_thread")]
async fn console_text_printed_before_subscribing_is_in_the_backlog() {
    let emulator = Emulator::start_with(false, |system| {
        for &byte in b"hello from the EE\n" {
            system.bus.write8(KPUTCHAR, byte);
        }
    });
    let mut media = MediaClient::connect(emulator.url()).await.unwrap();
    // The first field forwards the text; wait for it to have run.
    let mut text = Vec::new();
    for _ in 0..100 {
        let mut stream =
            media.console(ConsoleRequest { backlog: true }).await.unwrap().into_inner();
        while let Ok(Some(chunk)) =
            tokio::time::timeout(Duration::from_millis(50), stream.next()).await
        {
            let chunk = chunk.unwrap();
            assert_eq!(chunk.source, Source::Ee as i32);
            text.extend(chunk.text);
        }
        if !text.is_empty() {
            break;
        }
    }
    assert_eq!(text, b"hello from the EE\n");

    // Without the backlog, the old text is not sent again.
    let mut stream = media.console(ConsoleRequest { backlog: false }).await.unwrap().into_inner();
    assert!(tokio::time::timeout(Duration::from_millis(200), stream.next()).await.is_err());
}
