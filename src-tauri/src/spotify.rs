//! Spotify: OAuth (Authorization Code + PKCE, so no client secret),
//! automatic token refresh, playback polling and playback control.
//!
//! Why the old callback never completed, and what this file does instead:
//! * Spotify no longer accepts `localhost` redirect URIs. It must be the
//!   loopback IP literal, so the redirect is `http://127.0.0.1:8888/callback`
//!   (register exactly that in the Spotify dashboard).
//! * The listener is bound *before* the browser opens, so the redirect can
//!   never arrive before the server exists.
//! * Browsers open speculative "preconnect" sockets and ask for
//!   `/favicon.ico`. Each connection is handled in its own task and only a
//!   real `/callback` request finishes the flow, so an empty socket can't
//!   swallow the code.
//! * The connect command awaits the whole flow and returns the result, and
//!   also emits `spotify-status`, so the UI is told either way.

use crate::config;
use crate::state::AppState;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::distributions::Alphanumeric;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tauri_plugin_opener::OpenerExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

pub const REDIRECT_URI: &str = "http://127.0.0.1:8888/callback";
const LISTEN_ADDR: &str = "127.0.0.1:8888";
const SCOPES: &str =
    "user-read-currently-playing user-read-playback-state user-modify-playback-state";
const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const API: &str = "https://api.spotify.com/v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpotifyTokens {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds.
    pub expires_at: u64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: Option<String>,
    pub is_playing: bool,
    pub progress_ms: u64,
    pub duration_ms: u64,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn random_string(len: usize) -> String {
    rand::thread_rng().sample_iter(&Alphanumeric).take(len).map(char::from).collect()
}

fn set_connected(app: &AppHandle, state: &AppState, connected: bool, error: Option<String>) {
    state.last_spotify_connected.store(connected, Ordering::Relaxed);
    let _ = app.emit("spotify-status", json!({ "connected": connected, "error": error }));
}

// ───────────────────────────── OAuth ─────────────────────────────

pub async fn authorize(app: &AppHandle, state: &Arc<AppState>) -> Result<(), String> {
    let client_id = state.config().spotify_client_id.trim().to_string();
    if client_id.is_empty() {
        return Err("Add your Spotify Client ID in Settings first.".into());
    }

    // If an earlier attempt is still waiting (e.g. the tab was closed),
    // cancel it so it lets go of port 8888.
    state.spotify_cancel_auth.notify_waiters();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let listener = TcpListener::bind(LISTEN_ADDR)
        .await
        .map_err(|e| format!("Couldn't listen on {LISTEN_ADDR} ({e}). Is another app using port 8888?"))?;

    let verifier = random_string(96);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let csrf = random_string(24);

    let url = format!(
        "https://accounts.spotify.com/authorize?response_type=code&client_id={}&scope={}&redirect_uri={}&state={}&code_challenge_method=S256&code_challenge={}",
        urlencoding::encode(&client_id),
        urlencoding::encode(SCOPES),
        urlencoding::encode(REDIRECT_URI),
        csrf,
        challenge,
    );
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| format!("Couldn't open the browser: {e}"))?;

    let result = tokio::select! {
        r = tokio::time::timeout(Duration::from_secs(300), wait_for_code(listener, csrf)) => {
            r.unwrap_or_else(|_| Err("Timed out waiting for Spotify login (5 minutes).".into()))
        }
        _ = state.spotify_cancel_auth.notified() => Err("Login cancelled.".into()),
    };
    // `listener` was moved into wait_for_code and is dropped here either way.

    let code = match result {
        Ok(c) => c,
        Err(e) => {
            set_connected(app, state, false, Some(e.clone()));
            return Err(e);
        }
    };

    let res = state
        .http
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", REDIRECT_URI),
            ("client_id", client_id.as_str()),
            ("code_verifier", verifier.as_str()),
        ])
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !res.status().is_success() {
        let body = res.text().await.unwrap_or_default();
        let msg = format!("Token exchange failed: {body}");
        set_connected(app, state, false, Some(msg.clone()));
        return Err(msg);
    }
    let tr: TokenResponse = res.json().await.map_err(|e| e.to_string())?;
    let tokens = SpotifyTokens {
        access_token: tr.access_token,
        refresh_token: tr.refresh_token.unwrap_or_default(),
        expires_at: now() + tr.expires_in,
    };
    config::save_json(&state.paths.spotify_tokens, &Some(tokens.clone()))?;
    *state.spotify_tokens.lock().await = Some(tokens);

    set_connected(app, state, true, None);
    Ok(())
}

