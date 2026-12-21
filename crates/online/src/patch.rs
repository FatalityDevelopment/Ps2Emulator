//! The patch HTTP server: unpatched consoles (SOCOM II r0001) download
//! `<url>APACHE00.ZDB` here, as from `updates.pdonline.scea.com`, and save
//! it to the memory card. `/stats` serves the activity as JSON.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use crate::{Activity, Shared, status::Probe, traffic::Tapped};

const NAME: &str = "Patch";
const PATCH_NAME: &str = "APACHE00.ZDB";
const TRANSFER_LIMIT: Duration = Duration::from_secs(120);
/// How long a connection may stay open without sending a request.
const IDLE_LIMIT: Duration = Duration::from_secs(4 * 60 * 60);
const MAX_HEAD: usize = 8192;

/// What `/stats` reports.
pub(crate) type Stats = Arc<dyn Fn() -> Activity + Send + Sync>;

pub(crate) async fn serve(
    listener: TcpListener,
    shared: Arc<Shared>,
    probe: Arc<Probe>,
    stats: Stats,
) {
    let path = shared.config.patch_path();
    match std::fs::metadata(&path) {
        Ok(meta) => {
            shared.log.info(NAME, format!("serving {} ({} bytes)", path.display(), meta.len()));
        }
        Err(_) => shared.log.warn(
            NAME,
            format!("no patch file at {}: unpatched consoles get a 404", path.display()),
        ),
    }
    let svo_patch = shared.config.svo_patch_path();
    match std::fs::metadata(&svo_patch) {
        Ok(meta) => shared
            .log
            .info(NAME, format!("SVO patch {} ({} bytes)", svo_patch.display(), meta.len())),
        Err(_) => shared.log.info(
            NAME,
            format!("no SVO patch at {}: the patch page offers none", svo_patch.display()),
        ),
    }
    loop {
        let Ok((socket, peer)) = listener.accept().await else { continue };
        let socket = shared.tapped(socket, peer);
        let (shared, probe, stats, path) =
            (Arc::clone(&shared), Arc::clone(&probe), Arc::clone(&stats), path.clone());
        tokio::spawn(async move {
            let _connection = probe.connected();
            // A console may connect and send its request much later: SOCOM:
            // Combined Assault's browser starts a page's background image
            // load and stops driving it, so that connection waits. Closing
            // it after TRANSFER_LIMIT was followed by the lobby going quiet
            // about a minute later, so the request head may take
            // IDLE_LIMIT; only the answer has TRANSFER_LIMIT. (The data
            // replies in `svo` no longer start such loads at login.)
            let mut socket = socket;
            let mut head = Vec::new();
            let complete = timeout(IDLE_LIMIT, read_head(&mut socket, &mut head)).await;
            if complete.is_err() || !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let how = if complete.is_err() { "idle too long" } else { "closed by the console" };
                shared.log.info(
                    NAME,
                    format!(
                        "{peer}: no request ({how}), {} bytes: {:?}",
                        head.len(),
                        String::from_utf8_lossy(&head)
                    ),
                );
                return;
            }
            let work = client(socket, head, &shared, &probe, &stats, path);
            if timeout(TRANSFER_LIMIT, work).await.is_err() {
                shared.log.warn(NAME, format!("{peer}: timed out"));
            }
        });
    }
}

async fn status(socket: &mut Tapped<TcpStream>, code: u16, reason: &str) {
    let body = format!("{code} {reason}");
    let message = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(message.as_bytes()).await;
}

fn stats_json(activity: &Activity, shared: &Shared) -> String {
    serde_json::json!({
        "universe": shared.config.universe_name,
        "description": shared.config.universe_description,
        "accounts": activity.accounts,
        "playersOnline": activity.players_online,
        "playersInGames": activity.players_in_games,
        "games": activity.games,
        "dnasLogins": activity.dnas_logins,
    })
    .to_string()
}

/// Reads until the end of the request head (or the connection ends).
async fn read_head(socket: &mut Tapped<TcpStream>, head: &mut Vec<u8>) {
    let mut buffer = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < MAX_HEAD {
        match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buffer[..n]),
        }
    }
}

