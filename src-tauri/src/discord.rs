//! Discord local RPC over IPC (named pipe on Windows, Unix socket elsewhere).
//!
//! The old version failed with a `Send` error because the IPC handle was
//! shared across an `.await` behind a non-`Send` lock. Here one tokio task
//! owns the pipe outright (`Box<dyn IpcStream>`, which is `Send`), reads and
//! writes it sequentially, and only talks to the rest of the app by emitting
//! Tauri events. No locks are held across awaits.
//!
//! Requirements (Discord restricts these RPC scopes):
//! * A Discord application with a client ID and client secret.
//! * Under OAuth2, add the redirect `http://127.0.0.1`.
//! * While the app is unverified, only you and accounts listed under
//!   "App Testers" can authorise it. That's fine for a personal overlay.

use crate::config;
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;
const OP_PING: u32 = 3;
const OP_PONG: u32 = 4;

const SCOPES: [&str; 3] = ["rpc", "rpc.voice.read", "rpc.notifications.read"];
const TOKEN_URL: &str = "https://discord.com/api/oauth2/token";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    expires_in: u64,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn set_status(app: &AppHandle, state: &AppState, status: Value) {
    *state.last_discord_status.lock().unwrap() = status.clone();
    let _ = app.emit("discord-status", status);
}

// ─────────────────────────── Transport ───────────────────────────

trait IpcStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> IpcStream for T {}

#[cfg(windows)]
async fn open_pipe() -> Option<Box<dyn IpcStream>> {
    use tokio::net::windows::named_pipe::ClientOptions;
    for i in 0..10 {
        let path = format!(r"\\.\pipe\discord-ipc-{i}");
        if let Ok(client) = ClientOptions::new().open(&path) {
            return Some(Box::new(client));
        }
    }
    None
}

#[cfg(unix)]
async fn open_pipe() -> Option<Box<dyn IpcStream>> {
    let mut dirs: Vec<String> = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .collect();
    dirs.push("/tmp".into());
    for dir in dirs {
        for i in 0..10 {
            let path = format!("{dir}/discord-ipc-{i}");
            if let Ok(s) = tokio::net::UnixStream::connect(&path).await {
                return Some(Box::new(s));
            }
        }
    }
    None
}

struct Ipc {
    stream: Box<dyn IpcStream>,
    /// Events that arrived while we were waiting for a command reply.
    pending: VecDeque<Value>,
}

impl Ipc {
    async fn send(&mut self, op: u32, payload: &Value) -> Result<(), String> {
        let data = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
        let mut buf = Vec::with_capacity(8 + data.len());
        buf.extend_from_slice(&op.to_le_bytes());
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(&data);
        self.stream.write_all(&buf).await.map_err(|e| format!("Discord pipe write: {e}"))?;
        self.stream.flush().await.map_err(|e| e.to_string())
    }

    async fn recv(&mut self) -> Result<(u32, Value), String> {
        let mut header = [0u8; 8];
        self.stream
            .read_exact(&mut header)
            .await
            .map_err(|_| "Discord closed the connection".to_string())?;
        let op = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        if len > 8 * 1024 * 1024 {
            return Err("Discord sent an oversized frame".into());
        }
        let mut body = vec![0u8; len];
        self.stream.read_exact(&mut body).await.map_err(|e| e.to_string())?;
        let value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        Ok((op, value))
    }

    /// Next JSON frame, answering pings along the way.
    async fn read_frame(&mut self) -> Result<Value, String> {
        loop {
            let (op, v) = self.recv().await?;
            match op {
                OP_FRAME => return Ok(v),
                OP_PING => self.send(OP_PONG, &v).await?,
                OP_CLOSE => {
                    return Err(format!(
                        "Discord closed the connection: {}",
                        v["message"].as_str().unwrap_or("unknown reason")
                    ))
                }
                _ => {}
            }
        }
    }

    /// Send a command and wait for the reply with the same nonce.
    async fn command(&mut self, cmd: &str, args: Value, evt: Option<&str>) -> Result<Value, String> {
        let nonce = uuid::Uuid::new_v4().to_string();
        let mut payload = json!({ "cmd": cmd, "args": args, "nonce": nonce });
        if let Some(evt) = evt {
            payload["evt"] = json!(evt);
        }
        self.send(OP_FRAME, &payload).await?;
        loop {
            let frame = self.read_frame().await?;
            if frame["nonce"].as_str() == Some(nonce.as_str()) {
                if frame["evt"] == "ERROR" {
                    return Err(frame["data"]["message"].as_str().unwrap_or("Discord error").to_string());
                }
                return Ok(frame["data"].clone());
            }
            self.pending.push_back(frame);
        }
    }

    async fn next_event(&mut self) -> Result<Value, String> {
        if let Some(f) = self.pending.pop_front() {
            return Ok(f);
        }
        self.read_frame().await
    }
}

// ─────────────────────────── OAuth ───────────────────────────

