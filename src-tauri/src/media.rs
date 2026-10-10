//! "Now playing" from ANY app (Chrome/Edge/Firefox tabs, Apple Music,
//! Media Player, the Spotify desktop app…) via Windows'
//! GlobalSystemMediaTransportControls, the same source as the volume flyout.
//! Works without Spotify Premium and without any login.

use crate::state::AppState;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MediaInfo {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub app: String,
    pub art_url: Option<String>,
    pub is_playing: bool,
    pub progress_ms: u64,
    /// 0 when the app doesn't report a timeline (most browsers).
    pub duration_ms: u64,
}

#[cfg_attr(not(windows), allow(dead_code))]
/// "MSEdge" → "Edge", "SpotifyAB.SpotifyMusic_…!Spotify" → "Spotify", etc.
pub fn app_name(aumid: &str) -> String {
    let l = aumid.to_lowercase();
    let known = [
        ("spotify", "Spotify"),
        ("chrome", "Chrome"),
        ("msedge", "Edge"),
        ("firefox", "Firefox"),
        ("308046b0af4a39cb", "Firefox"),
        ("opera", "Opera"),
        ("brave", "Brave"),
        ("zunemusic", "Media Player"),
        ("applemusic", "Apple Music"),
        ("itunes", "iTunes"),
        ("vlc", "VLC"),
        ("tidal", "TIDAL"),
        ("deezer", "Deezer"),
        ("youtube", "YouTube Music"),
        ("discord", "Discord"),
    ];
    if let Some((_, n)) = known.iter().find(|(k, _)| l.contains(k)) {
        return n.to_string();
    }
    let s = aumid.rsplit('!').next().unwrap_or(aumid);
    let s = s.rsplit('\\').next().unwrap_or(s);
    s.trim_end_matches(".exe").to_string()
}

