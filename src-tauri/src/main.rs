// Hide the console window in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod discord;
mod media;
mod power;
mod processes;
mod spotify;
mod state;
mod weather;

use serde_json::{json, Value};
use state::{AppState, HitRect};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tauri::menu::MenuBuilder;
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, State, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use tauri_plugin_opener::OpenerExt;

type AppStateRef<'a> = State<'a, Arc<AppState>>;

// ───────────────────────── Window helpers ─────────────────────────

fn island(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window("main")
}

fn toggle_island(app: &AppHandle) {
    if let Some(w) = island(app) {
        if w.is_visible().unwrap_or(false) {
            let _ = w.hide();
        } else {
            let _ = w.show();
            let _ = w.set_always_on_top(true);
        }
    }
}

/// Centre the island horizontally on its monitor, `offset` logical px from the top.
fn centre_top(win: &WebviewWindow, offset: u32) {
    let monitor = win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| win.primary_monitor().ok().flatten());
    let (Some(m), Ok(size)) = (monitor, win.outer_size()) else { return };
    let x = m.position().x + (m.size().width as i32 - size.width as i32) / 2;
    let y = m.position().y + (offset as f64 * m.scale_factor()) as i32;
    let _ = win.set_position(PhysicalPosition::new(x, y));
}

/// Restore the saved position if it's still on a connected monitor
/// (e.g. not on a laptop's unplugged second screen), else centre it.
fn place_island(win: &WebviewWindow, state: &AppState) {
    let cfg = state.config();
    if let Some((x, y)) = cfg.position {
        let on_screen = win.available_monitors().unwrap_or_default().iter().any(|m| {
            let (p, s) = (m.position(), m.size());
            x >= p.x - 100 && x < p.x + s.width as i32 && y >= p.y - 100 && y < p.y + s.height as i32
        });
        if on_screen {
            let _ = win.set_position(PhysicalPosition::new(x, y));
            return;
        }
    }
    centre_top(win, cfg.top_offset);
}

fn open_settings_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let built = WebviewWindowBuilder::new(app, "settings", WebviewUrl::App("settings.html".into()))
        .title("Dynamic Island · Settings")
        .inner_size(580.0, 640.0)
        .min_inner_size(480.0, 520.0)
        .center()
        .build();
    if let Err(e) = built {
        eprintln!("[settings] couldn't open window: {e}");
    }
}

// ───────────────────────── Click-through ─────────────────────────
//
// The window is bigger than the island so it has room to expand. Without
// this, the transparent area around the island would swallow clicks meant
// for whatever is underneath. We poll the cursor and only make the window
// clickable while the cursor is over the island's current rectangle.

async fn hit_test_loop(app: AppHandle, state: Arc<AppState>) {
    let mut ignoring: Option<bool> = None;
    let mut hovering = false;
    loop {
        tokio::time::sleep(Duration::from_millis(33)).await;
        let Some(win) = island(&app) else { continue };
        if !win.is_visible().unwrap_or(false) {
            continue;
        }
        let (Ok(cursor), Ok(pos), Ok(scale)) = (win.cursor_position(), win.outer_position(), win.scale_factor())
        else {
            continue;
        };
        let r = *state.hit_rect.lock().unwrap();
        let x = (cursor.x - pos.x as f64) / scale;
        let y = (cursor.y - pos.y as f64) / scale;
        let inside = x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h;

        if ignoring != Some(!inside) {
            let _ = win.set_ignore_cursor_events(!inside);
            ignoring = Some(!inside);
        }
        if inside != hovering {
            hovering = inside;
            let _ = win.emit("island-hover", inside);
        }
    }
}

// ───────────────────────── Commands ─────────────────────────

#[tauri::command]
fn get_config(state: AppStateRef) -> config::Config {
    state.config()
}

