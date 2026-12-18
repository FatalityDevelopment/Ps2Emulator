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
}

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
    let (content_type, body) = match name.as_str() {
        _ if route == "/" || name == "index.jsp" => {
            svml(index(&base, patch_size(shared).is_some()))
        }
        _ if name.contains("login") => svml(login(shared, body)),
        "codedesigner-logo.tm2" => ("image/tm2", LOGO_TM2.to_vec()),
        "codedesigner-logo.gif" => ("image/gif", LOGO_GIF.to_vec()),
        n if n.eq_ignore_ascii_case(PATCH_NAME) => {
            match std::fs::read(shared.config.svo_patch_path()) {
                Ok(data) => ("application/octet-stream", data),
                Err(_) => svml(home(shared, &base)),
            }
        }
        "patchdownload.jsp" => svml(patch(shared, &base)),
        "patchdownload_submit.jsp" => svml(patch_progress()),
        "status.jsp" => svml(status(shared, &base)),
        "help.jsp" => svml(help(shared, &base)),
        _ => svml(home(shared, &base)),
    };
    Page { content_type, body, mac }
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
fn login(shared: &Shared, body: &[u8]) -> String {
    let name = user_name(body);
    let account_id = shared.store.lock().account_by_name(&name).map_or(1, |a| a.account_id);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<SVML>\r\n    <Login>\r\n        <status>\r\n            \
         <message>ACCT_LOGIN_SUCCESS</message>\r\n        </status>\r\n        <userName>{}</userName>\r\n        \
         <maxLength>{}</maxLength>\r\n        <accountID>{account_id}</accountID>\r\n    </Login>\r\n</SVML>",
        escape(&name),
        name.len(),
    )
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

/// The community menu: (button name, label, page).
const MENU: [(&str, &str, &str); 4] = [
    ("menuHome", "HOME", "home.jsp"),
    ("menuPatch", "DOWNLOAD UPDATE", "download/patchDownload.jsp"),
    ("menuStatus", "SERVER STATUS", "status.jsp"),
    ("menuHelp", "HELP", "help.jsp"),
];

/// The header every retail page has: the community's name at the top right
/// and the page title under it on the left; here also the Code Designer
/// logo and the server's name at the top left.
fn header_svml(shared: &Shared, base: &str, page_id: &str, title: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\r\n<SVML>\r\n\
         <PAGEID name=\"{page_id}\"/>\r\n\
         <IMAGE name=\"logo\" id=\"1\" x=\"20\" y=\"4\" width=\"64\" height=\"64\" download=\"pre\" \
         src=\"{base}images/codedesigner-logo.tm2\"/>\r\n\
         <TEXT name=\"server\" x=\"92\" y=\"22\" align=\"left\" fontSize=\"12\" textColor=\"{TITLE_COLOR}\" \
         class=\"TEXT1\">{}</TEXT>\r\n\
         <TEXT name=\"title\" x=\"620\" y=\"40\" align=\"right\" fontSize=\"11\" textColor=\"{HEADER_COLOR}\">\
         SOCOM: Combined Assault Online Community</TEXT>\r\n\
         <TEXT name=\"pageTitle\" x=\"25\" y=\"78\" align=\"left\" fontSize=\"12\" textColor=\"{TITLE_COLOR}\" \
         class=\"TEXT1\">{}</TEXT>\r\n",
        escape(&shared.config.universe_name.to_uppercase()),
        escape(title),
    )
}

/// Button hints along the bottom, as the retail pages show them: `¦` is
/// the X button's glyph in the game's font, `¬` Triangle's.
fn hints(hints: &[(u32, &str)]) -> String {
    hints
        .iter()
        .map(|(x, text)| {
            format!(
                "<TEXT name=\"hint\" x=\"{x}\" y=\"420\" align=\"left\" fontSize=\"12\" \
                 textColor=\"{TITLE_COLOR}\" class=\"TEXT1\">{}</TEXT>\r\n",
                escape(text)
            )
        })
        .collect()
}

/// A community page: the header, the menu down the left, `content` in the
/// framed panel on the right, who is online, and the button hints. Triangle
/// goes back to the home page (or, from home, leaves the community).
fn frame(shared: &Shared, base: &str, page_id: &str, title: &str, content: &str) -> String {
    let mut svml = header_svml(shared, base, page_id, title);
    for (i, (name, label, path)) in MENU.iter().enumerate() {
        let up = MENU[(i + MENU.len() - 1) % MENU.len()].0;
        let down = MENU[(i + 1) % MENU.len()].0;
        let selectable = if i == 0 { "default" } else { "true" };
        svml += &format!(
            "<BUTTON name=\"{name}\" x=\"25\" y=\"{}\" width=\"160\" height=\"20\" align=\"center\" \
             class=\"BUTTON3\" fontSize=\"10\" textColor=\"{BUTTON_COLOR}\" highlightTextColor=\"{TEXT_COLOR}\" \
             selectable=\"{selectable}\" up=\"{up}\" down=\"{down}\" right=\"content\" \
             href=\"{base}{path}\">{label}</BUTTON>\r\n",
            112 + 30 * i,
        );
    }
    let (players, games) = {
        let data = shared.store.lock();
        (data.presence.len(), data.games(APP_ID).count())
    };
    let back = if page_id == "pageID_Home" { String::new() } else { format!("{base}home.jsp") };
    svml += &format!(
        "<RECTANGLE name=\"panel\" x=\"200\" y=\"104\" width=\"420\" height=\"290\" lineThickness=\"2\" \
         lineColor=\"{BUTTON_COLOR}\" fillColor=\"#40000000\" rectType=\"SV_RECT_TYPE_90_CORNERS\"/>\r\n\
         {content}\
         <TEXT name=\"online\" x=\"25\" y=\"380\" align=\"left\" fontSize=\"10\" textColor=\"{TEXT_COLOR}\">\
         {players} online, {games} games</TEXT>\r\n\
         <QUICKLINK name=\"back\" button=\"SV_PAD_BACK\" href=\"{back}\"/>\r\n"
    );
    svml += &hints(&[(330, "\u{a6} SELECT"), (500, "\u{ac} BACK")]);
    svml += "</SVML>";
    svml
}