#[cfg(windows)]
mod imp {
    use super::{app_name, MediaInfo};
    use base64::Engine;
    use std::time::{SystemTime, UNIX_EPOCH};
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionMediaProperties as Props,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
    };
    use windows::Storage::Streams::DataReader;

    pub fn manager() -> Option<Manager> {
        Manager::RequestAsync().and_then(|op| op.get()).ok()
    }

    /// 100ns ticks since 1601 (Windows FILETIME), for comparing with LastUpdatedTime.
    fn now_filetime() -> i64 {
        let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        (d.as_nanos() / 100) as i64 + 116_444_736_000_000_000
    }

    fn thumbnail(props: &Props) -> Option<String> {
        let stream = props.Thumbnail().ok()?.OpenReadAsync().ok()?.get().ok()?;
        let size = stream.Size().ok()? as u32;
        if size == 0 || size > 4 * 1024 * 1024 {
            return None;
        }
        let input = stream.GetInputStreamAt(0).ok()?;
        let reader = DataReader::CreateDataReader(&input).ok()?;
        reader.LoadAsync(size).ok()?.get().ok()?;
        let mut buf = vec![0u8; size as usize];
        reader.ReadBytes(&mut buf).ok()?;
        let ct = stream.ContentType().map(|s| s.to_string()).unwrap_or_default();
        let ct = if ct.starts_with("image/") { ct } else { "image/png".into() };
        Some(format!("data:{ct};base64,{}", base64::engine::general_purpose::STANDARD.encode(buf)))
    }

    /// Returns the current session. `art` caches the last thumbnail so the
    /// (slow-ish) stream read only happens when the track changes.
    pub fn snapshot(mgr: &Manager, art: &mut (String, Option<String>)) -> Option<MediaInfo> {
        let session = mgr.GetCurrentSession().ok()?;
        let props = session.TryGetMediaPropertiesAsync().ok()?.get().ok()?;
        let title = props.Title().ok()?.to_string();
        if title.is_empty() {
            return None;
        }
        let artist = props.Artist().map(|s| s.to_string()).unwrap_or_default();
        let album = props.AlbumTitle().map(|s| s.to_string()).unwrap_or_default();
        let aumid = session.SourceAppUserModelId().map(|s| s.to_string()).unwrap_or_default();
        let is_playing = session
            .GetPlaybackInfo()
            .and_then(|i| i.PlaybackStatus())
            .map(|s| s == Status::Playing)
            .unwrap_or(false);

        let (mut progress_ms, mut duration_ms) = (0u64, 0u64);
        if let Ok(tl) = session.GetTimelineProperties() {
            let end = tl.EndTime().map(|t| t.Duration).unwrap_or(0);
            let start = tl.StartTime().map(|t| t.Duration).unwrap_or(0);
            let mut pos = tl.Position().map(|t| t.Duration).unwrap_or(0) - start;
            // Position is a snapshot from LastUpdatedTime; add time since then.
            if is_playing {
                if let Ok(updated) = tl.LastUpdatedTime() {
                    if updated.UniversalTime > 0 {
                        pos += (now_filetime() - updated.UniversalTime).max(0);
                    }
                }
            }
            if end > start {
                duration_ms = ((end - start) / 10_000) as u64;
                progress_ms = ((pos.max(0)) / 10_000) as u64;
                progress_ms = progress_ms.min(duration_ms);
            }
        }

        let id = format!("{aumid}|{title}|{artist}");
        if art.0 != id {
            *art = (id.clone(), thumbnail(&props));
        }

        Some(MediaInfo {
            id,
            title,
            artist,
            album,
            app: app_name(&aumid),
            art_url: art.1.clone(),
            is_playing,
            progress_ms,
            duration_ms,
        })
    }

    pub fn control(action: &str) -> Result<(), String> {
        let mgr = manager().ok_or("Windows media controls are unavailable")?;
        let s = mgr.GetCurrentSession().map_err(|_| "Nothing is playing".to_string())?;
        let op = match action {
            "play" => s.TryPlayAsync(),
            "pause" => s.TryPauseAsync(),
            "toggle" => s.TryTogglePlayPauseAsync(),
            "next" => s.TrySkipNextAsync(),
            "previous" => s.TrySkipPreviousAsync(),
            other => return Err(format!("Unknown action: {other}")),
        };
        match op.and_then(|o| o.get()) {
            Ok(true) => Ok(()),
            Ok(false) => Err("That app doesn't support this control".into()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Runs on its own OS thread because every WinRT call here blocks.
pub fn spawn_watcher(app: AppHandle, state: Arc<AppState>) {
    std::thread::spawn(move || {
        #[cfg(windows)]
        {
            let mut mgr = None;
            let mut art = (String::new(), None);
            let mut last: Option<MediaInfo> = None;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(1000));
                if !state.config().system_media {
                    if last.take().is_some() {
                        let _ = app.emit("system-media", Value::Null);
                    }
                    continue;
                }
                if mgr.is_none() {
                    mgr = imp::manager();
                }
                let info = mgr.as_ref().and_then(|m| imp::snapshot(m, &mut art));
                // Only emit on real changes (or a >3s seek), not every tick.
                let changed = match (&last, &info) {
                    (Some(a), Some(b)) => {
                        a.id != b.id
                            || a.is_playing != b.is_playing
                            || a.art_url != b.art_url
                            || a.duration_ms != b.duration_ms
                            || (b.progress_ms as i64 - a.progress_ms as i64 - 1000).abs() > 3000
                    }
                    (None, None) => false,
                    _ => true,
                };
                if changed {
                    let _ = app.emit("system-media", &info);
                }
                last = info;
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (&app, &state);
            let _ = app.emit("system-media", Value::Null);
        }
    });
}

pub fn control(action: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        imp::control(action)
    }
    #[cfg(not(windows))]
    {
        let _ = action;
        Err("System media controls are only available on Windows".into())
    }
}

#[cfg(test)]
mod tests {
    use super::app_name;

    #[test]
    fn names_apps() {
        assert_eq!(app_name("MSEdge"), "Edge");
        assert_eq!(app_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"), "Spotify");
        assert_eq!(app_name("308046B0AF4A39CB"), "Firefox");
        assert_eq!(app_name("C:\\Apps\\foobar2000.exe"), "foobar2000");
    }
}
