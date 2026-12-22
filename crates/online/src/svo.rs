//! SVO for SOCOM: Combined Assault: the online community's pages. The game
//! is an SVML browser (SVO client 2.11): it gets the SVO URL with the
//! universe (MUIS lobby ext 0x1E), reads the index there (`<DATA>` URIs and
//! `<BROWSER_INIT>`), logs in by posting to `loginEncryptedURI` (a
//! `<Login>` reply with ACCT_LOGIN_SUCCESS) and opens `homeURI`. Served by
//! the patch HTTP server under [`ROOT`]: the index, the login reply, the
//! community pages (home and news, the patch download, server status,
//! help) with the Code Designer logo, and the patch file itself.

use md5::{Digest, Md5};

use crate::Shared;

/// SOCOM: Combined Assault's AppId.
const APP_ID: i32 = 20604;

/// The logo on every page, white on transparent: a 64x64 32-bit TIM2 (the
/// PS2's own picture format, `image/tm2`) and a GIF (`image/gif`), the two
/// picture types the game's SVO client takes.
const LOGO_TM2: &[u8] = include_bytes!("../assets/codedesigner-logo.tm2");
const LOGO_GIF: &[u8] = include_bytes!("../assets/codedesigner-logo.gif");

/// The retail community's colours (`#AARRGGBB`, from its pages): the
/// header, titles, body text and buttons.
const HEADER_COLOR: &str = "#ff426478";
const TITLE_COLOR: &str = "#ff95994B";
const TEXT_COLOR: &str = "#d0f2e4b3";
const BUTTON_COLOR: &str = "#ff506450";

/// The patch's name: on the server, and on the memory card in
/// `BASCUS-97545SOCOMCP`, where the game loads it from at boot.
const PATCH_NAME: &str = "TRIDENT0.ZDB";

/// Where the pages are.
pub(crate) const ROOT: &str = "/SOCOMCA_SVML/";

/// The key the client and server MACs are made with: SOCOM CA carries it
/// too (EE 0x006B8800 area, `sp9ck0348sld` padded with zeros).
const SPEAKS_ID: &str = "sp9ck0348sld00000000000000000000";

/// A page to send.
pub(crate) struct Page {
    pub(crate) content_type: &'static str,
    pub(crate) body: Vec<u8>,
    /// The `X-SVOMac` to send back, when the client sent one.
    pub(crate) mac: Option<String>,
    /// A `Set-Cookie` value, after a login.
    pub(crate) cookie: Option<String>,
}

/// The cookie a login hands out. The game's SVO client sends it back with
/// every later request, and that is how the server knows whose results a
/// `Game_Finish_Submit.jsp` carries: the post names no player.
const SESSION_COOKIE: &str = "SVOSESSION";

/// The SVO URL consoles get with the universe.
pub(crate) fn index_url(host: &str, port: u16) -> String {
    format!("http://{host}:{port}{ROOT}index.jsp")
}

/// The reply MAC to a client's `X-SVOMac`: MD5 of it and the speaks id, in
/// lowercase hex. `None` unless it is the 32 characters a client sends.
pub(crate) fn server_mac(client: &str) -> Option<String> {
    let client = client.trim();
    if client.len() != 32 {
        return None;
    }
    let digest = Md5::digest(format!("{client}{SPEAKS_ID}").as_bytes());
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Whether `route` is an SVO page (the root as well, the URL older builds
/// announced).
pub(crate) fn is_svo(route: &str) -> bool {
    route == "/" || route.to_ascii_uppercase().starts_with(&ROOT.to_ascii_uppercase())
}

/// The page for `route`: the index, the login reply, a community page,
/// the logo or the patch; anything else is the home page.
pub(crate) fn page(shared: &Shared, host: &str, route: &str, head: &str, body: &[u8]) -> Page {
    let mac = header(head, "X-SVOMac").and_then(|m| server_mac(&m));
    let name = route.rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
    let base = format!("http://{host}:{}{ROOT}", shared.config.patch_port);
    let svml = |text: String| ("text/svml", text.into_bytes());
    let mut cookie = None;
    let (content_type, body) = match name.as_str() {
        _ if route == "/" || name == "index.jsp" => {
            svml(index(&base, patch_size(shared).is_some()))
        }
        _ if name.contains("login") => {
            let (page, session) = login(shared, body);
            cookie = session.map(|key| format!("{SESSION_COOKIE}={key}; path=/"));
            svml(page)
        }
        "codedesigner-logo.tm2" => ("image/tm2", LOGO_TM2.to_vec()),
        "codedesigner-logo.gif" => ("image/gif", LOGO_GIF.to_vec()),
        n if n.eq_ignore_ascii_case(PATCH_NAME) => {
            match std::fs::read(shared.config.svo_patch_path()) {
                Ok(data) => ("application/octet-stream", data),
                Err(_) => svml(home(shared, &base)),
            }
        }
        // Data the game reads without showing a page. A page here would
        // start loading its logo in the background, and the game stops
        // driving its browser once the data is in: that load then holds
        // the browser's only HTTP connection (stuck connecting) and every
        // later load fails, which crashes the game when it asks for its
        // friends' ranks (EE 0x5AD300).
        "commerce_purchaselist.jsp" => svml(empty_data()),
        "game_create.jsp" => svml(game_create(&base)),
        "game_create_submit.jsp" => svml(game_created(shared)),
        "game_create_player_submit.jsp" => svml(game_player_created()),
        "game_finish_submit.jsp" => {
            finish_game(shared, session(head).as_deref(), body);
            svml(empty_data())
        }
        // The game's other reports want no page either.
        _ if route.to_ascii_lowercase().contains("/game/") => svml(empty_data()),
        "stats_careerrankinfo.jsp" => svml(rank_info(shared, &query(head, "playerList"))),
        "profile_getplayerprofile.jsp" => svml(profile(shared, &query(head, "PlayerID"))),
        "patchdownload.jsp" => svml(patch(shared, &base)),
        "patchdownload_submit.jsp" => svml(patch_progress()),
        "status.jsp" => svml(status(shared, &base)),
        "players_online.jsp" => svml(players_online(shared, &base)),
        "players.jsp" => svml(players(shared, &base)),
        "clans.jsp" => svml(clans(shared, &base)),
        "leaderboards.jsp" => svml(leaderboards(shared, &base)),
        "help.jsp" => svml(help(shared, &base)),
        _ => svml(home(shared, &base)),
    };
    Page { content_type, body, mac, cookie }
}

/// The SVO session the request's `Cookie` names, if any.
fn session(head: &str) -> Option<String> {
    header(head, "Cookie")?.split(';').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key.trim() == SESSION_COOKIE).then(|| value.trim().to_owned())
    })
}

