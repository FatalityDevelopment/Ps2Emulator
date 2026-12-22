//! Protocol numbers, generated from Code Designer's ScertTypes.cs (only those the servers use).

/// `RT_MSG_TYPE`.
pub(crate) mod rt {
    pub(crate) const CLIENT_CONNECT_TCP: u8 = 0x00;
    pub(crate) const CLIENT_DISCONNECT: u8 = 0x01;
    pub(crate) const CLIENT_APP_BROADCAST: u8 = 0x02;
    pub(crate) const CLIENT_APP_SINGLE: u8 = 0x03;
    pub(crate) const CLIENT_APP_LIST: u8 = 0x04;
    pub(crate) const CLIENT_ECHO: u8 = 0x05;
    pub(crate) const SERVER_CONNECT_ACCEPT_TCP: u8 = 0x07;
    pub(crate) const SERVER_CONNECT_NOTIFY: u8 = 0x08;
    pub(crate) const SERVER_DISCONNECT_NOTIFY: u8 = 0x09;
    pub(crate) const SERVER_APP: u8 = 0x0A;
    pub(crate) const CLIENT_APP_TOSERVER: u8 = 0x0B;
    pub(crate) const CLIENT_SET_RECV_FLAG: u8 = 0x0D;
    pub(crate) const CLIENT_SET_AGG_TIME: u8 = 0x0E;
    pub(crate) const CLIENT_FLUSH_ALL: u8 = 0x0F;
    pub(crate) const CLIENT_FLUSH_SINGLE: u8 = 0x10;
    pub(crate) const SERVER_FORCED_DISCONNECT: u8 = 0x11;
    pub(crate) const CLIENT_CRYPTKEY_PUBLIC: u8 = 0x12;
    pub(crate) const SERVER_CRYPTKEY_PEER: u8 = 0x13;
    pub(crate) const SERVER_CRYPTKEY_GAME: u8 = 0x14;
    pub(crate) const SERVER_CONNECT_COMPLETE: u8 = 0x1A;
    pub(crate) const CLIENT_CRYPTKEY_PEER: u8 = 0x1B;
    pub(crate) const SERVER_CHEAT_QUERY: u8 = 0x1D;
    pub(crate) const SERVER_MEMORY_POKE: u8 = 0x1E;
    pub(crate) const SERVER_ECHO: u8 = 0x1F;
    pub(crate) const CLIENT_DISCONNECT_WITH_REASON: u8 = 0x20;
    pub(crate) const CLIENT_CONNECT_READY_TCP: u8 = 0x21;
    pub(crate) const SERVER_CONNECT_REQUIRE: u8 = 0x22;
    pub(crate) const CLIENT_CONNECT_READY_REQUIRE: u8 = 0x23;
    pub(crate) const CLIENT_HELLO: u8 = 0x24;
    pub(crate) const SERVER_HELLO: u8 = 0x25;
    pub(crate) const CLIENT_TIMEBASE_QUERY: u8 = 0x2D;
    pub(crate) const SERVER_TIMEBASE_QUERY_NOTIFY: u8 = 0x2E;
}

/// `NetMessageClass`.
pub(crate) mod class {
    pub(crate) const MESSAGE_CLASS_DME: u8 = 0;
    pub(crate) const MESSAGE_CLASS_LOBBY: u8 = 1;
    pub(crate) const MESSAGE_CLASS_LOBBY_EXT: u8 = 4;
}

