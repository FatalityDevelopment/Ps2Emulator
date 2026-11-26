//! The DHCP server: offers the PS2 its address, the gateway as router and
//! DNS server, and a day's lease.

use std::net::Ipv4Addr;

use crate::Config;

const BOOT_REQUEST: u8 = 1;
const BOOT_REPLY: u8 = 2;
const MAGIC: [u8; 4] = [99, 130, 83, 99];
const OPTIONS: usize = 240;
/// BOOTP replies are at least this long.
const MIN_REPLY: usize = 300;
const LEASE_SECONDS: u32 = 86_400;

const OPTION_PAD: u8 = 0;
const OPTION_SUBNET_MASK: u8 = 1;
const OPTION_ROUTER: u8 = 3;
const OPTION_DNS: u8 = 6;
const OPTION_LEASE: u8 = 51;
const OPTION_MESSAGE_TYPE: u8 = 53;
const OPTION_SERVER_ID: u8 = 54;
const OPTION_END: u8 = 255;

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const INFORM: u8 = 8;

/// The message type option of a DHCP message's options.
fn message_type(mut options: &[u8]) -> Option<u8> {
    while let [kind, rest @ ..] = options {
        match *kind {
            OPTION_PAD => options = rest,
            OPTION_END => return None,
            _ => {
                let (&length, rest) = rest.split_first()?;
                let value = rest.get(..usize::from(length))?;
                if *kind == OPTION_MESSAGE_TYPE {
                    return value.first().copied();
                }
                options = &rest[usize::from(length)..];
            }
        }
    }
    None
}

/// The reply to the DHCP `request` (a UDP payload to port 67), if any.
pub(crate) fn reply(request: &[u8], config: &Config) -> Option<Vec<u8>> {
    if request.len() < OPTIONS || request[0] != BOOT_REQUEST || request[236..240] != MAGIC {
        return None;
    }
    let (kind, address) = match message_type(&request[OPTIONS..])? {
        DISCOVER => (OFFER, config.ps2),
        REQUEST => (ACK, config.ps2),
        // An address the client already has: options only.
        INFORM => (ACK, Ipv4Addr::UNSPECIFIED),
        _ => return None,
    };
    let mut reply = vec![0u8; OPTIONS];
    reply[..4].copy_from_slice(&[BOOT_REPLY, 1, 6, 0]);
    reply[4..8].copy_from_slice(&request[4..8]); // transaction ID
    reply[10..12].copy_from_slice(&request[10..12]); // flags
    reply[12..16].copy_from_slice(&request[12..16]); // client address
    reply[16..20].copy_from_slice(&address.octets());
    reply[20..24].copy_from_slice(&config.gateway.octets());
    reply[28..44].copy_from_slice(&request[28..44]); // client hardware address
    reply[236..240].copy_from_slice(&MAGIC);
    let gateway = config.gateway.octets();
    let options: [(u8, &[u8]); 6] = [
        (OPTION_MESSAGE_TYPE, &[kind]),
        (OPTION_SERVER_ID, &gateway),
        (OPTION_LEASE, &LEASE_SECONDS.to_be_bytes()),
        (OPTION_SUBNET_MASK, &config.netmask.octets()),
        (OPTION_ROUTER, &gateway),
        (OPTION_DNS, &gateway),
    ];
    for (option, value) in options {
        reply.extend_from_slice(&[option, value.len() as u8]);
        reply.extend_from_slice(value);
    }
    reply.push(OPTION_END);
    reply.resize(reply.len().max(MIN_REPLY), 0);
    Some(reply)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A DHCP message of `kind` from `mac`.
    pub(crate) fn request(kind: u8, mac: [u8; 6]) -> Vec<u8> {
        let mut message = vec![0u8; OPTIONS];
        message[..4].copy_from_slice(&[BOOT_REQUEST, 1, 6, 0]);
        message[4..8].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        message[28..34].copy_from_slice(&mac);
        message[236..240].copy_from_slice(&MAGIC);
        message.extend_from_slice(&[OPTION_PAD, OPTION_MESSAGE_TYPE, 1, kind, OPTION_END]);
        message
    }

    #[test]
    fn discover_is_offered_and_request_acknowledged() {
        let config = Config::default();
        let offer = reply(&request(DISCOVER, [1; 6]), &config).unwrap();
        assert_eq!(offer[0], BOOT_REPLY);
        assert_eq!(&offer[4..8], &[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(&offer[16..20], &config.ps2.octets());
        assert_eq!(&offer[28..34], &[1; 6]);
        assert_eq!(message_type(&offer[OPTIONS..]), Some(OFFER));
        assert!(offer.len() >= MIN_REPLY);
        let ack = reply(&request(REQUEST, [1; 6]), &config).unwrap();
        assert_eq!(message_type(&ack[OPTIONS..]), Some(ACK));
        assert!(reply(&request(7, [1; 6]), &config).is_none(), "release");
        assert!(reply(&[0; 10], &config).is_none());
    }
}