/// The fields of a game's results that are not counts to add up.
const NOT_TOTALS: [&str; 4] = ["SVOGameID", "endStatus", "gameMode", "teamWon"];

/// Records a game's results (`Game_Finish_Submit.jsp`, a form such as
/// `SVOGameID=1&endStatus=1&gameMode=8&teamWon=0&kills=0&deaths=1&...
/// &recScore=-4&...&revived=0`) for the player whose session it comes
/// with: every count is added to the account's career, with one more game
/// (and a win for `recWin`, `defuseWin` and the other `*Win` fields), and
/// the game's scores (`recScore`, `defuseScore`, ...) to its game points,
/// the STATS screen's, which do not go below zero.
fn finish_game(shared: &Shared, session: Option<&str>, body: &[u8]) {
    let text = String::from_utf8_lossy(body);
    let fields: Vec<(&str, i64)> = text
        .split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            Some((key.trim(), value.trim().parse().ok()?))
        })
        .collect();
    let mut data = shared.store.lock();
    let account = session.and_then(|key| data.svo_sessions.get(key).copied());
    let Some(a) = account.and_then(|id| data.accounts.get_mut(&id)) else {
        drop(data);
        shared.log.warn("SVO", "game results from a player without an SVO session: not recorded");
        return;
    };
    record_results(a, &fields);
    let summary = format!(
        "game results for \"{}\": {} games, {} wins, {} game points",
        a.account_name,
        a.career.get("games").copied().unwrap_or(0),
        a.career.get("wins").copied().unwrap_or(0),
        game_points(&a.account_stats)
    );
    data.mark_dirty();
    drop(data);
    shared.log.info("SVO", summary);
}

fn record_results(a: &mut crate::medius::store::Account, fields: &[(&str, i64)]) {
    let won = fields.iter().any(|&(k, v)| k.ends_with("Win") && v > 0);
    *a.career.entry("games".into()).or_default() += 1;
    *a.career.entry("wins".into()).or_default() += i64::from(won);
    let mut score = 0i64;
    for &(key, value) in fields.iter().filter(|(k, _)| !NOT_TOTALS.contains(k)) {
        *a.career.entry(key.to_owned()).or_default() += value;
        if key.ends_with("Score") {
            score += value;
        }
    }
    if let Some(points) = a.account_stats.get_mut(4..8) {
        let now = i64::from(i32::from_le_bytes(points.try_into().expect("4 bytes")));
        let next = i32::try_from((now + score).max(0)).unwrap_or(i32::MAX);
        points.copy_from_slice(&next.to_le_bytes());
    }
}

/// `name`'s value in the request line's query (empty if none).
fn query(head: &str, name: &str) -> String {
    let line = head.lines().next().unwrap_or_default();
    let target = line.split(' ').nth(1).unwrap_or_default();
    let query = target.split_once('?').map_or("", |(_, q)| q);
    query
        .split('&')
        .find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            key.eq_ignore_ascii_case(name).then(|| value.to_owned())
        })
        .unwrap_or_default()
}

/// `ms` (since 1970) as `MM/DD/YYYY`, UTC.
fn date(ms: u64) -> String {
    if ms == 0 {
        return String::new();
    }
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = (ms / 86_400_000) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{month:02}/{day:02}/{year}")
}

/// Sets a player's game points (the debug API's `/points`, to try ranks).
pub(crate) fn set_game_points(shared: &Shared, name: &str, points: i32) -> Result<String, String> {
    let mut data = shared.store.lock();
    let id = data.account_by_name(name).map(|a| a.account_id).ok_or("no such player")?;
    let account = data.accounts.get_mut(&id).ok_or("no such player")?;
    let stats = account.account_stats.get_mut(4..8).ok_or("the player has no stats")?;
    stats.copy_from_slice(&points.to_le_bytes());
    data.mark_dirty();
    Ok(format!("{name}: {points} game points, rank level {}", rank_level(points)))
}

/// A player's game points: the second word of SOCOM CA's account stats.
fn game_points(stats: &[u8]) -> i32 {
    stats.get(4..8).map_or(0, |b| i32::from_le_bytes(b.try_into().expect("4 bytes")))
}

/// A player's profile for the STATS screen, read by SOCOM CA's
/// PlayerProfilePluginModule (EE 0x61BB10): a `Profile` tag whose
/// attribute `exists` is "true" or "false" and whose child elements are
/// `accountName`, `clan`, `quote`, `dateCreated`, `lastLogin`,
/// `gamePoints` and `rankPosition`.
fn profile(shared: &Shared, player: &str) -> String {
    let data = shared.store.lock();
    let account = player.parse::<i32>().ok().and_then(|id| data.accounts.get(&id));
    let (exists, fields) = match account {
        None => ("false", String::new()),
        Some(a) => {
            let clan = data.clan(a.clan_id).map(|c| c.clan_name.clone()).unwrap_or_default();
            let points = game_points(&a.account_stats);
            let position = rank_position(&data, points);
            let fields = format!(
                "<accountName>{}</accountName><clan>{}</clan><quote></quote>\
                 <dateCreated>{}</dateCreated><lastLogin>{}</lastLogin><gamePoints>{points}</gamePoints>\
                 <rankPosition>{position}</rankPosition>",
                escape(&a.account_name),
                escape(&clan),
                date(a.created_ms),
                date(a.last_login_ms),
            );
            ("true", fields)
        }
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<SVML>\r\n<Profile exists=\"{exists}\">{fields}</Profile>\r\n</SVML>"
    )
}