/// `MediusLobbyMessageId`.
pub(crate) mod lobby {
    pub(crate) const WORLD_REPORT0: u8 = 0x00;
    pub(crate) const PLAYER_REPORT: u8 = 0x01;
    pub(crate) const END_GAME_REPORT: u8 = 0x02;
    pub(crate) const SESSION_BEGIN: u8 = 0x03;
    pub(crate) const SESSION_BEGIN_RESPONSE: u8 = 0x04;
    pub(crate) const SESSION_END: u8 = 0x05;
    pub(crate) const SESSION_END_RESPONSE: u8 = 0x06;
    pub(crate) const ACCOUNT_LOGIN: u8 = 0x07;
    pub(crate) const ACCOUNT_LOGIN_RESPONSE: u8 = 0x08;
    pub(crate) const ACCOUNT_REGISTRATION: u8 = 0x09;
    pub(crate) const ACCOUNT_REGISTRATION_RESPONSE: u8 = 0x0A;
    pub(crate) const ACCOUNT_UPDATE_STATS: u8 = 0x11;
    pub(crate) const ACCOUNT_UPDATE_STATS_RESPONSE: u8 = 0x12;
    pub(crate) const ACCOUNT_LOGOUT: u8 = 0x15;
    pub(crate) const ACCOUNT_LOGOUT_RESPONSE: u8 = 0x16;
    pub(crate) const ACCOUNT_GET_ID: u8 = 0x17;
    pub(crate) const ACCOUNT_GET_ID_RESPONSE: u8 = 0x18;
    pub(crate) const ANONYMOUS_LOGIN: u8 = 0x19;
    pub(crate) const ANONYMOUS_LOGIN_RESPONSE: u8 = 0x1A;
    pub(crate) const GET_MY_IP: u8 = 0x1B;
    pub(crate) const GET_MY_IP_RESPONSE: u8 = 0x1C;
    pub(crate) const CREATE_GAME_REQUEST0: u8 = 0x1D;
    pub(crate) const CREATE_GAME_RESPONSE: u8 = 0x1E;
    pub(crate) const JOIN_GAME_REQUEST0: u8 = 0x23;
    pub(crate) const JOIN_GAME_RESPONSE: u8 = 0x24;
    pub(crate) const JOIN_CHANNEL: u8 = 0x25;
    pub(crate) const JOIN_CHANNEL_RESPONSE: u8 = 0x26;
    pub(crate) const GAME_LIST: u8 = 0x29;
    pub(crate) const GAME_LIST_RESPONSE: u8 = 0x2A;
    pub(crate) const CHANNEL_LIST: u8 = 0x2B;
    pub(crate) const CHANNEL_LIST_RESPONSE: u8 = 0x2C;
    pub(crate) const LOBBY_WORLD_PLAYER_LIST: u8 = 0x2D;
    pub(crate) const LOBBY_WORLD_PLAYER_LIST_RESPONSE: u8 = 0x2E;
    pub(crate) const GAME_WORLD_PLAYER_LIST: u8 = 0x2F;
    pub(crate) const GAME_WORLD_PLAYER_LIST_RESPONSE: u8 = 0x30;
    pub(crate) const PLAYER_INFO: u8 = 0x31;
    pub(crate) const PLAYER_INFO_RESPONSE: u8 = 0x32;
    pub(crate) const GAME_INFO0: u8 = 0x33;
    pub(crate) const GAME_INFO_RESPONSE0: u8 = 0x34;
    pub(crate) const CHANNEL_INFO: u8 = 0x35;
    pub(crate) const CHANNEL_INFO_RESPONSE: u8 = 0x36;
    pub(crate) const FIND_WORLD_BY_NAME: u8 = 0x37;
    pub(crate) const FIND_WORLD_BY_NAME_RESPONSE: u8 = 0x38;
    pub(crate) const FIND_PLAYER: u8 = 0x39;
    pub(crate) const FIND_PLAYER_RESPONSE: u8 = 0x3A;
    pub(crate) const CHAT_MESSAGE: u8 = 0x3B;
    pub(crate) const CHAT_FWD_MESSAGE: u8 = 0x3C;
    pub(crate) const GET_BUDDY_LIST: u8 = 0x3D;
    pub(crate) const GET_BUDDY_LIST_RESPONSE: u8 = 0x3E;
    pub(crate) const ADD_TO_BUDDY_LIST: u8 = 0x3F;
    pub(crate) const ADD_TO_BUDDY_LIST_RESPONSE: u8 = 0x40;
    pub(crate) const REMOVE_FROM_BUDDY_LIST: u8 = 0x41;
    pub(crate) const REMOVE_FROM_BUDDY_LIST_RESPONSE: u8 = 0x42;
    pub(crate) const POLICY: u8 = 0x47;
    pub(crate) const POLICY_RESPONSE: u8 = 0x48;
    pub(crate) const UPDATE_USER_STATE: u8 = 0x49;
    pub(crate) const GET_ANNOUNCEMENTS: u8 = 0x4B;
    pub(crate) const GET_ALL_ANNOUNCEMENTS: u8 = 0x4C;
    pub(crate) const GET_ANNOUNCEMENTS_RESPONSE: u8 = 0x4D;
    pub(crate) const SET_GAME_LIST_FILTER0: u8 = 0x4E;
    pub(crate) const SET_GAME_LIST_FILTER_RESPONSE0: u8 = 0x4F;
    pub(crate) const CLEAR_GAME_LIST_FILTER0: u8 = 0x50;
    pub(crate) const CLEAR_GAME_LIST_FILTER_RESPONSE: u8 = 0x51;
    pub(crate) const TICKET_LOGIN: u8 = 0x62;
    pub(crate) const TICKET_LOGIN_RESPONSE: u8 = 0x63;
    pub(crate) const GET_UNIVERSE: u8 = 0x64;
    pub(crate) const GET_UNIVERSE_RESPONSE: u8 = 0x65;
    pub(crate) const ADD_TO_BUDDY_LIST_CONFIRMATION_RESPONSE: u8 = 0x44;
    pub(crate) const CREATE_CLAN: u8 = 0x54;
    pub(crate) const CREATE_CLAN_RESPONSE: u8 = 0x55;
    pub(crate) const DISBAND_CLAN: u8 = 0x56;
    pub(crate) const DISBAND_CLAN_RESPONSE: u8 = 0x57;
    pub(crate) const GET_CLAN_BY_ID: u8 = 0x58;
    pub(crate) const GET_CLAN_BY_ID_RESPONSE: u8 = 0x59;
    pub(crate) const GET_CLAN_BY_NAME: u8 = 0x5A;
    pub(crate) const GET_CLAN_BY_NAME_RESPONSE: u8 = 0x5B;
    pub(crate) const TRANSFER_CLAN_LEADERSHIP: u8 = 0x5C;
    pub(crate) const TRANSFER_CLAN_LEADERSHIP_RESPONSE: u8 = 0x5D;
    pub(crate) const ADD_PLAYER_TO_CLAN: u8 = 0x5E;
    pub(crate) const ADD_PLAYER_TO_CLAN_RESPONSE: u8 = 0x5F;
    pub(crate) const REMOVE_PLAYER_FROM_CLAN: u8 = 0x60;
    pub(crate) const REMOVE_PLAYER_FROM_CLAN_RESPONSE: u8 = 0x61;
    pub(crate) const INVITE_PLAYER_TO_CLAN: u8 = 0x62;
    pub(crate) const INVITE_PLAYER_TO_CLAN_RESPONSE: u8 = 0x63;
    pub(crate) const CHECK_MY_CLAN_INVITATIONS: u8 = 0x64;
    pub(crate) const CHECK_MY_CLAN_INVITATIONS_RESPONSE: u8 = 0x65;
    pub(crate) const RESPOND_TO_CLAN_INVITATION: u8 = 0x66;
    pub(crate) const RESPOND_TO_CLAN_INVITATION_RESPONSE: u8 = 0x67;
    pub(crate) const REVOKE_CLAN_INVITATION: u8 = 0x68;
    pub(crate) const REVOKE_CLAN_INVITATION_RESPONSE: u8 = 0x69;
    pub(crate) const GET_MY_CLAN_MESSAGES: u8 = 0x6C;
    pub(crate) const GET_MY_CLAN_MESSAGES_RESPONSE: u8 = 0x6D;
    pub(crate) const SEND_CLAN_MESSAGE: u8 = 0x6E;
    pub(crate) const SEND_CLAN_MESSAGE_RESPONSE: u8 = 0x6F;
    pub(crate) const MODIFY_CLAN_MESSAGE: u8 = 0x70;
    pub(crate) const MODIFY_CLAN_MESSAGE_RESPONSE: u8 = 0x71;
    pub(crate) const DELETE_CLAN_MESSAGE: u8 = 0x72;
    pub(crate) const DELETE_CLAN_MESSAGE_RESPONSE: u8 = 0x73;
    pub(crate) const GET_CLAN_INVITATIONS_SENT: u8 = 0x7A;
    pub(crate) const GET_CLAN_INVITATIONS_SENT_RESPONSE: u8 = 0x7B;
    pub(crate) const GET_MY_CLANS: u8 = 0x7C;
    pub(crate) const GET_MY_CLANS_RESPONSE: u8 = 0x7D;
    pub(crate) const GET_ALL_CLAN_MESSAGES: u8 = 0x7E;
    pub(crate) const GET_ALL_CLAN_MESSAGES_RESPONSE: u8 = 0x7F;
    pub(crate) const UPDATE_CLAN_STATS: u8 = 0x84;
    pub(crate) const UPDATE_CLAN_STATS_RESPONSE: u8 = 0x85;
    pub(crate) const VERSION_SERVER: u8 = 0x86;
    pub(crate) const VERSION_SERVER_RESPONSE: u8 = 0x87;
    pub(crate) const GET_WORLD_SECURITY_LEVEL: u8 = 0x88;
    pub(crate) const GET_WORLD_SECURITY_LEVEL_RESPONSE: u8 = 0x89;
    pub(crate) const BAN_PLAYER: u8 = 0x8A;
    pub(crate) const BAN_PLAYER_RESPONSE: u8 = 0x8B;
    pub(crate) const GET_LOCATIONS: u8 = 0x8C;
    pub(crate) const GET_LOCATIONS_RESPONSE: u8 = 0x8D;
    pub(crate) const PICK_LOCATION: u8 = 0x8E;
    pub(crate) const PICK_LOCATION_RESPONSE: u8 = 0x8F;
    pub(crate) const GET_CLAN_MEMBER_LIST: u8 = 0x90;
    pub(crate) const GET_CLAN_MEMBER_LIST_RESPONSE: u8 = 0x91;
    pub(crate) const LADDER_POSITION: u8 = 0x92;
    pub(crate) const LADDER_POSITION_RESPONSE: u8 = 0x93;
    pub(crate) const LADDER_LIST: u8 = 0x94;
    pub(crate) const LADDER_LIST_RESPONSE: u8 = 0x95;
    pub(crate) const CHAT_TOGGLE: u8 = 0x96;
    pub(crate) const CHAT_TOGGLE_RESPONSE: u8 = 0x97;
    pub(crate) const TEXT_FILTER: u8 = 0x98;
    pub(crate) const TEXT_FILTER_RESPONSE: u8 = 0x99;
    pub(crate) const GET_TOTAL_GAMES: u8 = 0x9B;
    pub(crate) const GET_TOTAL_GAMES_RESPONSE: u8 = 0x9C;
    pub(crate) const GET_TOTAL_CHANNELS: u8 = 0x9D;
    pub(crate) const GET_TOTAL_CHANNELS_RESPONSE: u8 = 0x9E;
    pub(crate) const GET_LOBBY_PLAYER_NAMES: u8 = 0x9F;
    pub(crate) const GET_LOBBY_PLAYER_NAMES_RESPONSE: u8 = 0xA0;
    pub(crate) const GET_TOTAL_USERS: u8 = 0xA1;
    pub(crate) const GET_TOTAL_USERS_RESPONSE: u8 = 0xA2;
    pub(crate) const SET_LOCALIZATION_PARAMS: u8 = 0xA3;
    pub(crate) const SET_LOCALIZATION_PARAMS_RESPONSE: u8 = 0xA4;
    /// MediusFileDownload: `[MediusFile:172][message ID:21][pad:3]`.
    pub(crate) const FILE_DOWNLOAD: u8 = 0xAC;
    pub(crate) const FILE_DOWNLOAD_RESPONSE: u8 = 0xAD;
    pub(crate) const FILE_LIST_FILES: u8 = 0xB2;
    pub(crate) const FILE_LIST_FILES_RESPONSE: u8 = 0xB3;
    pub(crate) const GET_IGNORE_LIST: u8 = 0xC0;
    pub(crate) const GET_IGNORE_LIST_RESPONSE: u8 = 0xC1;
    pub(crate) const ADD_TO_IGNORE_LIST: u8 = 0xC2;
    pub(crate) const ADD_TO_IGNORE_LIST_RESPONSE: u8 = 0xC3;
    pub(crate) const REMOVE_FROM_IGNORE_LIST: u8 = 0xC4;
    pub(crate) const REMOVE_FROM_IGNORE_LIST_RESPONSE: u8 = 0xC5;
    /// MediusGetUniverseInformation (v > 108: SOCOM: Combined Assault).
    pub(crate) const GET_UNIVERSE_INFORMATION: u8 = 0xC8;
    pub(crate) const UNIVERSE_NEWS_RESPONSE: u8 = 0xC9;
    pub(crate) const UPDATE_LADDER_STATS: u8 = 0xCE;
    pub(crate) const UPDATE_LADDER_STATS_RESPONSE: u8 = 0xCF;
    pub(crate) const CLAN_LADDER_LIST: u8 = 0xD2;
    pub(crate) const CLAN_LADDER_LIST_RESPONSE: u8 = 0xD3;
    pub(crate) const CLAN_LADDER_POSITION: u8 = 0xD4;
    pub(crate) const CLAN_LADDER_POSITION_RESPONSE: u8 = 0xD5;
    pub(crate) const GET_BUDDY_LIST_EXTRA_INFO: u8 = 0xD6;
    pub(crate) const GET_BUDDY_LIST_EXTRA_INFO_RESPONSE: u8 = 0xD7;
    pub(crate) const GET_TOTAL_RANKINGS: u8 = 0xD8;
    pub(crate) const GET_TOTAL_RANKINGS_RESPONSE: u8 = 0xD9;
    pub(crate) const GET_CLAN_MEMBER_LIST_EXTRA_INFO: u8 = 0xDA;
    pub(crate) const GET_CLAN_MEMBER_LIST_EXTRA_INFO_RESPONSE: u8 = 0xDB;
    pub(crate) const GET_LOBBY_PLAYER_NAMES_EXTRA_INFO: u8 = 0xDC;
    pub(crate) const GET_LOBBY_PLAYER_NAMES_EXTRA_INFO_RESPONSE: u8 = 0xDD;
    pub(crate) const GAME_LIST_EXTRA_INFO0: u8 = 0xEA;
    pub(crate) const GAME_LIST_EXTRA_INFO_RESPONSE0: u8 = 0xEB;
    pub(crate) const CHANNEL_LIST_EXTRA_INFO0: u8 = 0xEC;
    pub(crate) const CHANNEL_LIST_EXTRA_INFO_RESPONSE: u8 = 0xED;
    pub(crate) const INVITE_PLAYER_TO_CLAN_BY_NAME: u8 = 0xEE;
    pub(crate) const LADDER_LIST_EXTRA_INFO0: u8 = 0xEF;
    pub(crate) const LADDER_LIST_EXTRA_INFO_RESPONSE: u8 = 0xF0;
    pub(crate) const LADDER_POSITION_EXTRA_INFO: u8 = 0xF1;
    pub(crate) const LADDER_POSITION_EXTRA_INFO_RESPONSE: u8 = 0xF2;
    pub(crate) const JOIN_GAME: u8 = 0xF3;
    pub(crate) const CREATE_GAME1: u8 = 0xF4;
}