async fn client(
    mut socket: Tapped<TcpStream>,
    head: Vec<u8>,
    shared: &Shared,
    probe: &Probe,
    stats: &Stats,
    path: PathBuf,
) {
    let peer = socket.get_ref().peer_addr().map_or_else(|_| "?".into(), |a| a.to_string());
    probe.received(head.len());
    let text = String::from_utf8_lossy(&head).into_owned();
    let request = text.lines().next().unwrap_or_default().to_owned();
    let mut parts = request.split(' ');
    let (method, target) =
        (parts.next().unwrap_or_default().to_ascii_uppercase(), parts.next().unwrap_or_default());
    let version = if parts.next() == Some("HTTP/1.0") { "HTTP/1.0" } else { "HTTP/1.1" };
    let route = target.split('?').next().unwrap_or_default();
    if target.is_empty() {
        return status(&mut socket, 400, "Bad Request").await;
    }
    probe.request();
    if route == "/stats" {
        let body = stats_json(&stats(), shared);
        let header = format!(
            "HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: *\r\nContent-Type: application/json; charset=utf-8\r\n\
             Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = socket.write_all(header.as_bytes()).await;
        if method == "GET" {
            let _ = socket.write_all(body.as_bytes()).await;
        }
        return;
    }
    if crate::svo::is_svo(route) {
        return svo(socket, shared, probe, &peer, &head, version).await;
    }
    shared.log.info(NAME, format!("{peer}: {request}"));
    let wanted = route.to_ascii_uppercase().ends_with(&format!("/{PATCH_NAME}"));
    if !matches!(method.as_str(), "GET" | "HEAD") || !wanted {
        return status(&mut socket, 404, "Not Found").await;
    }
    let Ok(data) = std::fs::read(&path) else {
        shared
            .log
            .warn(NAME, format!("{peer} asked for the patch, but {} is missing", path.display()));
        probe.error();
        return status(&mut socket, 404, "Not Found").await;
    };
    let header = format!(
        "{version} 200 OK\r\nServer: Apache\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\
         Content-Type: application/octet-stream\r\n\r\n",
        data.len()
    );
    let started = Instant::now();
    if socket.write_all(header.as_bytes()).await.is_err()
        || (method == "GET" && socket.write_all(&data).await.is_err())
    {
        shared.log.warn(NAME, format!("{peer}: the transfer failed"));
        probe.error();
        return;
    }
    probe.sent(header.len() + data.len());
    let _ = socket.shutdown().await;
    shared.log.info(
        NAME,
        format!(
            "{peer}: sent {PATCH_NAME} ({} bytes) in {:.1}s",
            data.len(),
            started.elapsed().as_secs_f64()
        ),
    );
}

/// An SVO page (SOCOM: Combined Assault's online community): reads the
/// posted body, if any, and answers with the page.
async fn svo(
    mut socket: Tapped<TcpStream>,
    shared: &Shared,
    probe: &Probe,
    peer: &str,
    head: &[u8],
    version: &str,
) {
    let end = head.windows(4).position(|w| w == b"\r\n\r\n").map_or(head.len(), |i| i + 4);
    let text = String::from_utf8_lossy(&head[..end]).into_owned();
    let length = text
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("Content-Length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0)
        .min(MAX_HEAD);
    let mut body = head[end..].to_vec();
    let mut buffer = [0u8; 1024];
    while body.len() < length {
        match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&buffer[..n]),
        }
    }
    probe.received(body.len());
    let route = text.split_whitespace().nth(1).unwrap_or_default();
    let route = route.split('?').next().unwrap_or_default();
    let host = shared.server_ip.to_string();
    let page = crate::svo::page(shared, &host, route, &text, &body);
    shared.log.info(
        "SVO",
        format!(
            "{peer}: {} | {} body bytes: {}",
            text.trim_end().replace("\r\n", " | "),
            body.len(),
            String::from_utf8_lossy(&body)
        ),
    );
    let mac = page.mac.map(|m| format!("X-SVOMac: {m}\r\n")).unwrap_or_default();
    let mac = match page.cookie {
        Some(cookie) => format!("{mac}Set-Cookie: {cookie}\r\n"),
        None => mac,
    };
    let header = format!(
        "{version} 200 OK\r\nServer: Apache\r\nContent-Type: {}{}\r\n{mac}Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        page.content_type,
        if page.content_type.starts_with("text/") { "; charset=UTF-8" } else { "" },
        page.body.len()
    );
    if socket.write_all(header.as_bytes()).await.is_err()
        || socket.write_all(&page.body).await.is_err()
    {
        probe.error();
        return;
    }
    probe.sent(header.len() + page.body.len());
    let _ = socket.shutdown().await;
}