/// A player's place by game points: one more than the players with more.
fn rank_position(data: &crate::medius::store::Data, points: i32) -> usize {
    1 + data.accounts.values().filter(|o| game_points(&o.account_stats) > points).count()
}

/// The highest rank level: SOCOM CA has 18 (0-17), each a symbol of its
/// font (the table at EE 0x6A1560).
const TOP_RANK_LEVEL: i32 = 17;

/// The game points one rank level takes, above the 1000 every player
/// starts with. The retail thresholds are not known: this is ours.
const POINTS_PER_RANK_LEVEL: i32 = 250;

/// A player's rank level (`rankIcon`) for their game points: 0 (Ensign) up
/// to 1000 points, one more per [`POINTS_PER_RANK_LEVEL`] above that, at
/// most [`TOP_RANK_LEVEL`]. The game files levels 0-6 as Ensigns, 7-9 as
/// Lieutenants, 10-12 as Lieutenant Commanders and 13 up as Captains (EE
/// 0x5CB5F0): the briefing rooms each rank may enter.
fn rank_level(points: i32) -> i32 {
    ((points - 1000).max(0) / POINTS_PER_RANK_LEVEL).min(TOP_RANK_LEVEL)
}

/// The ranks of `players` (comma-separated account IDs) for the friends
/// list, read by SOCOM CA's PlayerRankPluginModule (EE 0x61C090): a
/// `RankInfo` tag with a `user` per known player, its numbers in the
/// attributes `userID`, `rank` and `rankIcon`. The game keeps `rankIcon` as
/// the player's rank level (its own at EE 0x792950, each friend's at +0x1BC
/// of their entry, each clan member's at +0xB4) and `rank` with the friend
/// (+0x1B4): here the player's place by game points.
fn rank_info(shared: &Shared, players: &str) -> String {
    let data = shared.store.lock();
    let users: String = players
        .split(',')
        .filter_map(|id| id.trim().parse::<i32>().ok())
        .filter_map(|id| data.accounts.get(&id))
        .map(|a| {
            let points = game_points(&a.account_stats);
            format!(
                "<user userID=\"{}\" rank=\"{}\" rankIcon=\"{}\"/>",
                a.account_id,
                rank_position(&data, points),
                rank_level(points)
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<SVML>\r\n<RankInfo>{users}</RankInfo>\r\n</SVML>"
    )
}

/// A data reply with nothing in it: no purchases.
/// The IDs [`game_created`] hands out.
static NEXT_GAME_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// The answer to Game_Create.jsp, which SOCOM: Combined Assault posts when
/// its squad leader creates a game: a `<Create_Game>` form (its
/// CreateGameTagModule, EE 0x5B20C0) whose `action` it then posts to, with
/// the fields its children name (`<FIELD name=".."/>`; none here). Without
/// an action it posts to whatever its buffer holds and starts over.
fn game_create(base: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<SVML>\r\n\
         <Create_Game action=\"{base}game/Game_Create_Submit.jsp\"></Create_Game>\r\n</SVML>"
    )
}

/// The answer to that post: the status (`message`, one of the game's
/// GAME_CREATE_* names, EE 0x5B1FC0) and the game's SVO ID (`gameID`).
fn game_created(shared: &Shared) -> String {
    let id = NEXT_GAME_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    shared.log.info("SVO", format!("game {id} created"));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<SVML>\r\n<Create_Game><status><message>\
         GAME_CREATE_SUCCESS</message></status><gameID>{id}</gameID></Create_Game>\r\n</SVML>"
    )
}

/// The answer to Game_Create_Player_Submit.jsp (a player joining the
/// game): status ID 20422 is success to the game (EE 0x5B1E34).
fn game_player_created() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<SVML>\r\n\
     <GamePlayer><status><id>20422</id></status></GamePlayer>\r\n</SVML>"
        .into()
}

fn empty_data() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<SVML>\r\n</SVML>".into()
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_owned())
    })
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The index, an SVML page: the `<DATA>` URIs, then `<BROWSER_INIT>`. As a
/// page its tags become live objects, and BROWSER_INIT, once the page is
/// in, tells the game to log in (EE 0x005A6750 → its context's 0x00602410,
/// which opens `static://STATIC_LOGIN`). Sent as `text/xml` with an `<XML>`
/// root the game only reads the URIs out of it and never logs in.
///
/// The URIs SOCOM CA asks its index for: the names in its SVO code and
/// in its menu scripts (`mailURI`, `messageBoardURI`).
fn index(base: &str, patch: bool) -> String {
    let uris = [
        ("URI", "homeURI", "home.jsp"),
        ("URI", "entryURI", "home.jsp"),
        // The community menu's script looks these up before it opens.
        ("URI", "mailURI", "mail/Mail_Inbox.jsp"),
        ("URI", "messageBoardURI", "board/MessageBoard.jsp"),
        ("DATA", "loginEncryptedURI", "account/Account_Encrypted_Login_Submit.jsp"),
        ("DATA", "createGameURI", "game/Game_Create.jsp?gameMode=%d"),
        (
            "DATA",
            "createGamePlayerURI",
            "game/Game_Create_Player_Submit.jsp?SVOGameID=%d&amp;playerSide=%d",
        ),
        ("DATA", "finishGameURI", "game/Game_Finish_Submit.jsp"),
        ("URI", "downloadVerificationURI", "commerce/Commerce_VerifySubmit.jsp"),
        ("DATA", "purchaseListURI", "commerce/Commerce_PurchaseList.jsp?categoryID=default"),
        ("DATA", "createVerifiedFileGameURI", "commerce/Commerce_GameCreatorFileVerification.jsp"),
        ("DATA", "joinVerifiedFileGameURI", "commerce/Commerce_GameJoinerFileVerification.jsp"),
        (
            "DATA",
            "spectateVerifiedFileGameURI",
            "commerce/Commerce_GameSpectatorFileVerification.jsp",
        ),
        ("DATA", "rankInfoURI", "stats/Stats_CareerRankInfo.jsp?playerList="),
        ("DATA", "playerProfileURI", "profile/Profile_GetPlayerProfile.jsp?PlayerID=%d"),
        ("DATA", "getLadderMatchDataURI", "ladder/Ladder_GetMatchData.jsp?ladderMatchID=%d"),
        (
            "DATA",
            "getForfeitLadderMatchURI",
            "ladder/Ladder_Forfeit_Submit.jsp?ladderMatchID=%d&amp;clanID=%d",
        ),
        ("DATA", "teamTourneyForfeitURI", "teamtourney/TeamTourney_ForfeitTeam_Submit.jsp"),
        ("DATA", "teamTourneyMatchDataURI", "teamtourney/TeamTourney_MatchData.jsp?teamTourID=%d"),
        ("DATA", "downloadPatch", "download/patchDownload.jsp"),
    ];
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<SVML>\r\n");
    for (kind, name, path) in uris {
        xml +=
            &format!("    <DATA dataType=\"{kind}\" name=\"{name}\" value=\"{base}{path}\" />\r\n");
    }
    if patch {
        xml += &patch_data(base);
    }
    xml += "    <BROWSER_INIT name=\"init\" />\r\n</SVML>";
    xml
}

