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
    loop {
        let Ok((socket, peer)) = listener.accept().await else { continue };
        let socket = shared.tapped(socket, peer);
        let (shared, probe, stats, path) =
            (Arc::clone(&shared), Arc::clone(&probe), Arc::clone(&stats), path.clone());
        tokio::spawn(async move {
            let _connection = probe.connected();
            if timeout(TRANSFER_LIMIT, client(socket, &shared, &probe, &stats, path)).await.is_err()
            {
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

async fn client(
    mut socket: Tapped<TcpStream>,
    shared: &Shared,
    probe: &Probe,
    stats: &Stats,
    path: PathBuf,
) {
    let peer = socket.get_ref().peer_addr().map_or_else(|_| "?".into(), |a| a.to_string());
    let mut head = Vec::new();
    let mut buffer = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < MAX_HEAD {
        match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buffer[..n]),
        }
    }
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