/// The text in the panel, named `name`; `nav` is its pad navigation.
fn text_panel(name: &str, text: &str, height: u32, nav: &str) -> String {
    format!(
        "<TEXTAREA name=\"{name}\" x=\"212\" y=\"116\" width=\"396\" height=\"{height}\" fontSize=\"10\" \
         textColor=\"{TEXT_COLOR}\" lineSpacing=\"14\" readonly=\"true\" selectable=\"true\" blinkCursor=\"false\" \
         leftPadValue=\"0\" topPadValue=\"0\" {nav}>{}</TEXTAREA>\r\n",
        escape(text)
    )
}

/// The community home page: the universe's news.
fn home(shared: &Shared, base: &str) -> String {
    let news = shared.config.universe_news.trim();
    let news =
        if news.is_empty() { "Welcome to the Code Designer PS2 Multiplayer server." } else { news };
    frame(
        shared,
        base,
        "pageID_Home",
        "SERVER NEWS",
        &text_panel("content", news, 266, "left=\"menuHome\""),
    )
}

/// The patch page, after the retail one: what the update is, and DOWNLOAD
/// UPDATE NOW, the button the game's SOCOM plugin (type DOWNLOAD) acts on:
/// it downloads what SOCOMCA_PATCH names to the memory card while the
/// button's page shows the progress.
fn patch(shared: &Shared, base: &str) -> String {
    let content = match patch_size(shared) {
        Some(size) => {
            let text = format!(
                "A SOCOM: Combined Assault update is available ({PATCH_NAME}, {} KB). Download it and save \
                 it to your Memory Card (8MB) (for PlayStation\u{ae}2) in slot 1; the game restarts \
                 once it is saved and loads the update every time it starts.",
                size.div_ceil(1024)
            );
            format!(
                "{}{}\
                 <BUTTON name=\"download_patch\" x=\"285\" y=\"300\" width=\"250\" height=\"20\" align=\"center\" \
                 class=\"BUTTON3\" fontSize=\"10\" textColor=\"{BUTTON_COLOR}\" highlightTextColor=\"{TEXT_COLOR}\" \
                 selectable=\"true\" up=\"chatOutput\" left=\"menuPatch\" \
                 href=\"{base}download/patchDownload_Submit.jsp\">DOWNLOAD UPDATE NOW</BUTTON>\r\n\
                 <SOCOM_PLUGIN name=\"socom\" type=\"DOWNLOAD\" />\r\n",
                patch_data(base),
                text_panel("chatOutput", &text, 160, "left=\"menuPatch\" down=\"download_patch\""),
            )
        }
        None => text_panel(
            "content",
            "This server has no update to offer: the game is up to date.",
            266,
            "left=\"menuPatch\"",
        ),
    };
    frame(shared, base, "pageID_Patch", "DOWNLOAD UPDATE", &content)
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
    let (players, games, rooms) = {
        let data = shared.store.lock();
        (data.presence.len(), data.games(APP_ID).count(), data.channels.len())
    };
    let text = format!(
        "Universe: {}\n{}\n\nPlayers online: {players}\nGames open: {games}\nBriefing rooms: {rooms}\n\n\
         Update: {}\nServer: ps2-online {}",
        config.universe_name,
        config.universe_description,
        match patch_size(shared) {
            Some(size) => format!("{PATCH_NAME}, {} KB", size.div_ceil(1024)),
            None => "none".into(),
        },
        env!("CARGO_PKG_VERSION"),
    );
    frame(
        shared,
        base,
        "pageID_Status",
        "SERVER STATUS",
        &text_panel("content", &text, 266, "left=\"menuStatus\""),
    )
}

/// Help: getting around and getting patched.
fn help(shared: &Shared, base: &str) -> String {
    let text = "Use the menu on the left to move around the community: X opens a page, Triangle goes back.\n\n\
                DOWNLOAD UPDATE installs the latest SOCOM: Combined Assault update on your memory card.\n\n\
                Briefing rooms, games and chat are in the online lobby; co-op rooms end in CO-OP.\n\n\
                This is a community-run server, powered by Code Designer.";
    frame(
        shared,
        base,
        "pageID_Help",
        "HELP",
        &text_panel("content", text, 266, "left=\"menuHelp\""),
    )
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
