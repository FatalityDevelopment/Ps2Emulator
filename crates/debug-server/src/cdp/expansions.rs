//! CDP's Expansions service: the PS2's expansion bay, holding the network
//! adapter (connected through Ps2Emulator's user-mode NAT, as `--network`
//! does) and the hard disk that plugs into it. The disk's image is chosen in
//! the hard disk storage slot ([`super::storage`]), which shows while a
//! disk is fitted.
//!
//! Games and the BIOS look for the adapter and the disk as they start, so
//! every option takes effect when the game next starts: the change is made
//! at once and the reply says a reset is pending (Ps2Emulator cannot reset
//! a running game, so `reset` is refused).

use std::sync::atomic::Ordering;

use ps2_system::System;
use tonic::{Request, Response, Status};

use super::{Cdp, Reply};
use crate::cdp_proto::{
    self as cdp, ExpansionOption, ExpansionSlot, expansions_server::Expansions,
};

/// The bay's slot id.
const BAY: &str = "ps2-expansion-bay";
const NONE: &str = "none";
const NETWORK: &str = "network-adapter";
const NETWORK_HDD: &str = "network-adapter-hdd";
const HDD: &str = "hdd";

/// What each option puts in the bay: (network connected, hard disk fitted).
fn fitting(option: &str) -> Option<(bool, bool)> {
    match option {
        NONE => Some((false, false)),
        NETWORK => Some((true, false)),
        NETWORK_HDD => Some((true, true)),
        HDD => Some((false, true)),
        _ => None,
    }
}

fn option(id: &str, name: &str, description: &str, hdd: bool) -> ExpansionOption {
    ExpansionOption {
        id: id.into(),
        name: name.into(),
        description: description.into(),
        requires_reset: true,
        adds_storage: if hdd { vec![super::storage::HDD_SLOT.into()] } else { Vec::new() },
        adds_spaces: Vec::new(),
        adds_settings: Vec::new(),
    }
}

/// The bay as Describe and `Expansions.List` report it.
pub(crate) fn bay(system: &System, hdd_fitted: bool) -> ExpansionSlot {
    let network = system.bus.dev9.networked();
    let hdd = hdd_fitted || system.bus.dev9.hdd().is_some();
    let current = match (network, hdd) {
        (false, false) => NONE,
        (true, false) => NETWORK,
        (true, true) => NETWORK_HDD,
        (false, true) => HDD,
    };
    ExpansionSlot {
        id: BAY.into(),
        name: "Expansion bay".into(),
        location: "console".into(),
        options: vec![
            option(NONE, "Empty", "Nothing in the bay.", false),
            option(
                NETWORK,
                "Network adapter",
                "Online through Ps2Emulator's NAT (as --network): DHCP gives the PS2 \
                 192.0.2.100 and the internet is reached through this machine.",
                false,
            ),
            option(
                NETWORK_HDD,
                "Network adapter and hard disk",
                "Online, with a hard disk image (choose it under Memory Cards & Storage).",
                true,
            ),
            option(
                HDD,
                "Hard disk (network unplugged)",
                "The adapter with its hard disk, and no network cable.",
                true,
            ),
        ],
        current: current.into(),
    }
}

#[tonic::async_trait]
impl Expansions for Cdp {
    async fn list(
        &self,
        _: Request<cdp::ListExpansionsRequest>,
    ) -> Reply<cdp::ListExpansionsReply> {
        let fitted = self.0.shared.hdd_fitted.load(Ordering::Relaxed);
        let slot = self.0.host.call(move |system, _| bay(system, fitted)).await?;
        Ok(Response::new(cdp::ListExpansionsReply { slots: vec![slot] }))
    }

    async fn set(
        &self,
        request: Request<cdp::SetExpansionRequest>,
    ) -> Reply<cdp::SetExpansionReply> {
        let request = request.into_inner();
        if request.reset {
            return Err(Status::unimplemented("Ps2Emulator cannot reset a running game yet"));
        }
        if request.slot != BAY {
            return Err(Status::not_found(format!("no expansion slot {:?}", request.slot)));
        }
        let Some((network, hdd)) = fitting(&request.option) else {
            return Err(Status::invalid_argument(format!("no option {:?}", request.option)));
        };
        // Started here, off the emulation thread: it opens sockets.
        let networked = self.0.host.call(|system, _| system.bus.dev9.networked()).await?;
        let backend = if network && !networked {
            let backend = ps2_net::Sockets::start(ps2_net::Config::default())
                .map_err(|e| Status::internal(format!("cannot start the network: {e}")))?;
            Some(backend)
        } else {
            None
        };
        self.0.shared.hdd_fitted.store(hdd, Ordering::Relaxed);
        self.0
            .host
            .call(move |system, _| {
                let dev9 = &mut system.bus.dev9;
                if let Some(backend) = backend {
                    dev9.attach(Box::new(backend));
                } else if !network {
                    dev9.detach();
                }
                if !hdd {
                    dev9.eject_hdd();
                }
            })
            .await?;
        Ok(Response::new(cdp::SetExpansionReply { pending_reset: true }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_say_what_they_fit() {
        assert_eq!(fitting(NONE), Some((false, false)));
        assert_eq!(fitting(NETWORK_HDD), Some((true, true)));
        assert_eq!(fitting(HDD), Some((false, true)));
        assert_eq!(fitting("zip-drive"), None);
    }

    #[test]
    fn the_bay_shows_what_is_in_it() {
        let system = System::new(ps2_system::Bios::new(vec![0; ps2_system::BIOS_SIZE]).unwrap());
        let slot = bay(&system, false);
        assert_eq!(slot.current, NONE);
        assert_eq!(slot.options.len(), 4);
        assert!(slot.options.iter().all(|o| o.requires_reset));
        assert_eq!(bay(&system, true).current, HDD);
        let adds: Vec<_> = slot
            .options
            .iter()
            .filter(|o| !o.adds_storage.is_empty())
            .map(|o| o.id.as_str())
            .collect();
        assert_eq!(adds, [NETWORK_HDD, HDD]);
    }
}