/// Accept connections until one of them is the real `/callback` request.
async fn wait_for_code(listener: TcpListener, csrf: String) -> Result<String, String> {
    let (tx, mut rx) = mpsc::channel::<Result<String, String>>(4);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (sock, _) = accepted.map_err(|e| e.to_string())?;
                let tx = tx.clone();
                let csrf = csrf.clone();
                tokio::spawn(async move {
                    if let Some(result) = handle_connection(sock, &csrf).await {
                        let _ = tx.send(result).await;
                    }
                });
            }
            Some(result) = rx.recv() => return result,
        }
    }
}

/// Returns `None` for connections that aren't the OAuth callback
/// (preconnects, favicon requests and so on).
async fn handle_connection(mut sock: TcpStream, csrf: &str) -> Option<Result<String, String>> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let read = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16 * 1024 {
                return Some(());
            }
        }
    })
    .await;
    if !matches!(read, Ok(Some(()))) {
        return None;
    }

    let request = String::from_utf8_lossy(&buf);
    let target = request.lines().next()?.split_whitespace().nth(1)?.to_string();
    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));

    if path != "/callback" {
        respond(&mut sock, "404 Not Found", "Not found").await;
        return None;
    }

    let params: HashMap<String, String> = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), urlencoding::decode(v).map(|c| c.into_owned()).unwrap_or_default()))
        .collect();

    let result = if let Some(err) = params.get("error") {
        Err(format!("Spotify login was refused: {err}"))
    } else if params.get("state").map(String::as_str) != Some(csrf) {
        Err("Login state didn't match. Please try connecting again.".into())
    } else if let Some(code) = params.get("code") {
        Ok(code.clone())
    } else {
        Err("Spotify didn't send an authorization code.".into())
    };

    let page = match &result {
        Ok(_) => page_html("Connected to Spotify", "You can close this tab and go back to the island."),
        Err(e) => page_html("Spotify login failed", e),
    };
    respond(&mut sock, "200 OK", &page).await;
    Some(result)
}

async fn respond(sock: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.shutdown().await;
}

fn page_html(title: &str, msg: &str) -> String {
    let msg = msg.replace('<', "&lt;");
    format!(
        "<!doctype html><html><head><meta charset=utf-8><title>{title}</title></head>\
         <body style=\"background:#0b0b0c;color:#f5f5f7;font-family:Segoe UI,system-ui,sans-serif;\
         display:grid;place-items:center;height:100vh;margin:0\"><div style=\"text-align:center\">\
         <div style=\"width:120px;height:34px;border-radius:20px;background:#000;margin:0 auto 24px;\
         box-shadow:0 0 0 1px #2a2a2e\"></div><h2 style=\"margin:0 0 8px\">{title}</h2>\
         <p style=\"color:#a1a1a6;margin:0\">{msg}</p></div></body></html>"
    )
}

pub async fn disconnect(app: &AppHandle, state: &AppState) {
    state.spotify_cancel_auth.notify_waiters();
    *state.spotify_tokens.lock().await = None;
    let _ = std::fs::remove_file(&state.paths.spotify_tokens);
    set_connected(app, state, false, None);
    let _ = app.emit("spotify-track", Value::Null);
}

// ─────────────────────────── Tokens ────────────────────────────

#[derive(Debug)]
enum ApiError {
    NotConnected,
    RateLimited(u64),
    Other(String),
}