/// The settings window sends the whole config back. Window position and
/// top offset are owned by the island, so those are kept from the current one.
#[tauri::command]
async fn save_config(app: AppHandle, state: AppStateRef<'_>, input: config::Config) -> Result<config::Config, String> {
    let before = state.config();
    let after = state.update_config(|c| {
        let (position, top_offset) = (c.position, c.top_offset);
        *c = input;
        c.position = position;
        c.top_offset = top_offset;
        c.spotify_client_id = c.spotify_client_id.trim().to_string();
        c.discord_client_id = c.discord_client_id.trim().to_string();
        c.discord_client_secret = c.discord_client_secret.trim().to_string();
        c.games = c.games.iter().map(|g| g.trim().to_string()).filter(|g| !g.is_empty()).collect();
        if c.weather_units != "f" {
            c.weather_units = "c".into();
        }
    })?;

    if before.spotify_client_id != after.spotify_client_id && !before.spotify_client_id.is_empty() {
        // Tokens belong to the old app; they won't refresh with a new ID.
        spotify::disconnect(&app, &state).await;
    }
    if before.discord_client_id != after.discord_client_id
        || before.discord_client_secret != after.discord_client_secret
    {
        if before.discord_client_id != after.discord_client_id {
            discord::forget_tokens(&state);
        }
        state.discord_reconnect.notify_one();
    }
    if before.weather_enabled != after.weather_enabled
        || before.weather_units != after.weather_units
        || before.location_mode != after.location_mode
        || before.manual_location != after.manual_location
    {
        state.weather_refresh.notify_one();
    }
    let _ = app.emit("config-updated", &after);
    Ok(after)
}

#[tauri::command]
fn get_status(state: AppStateRef) -> Value {
    json!({
        "spotify_connected": state.last_spotify_connected.load(Ordering::Relaxed),
        "discord": state.last_discord_status.lock().unwrap().clone(),
        "game": state.last_game.lock().unwrap().clone(),
        "weather": state.last_weather.lock().unwrap().clone(),
        "power": state.last_power.lock().unwrap().clone(),
        "redirect_uri": spotify::REDIRECT_URI,
    })
}

#[tauri::command]
async fn spotify_connect(app: AppHandle, state: AppStateRef<'_>) -> Result<(), String> {
    let state = state.inner().clone();
    spotify::authorize(&app, &state).await
}

#[tauri::command]
async fn spotify_disconnect(app: AppHandle, state: AppStateRef<'_>) -> Result<(), String> {
    spotify::disconnect(&app, &state).await;
    Ok(())
}

#[tauri::command]
async fn spotify_control(state: AppStateRef<'_>, action: String) -> Result<(), String> {
    spotify::control(&state, &action).await
}

/// Controls whatever app Windows considers "now playing".
#[tauri::command]
async fn media_control(action: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || media::control(&action))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn weather_refresh(state: AppStateRef, relocate: bool) {
    if relocate {
        state.weather_relocate.store(true, Ordering::Relaxed);
    }
    state.weather_refresh.notify_one();
}

#[tauri::command]
async fn search_places(state: AppStateRef<'_>, query: String) -> Result<Vec<config::Place>, String> {
    if query.trim().len() < 2 {
        return Ok(vec![]);
    }
    weather::search_places(&state.http, &query).await
}