async fn token_request(state: &AppState, form: &[(&str, &str)]) -> Result<DiscordTokens, String> {
    let res = state.http.post(TOKEN_URL).form(form).send().await.map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("Discord token request failed: {}", res.text().await.unwrap_or_default()));
    }
    let tr: TokenResponse = res.json().await.map_err(|e| e.to_string())?;
    Ok(DiscordTokens {
        access_token: tr.access_token,
        refresh_token: tr.refresh_token,
        expires_at: now() + tr.expires_in,
    })
}

fn store_tokens(state: &AppState, tokens: Option<DiscordTokens>) {
    match &tokens {
        Some(_) => {
            let _ = config::save_json(&state.paths.discord_tokens, &tokens);
        }
        None => {
            let _ = std::fs::remove_file(&state.paths.discord_tokens);
        }
    }
    *state.discord_tokens.lock().unwrap() = tokens;
}

pub fn forget_tokens(state: &AppState) {
    store_tokens(state, None);
}

/// Saved token → refreshed token → fresh AUTHORIZE prompt inside Discord.
async fn get_access_token(
    app: &AppHandle,
    state: &AppState,
    ipc: &mut Ipc,
    client_id: &str,
    secret: &str,
) -> Result<String, String> {
    let saved = state.discord_tokens.lock().unwrap().clone();
    if let Some(t) = saved {
        if t.expires_at > now() + 300 {
            return Ok(t.access_token);
        }
        let refreshed = token_request(
            state,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &t.refresh_token),
                ("client_id", client_id),
                ("client_secret", secret),
            ],
        )
        .await;
        if let Ok(t) = refreshed {
            let token = t.access_token.clone();
            store_tokens(state, Some(t));
            return Ok(token);
        }
    }

    set_status(app, state, json!({ "state": "authorizing" }));
    let data = ipc
        .command("AUTHORIZE", json!({ "client_id": client_id, "scopes": SCOPES }), None)
        .await?;
    let code = data["code"].as_str().ok_or("Discord didn't return an authorisation code")?.to_string();

    // RPC codes normally exchange without a redirect URI; some app setups
    // insist on one, so fall back to the registered loopback redirect.
    let base = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("client_id", client_id),
        ("client_secret", secret),
    ];
    let tokens = match token_request(state, &base).await {
        Ok(t) => t,
        Err(_) => {
            let mut with_redirect = base.to_vec();
            with_redirect.push(("redirect_uri", "http://127.0.0.1"));
            token_request(state, &with_redirect).await?
        }
    };
    let token = tokens.access_token.clone();
    store_tokens(state, Some(tokens));
    Ok(token)
}

// ─────────────────────────── Voice ───────────────────────────

#[derive(Debug, Clone, Serialize)]
struct Member {
    id: String,
    name: String,
    avatar_url: Option<String>,
    muted: bool,
    speaking: bool,
}

#[derive(Default)]
struct Voice {
    channel_id: Option<String>,
    channel_name: String,
    members: BTreeMap<String, Member>,
    speaking: HashSet<String>,
}

impl Voice {
    fn upsert(&mut self, vs: &Value) {
        let user = &vs["user"];
        let Some(id) = user["id"].as_str() else { return };
        let name = vs["nick"]
            .as_str()
            .or_else(|| user["global_name"].as_str())
            .or_else(|| user["username"].as_str())
            .unwrap_or("Unknown")
            .to_string();
        let avatar_url = user["avatar"]
            .as_str()
            .map(|a| format!("https://cdn.discordapp.com/avatars/{id}/{a}.png?size=64"));
        let v = &vs["voice_state"];
        let muted = v["mute"].as_bool().unwrap_or(false)
            || v["self_mute"].as_bool().unwrap_or(false)
            || vs["mute"].as_bool().unwrap_or(false);
        self.members.insert(
            id.to_string(),
            Member { id: id.to_string(), name, avatar_url, muted, speaking: false },
        );
    }

    fn payload(&self) -> Value {
        if self.channel_id.is_none() {
            return Value::Null;
        }
        let members: Vec<Member> = self
            .members
            .values()
            .cloned()
            .map(|mut m| {
                m.speaking = self.speaking.contains(&m.id);
                m
            })
            .collect();
        json!({ "channel": self.channel_name, "members": members })
    }
}

const VOICE_EVENTS: [&str; 5] =
    ["SPEAKING_START", "SPEAKING_STOP", "VOICE_STATE_CREATE", "VOICE_STATE_UPDATE", "VOICE_STATE_DELETE"];

/// Switch voice subscriptions to `channel` (a GET_CHANNEL-style object, or null).
async fn set_channel(ipc: &mut Ipc, voice: &mut Voice, channel: &Value) -> Result<(), String> {
    if let Some(old) = voice.channel_id.take() {
        for evt in VOICE_EVENTS {
            let _ = ipc.command("UNSUBSCRIBE", json!({ "channel_id": old }), Some(evt)).await;
        }
    }
    *voice = Voice::default();

    let Some(id) = channel["id"].as_str() else { return Ok(()) };
    voice.channel_id = Some(id.to_string());
    voice.channel_name = channel["name"].as_str().unwrap_or("Voice").to_string();
    if let Some(states) = channel["voice_states"].as_array() {
        for vs in states {
            voice.upsert(vs);
        }
    }
    for evt in VOICE_EVENTS {
        ipc.command("SUBSCRIBE", json!({ "channel_id": id }), Some(evt)).await?;
    }
    Ok(())
}

