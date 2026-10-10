//! Weather from Open-Meteo (free, no API key) for the user's location.
//!
//! Location, in order of preference ("auto" mode):
//!   1. Windows Location Services (`Windows.Devices.Geolocation.Geolocator`).
//!      Accurate, and controlled by the user in Settings › Privacy › Location.
//!   2. Approximate location from the public IP address (city-level).
//! Or "manual" mode: a city the user picked from a search in Settings.
//!
//! Coordinates are rounded to ~1 km before being sent anywhere.

use crate::config::{Config, Place};
use crate::state::AppState;
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

const REFRESH: Duration = Duration::from_secs(15 * 60);
const RELOCATE: Duration = Duration::from_secs(60 * 60);
const ALERT_GAP: Duration = Duration::from_secs(3 * 60 * 60);

#[derive(Debug, Clone, Serialize)]
pub struct Located {
    pub place: Place,
    /// "windows" | "ip" | "manual"
    pub source: String,
    /// Why a less precise source was used, if it was.
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Hour {
    pub time: String,
    pub temp: f64,
    pub code: i64,
    pub icon: String,
    pub pop: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Weather {
    pub location: Located,
    pub unit: String,
    pub temp: f64,
    pub feels_like: f64,
    pub humidity: i64,
    pub wind: f64,
    pub wind_unit: String,
    pub code: i64,
    pub condition: String,
    pub icon: String,
    pub is_day: bool,
    pub high: f64,
    pub low: f64,
    pub rain_chance: i64,
    pub sunrise: String,
    pub sunset: String,
    pub hourly: Vec<Hour>,
}

/// WMO weather code → (description, icon key used by the frontend).
pub fn describe(code: i64) -> (&'static str, &'static str) {
    match code {
        0 => ("Clear", "clear"),
        1 => ("Mostly clear", "clear"),
        2 => ("Partly cloudy", "partly"),
        3 => ("Overcast", "cloudy"),
        45 | 48 => ("Fog", "fog"),
        51 | 53 | 55 => ("Drizzle", "drizzle"),
        56 | 57 => ("Freezing drizzle", "drizzle"),
        61 => ("Light rain", "rain"),
        63 => ("Rain", "rain"),
        65 => ("Heavy rain", "rain"),
        66 | 67 => ("Freezing rain", "rain"),
        71 => ("Light snow", "snow"),
        73 => ("Snow", "snow"),
        75 => ("Heavy snow", "snow"),
        77 => ("Snow grains", "snow"),
        80 | 81 => ("Showers", "rain"),
        82 => ("Heavy showers", "rain"),
        85 | 86 => ("Snow showers", "snow"),
        95 => ("Thunderstorm", "storm"),
        96 | 99 => ("Thunderstorm, hail", "storm"),
        _ => ("Unknown", "cloudy"),
    }
}

fn is_wet(code: i64) -> bool {
    matches!(code, 51..=67 | 80..=82 | 95..=99)
}

fn round(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

// ─────────────────────────── Location ───────────────────────────

/// Windows Location Services. Blocking, so call it from spawn_blocking.
#[cfg(windows)]
fn windows_location() -> Result<(f64, f64), String> {
    use windows::Devices::Geolocation::{GeolocationAccessStatus, Geolocator, PositionAccuracy};

    // RequestAccessAsync reports whether the user allows location for
    // desktop apps. It can fail outright on some builds when not called from
    // a UI thread, in which case we just try to read the position anyway.
    if let Ok(status) = Geolocator::RequestAccessAsync().and_then(|op| op.get()) {
        if status == GeolocationAccessStatus::Denied {
            return Err("Location is turned off for desktop apps in Windows settings".into());
        }
    }
    let locator = Geolocator::new().map_err(|e| format!("Location unavailable: {e}"))?;
    let _ = locator.SetDesiredAccuracy(PositionAccuracy::Default);
    let pos = locator
        .GetGeopositionAsync()
        .and_then(|op| op.get())
        .map_err(|e| format!("Windows couldn't get a location: {e}"))?;
    let p = pos
        .Coordinate()
        .and_then(|c| c.Point())
        .and_then(|pt| pt.Position())
        .map_err(|e| e.to_string())?;
    Ok((p.Latitude, p.Longitude))
}

#[cfg(not(windows))]
fn windows_location() -> Result<(f64, f64), String> {
    Err("Windows location isn't available on this platform".into())
}

async fn reverse_geocode(http: &reqwest::Client, lat: f64, lon: f64) -> Option<String> {
    let url = format!(
        "https://api.bigdatacloud.net/data/reverse-geocode-client?latitude={lat}&longitude={lon}&localityLanguage=en"
    );
    let v: Value = http.get(url).send().await.ok()?.json().await.ok()?;
    ["city", "locality", "principalSubdivision"]
        .iter()
        .filter_map(|k| v[*k].as_str())
        .find(|s| !s.is_empty())
        .map(String::from)
}

async fn ip_location(http: &reqwest::Client) -> Result<Place, String> {
    // Two free providers, in case one is down or rate-limited.
    if let Ok(res) = http.get("https://ipwho.is/").send().await {
        if let Ok(v) = res.json::<Value>().await {
            if v["success"].as_bool() == Some(true) {
                if let (Some(lat), Some(lon)) = (v["latitude"].as_f64(), v["longitude"].as_f64()) {
                    let name = v["city"].as_str().unwrap_or("Your area").to_string();
                    return Ok(Place { name, lat: round(lat), lon: round(lon) });
                }
            }
        }
    }
    let v: Value = http
        .get("https://ipapi.co/json/")
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    match (v["latitude"].as_f64(), v["longitude"].as_f64()) {
        (Some(lat), Some(lon)) => Ok(Place {
            name: v["city"].as_str().unwrap_or("Your area").to_string(),
            lat: round(lat),
            lon: round(lon),
        }),
        _ => Err("Couldn't work out your location from your IP address".into()),
    }
}

async fn locate(state: &AppState, cfg: &Config) -> Result<Located, String> {
    if cfg.location_mode == "manual" {
        let place = cfg
            .manual_location
            .clone()
            .ok_or("Choose a city in Settings › Weather")?;
        return Ok(Located { place, source: "manual".into(), note: None });
    }

    let win = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::task::spawn_blocking(windows_location),
    )
    .await;
    let note = match win {
        Ok(Ok(Ok((lat, lon)))) => {
            let (lat, lon) = (round(lat), round(lon));
            let name = reverse_geocode(&state.http, lat, lon)
                .await
                .unwrap_or_else(|| "Your location".into());
            return Ok(Located { place: Place { name, lat, lon }, source: "windows".into(), note: None });
        }
        Ok(Ok(Err(e))) => e,
        Ok(Err(e)) => e.to_string(),
        Err(_) => "Windows location timed out".into(),
    };

    let place = ip_location(&state.http).await?;
    Ok(Located { place, source: "ip".into(), note: Some(note) })
}

/// City search for manual mode (Open-Meteo geocoding).
pub async fn search_places(http: &reqwest::Client, query: &str) -> Result<Vec<Place>, String> {
    let url = format!(
        "https://geocoding-api.open-meteo.com/v1/search?name={}&count=8&language=en&format=json",
        urlencoding::encode(query.trim())
    );
    let v: Value = http.get(url).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
    Ok(v["results"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|r| {
                    let name = [r["name"].as_str(), r["admin1"].as_str(), r["country"].as_str()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(", ");
                    Some(Place { name, lat: r["latitude"].as_f64()?, lon: r["longitude"].as_f64()? })
                })
                .collect()
        })
        .unwrap_or_default())
}

// ─────────────────────────── Forecast ───────────────────────────

async fn fetch(http: &reqwest::Client, loc: &Located, unit: &str) -> Result<Weather, String> {
    let fahrenheit = unit == "f";
    let url = format!(
        "https://api.open-meteo.com/v1/forecast?latitude={}&longitude={}\
         &current=temperature_2m,apparent_temperature,relative_humidity_2m,weather_code,is_day,wind_speed_10m\
         &hourly=temperature_2m,weather_code,precipitation_probability&forecast_hours=6\
         &daily=temperature_2m_max,temperature_2m_min,sunrise,sunset,precipitation_probability_max&forecast_days=1\
         &timezone=auto&temperature_unit={}&wind_speed_unit={}",
        loc.place.lat,
        loc.place.lon,
        if fahrenheit { "fahrenheit" } else { "celsius" },
        if fahrenheit { "mph" } else { "kmh" },
    );
    let res = http.get(url).send().await.map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("Open-Meteo returned HTTP {}", res.status()));
    }
    let v: Value = res.json().await.map_err(|e| e.to_string())?;
    parse_forecast(&v, loc.clone(), fahrenheit).ok_or_else(|| "Unexpected weather response".into())
}