/// The login reply: the account named in the post (form field `userName`,
/// or the first name-like run of text), ACCT_LOGIN_SUCCESS.
/// The login reply, and the session (the cookie's value) of the player's
/// account when there is one.
fn login(shared: &Shared, body: &[u8]) -> (String, Option<String>) {
    let name = user_name(body);
    let mut data = shared.store.lock();
    let account = data.account_by_name(&name).map(|a| a.account_id);
    let session = account.map(|id| {
        let key: String =
            crate::crypto::random::<16>().iter().map(|b| format!("{b:02x}")).collect();
        data.svo_sessions.retain(|_, a| *a != id);
        data.svo_sessions.insert(key.clone(), id);
        key
    });
    drop(data);
    let account_id = account.unwrap_or(1);
    let page = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<SVML>\r\n    <Login>\r\n        <status>\r\n            \
         <message>ACCT_LOGIN_SUCCESS</message>\r\n        </status>\r\n        <userName>{}</userName>\r\n        \
         <maxLength>{}</maxLength>\r\n        <accountID>{account_id}</accountID>\r\n    </Login>\r\n</SVML>",
        escape(&name),
        name.len(),
    );
    (page, session)
}

fn user_name(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let form = text.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        key.eq_ignore_ascii_case("userName").then(|| value.replace('+', " "))
    });
    form.unwrap_or_else(|| {
        text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .find(|run| run.len() >= 3)
            .unwrap_or_default()
            .to_owned()
    })
}

/// `SOCOMCA_PATCH`: what the game downloads when the patch page's
/// `download_patch` button is pressed (its SOCOM plugin, EE 0x00612EEC,
/// looks the name up and queues the URL, EE 0x00596570).
fn patch_data(base: &str) -> String {
    format!(
        "    <DATA dataType=\"URI\" name=\"SOCOMCA_PATCH\" value=\"{base}download/{PATCH_NAME}\" />\r\n"
    )
}

/// The patch file's size, when there is one to offer.
fn patch_size(shared: &Shared) -> Option<u64> {
    std::fs::metadata(shared.config.svo_patch_path())
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|m| m.len())
}

/// The home page's menu: (button name, label, tooltip, page).
const MENU: [(&str, &str, &str, &str); 7] = [
    ("online", "Players Online", "Who is online, and where", "players_online.jsp"),
    ("players", "Player List", "Every player on this server", "players.jsp"),
    ("clans", "Clans", "The clans on this server", "clans.jsp"),
    ("leaders", "Leaderboards", "The players with the most points", "leaderboards.jsp"),
    (
        "update",
        "Download Update",
        "Get the latest SOCOM: Combined Assault update",
        "download/patchDownload.jsp",
    ),
    ("status", "Server Status", "This server and what is going on in it", "status.jsp"),
    ("help", "Help", "Getting around the community", "help.jsp"),
];

/// The top of every retail page: the community's name at the top right,
/// the page title and the tooltip line under it; here also the Code
/// Designer logo and the server's name at the top left.
fn header_svml(shared: &Shared, base: &str, page_id: &str, title: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<SVML>\r\n\
         <PAGEID name=\"{page_id}\"/>\r\n\
         <IMAGE name=\"logo\" id=\"1\" x=\"25\" y=\"2\" width=\"64\" height=\"64\" download=\"pre\" \
         src=\"{base}images/codedesigner-logo.tm2\"/>\r\n\
         <TEXT name=\"server\" x=\"620\" y=\"20\" align=\"right\" fontSize=\"12\" textColor=\"{TITLE_COLOR}\">{}</TEXT>\r\n\
         <TEXT name=\"title\" x=\"620\" y=\"40\" align=\"right\" fontSize=\"11\" textColor=\"{HEADER_COLOR}\">\
         SOCOM: Combined Assault Online Community</TEXT>\r\n\
         <TEXT name=\"pageTitle\" x=\"25\" y=\"70\" align=\"left\" fontSize=\"12\" textColor=\"{TITLE_COLOR}\">{}</TEXT>\r\n\
         <TEXT name=\"toolTipText\" x=\"25\" y=\"95\" align=\"left\" fontSize=\"10\" textColor=\"{TEXT_COLOR}\"> </TEXT>\r\n",
        escape(&shared.config.universe_name.to_uppercase()),
        escape(title),
    )
}