// ─────────────────────────── Session ───────────────────────────

pub async fn run_loop(app: AppHandle, state: Arc<AppState>) {
    loop {
        let cfg = state.config();
        let id = cfg.discord_client_id.trim().to_string();
        let secret = cfg.discord_client_secret.trim().to_string();

        if id.is_empty() || secret.is_empty() {
            set_status(&app, &state, json!({ "state": "not_configured" }));
            state.discord_reconnect.notified().await;
            continue;
        }

        let result = tokio::select! {
            r = session(&app, &state, &id, &secret) => r,
            _ = state.discord_reconnect.notified() => Ok(()),
        };
        let _ = app.emit("discord-voice", Value::Null);
        match result {
            Ok(()) => continue, // asked to reconnect: go straight round
            Err(e) => {
                let s = if e.contains("isn't running") { "offline" } else { "error" };
                set_status(&app, &state, json!({ "state": s, "error": e }));
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(15)) => {}
            _ = state.discord_reconnect.notified() => {}
        }
    }
}

async fn session(app: &AppHandle, state: &AppState, client_id: &str, secret: &str) -> Result<(), String> {
    let stream = open_pipe().await.ok_or("Discord isn't running")?;
    let mut ipc = Ipc { stream, pending: VecDeque::new() };

    ipc.send(OP_HANDSHAKE, &json!({ "v": 1, "client_id": client_id })).await?;
    let ready = ipc.read_frame().await?;
    if ready["evt"] != "READY" {
        return Err(format!("Unexpected handshake reply: {ready}"));
    }

    let token = get_access_token(app, state, &mut ipc, client_id, secret).await?;
    let auth = match ipc.command("AUTHENTICATE", json!({ "access_token": token }), None).await {
        Ok(a) => a,
        Err(e) => {
            // Token was revoked; forget it so the next attempt re-authorises.
            forget_tokens(state);
            return Err(format!("Discord authentication failed: {e}"));
        }
    };
    let user = auth["user"]["global_name"]
        .as_str()
        .or_else(|| auth["user"]["username"].as_str())
        .unwrap_or("")
        .to_string();
    set_status(app, state, json!({ "state": "connected", "user": user }));

    ipc.command("SUBSCRIBE", json!({}), Some("NOTIFICATION_CREATE")).await?;
    ipc.command("SUBSCRIBE", json!({}), Some("VOICE_CHANNEL_SELECT")).await?;

    let mut voice = Voice::default();
    let current = ipc.command("GET_SELECTED_VOICE_CHANNEL", json!({}), None).await?;
    set_channel(&mut ipc, &mut voice, &current).await?;
    let _ = app.emit("discord-voice", voice.payload());

    loop {
        let frame = ipc.next_event().await?;
        let data = &frame["data"];
        match frame["evt"].as_str().unwrap_or("") {
            "NOTIFICATION_CREATE" => {
                let msg = &data["message"];
                let author = msg["author"]["global_name"]
                    .as_str()
                    .or_else(|| msg["author"]["username"].as_str());
                let _ = app.emit(
                    "discord-notification",
                    json!({
                        "title": data["title"].as_str().or(author).unwrap_or("Discord"),
                        "body": data["body"].as_str().or_else(|| msg["content"].as_str()).unwrap_or(""),
                        "icon": data["icon_url"],
                    }),
                );
            }
            "VOICE_CHANNEL_SELECT" => {
                let channel = match data["channel_id"].as_str() {
                    Some(id) => ipc.command("GET_CHANNEL", json!({ "channel_id": id }), None).await?,
                    None => Value::Null,
                };
                set_channel(&mut ipc, &mut voice, &channel).await?;
                let _ = app.emit("discord-voice", voice.payload());
            }
            "SPEAKING_START" | "SPEAKING_STOP" => {
                if let Some(uid) = data["user_id"].as_str() {
                    if frame["evt"] == "SPEAKING_START" {
                        voice.speaking.insert(uid.to_string());
                    } else {
                        voice.speaking.remove(uid);
                    }
                    let _ = app.emit("discord-voice", voice.payload());
                }
            }
            "VOICE_STATE_CREATE" | "VOICE_STATE_UPDATE" => {
                voice.upsert(data);
                let _ = app.emit("discord-voice", voice.payload());
            }
            "VOICE_STATE_DELETE" => {
                if let Some(uid) = data["user"]["id"].as_str() {
                    voice.members.remove(uid);
                    voice.speaking.remove(uid);
                    let _ = app.emit("discord-voice", voice.payload());
                }
            }
            _ => {}
        }
    }
}