fn parse_forecast(v: &Value, location: Located, fahrenheit: bool) -> Option<Weather> {
    let cur = &v["current"];
    let daily = &v["daily"];
    let hourly = &v["hourly"];
    let code = cur["weather_code"].as_i64()?;
    let is_day = cur["is_day"].as_i64().unwrap_or(1) == 1;
    let (condition, icon) = describe(code);
    // Night variants for the two icons that show the sun.
    let icon = match (icon, is_day) {
        ("clear", false) => "clear-night",
        ("partly", false) => "partly-night",
        (i, _) => i,
    };
    let hhmm = |s: &Value| s.as_str().and_then(|t| t.split('T').nth(1)).unwrap_or("").to_string();

    let times = hourly["time"].as_array().cloned().unwrap_or_default();
    let hours = times
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let c = hourly["weather_code"][i].as_i64().unwrap_or(0);
            Hour {
                time: hhmm(t),
                temp: hourly["temperature_2m"][i].as_f64().unwrap_or(0.0),
                code: c,
                icon: describe(c).1.to_string(),
                pop: hourly["precipitation_probability"][i].as_i64().unwrap_or(0),
            }
        })
        .collect();

    Some(Weather {
        location,
        unit: if fahrenheit { "°F" } else { "°C" }.into(),
        temp: cur["temperature_2m"].as_f64()?,
        feels_like: cur["apparent_temperature"].as_f64().unwrap_or(0.0),
        humidity: cur["relative_humidity_2m"].as_i64().unwrap_or(0),
        wind: cur["wind_speed_10m"].as_f64().unwrap_or(0.0),
        wind_unit: if fahrenheit { "mph" } else { "km/h" }.into(),
        code,
        condition: condition.into(),
        icon: icon.into(),
        is_day,
        high: daily["temperature_2m_max"][0].as_f64().unwrap_or(0.0),
        low: daily["temperature_2m_min"][0].as_f64().unwrap_or(0.0),
        rain_chance: daily["precipitation_probability_max"][0].as_i64().unwrap_or(0),
        sunrise: hhmm(&daily["sunrise"][0]),
        sunset: hhmm(&daily["sunset"][0]),
        hourly: hours,
    })
}