/// `MediusLobbyExtMessageId`.
pub(crate) mod lobby_ext {
    pub(crate) const UTIL_GET_SERVER_VERSION: u8 = 0x01;
    pub(crate) const UTIL_GET_SERVER_VERSION_RESPONSE: u8 = 0x02;
    pub(crate) const GET_UNIVERSE_EXTRA_INFO: u8 = 0x03;
    pub(crate) const UNIVERSE_STATUS_LIST_EXTRA_INFO_RESPONSE: u8 = 0x04;
    pub(crate) const ADD_TO_BUDDY_LIST_CONFIRMATION: u8 = 0x05;
    pub(crate) const GET_BUDDY_INVITATIONS: u8 = 0x08;
    pub(crate) const GET_BUDDY_INVITATIONS_RESPONSE: u8 = 0x09;
    pub(crate) const DNAS_SIGNATURE_POST: u8 = 0x0A;
    /// The universe, with the fields the request's info filter names.
    pub(crate) const UNIVERSE_VARIABLE_INFORMATION_RESPONSE: u8 = 0x11;
    /// The universe's SVO URL, sent before its variable information.
    pub(crate) const UNIVERSE_SVO_URL_RESPONSE: u8 = 0x1E;
    pub(crate) const CHANNEL_LIST_EXTRA_INFO: u8 = 0x1F;
    pub(crate) const GENERIC_CHAT_MESSAGE: u8 = 0x23;
    pub(crate) const EXTENDED_SESSION_BEGIN_REQUEST: u8 = 0x27;
    /// GetServerTime: `[message ID:21]`.
    pub(crate) const GET_SERVER_TIME: u8 = 0x2A;
    pub(crate) const GET_SERVER_TIME_RESPONSE: u8 = 0x2B;
    /// GetAccessLevelInfo: `[message ID:21]`.
    pub(crate) const GET_ACCESS_LEVEL_INFO: u8 = 0x41;
    pub(crate) const GET_ACCESS_LEVEL_INFO_RESPONSE: u8 = 0x42;
    pub(crate) const VOTE_TO_BAN_PLAYER_REQUEST: u8 = 0x2C;
    pub(crate) const CREATE_GAME: u8 = 0x2F;
    pub(crate) const WORLD_REPORT: u8 = 0x30;
    pub(crate) const GAME_LIST_EXTRA_INFO: u8 = 0x37;
    pub(crate) const GAME_LIST_EXTRA_INFO_RESPONSE: u8 = 0x38;
}

