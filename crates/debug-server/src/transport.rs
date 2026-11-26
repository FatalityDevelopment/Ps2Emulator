//! Transports for the generated gRPC clients, and the hook that serves
//! other HTTP routes (the MCP endpoint) beside the gRPC services.
//!
//! A [`Transport`] is either a connection to a debug server or the
//! server's own services called in-process. A client written against it
//! (the emulator MCP tools) works the same either way, so the HTTP MCP
//! endpoint calls the services without a second network hop.

use std::{convert::Infallible, fmt, net::SocketAddr};

use tonic::{
    body::Body,
    codegen::{
        StdError,
        http::{Request, Response},
    },
    service::Routes,
    transport::Endpoint,
};
use tower::{ServiceExt, util::BoxCloneSyncService};

/// A gRPC transport for the generated clients (`proto::*_client`).
pub type Transport = BoxCloneSyncService<Request<Body>, Response<Body>, TransportError>;

/// Why a [`Transport`] could not carry a call (the connection failed).
///
/// A concrete type rather than a boxed `dyn Error`: with a boxed one, the
/// generated clients' futures do not prove `Send` (a compiler limitation
/// with higher-ranked lifetimes), which async callers such as MCP tools
/// need.
#[derive(Debug)]
pub struct TransportError(StdError);

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

/// Builds the routes served beside the gRPC services, given an in-process
/// [`Transport`] to them and the address the server is bound to (see
/// [`crate::Server::start_with`]). The routes must not use paths of the
/// form `/ps2debug.v1.*`.
pub type ExtraRoutes = Box<dyn FnOnce(Transport, SocketAddr) -> axum::Router + Send>;

/// A transport to the debug server at `addr` (`host:port`). Nothing
/// connects until the first call, so the server may start later.
pub fn connect_lazy(addr: &str) -> Result<Transport, String> {
    let channel = Endpoint::from_shared(format!("http://{addr}"))
        .map_err(|e| format!("bad debug server address `{addr}`: {e}"))?
        .connect_lazy();
    Ok(BoxCloneSyncService::new(channel.map_err(|e| TransportError(e.into()))))
}

/// A transport that calls `routes` in-process.
pub(crate) fn in_process(routes: Routes) -> Transport {
    let routes = ServiceExt::<Request<Body>>::map_err(routes, |never: Infallible| match never {});
    BoxCloneSyncService::new(routes)
}