/// The bottom of every retail page: the lobby chat box the SOCOM plugin
/// (type CHAT_LOBBY) runs, Circle to chat, Square to the home page, and the
/// button hints (`·` Circle, `¦` X, `¬` Triangle, `´` Square in the
/// game's font).
fn footer_svml(base: &str) -> String {
    format!(
        "<TEXTAREA name=\"chatOutput\" x=\"25\" y=\"355\" width=\"590\" height=\"50\" fontSize=\"10\" \
         lineSpacing=\"15.0\" linesVisible=\"3\" maxLength=\"1500\" readonly=\"true\" textColor=\"{BUTTON_COLOR}\" \
         highlightTextColor=\"{TEXT_COLOR}\" lineColor=\"{BUTTON_COLOR}\" fillColor=\"#ff222222\" blinkCursor=\"true\" \
         selectable=\"false\" class=\"chat\" leftPadValue=\"200\" topPadValue=\"5\"></TEXTAREA>\r\n\
         <INPUT type=\"text\" name=\"chatInput\" selectable=\"false\" value=\"enter chat text\" x=\"25\" y=\"370\" \
         width=\"550\" visible=\"false\" height=\"23\" fillColor=\"#ff222222\" maxLength=\"32\"/>\r\n\
         <SOCOM_PLUGIN name=\"socom\" type=\"CHAT_LOBBY\" chatBoxMinY=\"70\" chatBoxMaxY=\"300\" chatBoxMaxHeight=\"180\" \
         chatBoxBottomY=\"400\" chatBoxMaxInputH=\"23\" textColor=\"{TEXT_COLOR}\" />\r\n\
         <QUICKLINK name=\"circleButton\" button=\"SV_PAD_CIRCLE\" href=\"\" />\r\n\
         <QUICKLINK name=\"squareButton\" button=\"SV_PAD_SQUARE\" href=\"{base}home.jsp\" />\r\n{}\
         </SVML>",
        hints(&[
            (210, "\u{b7} CHAT"),
            (310, "\u{a6} SELECT"),
            (430, "\u{ac} BACK"),
            (530, "\u{b4} MAIN")
        ])
    )
}

/// Button hints along the bottom.
fn hints(hints: &[(u32, &str)]) -> String {
    hints
        .iter()
        .map(|(x, text)| {
            format!(
                "<TEXT name=\"text\" x=\"{x}\" y=\"420\" align=\"left\" fontSize=\"12\" \
                 textColor=\"{TITLE_COLOR}\" class=\"TEXT1\">{}</TEXT>\r\n",
                escape(text)
            )
        })
        .collect()
}

/// A retail menu button: left-aligned, `BUTTON1`, with a tooltip.
fn menu_button(
    name: &str,
    y: u32,
    up: &str,
    down: &str,
    tip: &str,
    href: &str,
    label: &str,
) -> String {
    format!(
        "<BUTTON name=\"{name}\" x=\"25\" y=\"{y}\" width=\"225\" height=\"20\" fontSize=\"10\" \
         textColor=\"{BUTTON_COLOR}\" highlightTextColor=\"{TEXT_COLOR}\" toolTip=\"{}\" toolTipTagName=\"toolTipText\" \
         align=\"left\" class=\"BUTTON1\" up=\"{up}\" down=\"{down}\" href=\"{href}\">{}</BUTTON>\r\n",
        escape(tip),
        escape(label),
    )
}

/// Text on a page, `x`, `y`, `width` by `height`.
fn text_box(name: &str, (x, y, width, height): (u32, u32, u32, u32), text: &str) -> String {
    format!(
        "<TEXTAREA name=\"{name}\" x=\"{x}\" y=\"{y}\" width=\"{width}\" height=\"{height}\" fontSize=\"10\" \
         textColor=\"{TEXT_COLOR}\" lineSpacing=\"14\" readonly=\"true\" selectable=\"false\" blinkCursor=\"false\" \
         scrollBarWidth=\"0\" scrollBarHeight=\"0\" leftPadValue=\"0\" topPadValue=\"0\">{}</TEXTAREA>\r\n",
        escape(text)
    )
}

/// A plain page: the header, `content`, the footer.
fn page_svml(shared: &Shared, base: &str, page_id: &str, title: &str, content: &str) -> String {
    header_svml(shared, base, page_id, title) + content + &footer_svml(base)
}

/// A retail leaderboard-style grid: `columns` (label, width, align) over
/// `rows` of cells.
fn grid(columns: &[(&str, u32, &str)], rows: &[Vec<String>], tip: &str) -> String {
    let mut svml = format!(
        "<GRID name=\"grid1\" x=\"25\" y=\"115\" numCols=\"{n}\" numVisRows=\"10\" numTotalRows=\"{rows}\" \
         numVisCols=\"{n}\" numLockedCols=\"1\" colWidth=\"75\" rowHeight=\"19\" cellFontSize=\"9\" \
         scrollbarClass=\"myScrollbar\" verticalScrollbarWidth=\"10\" horizontalScrollbarHeight=\"10\" \
         textColor=\"{BUTTON_COLOR}\" highlightTextColor=\"{TEXT_COLOR}\" toolTipTagName=\"toolTipText\" \
         toolTip=\"{}\" GridIsModal=\"true\" borderWidth=\"1\" borderHeight=\"1\" borderLineColor=\"{BUTTON_COLOR}\" \
         borderFillColor=\"#00000000\" borderHighlightLineColor=\"{TITLE_COLOR}\" borderHighlightFillColor=\"#00000000\">\r\n\
         <COLUMNS height=\"20\" fontSize=\"9\" textColor=\"#ff708C70\" highlightTextColor=\"{TEXT_COLOR}\" \
         lineColor=\"{BUTTON_COLOR}\" highlightLineColor=\"{TEXT_COLOR}\" fillColor=\"#00000000\" \
         highlightFillColor=\"#00000000\">\r\n",
        escape(tip),
        n = columns.len(),
        rows = rows.len().max(1),
    );
    for (label, width, align) in columns {
        svml += &format!(
            "<COLUMN colWidth=\"{width}\" align=\"{align}\">{}</COLUMN>\r\n",
            escape(label)
        );
    }
    svml += "</COLUMNS>\r\n<ROWS>\r\n";
    for row in rows {
        svml += "<ROW>";
        for cell in row {
            svml += &format!("<CELL>{}</CELL>", escape(cell));
        }
        svml += "</ROW>\r\n";
    }
    svml += "</ROWS>\r\n</GRID>\r\n";
    svml
}

