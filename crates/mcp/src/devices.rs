//! Tools for patches (cheats the emulator applies every field) and the
//! controller.

use base64::Engine;
use ps2_debug_server::proto::{
    self, CaptureFilter, Empty, NetDirection, NetProtocol, PadButton, capture_filter::By,
    network_client::NetworkClient, pads_client::PadsClient, patches_client::PatchesClient,
};
use rmcp::{handler::server::wrapper::Parameters, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{Ps2Tools, ToolResult, fail, ok};

/// `ps2_set_patch`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SetPatchArgs {
    /// Its name (setting the same name again replaces it).
    pub(crate) name: String,
    /// Raw (decrypted) PS2 cheat codes, `AAAAAAAA VVVVVVVV` per line:
    /// 0/1/2 writes, 3 increments, 4 serial writes, 5 copies, 6 pointer
    /// writes, 7 bitwise, B timers, C/D compares (guarding the rest of the
    /// cheat), E compares (guarding the next lines), F0/F1/F2 IOP RAM
    /// writes. A name or blank line starts the next cheat.
    pub(crate) codes: String,
    /// Apply it (default true).
    pub(crate) enabled: Option<bool>,
}

/// `ps2_enable_patch`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct EnablePatchArgs {
    pub(crate) name: String,
    pub(crate) enabled: bool,
}

/// `ps2_remove_patch`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct PatchNameArgs {
    pub(crate) name: String,
}

/// `ps2_press`, `ps2_hold`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct PadArgs {
    /// cross, circle, square, triangle, start, select, up, down, left,
    /// right, l1, l2, l3, r1, r2, r3.
    pub(crate) buttons: Vec<String>,
    /// Sticks: left x, left y, right x, right y, 0-255 (127 at rest; y
    /// grows downwards).
    pub(crate) sticks: Option<[u32; 4]>,
    /// ps2_press: fields to hold them (default 6, a tenth of a second).
    pub(crate) fields: Option<u32>,
    /// Controller port, 0 (default) or 1.
    pub(crate) port: Option<u32>,
}

/// `ps2_capture`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CaptureArgs {
    /// Seconds to capture while the game runs (default 2, at most 30).
    pub(crate) seconds: Option<f64>,
    /// Only tcp, udp, icmp, arp, dns or dhcp.
    pub(crate) protocol: Option<String>,
    /// Only TCP or UDP to or from this port.
    pub(crate) port: Option<u32>,
    /// Only IPv4 to or from this address.
    pub(crate) ip: Option<String>,
    /// tx (sent by the PS2), rx (received) or both (default).
    pub(crate) direction: Option<String>,
    /// Frames to show (default 50).
    pub(crate) limit: Option<u32>,
    /// Also give each frame's bytes, in base64 on the line after it (for
    /// dissectors that decode game protocols), default false.
    pub(crate) bytes: Option<bool>,
}

/// `ps2_release`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct PortArgs {
    /// Controller port, 0 (default) or 1.
    pub(crate) port: Option<u32>,
}

fn button(name: &str) -> Result<PadButton, String> {
    Ok(match name.to_ascii_lowercase().as_str() {
        "cross" | "x" => PadButton::PadCross,
        "circle" | "o" => PadButton::PadCircle,
        "square" => PadButton::PadSquare,
        "triangle" => PadButton::PadTriangle,
        "start" => PadButton::PadStart,
        "select" => PadButton::PadSelect,
        "up" => PadButton::PadUp,
        "down" => PadButton::PadDown,
        "left" => PadButton::PadLeft,
        "right" => PadButton::PadRight,
        "l1" => PadButton::PadL1,
        "l2" => PadButton::PadL2,
        "l3" => PadButton::PadL3,
        "r1" => PadButton::PadR1,
        "r2" => PadButton::PadR2,
        "r3" => PadButton::PadR3,
        other => return Err(format!("no button {other:?}")),
    })
}

fn button_name(b: i32) -> &'static str {
    const NAMES: [&str; 16] = [
        "l2", "r2", "l1", "r1", "triangle", "circle", "cross", "square", "select", "l3", "r3",
        "start", "up", "right", "down", "left",
    ];
    NAMES.get(b as usize).copied().unwrap_or("?")
}

pub(crate) fn patch_text(p: &proto::PatchInfo) -> String {
    let mut text = format!(
        "patch {:?}: {}, {} rows, applied in {} fields",
        p.name,
        if p.enabled { "on" } else { "off" },
        p.rows,
        p.applied
    );
    for e in &p.errors {
        text += &format!("\n  not applied: {e}");
    }
    for w in &p.warnings {
        text += &format!("\n  ignored: {w}");
    }
    text
}

