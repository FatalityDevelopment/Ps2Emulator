//! Titles' signed RSA tickets: the 128 bytes each title's genuine S1
//! carried, which the retail client checks with its own public key.
//!
//! A ticket is taken from a captured S1 (DNASrep's layout,
//! `<region>/packets/<lookup>_<operation>`, where the file holds the S1
//! answering that C1 with its body already decrypted) the first time a
//! title logs in, and cached as `Signatures/<SERIAL>.BIN`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use super::{
    Error,
    packet::{HEADER, Packet},
    session::Tickets,
};
use crate::crypto::hex;

const REGIONS: [&str; 3] = ["us-gw", "eu-gw", "gai-gw"];
const LAYOUTS: [&str; 3] = ["{region}/packets", "data/{region}/packets", "packets/{region}"];

/// Tickets cached under one directory, taken from captured packets.
#[derive(Debug)]
pub(crate) struct TicketStore {
    cache: PathBuf,
    packets: PathBuf,
    regions: Vec<&'static str>,
    lock: Mutex<()>,
}

impl TicketStore {
    /// Tickets cached in `cache/Signatures`, taken from the captures under
    /// `packets`, searching `preferred_region` first.
    pub(crate) fn new(cache: PathBuf, packets: PathBuf, preferred_region: &str) -> Self {
        let mut regions = REGIONS.to_vec();
        regions.sort_by_key(|region| !region.eq_ignore_ascii_case(preferred_region));
        Self { cache, packets, regions, lock: Mutex::new(()) }
    }

    /// Where the captured packets are read from.
    pub(crate) fn packets(&self) -> &Path {
        &self.packets
    }

    fn template(&self, c1: &Packet) -> Result<Vec<u8>, Error> {
        let lookup = hex(&c1.body()[4..12]).to_ascii_lowercase();
        let name = format!("{lookup}_{:08x}", c1.operation());
        for region in &self.regions {
            for layout in LAYOUTS {
                let path = self.packets.join(layout.replace("{region}", region)).join(&name);
                if let Ok(content) = fs::read(&path) {
                    return Ok(content);
                }
            }
        }
        Err(Error::missing(format!(
            "no captured S1 named {name} under {} for this title",
            self.packets.display()
        )))
    }
}

impl Tickets for TicketStore {
    fn ticket(&self, serial: &str, c1: &Packet) -> Result<[u8; 128], Error> {
        let name = serial.replace('-', "");
        let path = self.cache.join("Signatures").join(format!("{name}.BIN"));
        let _guard = self.lock.lock().expect("ticket lock");
        if let Ok(cached) = fs::read(&path) {
            return cached.try_into().map_err(|_| {
                Error::format(format!("{} is not a 128-byte ticket", path.display()))
            });
        }
        let template = self.template(c1)?;
        if template.len() != HEADER + 288 {
            return Err(Error::format("a captured S1 is 328 bytes"));
        }
        let operation = u32::from_be_bytes(template[0..4].try_into().expect("4 bytes"));
        let expected = (c1.operation() & 0xFFFF_0000) | 5;
        if operation != expected {
            return Err(Error::format(format!(
                "the captured S1 is operation {operation:08X}, expected {expected:08X}"
            )));
        }
        if u32::from_be_bytes(template[36..40].try_into().expect("4 bytes")) != 288 {
            return Err(Error::format("the captured S1's header gives the wrong body length"));
        }
        let ticket: [u8; 128] = template[0x48..0x48 + 128].try_into().expect("128 bytes");
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        // A cache that cannot be written only costs the lookup next time.
        let _ = fs::write(&path, ticket);
        Ok(ticket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dnas::proof::tests::c1_for;

    #[test]
    fn tickets_come_from_captures_then_the_cache() {
        let root = std::env::temp_dir().join(format!("ps2-online-tickets-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let packets = root.join("Data");
        let c1 = c1_for(b"SCUS97275", [0xab; 8]);
        let mut s1 = vec![0u8; 328];
        s1[0..4].copy_from_slice(&0x0108_0005u32.to_be_bytes());
        s1[36..40].copy_from_slice(&288u32.to_be_bytes());
        s1[0x48..0xC8].fill(0x5c);
        let dir = packets.join("eu-gw/packets");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("abababababababab_01080000"), &s1).unwrap();

        let store = TicketStore::new(root.join("RSA"), packets.clone(), "us-gw");
        assert_eq!(store.ticket("SCUS-97275", &c1).unwrap(), [0x5c; 128]);
        fs::remove_dir_all(&packets).unwrap();
        assert_eq!(store.ticket("SCUS-97275", &c1).unwrap(), [0x5c; 128], "cached");
        assert!(store.ticket("SLUS-20000", &c1).is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
