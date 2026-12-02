//! The emulator's debug server: the `ps2debug` gRPC protocol
//! (`proto/ps2debug.proto`) over the [`ps2_debug`] engine.
//!
//! It is opt-in. A frontend that wants it starts a [`Session`]; without one
//! nothing here runs and the emulator's run path is unchanged.
//!
//! The server runs on threads of its own (a small Tokio runtime). Requests
//! become jobs that the emulation thread runs between slices of emulation
//! ([`Server::serve`]), so the [`ps2_system::System`] has one owner and
//! needs no locks. [`Session::run_field`] runs a field in short slices so
//! requests are answered promptly, and waits for requests while paused.
//!
//! Other HTTP routes can share the port ([`Server::start_with`]): the
//! frontend serves the MCP endpoint there, whose tools call the services
//! in-process through a [`Transport`].
//!
//! Events, console text and frames are pushed to subscribers: events and
//! console text in order, frames latest-only (a slow viewer gets fewer
//! frames, emulation never waits for it).

mod analysis;
mod cdp;
mod convert;
mod devices;
mod hints;
mod host;
mod network;
mod online;
mod search;
mod server;
mod service;
mod session;
mod trace;
mod transport;

/// Types and services generated from `proto/ps2debug.proto`.
#[allow(missing_docs, unreachable_pub, clippy::all)]
pub mod proto {
    tonic::include_proto!("ps2debug.v1");
}

/// Types and services generated from `proto/consoledbg/v1`, the Console
/// Debug Protocol (CDP) every emulator Code Designer Studio drives speaks.
#[allow(missing_docs, unreachable_pub, clippy::all)]
pub mod cdp_proto {
    tonic::include_proto!("consoledbg.v1");
}

pub use cdp::storage::{MemcardPaths, save_card};
pub use server::{MAX_MESSAGE_BYTES, PROTOCOL_VERSION, Server};
pub use session::Session;
pub use transport::{ExtraRoutes, Transport, TransportError, connect_lazy};
