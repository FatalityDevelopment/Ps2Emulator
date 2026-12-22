//! The servers' settings, as JSON (camelCase), with the C# server's
//! defaults. Every field is optional in the file.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Where the servers run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Behind a NAT gateway on this machine: every server listens on a
    /// free loopback port and the gateway leads the console there (the
    /// tests run this way).
    Emulator,
    /// For real consoles: the servers listen on their usual ports on
    /// [`Config::bind_address`] and announce [`Config::server_ip`].
    Standalone,
}

/// All the settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    /// The log level: `debug` (packet hex), `info`, `warning`, `error`.
    pub log_level: String,
    /// Address the servers bind in standalone mode.
    pub bind_address: String,
    /// The address consoles are told to use (standalone). `auto` picks
    /// this machine's LAN address.
    pub server_ip: String,
    /// Folder for accounts, stats, clans and DNAS tickets. Empty: the
    /// `ps2-online` folder in the user's data directory.
    pub data_directory: String,

    /// Answer DNS (standalone; inside the emulator the NAT answers).
    pub dns_enabled: bool,
    /// DNS port (standalone).
    pub dns_port: u16,
    /// Forward names the server does not answer to the host's resolver.
    pub dns_forward_unknown: bool,
    /// Extra names DNS answers: `name` → IPv4 address.
    pub dns_mappings: Vec<DnsMapping>,

    /// Run the DNAS gateway.
    pub dnas_enabled: bool,
    /// DNAS HTTPS port.
    pub dnas_port: u16,
    /// Use another DNAS server (IP or host name) instead of this one.
    pub external_dnas_server: String,
    /// `us-gw`, `eu-gw` or `gai-gw`: the certificate, and the packet region
    /// searched first.
    pub dnas_region: String,
    /// Folder with the gateway certificates (`cert-us.pem`,
    /// `cert-us-key.pem`, `ca-cert.pem`, ...).
    pub dnas_certificates: String,
    /// Certificate, key and CA overrides (PEM files); empty: from
    /// [`Config::dnas_certificates`] by region.
    pub dnas_cert_path: String,
    /// The certificate's RSA private key.
    pub dnas_key_path: String,
    /// The issuer certificate sent with it.
    pub dnas_ca_path: String,
    /// Captured DNAS packets (`<region>/packets/<lookup>_<operation>`),
    /// where each title's signed ticket comes from.
    pub dnas_packets: String,

    /// Serve the patch file over HTTP.
    pub patch_enabled: bool,
    /// Patch HTTP port.
    pub patch_port: u16,
    /// The `APACHE00.ZDB` to serve. Empty: `<data>/patch/APACHE00.ZDB`.
    pub patch_file: String,
    /// SOCOM: Combined Assault's patch (`TRIDENT0.ZDB`), offered on its
    /// online community's patch page. Empty: `<data>/patch/TRIDENT0.ZDB`.
    pub svo_patch_file: String,
    /// The patch level announced to consoles.
    pub universe_patch_version: String,
    /// The folder URL consoles download the patch from (`http://.../`).
    /// Empty: this server's patch HTTP server.
    pub universe_patch_url: String,

    /// Medius ports.
    pub muis_port: u16,
    /// MAS (account login).
    pub mas_port: u16,
    /// MLS (lobby).
    pub mls_port: u16,
    /// DME (game worlds).
    pub dme_port: u16,
    /// NAT helper (UDP).
    pub nat_port: u16,

    /// AppIds allowed to connect; empty accepts any.
    pub allowed_app_ids: Vec<i32>,
    /// Create accounts on first login.
    pub auto_create_accounts: bool,
    /// Connections that finish no handshake by then are closed (0: never).
    pub client_timeout_seconds: u64,
    /// Connections per listener (0: no limit).
    pub max_clients: u32,

    /// The universe's name on the universe screen.
    pub universe_name: String,
    /// Its description.
    pub universe_description: String,
    /// News shown at universe select, before login.
    pub universe_news: String,
    /// The usage policy shown on entering the lobby.
    pub eula_text: String,
    /// The lobby's SERVER NEWS panel.
    pub server_news: String,
    /// More news items after [`Config::server_news`].
    pub announcements: Vec<String>,
    /// The name FindPlayer and room searches show.
    pub application_name: String,

    /// The BRIEFING screen's rooms.
    pub briefing_rooms: Vec<BriefingRoom>,
    /// `Manual` (as written) or `Alphabetical`.
    pub briefing_room_sort_order: String,
    /// Permanent games listed in every briefing room.
    pub default_games: Vec<DefaultGame>,
    /// Answer the community connection's batch as retail did.
    pub community_retail_replies: bool,
    /// Apply the game-list filters consoles set.
    pub apply_game_list_filters: bool,
    /// Tell DME players when others join or leave.
    pub dme_player_notifications: bool,

    /// Binaries pushed into consoles over SERVER_MEMORY_POKE at the lobby.
    pub injections: Vec<Injection>,
    /// A captured SERVER_MEMORY_POKE stream replayed at the lobby.
    pub lobby_poke_stream_file: String,

    /// Serve the debug API (when [`Config::debug_api_port`] is set too).
    pub debug_api_enabled: bool,
    /// The debug API's port on 127.0.0.1 (Code Designer's bot and lobby
    /// scripts use 10090); 0 leaves it off.
    pub debug_api_port: u16,
}

