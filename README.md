# Dynamic Island for Windows 11

A macOS-style Dynamic Island overlay for Windows, built with **Tauri 2** (Rust backend, plain HTML/CSS/JS frontend).

- Live **Spotify** track with album art, a progress bar and working play / pause / skip
- **Discord** voice channel (who's in it, who's speaking) and notifications over local RPC
- **Media from any app** (YouTube in a browser, Apple Music, the Spotify desktop app…) through Windows media controls. No login or Premium needed
- **Weather** for your location from Open-Meteo: Windows Location Services first, approximate IP location as a fallback, or a city you choose. Includes a rain-soon alert
- **Timer and Pomodoro** (25/5, with a long break every 4 rounds) as a live countdown ring in the island
- **Battery**: charge level in the header, plus alerts for charger in/out and low battery
- **Game detection** by watching for known `.exe` files, with live CPU/RAM while playing, and **quiet mode** that holds Discord notifications until you stop
- Global hotkey **Alt + `** to show/hide, plus a system tray icon
- **Draggable**, remembers its position, click-through everywhere except the island itself

## Requirements

- Rust via [rustup](https://rustup.rs), using the MSVC toolchain: `rustup default stable-x86_64-pc-windows-msvc`
- Visual Studio Build Tools with **Desktop development with C++**
- WebView2 (already installed on Windows 11)
- Tauri CLI: `cargo install tauri-cli --version "^2"`

## Run

```powershell
cd dynamic-island
cargo tauri dev
```

Build an installer (`.msi` and NSIS `.exe` in `src-tauri/target/release/bundle/`):

```powershell
cargo tauri build
```

Run the tests:

```powershell
cd src-tauri
cargo test
```

## Spotify setup

1. Create an app at <https://developer.spotify.com/dashboard> and tick **Web API**.
2. Add the redirect URI **`http://127.0.0.1:8888/callback`**. Spotify no longer accepts `localhost`.
3. Right-click the island → Settings → Spotify, paste the **Client ID**, Save, then Connect.

No client secret is needed because the app uses Authorization Code + PKCE. Tokens refresh automatically. Playback control needs Spotify Premium. While the app is in development mode, add your own account under *User Management*.

## Weather and location

Settings › Weather. **Automatic** uses Windows Location Services. To allow it, turn on *Settings › Privacy & security › Location › Location services* and *Let desktop apps access your location* (the "Open Windows location settings" button goes straight there). If it's off, the island falls back to a city-level location from your IP address and shows "(approx.)". **Choose a city** lets you search for a place and fixes the weather there.

Coordinates are rounded to about 1 km. They're sent only to Open-Meteo (forecast) and BigDataCloud (place name). The IP fallback queries ipwho.is, and ipapi.co if that fails.

## Discord setup

1. Create an application at <https://discord.com/developers/applications>.
2. Under **OAuth2**, copy the Client ID and Client Secret, and add the redirect `http://127.0.0.1`.
3. Under **App Testers**, add your account and accept the invite. The `rpc` scopes are restricted to the app owner and testers.
4. Paste both values into Settings → Discord and Save. Approve the prompt that appears inside the Discord desktop app.

## Project structure

```
dynamic-island/
├── src/
│   ├── index.html          Island UI (compact / expanded / notification states)
│   └── settings.html       Settings window (Spotify, Discord, Games, Position, Hotkeys)
└── src-tauri/
    ├── build.rs
    ├── tauri.conf.json      Transparent, frameless, always-on-top, withGlobalTauri
    ├── capabilities/default.json
    ├── icons/
    └── src/
        ├── main.rs          Setup, tray, hotkey, commands, click-through loop
        ├── state.rs         Shared state (Arc, no std locks held across .await)
        ├── config.rs        JSON settings in %APPDATA%\dev.caswell30.dynamicisland
        ├── spotify.rs       PKCE OAuth, loopback callback server, refresh, polling, controls
        ├── discord.rs       IPC framing over named pipes, AUTHORIZE/AUTHENTICATE, voice + notifications
        └── processes.rs     Win32 ToolHelp process snapshot + game detection loop
```

## How it works

| Piece | Approach |
|---|---|
| Click-through | The window is larger than the island so it can expand. A 30 Hz loop compares the cursor position with the island's rectangle (reported by the frontend) and toggles `set_ignore_cursor_events`, so clicks pass through the transparent area. |
| Spotify OAuth | The `127.0.0.1:8888` listener is bound before the browser opens. Each connection is handled in its own task, so browser preconnects and `/favicon.ico` requests can't block the real `/callback`. The CSRF `state` is checked. |
| Token refresh | `access_token()` refreshes when there's under 60 s left. A 401 forces a refresh and one retry. PKCE refresh tokens rotate, so the newest one is always saved. |
| Discord `Send` safety | One tokio task owns the pipe (`Box<dyn AsyncRead + AsyncWrite + Send + Unpin>`) and does all reads and writes in sequence. Events that arrive while it waits for a command reply are queued, and updates go to the UI only as Tauri events. |
| Any-app media | A dedicated thread polls `GlobalSystemMediaTransportControlsSessionManager` once a second. It reads the album art stream into a `data:` URL only when the track changes, and emits only on real changes. If the Spotify Web API refuses a control (no Premium), the island falls back to Windows media controls. |
| Location | `Geolocator` runs in `spawn_blocking` with a 15 s timeout. On failure, the reason is shown in Settings and the IP lookup is used instead. The location is re-resolved hourly, and the forecast refreshes every 15 minutes. |
| Timer | Lives in the frontend and is saved to `localStorage`, so a running Pomodoro survives a restart. |
| Dragging | `mousedown`, then 4 px of movement, then `startDragging()`. `WindowEvent::Moved` updates the config in memory, and it's written to disk every 2 s. |

## Troubleshooting

- **Weather says "(approx.)"**: Windows location is off for desktop apps. Turn it on (see above) and click Refresh in Settings › Weather.
- **YouTube shows no progress bar**: browsers don't report a timeline to Windows. Title, art and controls still work.

- **"Couldn't listen on 127.0.0.1:8888"**: another app is using port 8888. Close it and try again.
- **`INVALID_CLIENT: Invalid redirect URI`**: the dashboard redirect must be exactly `http://127.0.0.1:8888/callback`.
- **Controls show "No active Spotify device"**: start playback in a Spotify app once so there's an active device.
- **Alt + ` does nothing**: another app has registered that shortcut.
- **Discord stuck on "Approve the prompt"**: check that your account is an App Tester, and that the Discord desktop app (not the browser version) is running.