/// A grid page with a count line under the grid, or `empty` when there
/// are no rows.
fn grid_page(
    shared: &Shared,
    base: &str,
    (page_id, title): (&str, &str),
    columns: &[(&str, u32, &str)],
    rows: &[Vec<String>],
    (tip, noun, empty): (&str, &str, &str),
) -> String {
    let content = if rows.is_empty() {
        text_box("content", (25, 120, 590, 200), empty)
    } else {
        grid(columns, rows, tip)
            + &format!(
                "<TEXT name=\"text\" x=\"320\" y=\"336\" align=\"center\" fontSize=\"10\" \
                 textColor=\"{BUTTON_COLOR}\">{} {noun}</TEXT>\r\n",
                rows.len()
            )
    };
    page_svml(shared, base, page_id, title, &content)
}

/// The community home page, as the retail menus are laid out: the menu
/// down the left, the server's news on the right.
fn home(shared: &Shared, base: &str) -> String {
    let mut content = String::new();
    for (i, (name, label, tip, path)) in MENU.iter().enumerate() {
        let up = MENU[(i + MENU.len() - 1) % MENU.len()].0;
        let down = MENU[(i + 1) % MENU.len()].0;
        content +=
            &menu_button(name, 120 + 25 * i as u32, up, down, tip, &format!("{base}{path}"), label);
    }
    let news = shared.config.universe_news.trim();
    let news =
        if news.is_empty() { "Welcome to the Code Designer PS2 Multiplayer server." } else { news };
    content += "<TEXT name=\"newsTitle\" x=\"280\" y=\"120\" align=\"left\" fontSize=\"10\" \
                textColor=\"#ff708C70\">SERVER NEWS</TEXT>\r\n";
    content += &text_box("news", (280, 140, 335, 200), news);
    page_svml(shared, base, "pageID_Home", "MAIN MENU", &content)
}

/// Who is online and where: in a briefing room, or in a game.
fn players_online(shared: &Shared, base: &str) -> String {
    let rows: Vec<Vec<String>> = {
        let data = shared.store.lock();
        let mut rows: Vec<Vec<String>> = data
            .presence
            .iter()
            .filter_map(|(id, presence)| {
                let name = data.accounts.get(id)?.account_name.clone();
                let (status, place) = if presence.status == crate::medius::store::IN_GAME_WORLD {
                    (
                        "In game",
                        presence.game_name.split("$~").next().unwrap_or_default().to_owned(),
                    )
                } else if presence.lobby_name.is_empty() {
                    ("Online", String::new())
                } else {
                    ("In lobby", presence.lobby_name.clone())
                };
                Some(vec![name, status.to_owned(), place])
            })
            .collect();
        rows.sort();
        rows
    };
    grid_page(
        shared,
        base,
        ("pageID_PlayersOnline", "PLAYERS ONLINE"),
        &[("Player", 190, "left"), ("Status", 120, "center"), ("Where", 270, "left")],
        &rows,
        ("Players on this server now", "online", "Nobody else is online right now."),
    )
}

/// Every account on the server, with its clan.
fn players(shared: &Shared, base: &str) -> String {
    let rows: Vec<Vec<String>> = {
        let data = shared.store.lock();
        let mut accounts: Vec<_> = data.accounts.values().filter(|a| !a.is_banned).collect();
        accounts.sort_by_key(|a| a.account_name.to_ascii_lowercase());
        accounts
            .into_iter()
            .map(|a| {
                let clan =
                    data.clans.get(&a.clan_id).map(|c| c.clan_name.clone()).unwrap_or_default();
                let online = if data.presence.contains_key(&a.account_id) { "Online" } else { "" };
                vec![a.account_name.clone(), clan, online.to_owned()]
            })
            .collect()
    };
    grid_page(
        shared,
        base,
        ("pageID_Players", "PLAYER LIST"),
        &[("Player", 220, "left"), ("Clan", 240, "left"), ("", 120, "center")],
        &rows,
        ("Every player on this server", "players", "No players yet."),
    )
}

/// The players with the most game points, best first, with the totals of
/// the games they finished.
fn leaderboards(shared: &Shared, base: &str) -> String {
    let rows = leaderboard_rows(&shared.store.lock());
    grid_page(
        shared,
        base,
        ("pageID_Leaderboards", "LEADERBOARDS"),
        &[
            ("#", 35, "center"),
            ("Player", 140, "left"),
            ("Clan", 105, "left"),
            ("Points", 70, "center"),
            ("Games", 55, "center"),
            ("Wins", 50, "center"),
            ("Kills", 55, "center"),
            ("Deaths", 60, "center"),
        ],
        &rows,
        ("The players with the most points", "players", "No players yet."),
    )
}

/// The leaderboard's rows: rank, player, clan, game points, then games,
/// wins, kills and deaths from the results the player's games posted.
fn leaderboard_rows(data: &crate::medius::store::Data) -> Vec<Vec<String>> {
    let mut accounts: Vec<_> = data.accounts.values().filter(|a| !a.is_banned).collect();
    accounts.sort_by_key(|a| {
        (std::cmp::Reverse(game_points(&a.account_stats)), a.account_name.to_ascii_lowercase())
    });
    accounts
        .into_iter()
        .take(50)
        .enumerate()
        .map(|(i, a)| {
            let clan = data.clans.get(&a.clan_id).map(|c| c.clan_name.clone()).unwrap_or_default();
            let total = |k: &str| a.career.get(k).copied().unwrap_or(0).to_string();
            vec![
                (i + 1).to_string(),
                a.account_name.clone(),
                clan,
                game_points(&a.account_stats).to_string(),
                total("games"),
                total("wins"),
                total("kills"),
                total("deaths"),
            ]
        })
        .collect()
}