/// A name DNS answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DnsMapping {
    /// The name (or a suffix: `example.com` covers `a.example.com`).
    pub name: String,
    /// The IPv4 address.
    pub address: String,
}

/// A BRIEFING-screen room.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BriefingRoom {
    /// Its name.
    pub name: String,
    /// Its Medius world ID (also its channel ID).
    pub world_id: i32,
    /// Players it holds.
    pub max_players: u16,
    /// Security level (0 on every retail room).
    pub security_level: i32,
    /// Packed attributes: byte 0 a rank mask, byte 3 the display order.
    pub generic_field: u32,
    /// A password JoinChannel must present; empty for none.
    pub password: String,
}

impl Default for BriefingRoom {
    fn default() -> Self {
        Self {
            name: String::new(),
            world_id: 0,
            max_players: 256,
            security_level: 0,
            generic_field: 0,
            password: String::new(),
        }
    }
}

/// A permanent game listed in every briefing room.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DefaultGame {
    /// Its name.
    pub name: String,
    /// Map IDs in rotation order; the first is its level.
    pub maps: Vec<i32>,
}

/// A binary pushed into the console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Injection {
    /// Off without deleting it.
    pub enabled: bool,
    /// A label for the log.
    pub name: String,
    /// The `.bin` file.
    pub file: String,
    /// EE address it is written to (hex `0x...` or decimal).
    pub load_address: String,
    /// EE address a `J entry` is written to; empty for none.
    pub hook_address: String,
    /// Where the hook jumps; empty: the load address.
    pub entry_point: String,
    /// Bytes per poke (retail used 512).
    pub chunk_size: usize,
}

impl Default for Injection {
    fn default() -> Self {
        Self {
            enabled: true,
            name: String::new(),
            file: String::new(),
            load_address: String::new(),
            hook_address: String::new(),
            entry_point: String::new(),
            chunk_size: 512,
        }
    }
}

fn room(world_id: i32, name: &str, generic_field: u32) -> BriefingRoom {
    BriefingRoom { name: name.into(), world_id, generic_field, ..BriefingRoom::default() }
}

fn game(name: &str, maps: &[i32]) -> DefaultGame {
    DefaultGame { name: name.into(), maps: maps.to_vec() }
}