/// The name of a lobby message id, for logs (ids several messages share are joined with `/`).
pub(crate) fn lobby_name(kind: u8) -> &'static str {
    match kind {
        0x00 => "WORLD_REPORT0",
        0x01 => "PLAYER_REPORT",
        0x02 => "END_GAME_REPORT",
        0x03 => "SESSION_BEGIN",
        0x04 => "SESSION_BEGIN_RESPONSE",
        0x05 => "SESSION_END",
        0x06 => "SESSION_END_RESPONSE",
        0x07 => "ACCOUNT_LOGIN",
        0x08 => "ACCOUNT_LOGIN_RESPONSE",
        0x09 => "ACCOUNT_REGISTRATION",
        0x0A => "ACCOUNT_REGISTRATION_RESPONSE",
        0x11 => "ACCOUNT_UPDATE_STATS",
        0x12 => "ACCOUNT_UPDATE_STATS_RESPONSE",
        0x15 => "ACCOUNT_LOGOUT",
        0x16 => "ACCOUNT_LOGOUT_RESPONSE",
        0x17 => "ACCOUNT_GET_ID",
        0x18 => "ACCOUNT_GET_ID_RESPONSE",
        0x19 => "ANONYMOUS_LOGIN",
        0x1A => "ANONYMOUS_LOGIN_RESPONSE",
        0x1B => "GET_MY_IP",
        0x1C => "GET_MY_IP_RESPONSE",
        0x1D => "CREATE_GAME_REQUEST0",
        0x1E => "CREATE_GAME_RESPONSE",
        0x23 => "JOIN_GAME_REQUEST0",
        0x24 => "JOIN_GAME_RESPONSE",
        0x25 => "JOIN_CHANNEL",
        0x26 => "JOIN_CHANNEL_RESPONSE",
        0x29 => "GAME_LIST",
        0x2A => "GAME_LIST_RESPONSE",
        0x2B => "CHANNEL_LIST",
        0x2C => "CHANNEL_LIST_RESPONSE",
        0x2D => "LOBBY_WORLD_PLAYER_LIST",
        0x2E => "LOBBY_WORLD_PLAYER_LIST_RESPONSE",
        0x2F => "GAME_WORLD_PLAYER_LIST",
        0x30 => "GAME_WORLD_PLAYER_LIST_RESPONSE",
        0x31 => "PLAYER_INFO",
        0x32 => "PLAYER_INFO_RESPONSE",
        0x33 => "GAME_INFO0",
        0x34 => "GAME_INFO_RESPONSE0",
        0x35 => "CHANNEL_INFO",
        0x36 => "CHANNEL_INFO_RESPONSE",
        0x37 => "FIND_WORLD_BY_NAME",
        0x38 => "FIND_WORLD_BY_NAME_RESPONSE",
        0x39 => "FIND_PLAYER",
        0x3A => "FIND_PLAYER_RESPONSE",
        0x3B => "CHAT_MESSAGE",
        0x3C => "CHAT_FWD_MESSAGE",
        0x3D => "GET_BUDDY_LIST",
        0x3E => "GET_BUDDY_LIST_RESPONSE",
        0x3F => "ADD_TO_BUDDY_LIST",
        0x40 => "ADD_TO_BUDDY_LIST_RESPONSE",
        0x41 => "REMOVE_FROM_BUDDY_LIST",
        0x42 => "REMOVE_FROM_BUDDY_LIST_RESPONSE",
        0x44 => "ADD_TO_BUDDY_LIST_CONFIRMATION_RESPONSE",
        0x47 => "POLICY",
        0x48 => "POLICY_RESPONSE",
        0x49 => "UPDATE_USER_STATE",
        0x4B => "GET_ANNOUNCEMENTS",
        0x4C => "GET_ALL_ANNOUNCEMENTS",
        0x4D => "GET_ANNOUNCEMENTS_RESPONSE",
        0x4E => "SET_GAME_LIST_FILTER0",
        0x4F => "SET_GAME_LIST_FILTER_RESPONSE0",
        0x50 => "CLEAR_GAME_LIST_FILTER0",
        0x51 => "CLEAR_GAME_LIST_FILTER_RESPONSE",
        0x54 => "CREATE_CLAN",
        0x55 => "CREATE_CLAN_RESPONSE",
        0x56 => "DISBAND_CLAN",
        0x57 => "DISBAND_CLAN_RESPONSE",
        0x58 => "GET_CLAN_BY_ID",
        0x59 => "GET_CLAN_BY_ID_RESPONSE",
        0x5A => "GET_CLAN_BY_NAME",
        0x5B => "GET_CLAN_BY_NAME_RESPONSE",
        0x5C => "TRANSFER_CLAN_LEADERSHIP",
        0x5D => "TRANSFER_CLAN_LEADERSHIP_RESPONSE",
        0x5E => "ADD_PLAYER_TO_CLAN",
        0x5F => "ADD_PLAYER_TO_CLAN_RESPONSE",
        0x60 => "REMOVE_PLAYER_FROM_CLAN",
        0x61 => "REMOVE_PLAYER_FROM_CLAN_RESPONSE",
        0x62 => "TICKET_LOGIN/INVITE_PLAYER_TO_CLAN",
        0x63 => "TICKET_LOGIN_RESPONSE/INVITE_PLAYER_TO_CLAN_RESPONSE",
        0x64 => "GET_UNIVERSE/CHECK_MY_CLAN_INVITATIONS",
        0x65 => "GET_UNIVERSE_RESPONSE/CHECK_MY_CLAN_INVITATIONS_RESPONSE",
        0x66 => "RESPOND_TO_CLAN_INVITATION",
        0x67 => "RESPOND_TO_CLAN_INVITATION_RESPONSE",
        0x68 => "REVOKE_CLAN_INVITATION",
        0x69 => "REVOKE_CLAN_INVITATION_RESPONSE",
        0x6C => "GET_MY_CLAN_MESSAGES",
        0x6D => "GET_MY_CLAN_MESSAGES_RESPONSE",
        0x6E => "SEND_CLAN_MESSAGE",
        0x6F => "SEND_CLAN_MESSAGE_RESPONSE",
        0x70 => "MODIFY_CLAN_MESSAGE",
        0x71 => "MODIFY_CLAN_MESSAGE_RESPONSE",
        0x72 => "DELETE_CLAN_MESSAGE",
        0x73 => "DELETE_CLAN_MESSAGE_RESPONSE",
        0x7A => "GET_CLAN_INVITATIONS_SENT",
        0x7B => "GET_CLAN_INVITATIONS_SENT_RESPONSE",
        0x7C => "GET_MY_CLANS",
        0x7D => "GET_MY_CLANS_RESPONSE",
        0x7E => "GET_ALL_CLAN_MESSAGES",
        0x7F => "GET_ALL_CLAN_MESSAGES_RESPONSE",
        0x84 => "UPDATE_CLAN_STATS",
        0x85 => "UPDATE_CLAN_STATS_RESPONSE",
        0x86 => "VERSION_SERVER",
        0x87 => "VERSION_SERVER_RESPONSE",
        0x88 => "GET_WORLD_SECURITY_LEVEL",
        0x89 => "GET_WORLD_SECURITY_LEVEL_RESPONSE",
        0x8A => "BAN_PLAYER",
        0x8B => "BAN_PLAYER_RESPONSE",
        0x8C => "GET_LOCATIONS",
        0x8D => "GET_LOCATIONS_RESPONSE",
        0x8E => "PICK_LOCATION",
        0x8F => "PICK_LOCATION_RESPONSE",
        0x90 => "GET_CLAN_MEMBER_LIST",
        0x91 => "GET_CLAN_MEMBER_LIST_RESPONSE",
        0x92 => "LADDER_POSITION",
        0x93 => "LADDER_POSITION_RESPONSE",
        0x94 => "LADDER_LIST",
        0x95 => "LADDER_LIST_RESPONSE",
        0x96 => "CHAT_TOGGLE",
        0x97 => "CHAT_TOGGLE_RESPONSE",
        0x98 => "TEXT_FILTER",
        0x99 => "TEXT_FILTER_RESPONSE",
        0x9B => "GET_TOTAL_GAMES",
        0x9C => "GET_TOTAL_GAMES_RESPONSE",
        0x9D => "GET_TOTAL_CHANNELS",
        0x9E => "GET_TOTAL_CHANNELS_RESPONSE",
        0x9F => "GET_LOBBY_PLAYER_NAMES",
        0xA0 => "GET_LOBBY_PLAYER_NAMES_RESPONSE",
        0xA1 => "GET_TOTAL_USERS",
        0xA2 => "GET_TOTAL_USERS_RESPONSE",
        0xA3 => "SET_LOCALIZATION_PARAMS",
        0xA4 => "SET_LOCALIZATION_PARAMS_RESPONSE",
        0xAC => "FILE_DOWNLOAD",
        0xAD => "FILE_DOWNLOAD_RESPONSE",
        0xB2 => "FILE_LIST_FILES",
        0xB3 => "FILE_LIST_FILES_RESPONSE",
        0xC0 => "GET_IGNORE_LIST",
        0xC1 => "GET_IGNORE_LIST_RESPONSE",
        0xC2 => "ADD_TO_IGNORE_LIST",
        0xC3 => "ADD_TO_IGNORE_LIST_RESPONSE",
        0xC4 => "REMOVE_FROM_IGNORE_LIST",
        0xC5 => "REMOVE_FROM_IGNORE_LIST_RESPONSE",
        0xC8 => "GET_UNIVERSE_INFORMATION",
        0xC9 => "UNIVERSE_NEWS_RESPONSE",
        0xCE => "UPDATE_LADDER_STATS",
        0xCF => "UPDATE_LADDER_STATS_RESPONSE",
        0xD2 => "CLAN_LADDER_LIST",
        0xD3 => "CLAN_LADDER_LIST_RESPONSE",
        0xD4 => "CLAN_LADDER_POSITION",
        0xD5 => "CLAN_LADDER_POSITION_RESPONSE",
        0xD6 => "GET_BUDDY_LIST_EXTRA_INFO",
        0xD7 => "GET_BUDDY_LIST_EXTRA_INFO_RESPONSE",
        0xD8 => "GET_TOTAL_RANKINGS",
        0xD9 => "GET_TOTAL_RANKINGS_RESPONSE",
        0xDA => "GET_CLAN_MEMBER_LIST_EXTRA_INFO",
        0xDB => "GET_CLAN_MEMBER_LIST_EXTRA_INFO_RESPONSE",
        0xDC => "GET_LOBBY_PLAYER_NAMES_EXTRA_INFO",
        0xDD => "GET_LOBBY_PLAYER_NAMES_EXTRA_INFO_RESPONSE",
        0xEA => "GAME_LIST_EXTRA_INFO0",
        0xEB => "GAME_LIST_EXTRA_INFO_RESPONSE0",
        0xEC => "CHANNEL_LIST_EXTRA_INFO0",
        0xED => "CHANNEL_LIST_EXTRA_INFO_RESPONSE",
        0xEE => "INVITE_PLAYER_TO_CLAN_BY_NAME",
        0xEF => "LADDER_LIST_EXTRA_INFO0",
        0xF0 => "LADDER_LIST_EXTRA_INFO_RESPONSE",
        0xF1 => "LADDER_POSITION_EXTRA_INFO",
        0xF2 => "LADDER_POSITION_EXTRA_INFO_RESPONSE",
        0xF3 => "JOIN_GAME",
        0xF4 => "CREATE_GAME1",
        _ => "?",
    }
}

