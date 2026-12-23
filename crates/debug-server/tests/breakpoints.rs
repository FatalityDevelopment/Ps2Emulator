//! CDP's Breakpoints service over a real socket: conditions, log messages
//! and hit counts, on the test program (a loop counting `t0` up).

mod common;

use std::time::Duration;

use common::{Emulator, MAIN};
use ps2_debug_server::cdp_proto::{
    self as cdp, Breakpoint, BreakpointAction, BreakpointKind, EventsRequest, SetBreakpointRequest,
    breakpoints_client::BreakpointsClient, event::Kind, execution_client::ExecutionClient,
    session_client::SessionClient,
};
use tokio_stream::StreamExt;
use tonic::Code;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

/// A breakpoint on the loop's `addiu t0, t0, 1`.
fn on_the_loop(condition: &str) -> Breakpoint {
    Breakpoint {
        kind: BreakpointKind::Execute.into(),
        address: Some(cdp::Address { space: "ee".into(), address: MAIN.into() }),
        condition: condition.into(),
        enabled: true,
        ..Default::default()
    }
}

/// The next event `wanted` picks, within a generous time.
async fn next<T>(
    events: &mut tonic::Streaming<cdp::Event>,
    wanted: impl Fn(Kind) -> Option<T>,
) -> T {
    let found = async {
        loop {
            let event = events.next().await.expect("the stream goes on").unwrap();
            if let Some(found) = event.kind.and_then(&wanted) {
                return found;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), found).await.expect("an event in time")
}

#[test]
fn conditions_and_log_messages_are_expressions() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel =
            tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await.unwrap();
        let mut breakpoints = BreakpointsClient::new(channel.clone());
        let mut execution = ExecutionClient::new(channel.clone());
        let mut events = SessionClient::new(channel)
            .events(EventsRequest::default())
            .await
            .unwrap()
            .into_inner();
        let set = |breakpoint| SetBreakpointRequest { breakpoint: Some(breakpoint) };

        let log = Breakpoint {
            action: BreakpointAction::Log.into(),
            log_format: "t0 is {t0}".into(),
            ..on_the_loop("(t0 & 0xfff) == 0x10")
        };
        breakpoints.set(set(log)).await.unwrap();
        let logged = next(&mut events, |kind| match kind {
            Kind::BreakpointLogged(logged) => Some(logged),
            _ => None,
        });
        let message = logged.await.message;
        assert!(message.starts_with("t0 is ") && message.ends_with("010"), "{message}");

        let stop = breakpoints.set(set(on_the_loop("(t0 & 0xff) == 0x20"))).await.unwrap();
        let stop = stop.into_inner().breakpoint.unwrap();
        let paused = next(&mut events, |kind| match kind {
            Kind::Paused(paused) => Some(paused),
            _ => None,
        });
        assert_eq!(paused.await.breakpoint_id, Some(stop.id));
        let listed = breakpoints.list(cdp::ListBreakpointsRequest {}).await.unwrap().into_inner();
        let listed: Vec<_> =
            listed.breakpoints.iter().map(|b| (&*b.condition, &*b.log_format)).collect();
        assert_eq!(listed, [("(t0 & 0xfff) == 0x10", "t0 is {t0}"), ("(t0 & 0xff) == 0x20", "")]);
        breakpoints.remove(cdp::RemoveBreakpointRequest { id: stop.id }).await.unwrap();

        // What cannot be evaluated stops, and says why.
        breakpoints.set(set(on_the_loop("u32[0x1_0000_0000] == 0"))).await.unwrap();
        execution.resume(cdp::ResumeRequest {}).await.unwrap();
        let paused = next(&mut events, |kind| match kind {
            Kind::Paused(paused) => Some(paused),
            _ => None,
        });
        assert!(paused.await.message.contains("cannot be read"));

        let bad = breakpoints.set(set(on_the_loop("t0 = 5"))).await.unwrap_err();
        assert_eq!(bad.code(), Code::InvalidArgument, "{bad}");
        let count = breakpoints.list(cdp::ListBreakpointsRequest {}).await.unwrap().into_inner();
        assert_eq!(count.breakpoints.len(), 2, "a refused one is not kept");
    });
}
