//! The control channel: `ps2debug.v1.Online` (the servers' state and log)
//! and `ps2debug.v1.Network` (the capture of the servers' own traffic, see
//! [`frames`](crate::frames)), as `proto/ps2debug.proto` defines them.

use std::{pin::Pin, sync::Arc};

use ps2_dev9::{CaptureDirection, CaptureFilter, DirectionFilter, Protocol, dissect};
use ps2_online::{Entry, Online as Servers, ServerStatus};
use tokio_stream::{Stream, StreamExt, wrappers::BroadcastStream};
use tonic::{Request, Response, Status};

use crate::{
    frames::{Recorder, SERVER_MAC},
    proto::{self, Empty, network_server::Network, online_server::Online},
};

/// Frames one take returns, by default and at most.
const DEFAULT_TAKE: u32 = 100;
const MAX_TAKE: u32 = 1000;

type Reply<T> = Result<Response<T>, Status>;

/// Both services, over the running servers and their traffic.
#[derive(Clone)]
pub(crate) struct Control {
    pub(crate) servers: Arc<Servers>,
    pub(crate) recorder: Arc<Recorder>,
}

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

#[tonic::async_trait]
impl Online for Control {
    async fn status(&self, _: Request<Empty>) -> Reply<proto::OnlineStatus> {
        let activity = self.servers.activity();
        Ok(Response::new(proto::OnlineStatus {
            running: true,
            server_ip: self.servers.server_ip().to_string(),
            servers: self.servers.status().into_iter().map(server).collect(),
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
        let (backlog, receiver) = self.servers.log().subscribe();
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

impl Control {
    fn network_status(&self) -> proto::NetworkStatus {
        let frames = self.recorder.lock();
        let stats = frames.capture.stats();
        proto::NetworkStatus {
            attached: true,
            mac: SERVER_MAC.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":"),
            ip: self.servers.server_ip().to_string(),
            tx_packets: u64::from(stats.tx_packets),
            rx_packets: u64::from(stats.rx_packets),
            tx_bytes: stats.tx_bytes,
            rx_bytes: stats.rx_bytes,
            capturing: frames.capture.enabled(),
            queued: u32::from(stats.queued),
            dropped: u64::from(stats.dropped),
        }
    }
}

fn direction_to_wire(direction: CaptureDirection) -> proto::NetDirection {
    match direction {
        CaptureDirection::Tx => proto::NetDirection::NetTx,
        CaptureDirection::Rx => proto::NetDirection::NetRx,
    }
}

fn filter(by: Option<proto::capture_filter::By>) -> Result<CaptureFilter, Status> {
    use proto::capture_filter::By;
    Ok(match by {
        None => CaptureFilter::None,
        Some(By::Protocol(p)) => {
            use proto::NetProtocol as P;
            CaptureFilter::Protocol(match P::try_from(p).unwrap_or(P::NetAll) {
                P::NetAll => Protocol::All,
                P::NetTcp => Protocol::Tcp,
                P::NetUdp => Protocol::Udp,
                P::NetIcmp => Protocol::Icmp,
                P::NetArp => Protocol::Arp,
                P::NetDns => Protocol::Dns,
                P::NetDhcp => Protocol::Dhcp,
            })
        }
        Some(By::Port(port)) => CaptureFilter::Port(
            u16::try_from(port).map_err(|_| Status::invalid_argument("ports are 0-65535"))?,
        ),
        Some(By::Ip(text)) => {
            let ip: std::net::Ipv4Addr = text.parse().map_err(|_| {
                Status::invalid_argument(format!("{text:?} is not an IPv4 address"))
            })?;
            CaptureFilter::Ip(ip.octets())
        }
    })
}

#[tonic::async_trait]
impl Network for Control {
    async fn status(&self, _: Request<Empty>) -> Reply<proto::NetworkStatus> {
        Ok(Response::new(self.network_status()))
    }

    async fn set_capture(
        &self,
        request: Request<proto::SetCaptureRequest>,
    ) -> Reply<proto::NetworkStatus> {
        let r = request.into_inner();
        let directions = match proto::NetDirection::try_from(r.direction)
            .unwrap_or(proto::NetDirection::NetBoth)
        {
            proto::NetDirection::NetBoth => DirectionFilter::Both,
            proto::NetDirection::NetTx => DirectionFilter::TxOnly,
            proto::NetDirection::NetRx => DirectionFilter::RxOnly,
        };
        let limit = u16::try_from(r.max_queue).unwrap_or(u16::MAX);
        {
            let mut frames = self.recorder.lock();
            if r.enable {
                frames.capture.enable(directions, limit);
            } else {
                frames.capture.disable();
            }
        }
        Ok(Response::new(self.network_status()))
    }

    async fn set_filter(&self, request: Request<proto::CaptureFilter>) -> Reply<Empty> {
        let filter = filter(request.into_inner().by)?;
        self.recorder.lock().capture.set_filter(filter);
        Ok(Response::new(Empty {}))
    }

    async fn take_captured(
        &self,
        request: Request<proto::TakeCapturedRequest>,
    ) -> Reply<proto::CapturedFrames> {
        let max = match request.into_inner().max {
            0 => DEFAULT_TAKE,
            n => n.min(MAX_TAKE),
        } as u16;
        let packets = self.recorder.lock().capture.drain(max);
        let frames = packets
            .into_iter()
            .map(|p| proto::CapturedFrame {
                direction: direction_to_wire(p.direction).into(),
                timestamp_us: p.timestamp_us,
                summary: dissect(&p.data),
                data: p.data,
            })
            .collect();
        Ok(Response::new(proto::CapturedFrames { frames }))
    }

    async fn inject(&self, _: Request<proto::InjectRequest>) -> Reply<proto::InjectReply> {
        Err(Status::unimplemented("the standalone online servers have no wire to inject on"))
    }
}