/// The name of a lobby-ext message id, for logs.
pub(crate) fn lobby_ext_name(kind: u8) -> &'static str {
    match kind {
        0x01 => "UTIL_GET_SERVER_VERSION",
        0x02 => "UTIL_GET_SERVER_VERSION_RESPONSE",
        0x03 => "GET_UNIVERSE_EXTRA_INFO",
        0x04 => "UNIVERSE_STATUS_LIST_EXTRA_INFO_RESPONSE",
        0x05 => "ADD_TO_BUDDY_LIST_CONFIRMATION",
        0x08 => "GET_BUDDY_INVITATIONS",
        0x09 => "GET_BUDDY_INVITATIONS_RESPONSE",
        0x0A => "DNAS_SIGNATURE_POST",
        0x11 => "UNIVERSE_VARIABLE_INFORMATION_RESPONSE",
        0x1E => "UNIVERSE_SVO_URL_RESPONSE",
        0x1F => "CHANNEL_LIST_EXTRA_INFO",
        0x23 => "GENERIC_CHAT_MESSAGE",
        0x27 => "EXTENDED_SESSION_BEGIN_REQUEST",
        0x2A => "GET_SERVER_TIME",
        0x2B => "GET_SERVER_TIME_RESPONSE",
        0x2C => "VOTE_TO_BAN_PLAYER_REQUEST",
        0x2F => "CREATE_GAME",
        0x30 => "WORLD_REPORT",
        0x37 => "GAME_LIST_EXTRA_INFO",
        0x38 => "GAME_LIST_EXTRA_INFO_RESPONSE",
        0x41 => "GET_ACCESS_LEVEL_INFO",
        0x42 => "GET_ACCESS_LEVEL_INFO_RESPONSE",
        _ => "?",
    }
}