/// The 11 rooms of the retail BRIEFING screen, in retail order.
pub fn retail_rooms() -> Vec<BriefingRoom> {
    vec![
        room(0x40, "ENSIGNS ONLY", 0x0010_0001),
        room(0x41, "LIEUTENANTS ONLY", 0x0200_0002),
        room(0x42, "LT COMMANDERS ONLY", 0x0300_0004),
        room(0x43, "CAPTAINS ONLY", 0x0400_0008),
        room(0x44, "US EAST", 0x0500_0000),
        room(0x45, "US CENTRAL", 0x0600_0000),
        room(0x46, "US WEST", 0x0700_0000),
        room(0x47, "CANADA EAST", 0x0800_0000),
        room(0x48, "CANADA WEST", 0x0900_0000),
        room(0x49, "CLAN GAMES", 0x0A00_0000),
        room(0x4A, "E-SEALs", 0x0B00_0000),
    ]
}

/// The 27 default games of the retail US EAST list, in retail order.
pub fn retail_games() -> Vec<DefaultGame> {
    vec![
        game("Breach Medley", &[0x3D, 0x3E, 0x49]),
        game("Demolition Medley", &[0x48, 0x53, 0x07, 0x09]),
        game("Escort Medley", &[0x34, 0x35, 0x52]),
        game("Extraction Medley", &[0x06, 0x0A, 0x0B, 0x47]),
        game("Suppression Medley", &[0x02, 0x05, 0x08, 0x33]),
        game("Vigilance", &[0x33]),
        game("The Mixer", &[0x34]),
        game("Foxhunt", &[0x35]),
        game("Sujo", &[0x3D]),
        game("Enowapi", &[0x3E]),
        game("Shadow Falls", &[0x40]),
        game("Fish Hook", &[0x47]),
        game("Crossroads", &[0x48]),
        game("Sandstorm", &[0x49]),
        game("Chain Reaction", &[0x51]),
        game("Guidance", &[0x52]),
        game("Requiem", &[0x53]),
        game("Blizzard", &[0x01]),
        game("Frostfire", &[0x02]),
        game("Abandoned", &[0x05]),
        game("The Ruins", &[0x0C]),
        game("Desert Glory", &[0x06]),
        game("Night Stalker", &[0x07]),
        game("Rat's Nest", &[0x08]),
        game("Bitter Jungle", &[0x09]),
        game("Blood Lake", &[0x0A]),
        game("Death Trap", &[0x0B]),
    ]
}

impl Default for Config {
    fn default() -> Self {
        Self {
            log_level: "info".into(),
            bind_address: "0.0.0.0".into(),
            server_ip: "auto".into(),
            data_directory: String::new(),
            dns_enabled: true,
            dns_port: 53,
            dns_forward_unknown: true,
            dns_mappings: Vec::new(),
            dnas_enabled: true,
            dnas_port: 443,
            external_dnas_server: String::new(),
            dnas_region: "us-gw".into(),
            dnas_certificates: String::new(),
            dnas_cert_path: String::new(),
            dnas_key_path: String::new(),
            dnas_ca_path: String::new(),
            dnas_packets: String::new(),
            patch_enabled: true,
            patch_port: 80,
            patch_file: String::new(),
            svo_patch_file: String::new(),
            universe_patch_version: "r0004".into(),
            universe_patch_url: String::new(),
            muis_port: 10071,
            mas_port: 10077,
            mls_port: 10075,
            dme_port: 10070,
            nat_port: 10069,
            allowed_app_ids: Vec::new(),
            auto_create_accounts: true,
            client_timeout_seconds: 60,
            max_clients: 1000,
            universe_name: "Ps2Emulator".into(),
            universe_description: "A private PS2 online server. Pick this universe to play.".into(),
            universe_news: "Welcome! Select this universe and sign in to play online.".into(),
            eula_text: "Welcome to the server!\r\n\r\nBy playing here you agree to be respectful \
                to other players, avoid cheating or exploits, and have fun. This is a \
                community-run private server and is not affiliated with the original publisher."
                .into(),
            server_news: "Welcome to the server!\r\n\r\n- Servers are up and running.\r\n- Be \
                respectful and have fun.\r\n- Check back here for the latest news and events."
                .into(),
            announcements: Vec::new(),
            application_name: "SOCOM II".into(),
            briefing_rooms: retail_rooms(),
            briefing_room_sort_order: "Manual".into(),
            default_games: retail_games(),
            community_retail_replies: false,
            apply_game_list_filters: false,
            dme_player_notifications: false,
            injections: Vec::new(),
            lobby_poke_stream_file: String::new(),
            debug_api_enabled: true,
            debug_api_port: 0,
        }
    }
}