fn pad_text(s: &proto::PadState) -> String {
    if !s.connected {
        return format!("no controller in port {}", s.port);
    }
    let held: Vec<&str> = s.held.iter().map(|&b| button_name(b)).collect();
    let mut text = format!(
        "port {}: {}",
        s.port,
        if held.is_empty() { "nothing held".to_owned() } else { held.join(" + ") }
    );
    if let Some(st) = &s.sticks {
        text += &format!(", sticks {} {} {} {}", st.left_x, st.left_y, st.right_x, st.right_y);
    }
    if s.fields_left > 0 {
        text += &format!(" for {} more fields", s.fields_left);
    }
    text
}

fn sticks(s: Option<[u32; 4]>) -> Option<proto::Sticks> {
    s.map(|[left_x, left_y, right_x, right_y]| proto::Sticks { left_x, left_y, right_x, right_y })
}

fn capture_filter(args: &CaptureArgs) -> Result<CaptureFilter, String> {
    let by = match (args.protocol.as_deref(), args.port, &args.ip) {
        (None, None, None) => None,
        (Some(p), None, None) => Some(By::Protocol(
            match p {
                "tcp" => NetProtocol::NetTcp,
                "udp" => NetProtocol::NetUdp,
                "icmp" => NetProtocol::NetIcmp,
                "arp" => NetProtocol::NetArp,
                "dns" => NetProtocol::NetDns,
                "dhcp" => NetProtocol::NetDhcp,
                other => return Err(format!("no protocol {other:?}")),
            }
            .into(),
        )),
        (None, Some(port), None) => Some(By::Port(port)),
        (None, None, Some(ip)) => Some(By::Ip(ip.clone())),
        _ => return Err("filter by one of protocol, port or ip".into()),
    };
    Ok(CaptureFilter { by })
}

#[tool_router(router = devices_router, vis = "pub(crate)")]
impl Ps2Tools {
    #[tool(description = "The network adapter (DEV9, attached with --network): MAC, the PS2's \
        address, traffic counters.")]
    async fn ps2_network(&self) -> ToolResult {
        let s = tri!(self, NetworkClient::new(self.channel.clone()).status(Empty {}).await)
            .into_inner();
        if !s.attached {
            return ok("no network adapter (start the emulator with --network)");
        }
        ok(format!(
            "adapter {} at {}: sent {} frames ({} bytes), received {} frames ({} bytes){}",
            s.mac,
            s.ip,
            s.tx_packets,
            s.tx_bytes,
            s.rx_packets,
            s.rx_bytes,
            if s.capturing { ", capturing" } else { "" }
        ))
    }

    #[tool(description = "Capture the network traffic for a few seconds of play and list it, a \
        line per frame (direction, then each layer: Ethernet, ARP/IPv4, TCP/UDP, DNS/DHCP).")]
    async fn ps2_capture(&self, Parameters(args): Parameters<CaptureArgs>) -> ToolResult {
        let filter = tri!(self, capture_filter(&args));
        let direction = match args.direction.as_deref().unwrap_or("both") {
            "both" => NetDirection::NetBoth,
            "tx" => NetDirection::NetTx,
            "rx" => NetDirection::NetRx,
            other => return fail(format!("direction is tx, rx or both, not {other:?}")),
        };
        let mut network = NetworkClient::new(self.channel.clone());
        if !tri!(self, network.status(Empty {}).await).into_inner().attached {
            return fail("no network adapter (start the emulator with --network)");
        }
        tri!(self, network.set_filter(filter).await);
        let start =
            proto::SetCaptureRequest { enable: true, direction: direction.into(), max_queue: 0 };
        tri!(self, network.set_capture(start).await);
        let seconds = args.seconds.unwrap_or(2.0).clamp(0.1, 30.0);
        tokio::time::sleep(std::time::Duration::from_secs_f64(seconds)).await;
        let take = proto::TakeCapturedRequest { max: args.limit.unwrap_or(50) };
        let frames = tri!(self, network.take_captured(take).await).into_inner().frames;
        let stop = proto::SetCaptureRequest { enable: false, ..Default::default() };
        tri!(self, network.set_capture(stop).await);
        if frames.is_empty() {
            return ok(format!("no frames in {seconds} s"));
        }
        let with_bytes = args.bytes.unwrap_or(false);
        let lines: Vec<String> = frames
            .iter()
            .map(|f| {
                let way = if f.direction == NetDirection::NetTx as i32 { "->" } else { "<-" };
                let layers: Vec<&str> = f.summary.lines().skip(1).collect();
                let line = format!("{way} {} bytes  {}", f.data.len(), layers.join("  "));
                if with_bytes {
                    let data = base64::engine::general_purpose::STANDARD.encode(&f.data);
                    format!("{line}\n   {data}")
                } else {
                    line
                }
            })
            .collect();
        ok(lines.join("\n"))
    }