/// Returns a valid access token, refreshing it first if it expires within
/// a minute. This is what stops the connection dying after an hour.
async fn access_token(state: &AppState, force_refresh: bool) -> Result<String, ApiError> {
    let mut guard = state.spotify_tokens.lock().await;
    let tokens = guard.as_mut().ok_or(ApiError::NotConnected)?;
    if !force_refresh && tokens.expires_at > now() + 60 {
        return Ok(tokens.access_token.clone());
    }
    if tokens.refresh_token.is_empty() {
        return Err(ApiError::NotConnected);
    }

    let client_id = state.config().spotify_client_id.trim().to_string();
    let res = state
        .http
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", tokens.refresh_token.as_str()),
            ("client_id", client_id.as_str()),
        ])
        .send()
        .await
        .map_err(|e| ApiError::Other(e.to_string()))?;

    if res.status().as_u16() == 400 || res.status().as_u16() == 401 {
        // Refresh token revoked or the app's client ID changed.
        *guard = None;
        let _ = std::fs::remove_file(&state.paths.spotify_tokens);
        return Err(ApiError::NotConnected);
    }
    if !res.status().is_success() {
        return Err(ApiError::Other(format!("refresh failed: HTTP {}", res.status())));
    }
    let tr: TokenResponse = res.json().await.map_err(|e| ApiError::Other(e.to_string()))?;
    tokens.access_token = tr.access_token;
    if let Some(rt) = tr.refresh_token {
        // PKCE refresh tokens rotate, so always keep the newest one.
        tokens.refresh_token = rt;
    }
    tokens.expires_at = now() + tr.expires_in;
    let _ = config::save_json(&state.paths.spotify_tokens, &Some(tokens.clone()));
    Ok(tokens.access_token.clone())
}

/// Sends an authorised request, refreshing and retrying once on a 401.
async fn api(
    state: &AppState,
    method: reqwest::Method,
    path: &str,
) -> Result<reqwest::Response, ApiError> {
    for attempt in 0..2 {
        let token = access_token(state, attempt == 1).await?;
        let res = state
            .http
            .request(method.clone(), format!("{API}{path}"))
            .bearer_auth(token)
            // Spotify answers 411 to body-less PUT/POST without this.
            .header(reqwest::header::CONTENT_LENGTH, "0")
            .send()
            .await
            .map_err(|e| ApiError::Other(e.to_string()))?;

        match res.status().as_u16() {
            401 if attempt == 0 => continue,
            429 => {
                let wait = res
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(5);
                return Err(ApiError::RateLimited(wait));
            }
            _ => return Ok(res),
        }
    }
    Err(ApiError::NotConnected)
}

// ─────────────────────────── Playback ───────────────────────────

async fn currently_playing(state: &AppState) -> Result<Option<Track>, ApiError> {
    let res = api(state, reqwest::Method::GET, "/me/player/currently-playing?additional_types=episode").await?;
    if res.status().as_u16() == 204 {
        return Ok(None); // nothing playing
    }
    if !res.status().is_success() {
        return Err(ApiError::Other(format!("HTTP {}", res.status())));
    }
    let v: Value = res.json().await.map_err(|e| ApiError::Other(e.to_string()))?;
    Ok(parse_track(&v))
}

fn parse_track(v: &Value) -> Option<Track> {
    let item = v.get("item")?;
    if item.is_null() {
        return None; // adverts have no item
    }
    let is_episode = item["type"] == "episode";
    let (artist, album, images) = if is_episode {
        (
            item["show"]["publisher"].as_str().unwrap_or_default().to_string(),
            item["show"]["name"].as_str().unwrap_or_default().to_string(),
            &item["images"],
        )
    } else {
        let artists = item["artists"]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x["name"].as_str()).collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        (
            artists,
            item["album"]["name"].as_str().unwrap_or_default().to_string(),
            &item["album"]["images"],
        )
    };
    // Images are largest first; the middle one (~300px) is plenty.
    let art_url = images
        .as_array()
        .and_then(|imgs| imgs.get(1).or_else(|| imgs.first()))
        .and_then(|i| i["url"].as_str())
        .map(String::from);

    Some(Track {
        id: item["id"].as_str().unwrap_or_default().to_string(),
        title: item["name"].as_str().unwrap_or_default().to_string(),
        artist,
        album,
        art_url,
        is_playing: v["is_playing"].as_bool().unwrap_or(false),
        progress_ms: v["progress_ms"].as_u64().unwrap_or(0),
        duration_ms: item["duration_ms"].as_u64().unwrap_or(0),
    })
}