/// The clans: name, leader, size and their members' points.
fn clans(shared: &Shared, base: &str) -> String {
    let rows: Vec<Vec<String>> = {
        let data = shared.store.lock();
        let mut clans: Vec<_> = data.clans.values().filter(|c| c.status == 0).collect();
        clans.sort_by_key(|c| c.clan_name.to_ascii_lowercase());
        clans
            .into_iter()
            .map(|c| {
                let leader = data
                    .accounts
                    .get(&c.leader_account_id)
                    .map(|a| a.account_name.clone())
                    .unwrap_or_default();
                let points: i32 = c
                    .members
                    .iter()
                    .filter_map(|m| data.accounts.get(m))
                    .map(|a| game_points(&a.account_stats))
                    .sum();
                vec![c.clan_name.clone(), leader, c.members.len().to_string(), points.to_string()]
            })
            .collect()
    };
    grid_page(
        shared,
        base,
        ("pageID_Clans", "CLANS"),
        &[
            ("Clan", 200, "left"),
            ("Leader", 180, "left"),
            ("Members", 100, "center"),
            ("Points", 100, "center"),
        ],
        &rows,
        ("The clans on this server", "clans", "No clans yet: create one from the online lobby."),
    )
}

/// The patch page, after the retail one: what the update is, and DOWNLOAD
/// UPDATE NOW, the button the game's SOCOM plugin (type DOWNLOAD) acts on:
/// it downloads what SOCOMCA_PATCH names to the memory card while the
/// button's page shows the progress.
fn patch(shared: &Shared, base: &str) -> String {
    let mut svml = header_svml(shared, base, "pageID_Patch", "DOWNLOAD UPDATE");
    match patch_size(shared) {
        Some(size) => {
            let text = format!(
                "A new SOCOM: Combined Assault update is available ({PATCH_NAME}, {} KB). You must download the \
                 new update and save it to your Memory Card (8MB) (for PlayStation\u{ae}2) in order to play \
                 SOCOM: Combined Assault Online.",
                size.div_ceil(1024)
            );
            svml += &format!(
                "<TEXTAREA class=\"NoScroll\" name=\"download_patch_01\" x=\"29\" y=\"116\" width=\"595\" height=\"60\" \
                 fontSize=\"10\" textColor=\"{TEXT_COLOR}\" lineSpacing=\"14\" linesVisible=\"4\" visible=\"true\" \
                 readonly=\"true\" selectable=\"false\" blinkCursor=\"false\" scrollBarWidth=\"0\" scrollBarHeight=\"0\" \
                 defaultTextEntry=\"1\" defaultTextScroll=\"0\" leftPadValue=\"0\" topPadValue=\"0\">{}</TEXTAREA>\r\n\
                 {}\
                 <BUTTON name=\"download_patch\" x=\"200\" y=\"200\" width=\"250\" height=\"20\" align=\"center\" \
                 class=\"BUTTON3\" fontSize=\"10\" textColor=\"{BUTTON_COLOR}\" highlightTextColor=\"{TEXT_COLOR}\" \
                 href=\"{base}download/patchDownload_Submit.jsp\">DOWNLOAD UPDATE NOW</BUTTON>\r\n\
                 <SOCOM_PLUGIN name=\"socom\" type=\"DOWNLOAD\" />\r\n",
                escape(&text),
                patch_data(base),
            );
        }
        None => {
            svml += &text_box(
                "content",
                (29, 116, 590, 60),
                "This server has no update to offer: the game is up to date.",
            );
        }
    }
    svml += &format!(
        "<QUICKLINK name=\"squareButton\" button=\"SV_PAD_SQUARE\" href=\"{base}home.jsp\" />\r\n"
    );
    svml += &hints(&[(330, "\u{a6} DOWNLOAD"), (430, "\u{ac} BACK"), (530, "\u{b4} MAIN")]);
    svml += "</SVML>";
    svml
}

/// The page DOWNLOAD UPDATE NOW opens while the update downloads: the
/// retail one, whose `downloadProgress` text and `downloadProgressRect` the
/// game's download manager fills in.
fn patch_progress() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\r\n<SVML>\r\n\
         <TEXT name=\"title\" x=\"620\" y=\"40\" align=\"right\" fontSize=\"11\" textColor=\"{HEADER_COLOR}\">\
         SOCOM: Combined Assault Online Community</TEXT>\r\n\
         <TEXT name=\"pageTitle\" x=\"25\" y=\"70\" align=\"left\" fontSize=\"12\" textColor=\"{TITLE_COLOR}\" \
         class=\"TEXT1\">DOWNLOAD UPDATE</TEXT>\r\n\
         <TEXT name=\"toolTipText\" x=\"25\" y=\"95\" align=\"left\" fontSize=\"10\" textColor=\"{TEXT_COLOR}\"> </TEXT>\r\n\
         <TEXT name=\"downloadProgress\" x=\"320\" y=\"120\" align=\"center\" fontSize=\"12\" \
         textColor=\"{TEXT_COLOR}\">Downloading</TEXT>\r\n\
         <RECTANGLE name=\"downloadProgressRect\" x=\"225\" y=\"170\" width=\"200\" height=\"30\" lineThickness=\"2\" \
         lineColor=\"{BUTTON_COLOR}\" fillColor=\"{TEXT_COLOR}\" rectType=\"SV_RECT_TYPE_90_CORNERS\"/>\r\n\
         <QUICKLINK name=\"back\" button=\"SV_PAD_BACK\" href=\"\"/>\r\n\
         </SVML>"
    )
}

/// Server status: the universe and what is going on in it.
fn status(shared: &Shared, base: &str) -> String {
    let config = &shared.config;
    let (players, games, rooms, accounts, clans) = {
        let data = shared.store.lock();
        (
            data.presence.len(),
            data.games(APP_ID).count(),
            data.channels.len(),
            data.accounts.len(),
            data.clans.values().filter(|c| c.status == 0).count(),
        )
    };
    let text = format!(
        "{}\n{}\n\nPlayers online: {players}\nGames open: {games}\nBriefing rooms: {rooms}\n\
         Players: {accounts}\nClans: {clans}\n\nUpdate: {}\nServer: ps2-online {}",
        config.universe_name,
        config.universe_description,
        match patch_size(shared) {
            Some(size) => format!("{PATCH_NAME}, {} KB", size.div_ceil(1024)),
            None => "none".into(),
        },
        env!("CARGO_PKG_VERSION"),
    );
    page_svml(
        shared,
        base,
        "pageID_Status",
        "SERVER STATUS",
        &text_box("content", (25, 120, 590, 220), &text),
    )
}