/// Opens Settings › Privacy & security › Location.
#[tauri::command]
fn open_location_settings(app: AppHandle) -> Result<(), String> {
    app.opener()
        .open_url("ms-settings:privacy-location", None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn discord_reconnect(state: AppStateRef, forget: bool) {
    if forget {
        discord::forget_tokens(&state);
    }
    state.discord_reconnect.notify_one();
}

#[tauri::command]
async fn list_processes() -> Vec<String> {
    tokio::task::spawn_blocking(processes::unique_processes).await.unwrap_or_default()
}

#[tauri::command]
fn set_hit_rect(state: AppStateRef, rect: HitRect) {
    *state.hit_rect.lock().unwrap() = rect;
}

// Async so building the window can't deadlock the main thread on Windows.
#[tauri::command]
async fn open_settings(app: AppHandle) {
    open_settings_window(&app);
}

#[tauri::command]
fn centre_island(app: AppHandle, state: AppStateRef) {
    if let Some(w) = island(&app) {
        centre_top(&w, state.config().top_offset);
    }
}

#[tauri::command]
fn set_top_offset(app: AppHandle, state: AppStateRef, offset: u32) -> Result<(), String> {
    let offset = offset.min(200);
    state.update_config(|c| c.top_offset = offset)?;
    if let Some(w) = island(&app) {
        let monitor = w.current_monitor().ok().flatten();
        if let (Some(m), Ok(pos)) = (monitor, w.outer_position()) {
            let y = m.position().y + (offset as f64 * m.scale_factor()) as i32;
            let _ = w.set_position(PhysicalPosition::new(pos.x, y));
        }
    }
    Ok(())
}

#[tauri::command]
fn hide_island(app: AppHandle) {
    if let Some(w) = island(&app) {
        let _ = w.hide();
    }
}

// ───────────────────────── App ─────────────────────────

fn main() {
    let toggle_shortcut = Shortcut::new(Some(Modifiers::ALT), Code::Backquote);

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, shortcut, event| {
                    if shortcut == &toggle_shortcut && event.state() == ShortcutState::Pressed {
                        toggle_island(app);
                    }
                })
                .build(),
        )
        .setup(move |app| {
            let handle = app.handle().clone();

            // State
            let dir = app.path().app_config_dir()?;
            let state = Arc::new(AppState::new(config::Paths::new(dir)));
            app.manage(state.clone());

            // Island window: position, then show (it starts hidden to avoid a flash).
            if let Some(win) = island(&handle) {
                place_island(&win, &state);
                win.show()?;
                // After show(): some platforms need a realised window for this.
                let _ = win.set_ignore_cursor_events(true);

                let st = state.clone();
                win.on_window_event(move |event| {
                    if let WindowEvent::Moved(p) = event {
                        st.update_config_lazy(|c| c.position = Some((p.x, p.y)));
                    }
                });
            }

            // Global hotkey
            if let Err(e) = app.global_shortcut().register(toggle_shortcut) {
                eprintln!("[hotkey] Alt+` is already taken by another app: {e}");
            }

            // Tray
            let menu = MenuBuilder::new(app)
                .text("toggle", "Show / Hide   (Alt+`)")
                .text("settings", "Settings…")
                .separator()
                .text("quit", "Quit")
                .build()?;
            let mut tray = TrayIconBuilder::with_id("tray")
                .tooltip("Dynamic Island")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "toggle" => toggle_island(app),
                    "settings" => open_settings_window(app),
                    "quit" => {
                        if let Some(s) = app.try_state::<Arc<AppState>>() {
                            s.flush_config();
                        }
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_island(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;

            // Background tasks. Each one owns its own Arc clone; none of
            // them hold a std Mutex across an await, so they're all Send.
            tauri::async_runtime::spawn(spotify::poll_loop(handle.clone(), state.clone()));
            tauri::async_runtime::spawn(discord::run_loop(handle.clone(), state.clone()));
            tauri::async_runtime::spawn(processes::game_loop(handle.clone(), state.clone()));
            tauri::async_runtime::spawn(hit_test_loop(handle.clone(), state.clone()));
            tauri::async_runtime::spawn(weather::run_loop(handle.clone(), state.clone()));
            tauri::async_runtime::spawn(power::run_loop(handle.clone(), state.clone()));
            media::spawn_watcher(handle.clone(), state.clone());
            let st = state.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    st.flush_config();
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_config,
            get_status,
            spotify_connect,
            spotify_disconnect,
            spotify_control,
            media_control,
            weather_refresh,
            search_places,
            open_location_settings,
            discord_reconnect,
            list_processes,
            set_hit_rect,
            open_settings,
            centre_island,
            set_top_offset,
            hide_island,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Dynamic Island");
}