/// What an application message is, for logs: `lobby NAME (0xNN)` from its class and id bytes.
pub(crate) fn app_message_name(payload: &[u8]) -> Option<String> {
    let (&message_class, &kind) = (payload.first()?, payload.get(1)?);
    let name = match message_class {
        class::MESSAGE_CLASS_LOBBY => lobby_name(kind),
        class::MESSAGE_CLASS_LOBBY_EXT => lobby_ext_name(kind),
        _ => return None,
    };
    let class_name =
        if message_class == class::MESSAGE_CLASS_LOBBY { "lobby" } else { "lobby-ext" };
    Some(format!("{class_name} {name} ({kind:#04X})"))
}

/// `MediusCallbackStatus`.
pub(crate) mod status {
    pub(crate) const MEDIUS_ACCOUNT_ALREADY_EXISTS: i32 = -999;
    pub(crate) const MEDIUS_ACCOUNT_NOT_FOUND: i32 = -998;
    pub(crate) const MEDIUS_LOGIN_FAILED: i32 = -995;
    pub(crate) const MEDIUS_ALREADY_LEADER_OF_CLAN: i32 = -992;
    pub(crate) const MEDIUS_NOT_CLAN_LEADER: i32 = -990;
    pub(crate) const MEDIUS_INVALID_REQUEST_MSG: i32 = -979;
    pub(crate) const MEDIUS_INVALID_PASSWORD: i32 = -978;
    pub(crate) const MEDIUS_GAME_NOT_FOUND: i32 = -977;
    pub(crate) const MEDIUS_CHANNEL_NOT_FOUND: i32 = -976;
    pub(crate) const MEDIUS_PLAYER_BANNED: i32 = -972;
    pub(crate) const MEDIUS_CLAN_NOT_FOUND: i32 = -971;
    pub(crate) const MEDIUS_CLAN_NAME_IN_USE: i32 = -970;
    pub(crate) const MEDIUS_ACCOUNT_BANNED: i32 = -953;
    pub(crate) const MEDIUS_LEADER_CANNOT_LEAVE_CLAN: i32 = -951;
    pub(crate) const MEDIUS_WORLD_IS_FULL: i32 = -948;
    pub(crate) const MEDIUS_NOT_CLAN_MEMBER: i32 = -947;
    pub(crate) const MEDIUS_SUCCESS: i32 = 0;
    pub(crate) const MEDIUS_NO_RESULT: i32 = 1;
    pub(crate) const MEDIUS_REQUEST_ACCEPTED: i32 = 2;
}