/// "Rain likely around 18:00" if it's dry now but wet within two hours.
fn rain_alert(w: &Weather) -> Option<Value> {
    if is_wet(w.code) {
        return None;
    }
    let h = w.hourly.iter().skip(1).take(2).find(|h| h.pop >= 60 && is_wet(h.code))?;
    Some(json!({
        "title": format!("{} likely around {}", describe(h.code).0, h.time),
        "body": format!("{}% chance in {}", h.pop, w.location.place.name),
        "icon": h.icon,
    }))
}

// ─────────────────────────── Loop ───────────────────────────

pub async fn run_loop(app: AppHandle, state: Arc<AppState>) {
    let mut cached: Option<(Located, Instant, String)> = None; // (location, when, mode)
    let mut last_alert: Option<Instant> = None;

    loop {
        let cfg = state.config();
        if !cfg.weather_enabled {
            *state.last_weather.lock().unwrap() = Value::Null;
            let _ = app.emit("weather", Value::Null);
            state.weather_refresh.notified().await;
            continue;
        }

        let force = state.weather_relocate.swap(false, Ordering::Relaxed);
        let stale = match &cached {
            Some((loc, when, mode)) => {
                force
                    || *mode != cfg.location_mode
                    || when.elapsed() > RELOCATE
                    || (cfg.location_mode == "manual" && Some(&loc.place) != cfg.manual_location.as_ref())
            }
            None => true,
        };
        if stale {
            match locate(&state, &cfg).await {
                Ok(loc) => cached = Some((loc, Instant::now(), cfg.location_mode.clone())),
                Err(e) => {
                    let payload = json!({ "error": e });
                    *state.last_weather.lock().unwrap() = payload.clone();
                    let _ = app.emit("weather", payload);
                    cached = None;
                }
            }
        }

        let mut wait = REFRESH;
        if let Some((loc, _, _)) = &cached {
            match fetch(&state.http, loc, &cfg.weather_units).await {
                Ok(w) => {
                    if let Some(alert) = rain_alert(&w) {
                        if last_alert.map(|t| t.elapsed() > ALERT_GAP).unwrap_or(true) {
                            last_alert = Some(Instant::now());
                            let _ = app.emit("weather-alert", alert);
                        }
                    }
                    let payload = serde_json::to_value(&w).unwrap_or(Value::Null);
                    *state.last_weather.lock().unwrap() = payload.clone();
                    let _ = app.emit("weather", payload);
                }
                Err(e) => {
                    eprintln!("[weather] {e}");
                    wait = Duration::from_secs(120);
                }
            }
        } else {
            wait = Duration::from_secs(300);
        }

        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = state.weather_refresh.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({
          "current": { "temperature_2m": 11.4, "apparent_temperature": 9.0, "relative_humidity_2m": 80,
                       "weather_code": 2, "is_day": 0, "wind_speed_10m": 14.2 },
          "hourly": { "time": ["2026-10-10T20:00","2026-10-10T21:00","2026-10-10T22:00"],
                      "temperature_2m": [11.0, 10.5, 10.1], "weather_code": [2, 61, 63],
                      "precipitation_probability": [10, 70, 85] },
          "daily": { "temperature_2m_max": [14.0], "temperature_2m_min": [6.0],
                     "sunrise": ["2026-10-10T07:28"], "sunset": ["2026-10-10T18:31"],
                     "precipitation_probability_max": [85] }
        })
    }

    fn loc() -> Located {
        Located { place: Place { name: "Oxton".into(), lat: 55.75, lon: -2.53 }, source: "ip".into(), note: None }
    }

    #[test]
    fn parses_open_meteo() {
        let w = parse_forecast(&sample(), loc(), false).unwrap();
        assert_eq!(w.icon, "partly-night");
        assert_eq!(w.sunset, "18:31");
        assert_eq!(w.hourly.len(), 3);
        assert_eq!(w.hourly[1].icon, "rain");
        assert_eq!(w.unit, "°C");
    }

    #[test]
    fn warns_about_rain() {
        let w = parse_forecast(&sample(), loc(), false).unwrap();
        let a = rain_alert(&w).unwrap();
        assert_eq!(a["title"], "Light rain likely around 21:00");
    }
}
