//! Battery and charger state (laptops). Emits `power` on change, and
//! `power-alert` when the charger is plugged in or out, or the battery is low.

use crate::state::AppState;
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct Power {
    pub percent: u8,
    pub charging: bool,
}

/// None on desktops with no battery.
#[cfg(windows)]
fn read() -> Option<Power> {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut s) }.ok()?;
    // BatteryFlag 128 = no system battery, 255 = unknown.
    if s.BatteryFlag & 128 != 0 || s.BatteryFlag == 255 || s.BatteryLifePercent > 100 {
        return None;
    }
    Some(Power { percent: s.BatteryLifePercent, charging: s.ACLineStatus == 1 })
}

#[cfg(not(windows))]
fn read() -> Option<Power> {
    let dir = std::path::Path::new("/sys/class/power_supply/BAT0");
    let percent = std::fs::read_to_string(dir.join("capacity")).ok()?.trim().parse().ok()?;
    let status = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
    Some(Power { percent, charging: !status.trim().eq_ignore_ascii_case("discharging") })
}

/// What to announce when going from `prev` to `now`.
fn alert_for(prev: Option<Power>, now: Power, warned: &mut u8) -> Option<Value> {
    if now.charging {
        *warned = 0;
    }
    match prev {
        Some(p) if !p.charging && now.charging => {
            return Some(json!({ "title": "Charging", "body": format!("{}%", now.percent), "percent": now.percent, "charging": true }))
        }
        Some(p) if p.charging && !now.charging => {
            return Some(json!({ "title": "On battery", "body": format!("{}% remaining", now.percent), "percent": now.percent, "charging": false }))
        }
        _ => {}
    }
    if !now.charging {
        for level in [10u8, 20] {
            if now.percent <= level && (*warned == 0 || *warned > level) {
                *warned = level;
                return Some(json!({
                    "title": "Low battery",
                    "body": format!("{}% remaining. Plug in soon.", now.percent),
                    "percent": now.percent, "charging": false, "low": true
                }));
            }
        }
    }
    None
}

pub async fn run_loop(app: AppHandle, state: Arc<AppState>) {
    let mut prev: Option<Power> = None;
    let mut warned = 0u8;
    loop {
        let now = tokio::task::spawn_blocking(read).await.ok().flatten();
        if now != prev {
            let payload = serde_json::to_value(now).unwrap_or(Value::Null);
            *state.last_power.lock().unwrap() = payload.clone();
            let _ = app.emit("power", payload);
            if let Some(n) = now {
                if let Some(alert) = alert_for(prev, n, &mut warned) {
                    if state.config().battery_alerts {
                        let _ = app.emit("power-alert", alert);
                    }
                }
            }
            prev = now;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alerts() {
        let mut w = 0;
        let a = |p, c| Power { percent: p, charging: c };
        assert_eq!(alert_for(Some(a(50, false)), a(50, true), &mut w).unwrap()["title"], "Charging");
        assert_eq!(alert_for(Some(a(50, true)), a(50, false), &mut w).unwrap()["title"], "On battery");
        assert_eq!(alert_for(Some(a(21, false)), a(20, false), &mut w).unwrap()["title"], "Low battery");
        assert!(alert_for(Some(a(20, false)), a(19, false), &mut w).is_none()); // already warned at 20
        assert!(alert_for(Some(a(11, false)), a(10, false), &mut w).is_some()); // 10% warning
        assert!(alert_for(Some(a(10, false)), a(9, false), &mut w).is_none());
    }
}
