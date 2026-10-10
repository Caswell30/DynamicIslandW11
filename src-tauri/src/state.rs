//! Shared application state. Wrapped in an `Arc` and handed to every
//! background task, so nothing here may hold a `std::sync::Mutex` guard
//! across an `.await` (that is what makes futures non-`Send`).

use crate::config::{self, Config, Paths};
use crate::discord::DiscordTokens;
use crate::spotify::SpotifyTokens;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tokio::sync::Notify;

/// The island's clickable area, in CSS pixels relative to the window.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct HitRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

pub struct AppState {
    pub paths: Paths,
    pub http: reqwest::Client,

    config: Mutex<Config>,
    config_dirty: AtomicBool,

    /// tokio Mutex because it's held while refreshing over HTTP.
    pub spotify_tokens: tokio::sync::Mutex<Option<SpotifyTokens>>,
    /// Wakes a pending Spotify login so a new one can take port 8888.
    pub spotify_cancel_auth: Notify,

    pub discord_tokens: Mutex<Option<DiscordTokens>>,
    /// Tells the Discord task to drop its connection and start over.
    pub discord_reconnect: Notify,

    pub hit_rect: Mutex<HitRect>,

    /// Wakes the weather task early (settings changed / refresh clicked).
    pub weather_refresh: Notify,
    /// Next weather run should look up the location again.
    pub weather_relocate: AtomicBool,

    /// Last values sent to the UI, so a freshly opened window can catch up.
    pub last_spotify_connected: AtomicBool,
    pub last_discord_status: Mutex<Value>,
    pub last_game: Mutex<Value>,
    pub last_weather: Mutex<Value>,
    pub last_power: Mutex<Value>,
}

impl AppState {
    pub fn new(paths: Paths) -> Self {
        let cfg: Config = config::load_json(&paths.config);
        let spotify: Option<SpotifyTokens> = config::load_json(&paths.spotify_tokens);
        let discord: Option<DiscordTokens> = config::load_json(&paths.discord_tokens);
        let http = reqwest::Client::builder()
            .user_agent("DynamicIslandW11/0.1")
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("failed to build HTTP client");

        Self {
            paths,
            http,
            config: Mutex::new(cfg),
            config_dirty: AtomicBool::new(false),
            spotify_tokens: tokio::sync::Mutex::new(spotify),
            spotify_cancel_auth: Notify::new(),
            discord_tokens: Mutex::new(discord),
            discord_reconnect: Notify::new(),
            hit_rect: Mutex::new(HitRect { x: 150.0, y: 8.0, w: 160.0, h: 36.0 }),
            weather_refresh: Notify::new(),
            weather_relocate: AtomicBool::new(false),
            last_spotify_connected: AtomicBool::new(false),
            last_discord_status: Mutex::new(serde_json::json!({ "state": "starting" })),
            last_game: Mutex::new(Value::Null),
            last_weather: Mutex::new(Value::Null),
            last_power: Mutex::new(Value::Null),
        }
    }

    /// A copy of the current config (cheap, and never holds the lock).
    pub fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    /// Change the config and write it to disk straight away.
    pub fn update_config(&self, f: impl FnOnce(&mut Config)) -> Result<Config, String> {
        let snapshot = {
            let mut cfg = self.config.lock().unwrap();
            f(&mut cfg);
            cfg.clone()
        };
        config::save_json(&self.paths.config, &snapshot)?;
        self.config_dirty.store(false, Ordering::Relaxed);
        Ok(snapshot)
    }

    /// Change the config in memory only; `flush_config` writes it later.
    /// Used for window moves, which fire dozens of times per drag.
    pub fn update_config_lazy(&self, f: impl FnOnce(&mut Config)) {
        f(&mut self.config.lock().unwrap());
        self.config_dirty.store(true, Ordering::Relaxed);
    }

    pub fn flush_config(&self) {
        if self.config_dirty.swap(false, Ordering::Relaxed) {
            let snapshot = self.config();
            if let Err(e) = config::save_json(&self.paths.config, &snapshot) {
                eprintln!("[config] save failed: {e}");
            }
        }
    }
}
