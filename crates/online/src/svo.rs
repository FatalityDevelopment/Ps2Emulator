//! SVO for SOCOM: Combined Assault: the online community's pages. The game
//! is an SVML browser (SVO client 2.11): it gets the SVO URL with the
//! universe (MUIS lobby ext 0x1E), reads the index there (`<DATA>` URIs and
//! `<BROWSER_INIT>`), logs in by posting to `loginEncryptedURI` (a
//! `<Login>` reply with ACCT_LOGIN_SUCCESS) and opens `homeURI`. Served by
//! the patch HTTP server under [`ROOT`].

use md5::{Digest, Md5};

use crate::Shared;

/// Where the pages are.
pub(crate) const ROOT: &str = "/SOCOMCA_SVML/";

/// The key the client and server MACs are made with: SOCOM CA carries it
/// too (EE 0x006B8800 area, `sp9ck0348sld` padded with zeros).
const SPEAKS_ID: &str = "sp9ck0348sld00000000000000000000";

/// A page to send.
pub(crate) struct Page {
    pub(crate) content_type: &'static str,
    pub(crate) body: String,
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

/// The page for `route`: the index, the login reply, or else the home page.
pub(crate) fn page(shared: &Shared, host: &str, route: &str, head: &str, body: &[u8]) -> Page {
    let mac = header(head, "X-SVOMac").and_then(|m| server_mac(&m));
    let name = route.rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
    let (content_type, body) = if route == "/" || name == "index.jsp" {
        ("text/svml", index(host, shared.config.patch_port))
    } else if name.contains("login") {
        ("text/svml", login(shared, body))
    } else {
        ("text/svml", home(shared))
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
fn index(host: &str, port: u16) -> String {
    let base = format!("http://{host}:{port}{ROOT}");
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

/// The community home page: the universe's name and news.
fn home(shared: &Shared) -> String {
    let config = &shared.config;
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<SVML>\r\n    \
         <PAGEID name=\"pageID_Home\"/>\r\n    \
         <TEXT name=\"title\" x=\"320\" y=\"30\" align=\"center\" class=\"TEXT1\">{}</TEXT>\r\n    \
         <RECTANGLE name=\"rect\" x=\"70\" y=\"70\" width=\"500\" height=\"225\" zValue=\"200000.0\" class=\"RECT1\"/>\r\n    \
         <TEXTAREA name=\"news\" x=\"90\" y=\"90\" width=\"460\" height=\"185\" class=\"TEXTAREA1\" readonly=\"true\">{}</TEXTAREA>\r\n\
         </SVML>",
        escape(&config.universe_name),
        escape(&config.universe_news),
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
        let xml = index("10.0.0.2", 80);
        assert!(
            xml.contains("name=\"homeURI\" value=\"http://10.0.0.2:80/SOCOMCA_SVML/home.jsp\"")
        );
        assert!(xml.contains("name=\"loginEncryptedURI\""));
        assert!(xml.contains("name=\"mailURI\"") && xml.contains("name=\"messageBoardURI\""));
        assert!(xml.ends_with("<BROWSER_INIT name=\"init\" />\r\n</SVML>"));
        assert!(is_svo("/SOCOMCA_SVML/index.jsp") && is_svo("/") && !is_svo("/stats"));
    }
}