/// Help: getting around and getting patched.
fn help(shared: &Shared, base: &str) -> String {
    let text = "X selects, Triangle goes back, Square returns to the main menu and Circle opens the lobby chat.\n\n\
                DOWNLOAD UPDATE installs the latest SOCOM: Combined Assault update on your memory card.\n\n\
                Briefing rooms, games and chat are in the online lobby; co-op rooms end in CO-OP.\n\n\
                This is a community-run server, powered by Code Designer.";
    page_svml(shared, base, "pageID_Help", "HELP", &text_box("content", (25, 120, 590, 220), text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_mac_hashes_the_client_mac_with_the_speaks_id() {
        let client = "0123456789abcdef0123456789abcdef";
        let mac = server_mac(client).unwrap();
        assert_eq!(mac.len(), 32);
        let expected = Md5::digest(format!("{client}{SPEAKS_ID}"));
        assert_eq!(mac, expected.iter().map(|b| format!("{b:02x}")).collect::<String>());
        assert_eq!(server_mac("short"), None);
    }

    #[test]
    fn dates_and_queries_read_as_the_game_shows_them() {
        assert_eq!(date(1_797_724_800_000), "12/20/2026");
        assert_eq!(date(0), "");
        let head = "GET /SOCOMCA_SVML/profile/Profile_GetPlayerProfile.jsp?PlayerID=4 HTTP/1.0\r\n";
        assert_eq!(query(head, "playerid"), "4");
        assert_eq!(query(head, "other"), "");
    }

    #[test]
    fn a_games_results_add_to_the_players_career_and_game_points() {
        let mut a = crate::medius::store::Account::default();
        a.account_stats[4..8].copy_from_slice(&1000i32.to_le_bytes());
        let lost = [
            ("SVOGameID", 1),
            ("gameMode", 8),
            ("kills", 2),
            ("deaths", 1),
            ("recWin", 0),
            ("recScore", -4),
        ];
        record_results(&mut a, &lost);
        assert_eq!(game_points(&a.account_stats), 996);
        let won = [("kills", 3), ("recWin", 1), ("recScore", 10)];
        record_results(&mut a, &won);
        assert_eq!(game_points(&a.account_stats), 1006);
        let career = |k: &str| a.career.get(k).copied().unwrap_or(0);
        assert_eq!((career("games"), career("wins")), (2, 1));
        assert_eq!((career("kills"), career("deaths")), (5, 1));
        assert_eq!(career("SVOGameID"), 0, "ids are not totals");
        record_results(&mut a, &[("recScore", -5000)]);
        assert_eq!(game_points(&a.account_stats), 0, "points stop at zero");
    }

    #[test]
    fn the_leaderboard_ranks_by_points_and_shows_the_results_totals() {
        let mut data = crate::medius::store::Data::default();
        for (name, points, kills) in [("low", 900, 7), ("high", 1200, 3)] {
            let a = data.create_account(name, String::new());
            a.account_stats[4..8].copy_from_slice(&i32::to_le_bytes(points));
            record_results(a, &[("kills", kills), ("deaths", 2), ("recWin", 1)]);
        }
        let rows = leaderboard_rows(&data);
        assert_eq!(rows[0], ["1", "high", "", "1200", "1", "1", "3", "2"]);
        assert_eq!(rows[1], ["2", "low", "", "900", "1", "1", "7", "2"]);
    }

    #[test]
    fn rank_levels_rise_with_game_points() {
        assert_eq!(rank_level(0), 0);
        assert_eq!(rank_level(1000), 0);
        assert_eq!(rank_level(1249), 0);
        assert_eq!(rank_level(1250), 1);
        assert_eq!(rank_level(1000 + 7 * 250), 7, "the first Lieutenant level");
        assert_eq!(rank_level(1_000_000), TOP_RANK_LEVEL);
    }

    #[test]
    fn the_session_comes_from_the_cookie() {
        let head = "POST /x HTTP/1.0\r\nCookie: other=1; SVOSESSION=abc123\r\n\r\n";
        assert_eq!(session(head).as_deref(), Some("abc123"));
        assert_eq!(session("POST /x HTTP/1.0\r\n\r\n"), None);
    }

    #[test]
    fn the_user_name_comes_from_the_form_or_the_text() {
        assert_eq!(user_name(b"userName=SPECTER&passWord=x"), "SPECTER");
        assert_eq!(user_name(b"\x01\x02SPECTER\0\0"), "SPECTER");
    }

    #[test]
    fn the_index_lists_the_uris_and_starts_the_browser() {
        let xml = index("http://10.0.0.2:80/SOCOMCA_SVML/", false);
        assert!(
            xml.contains("name=\"homeURI\" value=\"http://10.0.0.2:80/SOCOMCA_SVML/home.jsp\"")
        );
        assert!(xml.contains("name=\"loginEncryptedURI\""));
        assert!(xml.contains("name=\"mailURI\"") && xml.contains("name=\"messageBoardURI\""));
        assert!(xml.ends_with("<BROWSER_INIT name=\"init\" />\r\n</SVML>"));
        assert!(is_svo("/SOCOMCA_SVML/index.jsp") && is_svo("/") && !is_svo("/stats"));
        assert!(!xml.contains("SOCOMCA_PATCH"), "no patch, nothing to download");
        let with_patch = index("http://10.0.0.2:80/SOCOMCA_SVML/", true);
        assert!(with_patch.contains(
            "name=\"SOCOMCA_PATCH\" value=\"http://10.0.0.2:80/SOCOMCA_SVML/download/TRIDENT0.ZDB\""
        ));
    }
}