    #[tool(description = "Apply cheat codes natively: raw (decrypted) PS2 codes the emulator \
        applies at the start of every field, as an injected cheat engine would, with nothing \
        hooked in the game. Shows lines it could not translate.")]
    async fn ps2_set_patch(&self, Parameters(args): Parameters<SetPatchArgs>) -> ToolResult {
        let request = proto::SetPatchRequest {
            name: args.name,
            codes: args.codes,
            enabled: args.enabled.unwrap_or(true),
        };
        let info =
            tri!(self, PatchesClient::new(self.channel.clone()).set(request).await).into_inner();
        ok(patch_text(&info))
    }

    #[tool(description = "The patches set, on or off.")]
    async fn ps2_patches(&self) -> ToolResult {
        let list =
            tri!(self, PatchesClient::new(self.channel.clone()).list(Empty {}).await).into_inner();
        if list.patches.is_empty() {
            return ok("no patches");
        }
        ok(list.patches.iter().map(patch_text).collect::<Vec<_>>().join("\n"))
    }

    #[tool(description = "Turn a patch on or off.")]
    async fn ps2_enable_patch(&self, Parameters(args): Parameters<EnablePatchArgs>) -> ToolResult {
        let request = proto::EnablePatchRequest { name: args.name, enabled: args.enabled };
        let info =
            tri!(self, PatchesClient::new(self.channel.clone()).enable(request).await).into_inner();
        ok(patch_text(&info))
    }

    #[tool(description = "Remove a patch (what it wrote stays until the game changes it).")]
    async fn ps2_remove_patch(&self, Parameters(args): Parameters<PatchNameArgs>) -> ToolResult {
        let request = proto::PatchRef { name: args.name.clone() };
        tri!(self, PatchesClient::new(self.channel.clone()).remove(request).await);
        ok(format!("removed patch {:?}", args.name))
    }

    #[tool(description = "Press controller buttons for a moment (`fields`, default a tenth of a \
        second), on top of whatever the player holds. Menus usually want one press at a time \
        with the game running.")]
    async fn ps2_press(&self, Parameters(args): Parameters<PadArgs>) -> ToolResult {
        let buttons = tri!(
            self,
            args.buttons.iter().map(|b| button(b).map(i32::from)).collect::<Result<Vec<_>, _>>()
        );
        let request = proto::PressRequest {
            port: args.port.unwrap_or(0),
            buttons,
            sticks: sticks(args.sticks),
            fields: args.fields.unwrap_or(0),
        };
        let state =
            tri!(self, PadsClient::new(self.channel.clone()).press(request).await).into_inner();
        ok(pad_text(&state))
    }

    #[tool(description = "Hold controller buttons and sticks until ps2_release (or another hold).")]
    async fn ps2_hold(&self, Parameters(args): Parameters<PadArgs>) -> ToolResult {
        if args.fields.is_some() {
            return fail("ps2_hold holds until released; ps2_press takes `fields`");
        }
        let buttons = tri!(
            self,
            args.buttons.iter().map(|b| button(b).map(i32::from)).collect::<Result<Vec<_>, _>>()
        );
        let request = proto::PadInputRequest {
            port: args.port.unwrap_or(0),
            buttons,
            sticks: sticks(args.sticks),
        };
        let state =
            tri!(self, PadsClient::new(self.channel.clone()).hold(request).await).into_inner();
        ok(pad_text(&state))
    }

    #[tool(description = "Let go of everything held on a controller port.")]
    async fn ps2_release(&self, Parameters(args): Parameters<PortArgs>) -> ToolResult {
        let request = proto::PadPort { port: args.port.unwrap_or(0) };
        let state =
            tri!(self, PadsClient::new(self.channel.clone()).release(request).await).into_inner();
        ok(pad_text(&state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_names_round_trip() {
        for b in 0..16 {
            assert_eq!(button(button_name(b)).map(i32::from), Ok(b));
        }
        assert!(button("turbo").is_err());
    }
}