/// action: "play" | "pause" | "next" | "previous"
pub async fn control(state: &AppState, action: &str) -> Result<(), String> {
    let (method, path) = match action {
        "play" => (reqwest::Method::PUT, "/me/player/play"),
        "pause" => (reqwest::Method::PUT, "/me/player/pause"),
        "next" => (reqwest::Method::POST, "/me/player/next"),
        "previous" => (reqwest::Method::POST, "/me/player/previous"),
        other => return Err(format!("Unknown action: {other}")),
    };
    let res = api(state, method, path).await.map_err(|e| match e {
        ApiError::NotConnected => "Spotify isn't connected.".to_string(),
        ApiError::RateLimited(s) => format!("Rate limited by Spotify, try again in {s}s."),
        ApiError::Other(e) => e,
    })?;
    match res.status().as_u16() {
        200..=299 => Ok(()),
        403 => Err("Spotify Premium is needed to control playback.".into()),
        404 => Err("No active Spotify device. Start playing something in Spotify first.".into()),
        code => Err(format!("Spotify returned HTTP {code}")),
    }
}

/// Polls the current track every second and emits `spotify-track`.
pub async fn poll_loop(app: AppHandle, state: Arc<AppState>) {
    let mut was_connected = state.spotify_tokens.lock().await.is_some();
    set_connected(&app, &state, was_connected, None);

    loop {
        let delay = match currently_playing(&state).await {
            Ok(track) => {
                if !was_connected {
                    was_connected = true;
                    set_connected(&app, &state, true, None);
                }
                let _ = app.emit("spotify-track", &track);
                if track.as_ref().map(|t| t.is_playing).unwrap_or(false) { 1000 } else { 2500 }
            }
            Err(ApiError::NotConnected) => {
                if was_connected {
                    was_connected = false;
                    set_connected(&app, &state, false, None);
                    let _ = app.emit("spotify-track", Value::Null);
                }
                3000
            }
            Err(ApiError::RateLimited(secs)) => secs * 1000,
            Err(ApiError::Other(e)) => {
                eprintln!("[spotify] poll error: {e}");
                5000
            }
        };
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn get(path: &str) -> String {
        let mut s = TcpStream::connect("127.0.0.1:8899").await.unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    /// A browser preconnect (socket with no data) and a favicon request
    /// must not stop the real callback from completing.
    #[tokio::test]
    async fn callback_survives_preconnect_and_favicon() {
        let listener = TcpListener::bind("127.0.0.1:8899").await.unwrap();
        let waiter = tokio::spawn(wait_for_code(listener, "xyz".into()));

        let _idle = TcpStream::connect("127.0.0.1:8899").await.unwrap(); // preconnect
        assert!(get("/favicon.ico").await.starts_with("HTTP/1.1 404"));
        let page = get("/callback?code=abc%2D123&state=xyz").await;
        assert!(page.contains("Connected to Spotify"));

        assert_eq!(waiter.await.unwrap(), Ok("abc-123".to_string()));
    }

    #[tokio::test]
    async fn callback_rejects_wrong_state() {
        let listener = TcpListener::bind("127.0.0.1:8898").await.unwrap();
        let waiter = tokio::spawn(wait_for_code(listener, "good".into()));
        let mut s = TcpStream::connect("127.0.0.1:8898").await.unwrap();
        s.write_all(b"GET /callback?code=abc&state=evil HTTP/1.1\r\n\r\n").await.unwrap();
        assert!(waiter.await.unwrap().is_err());
    }

    #[test]
    fn parses_track_payload() {
        let v = json!({
            "is_playing": true, "progress_ms": 1000,
            "item": { "id": "1", "name": "Song", "type": "track", "duration_ms": 200000,
                      "artists": [{"name": "A"}, {"name": "B"}],
                      "album": { "name": "Alb", "images": [{"url": "big"}, {"url": "mid"}] } }
        });
        let t = parse_track(&v).unwrap();
        assert_eq!(t.artist, "A, B");
        assert_eq!(t.art_url.as_deref(), Some("mid"));
        assert!(parse_track(&json!({ "item": null })).is_none());
    }
}
