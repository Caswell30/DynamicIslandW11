//! Persistent settings, stored as JSON in the app's config directory
//! (e.g. %APPDATA%\dev.caswell30.dynamicisland\config.json on Windows).

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub spotify_client_id: String,
    pub discord_client_id: String,
    pub discord_client_secret: String,
    /// Executable names to treat as games, e.g. "cs2.exe".
    pub games: Vec<String>,
    /// Saved window position in physical pixels (None = top centre).
    pub position: Option<(i32, i32)>,
    /// Gap between the top of the screen and the island, in logical px.
    pub top_offset: u32,
    /// When true the island can't be dragged.
    pub locked: bool,

    // ── Weather ──
    pub weather_enabled: bool,
    /// "c" or "f"
    pub weather_units: String,
    /// "auto" (Windows location, then IP) or "manual"
    pub location_mode: String,
    pub manual_location: Option<Place>,

    // ── Extras ──
    /// Show media from any app (browsers, Apple Music…) via Windows media controls.
    pub system_media: bool,
    pub battery_alerts: bool,
    /// Hold Discord notifications while a game is running.
    pub quiet_while_gaming: bool,
    pub timer_sound: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Place {
    pub name: String,
    pub lat: f64,
    pub lon: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            spotify_client_id: String::new(),
            discord_client_id: String::new(),
            discord_client_secret: String::new(),
            games: [
                "cs2.exe",
                "VALORANT-Win64-Shipping.exe",
                "FortniteClient-Win64-Shipping.exe",
                "RocketLeague.exe",
                "r5apex.exe",
                "League of Legends.exe",
                "Overwatch.exe",
                "GTA5.exe",
                "eldenring.exe",
                "Cyberpunk2077.exe",
                "bg3.exe",
                "helldivers2.exe",
                "Marvel-Win64-Shipping.exe",
                "Minecraft.Windows.exe",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            position: None,
            top_offset: 8,
            locked: false,
            weather_enabled: true,
            weather_units: "c".into(),
            location_mode: "auto".into(),
            manual_location: None,
            system_media: true,
            battery_alerts: true,
            quiet_while_gaming: true,
            timer_sound: true,
        }
    }
}

pub fn load_json<T: DeserializeOwned + Default>(path: &Path) -> T {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    // Write to a temp file then rename, so a crash never leaves half a file.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

pub struct Paths {
    pub config: PathBuf,
    pub spotify_tokens: PathBuf,
    pub discord_tokens: PathBuf,
}

impl Paths {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            config: dir.join("config.json"),
            spotify_tokens: dir.join("spotify_tokens.json"),
            discord_tokens: dir.join("discord_tokens.json"),
        }
    }
}