/// `MediusLadderType`.
pub(crate) mod ladder {
    pub(crate) const MEDIUS_LADDER_TYPE_CLAN: i32 = 1;
}

/// `MediusPlayerStatus`.
pub(crate) mod player_status {
    pub(crate) const MEDIUS_PLAYER_DISCONNECTED: i32 = 0;
    pub(crate) const MEDIUS_PLAYER_IN_CHAT_WORLD: i32 = 2;
}

/// `MediusClanStatus`.
pub(crate) mod clan_status {
    pub(crate) const CLAN_DISBANDED: i32 = -1;
}

/// `MediusConnectionType`.
pub(crate) mod connection {
    pub(crate) const ETHERNET: i32 = 1;
}

/// `MediusPlayerSearchType`.
pub(crate) mod search {
    pub(crate) const PLAYER_ACCOUNT_ID: i32 = 0;
}

/// `MediusClanInvitationsResponseStatus`.
pub(crate) mod invitation {
    pub(crate) const CLAN_INVITATION_UNDECIDED: i32 = 0;
    pub(crate) const CLAN_INVITATION_ACCEPT: i32 = 1;
    pub(crate) const CLAN_INVITATION_REVOKED: i32 = 3;
}

/// `MediusJoinType`.
pub(crate) mod join_type {
    pub(crate) const MEDIUS_JOIN_AS_PLAYER: i32 = 0;
    pub(crate) const MEDIUS_JOIN_AS_SPECTATOR: i32 = 1;
    pub(crate) const MEDIUS_JOIN_AS_MASS_SPECTATOR: i32 = 2;
}

/// `MediusChatMessageType`.
pub(crate) mod chat {
    pub(crate) const BROADCAST: i32 = 0;
    pub(crate) const WHISPER: i32 = 1;
    pub(crate) const BROADCAST_ACROSS_ENTIRE_UNIVERSE: i32 = 2;
    pub(crate) const MEDIUS_CLAN_CHAT_TYPE: i32 = 3;
    pub(crate) const MEDIUS_BUDDY_CHAT_TYPE: i32 = 4;
}

/// `CheatQueryType`.
pub(crate) mod cheat {
    pub(crate) const RAW_MEMORY: u8 = 0;
    pub(crate) const SALTY_MD5_HASH: u8 = 6;
}

/// `MediusClanMessageStatus`.
pub(crate) mod clan_message {
    pub(crate) const CLAN_MESSAGE_MODIFIED: i32 = 1;
    pub(crate) const CLAN_MESSAGE_DELETED: i32 = 2;
}

/// `DmeAppMessageId`.
pub(crate) mod dme_app {
    pub(crate) const SERVER_VERSION: u8 = 0x00;
    pub(crate) const PING: u8 = 0x01;
}