impl Config {
    /// Reads settings from a JSON file; missing fields keep their defaults.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Self::from_json(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Reads settings from JSON text.
    pub fn from_json(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|e| e.to_string())
    }

    /// The data folder.
    pub fn data_dir(&self) -> PathBuf {
        if !self.data_directory.trim().is_empty() {
            return PathBuf::from(self.data_directory.trim());
        }
        let base = std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("XDG_DATA_HOME"))
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("Ps2Emulator").join("online")
    }

    /// The patch file served.
    pub fn patch_path(&self) -> PathBuf {
        if self.patch_file.trim().is_empty() {
            self.data_dir().join("patch").join("APACHE00.ZDB")
        } else {
            PathBuf::from(self.patch_file.trim())
        }
    }

    /// SOCOM: Combined Assault's patch file.
    pub fn svo_patch_path(&self) -> PathBuf {
        if self.svo_patch_file.trim().is_empty() {
            self.data_dir().join("patch").join("TRIDENT0.ZDB")
        } else {
            PathBuf::from(self.svo_patch_file.trim())
        }
    }

    /// Whether DNAS goes to another server.
    pub fn uses_external_dnas(&self) -> bool {
        !self.external_dnas_server.trim().is_empty()
    }

    /// The briefing rooms in display order.
    pub fn rooms(&self) -> Vec<BriefingRoom> {
        let mut rooms = self.briefing_rooms.clone();
        if self.briefing_room_sort_order.eq_ignore_ascii_case("alphabetical") {
            rooms.sort_by_key(|room| room.name.to_ascii_lowercase());
        }
        rooms
    }

    /// The patch folder URL announced to consoles reaching this server at
    /// `server_ip`, with the patch server on `patch_port`.
    pub fn patch_url(&self, server_ip: &str, patch_port: u16) -> String {
        let configured = self.universe_patch_url.trim();
        let url = if configured.to_ascii_lowercase().starts_with("http://") {
            configured.to_owned()
        } else {
            format!("http://{server_ip}:{patch_port}/_socom2-prod/currentpatch/")
        };
        if url.ends_with('/') { url } else { url + "/" }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_keep_their_defaults() {
        let config = Config::from_json(r#"{"masPort": 10073, "briefingRooms": []}"#).unwrap();
        assert_eq!(config.mas_port, 10073);
        assert_eq!(config.debug_api_port, 0, "the debug API is off");
        assert!(config.debug_api_enabled, "until a port is set");
        assert_eq!(config.muis_port, 10071);
        assert!(config.briefing_rooms.is_empty());
        assert_eq!(config.default_games.len(), 27);
    }

    #[test]
    fn rooms_sort_when_asked() {
        let config =
            Config { briefing_room_sort_order: "Alphabetical".into(), ..Config::default() };
        assert_eq!(config.rooms()[0].name, "CANADA EAST");
        assert_eq!(Config::default().rooms()[0].name, "ENSIGNS ONLY");
    }

    #[test]
    fn the_patch_url_ends_in_a_slash() {
        let config = Config::default();
        assert_eq!(
            config.patch_url("10.0.0.2", 80),
            "http://10.0.0.2:80/_socom2-prod/currentpatch/"
        );
        let config = Config { universe_patch_url: "http://x/y".into(), ..Config::default() };
        assert_eq!(config.patch_url("10.0.0.2", 80), "http://x/y/");
    }
}
