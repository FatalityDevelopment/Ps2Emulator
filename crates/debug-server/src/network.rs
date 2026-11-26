//! The Network service: the DEV9 adapter's state, its capture queue and
//! frames put on its wire, all on the emulation thread.

use ps2_dev9::{CaptureDirection, CaptureFilter, DirectionFilter, Protocol, dissect};
use tonic::{Request, Response, Status};

use crate::{
    proto::{self, Empty, network_server::Network},
    service::Service,
};

/// Frames one take returns, by default and at most.
const DEFAULT_TAKE: u32 = 100;
const MAX_TAKE: u32 = 1000;

type Reply<T> = Result<Response<T>, Status>;

fn status(dev9: &ps2_dev9::Dev9) -> proto::NetworkStatus {
    let stats = dev9.capture.stats();
    let [a, b, c, d] = dev9.ip();
    proto::NetworkStatus {
        attached: dev9.enabled(),
        mac: dev9.mac().iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":"),
        ip: format!("{a}.{b}.{c}.{d}"),
        tx_packets: u64::from(stats.tx_packets),
        rx_packets: u64::from(stats.rx_packets),
        tx_bytes: stats.tx_bytes,
        rx_bytes: stats.rx_bytes,
        capturing: dev9.capture.enabled(),
        queued: u32::from(stats.queued),
        dropped: u64::from(stats.dropped),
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
impl Network for Service {
    async fn status(&self, _: Request<Empty>) -> Reply<proto::NetworkStatus> {
        let reply = self.host.call(|system, _| status(&system.bus.dev9)).await?;
        Ok(Response::new(reply))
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
        let reply = self
            .host
            .call(move |system, _| {
                let dev9 = &mut system.bus.dev9;
                if r.enable {
                    dev9.capture.enable(directions, limit);
                } else {
                    dev9.capture.disable();
                }
                status(dev9)
            })
            .await?;
        Ok(Response::new(reply))
    }

    async fn set_filter(&self, request: Request<proto::CaptureFilter>) -> Reply<Empty> {
        let filter = filter(request.into_inner().by)?;
        self.host.call(move |system, _| system.bus.dev9.capture.set_filter(filter)).await?;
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
        let packets = self.host.call(move |system, _| system.bus.dev9.capture.drain(max)).await?;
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

    async fn inject(&self, request: Request<proto::InjectRequest>) -> Reply<proto::InjectReply> {
        let r = request.into_inner();
        let tx = match proto::NetDirection::try_from(r.direction) {
            Ok(proto::NetDirection::NetTx) => true,
            Ok(proto::NetDirection::NetRx) => false,
            _ => return Err(Status::invalid_argument("inject NET_TX or NET_RX")),
        };
        let accepted = self
            .host
            .call(move |system, _| {
                let dev9 = &mut system.bus.dev9;
                if tx { dev9.inject_tx(&r.frame) } else { dev9.inject_rx(&r.frame) }
            })
            .await?;
        Ok(Response::new(proto::InjectReply { accepted }))
    }
}
