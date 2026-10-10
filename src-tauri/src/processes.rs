//! Running-process enumeration (Win32 ToolHelp snapshot) and the game
//! detection loop.

use crate::state::AppState;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};

#[cfg(windows)]
pub fn running_processes() -> Vec<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let mut out = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let name = &entry.szExeFile;
                let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
                out.push(String::from_utf16_lossy(&name[..len]));
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    out
}

/// Non-Windows fallback so the crate still builds and runs elsewhere.
#[cfg(not(windows))]
pub fn running_processes() -> Vec<String> {
    std::fs::read_dir("/proc")
        .map(|dir| {
            dir.flatten()
                .filter_map(|e| std::fs::read_to_string(e.path().join("comm")).ok())
                .map(|s| s.trim().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Sorted, de-duplicated list for the settings "pick a process" list.
pub fn unique_processes() -> Vec<String> {
    let mut list = running_processes();
    list.sort_by_key(|s| s.to_lowercase());
    list.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    list
}

/// "VALORANT-Win64-Shipping.exe" → "Valorant", etc.
fn pretty_name(exe: &str) -> String {
    let known = [
        ("cs2.exe", "Counter-Strike 2"),
        ("valorant-win64-shipping.exe", "Valorant"),
        ("fortniteclient-win64-shipping.exe", "Fortnite"),
        ("rocketleague.exe", "Rocket League"),
        ("r5apex.exe", "Apex Legends"),
        ("league of legends.exe", "League of Legends"),
        ("overwatch.exe", "Overwatch 2"),
        ("gta5.exe", "GTA V"),
        ("eldenring.exe", "Elden Ring"),
        ("cyberpunk2077.exe", "Cyberpunk 2077"),
        ("bg3.exe", "Baldur's Gate 3"),
        ("helldivers2.exe", "Helldivers 2"),
        ("marvel-win64-shipping.exe", "Marvel Rivals"),
        ("minecraft.windows.exe", "Minecraft"),
    ];
    let lower = exe.to_lowercase();
    if let Some((_, name)) = known.iter().find(|(k, _)| *k == lower) {
        return name.to_string();
    }
    exe.trim_end_matches(".exe")
        .trim_end_matches(".EXE")
        .replace("-Win64-Shipping", "")
        .replace(['_', '-'], " ")
}

pub async fn game_loop(app: AppHandle, state: Arc<AppState>) {
    let mut current: Option<String> = None;
    // CPU usage needs two samples, so keep one System around between ticks.
    let mut sys = sysinfo::System::new();
    loop {
        let games = state.config().games;
        let procs = tokio::task::spawn_blocking(running_processes).await.unwrap_or_default();
        let found = games
            .iter()
            .find(|g| procs.iter().any(|p| p.eq_ignore_ascii_case(g.trim())))
            .cloned();

        if found != current {
            current = found.clone();
            let payload: Value = match &found {
                Some(exe) => json!({ "exe": exe, "name": pretty_name(exe) }),
                None => Value::Null,
            };
            *state.last_game.lock().unwrap() = payload.clone();
            let _ = app.emit("game-status", payload);
            if current.is_none() {
                let _ = app.emit("system-stats", Value::Null);
            }
        }

        // Live CPU / RAM while a game is running.
        if current.is_some() {
            sys.refresh_cpu_usage();
            sys.refresh_memory();
            let total = sys.total_memory().max(1) as f64;
            let _ = app.emit(
                "system-stats",
                json!({
                    "cpu": sys.global_cpu_usage().round(),
                    "ram": (sys.used_memory() as f64 / total * 100.0).round(),
                }),
            );
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}
