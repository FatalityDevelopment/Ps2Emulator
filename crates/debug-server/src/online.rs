//! The Online service: the state and log of the private online servers
//! (`ps2-online`) the emulator runs with `--online`. Nothing here touches
//! the emulation thread.

use std::{
    pin::Pin,
    sync::{Arc, PoisonError},
};

use ps2_online::{Entry, Online as Servers, ServerStatus};
use tokio_stream::{Stream, StreamExt, wrappers::BroadcastStream};
use tonic::{Request, Response, Status};

use crate::{
    proto::{self, Empty, online_server::Online},
    service::Service,
};

type Reply<T> = Result<Response<T>, Status>;

fn server(status: ServerStatus) -> proto::OnlineServer {
    proto::OnlineServer {
        name: status.name.into(),
        description: status.description.into(),
        protocol: status.protocol.into(),
        port: u32::from(status.port),
        state: status.state.name().into(),
        detail: status.state.detail().into(),
        address: status.address.map(|a| a.to_string()).unwrap_or_default(),
        connections: status.connections,
        total_connections: status.total_connections,
        requests: status.requests,
        errors: status.errors,
        bytes_in: status.bytes_in,
        bytes_out: status.bytes_out,
        last_activity_ms: status.last_activity_ms,
    }
}

fn line(entry: Entry) -> proto::OnlineLogLine {
    proto::OnlineLogLine {
        time_ms: entry.time_ms,
        level: entry.level.name().into(),
        server: entry.server.into(),
        text: entry.text,
    }
}

impl Service {
    fn online(&self) -> Option<Arc<Servers>> {
        self.shared.online.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

#[tonic::async_trait]
impl Online for Service {
    async fn status(&self, _: Request<Empty>) -> Reply<proto::OnlineStatus> {
        let Some(online) = self.online() else {
            return Ok(Response::new(proto::OnlineStatus::default()));
        };
        let activity = online.activity();
        Ok(Response::new(proto::OnlineStatus {
            running: true,
            server_ip: online.server_ip().to_string(),
            servers: online.status().into_iter().map(server).collect(),
            activity: Some(proto::OnlineActivity {
                accounts: activity.accounts,
                players_online: activity.players_online,
                games: activity.games,
                players_in_games: activity.players_in_games,
                dnas_logins: activity.dnas_logins,
            }),
        }))
    }

    type LogStream = Pin<Box<dyn Stream<Item = Result<proto::OnlineLogLine, Status>> + Send>>;

    async fn log(&self, request: Request<proto::OnlineLogRequest>) -> Reply<Self::LogStream> {
        let online = self
            .online()
            .ok_or_else(|| Status::unavailable("the emulator was started without --online"))?;
        let (backlog, receiver) = online.log().subscribe();
        let backlog: Vec<_> = if request.into_inner().backlog {
            backlog.into_iter().map(|entry| Ok(line(entry))).collect()
        } else {
            Vec::new()
        };
        let lines = tokio_stream::iter(backlog).chain(
            BroadcastStream::new(receiver).filter_map(|entry| entry.ok().map(|e| Ok(line(e)))),
        );
        Ok(Response::new(Box::pin(lines)))
    }
}
