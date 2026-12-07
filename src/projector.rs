//! Projector controls for devices whose light engine is driven by a kernel driver exposing sysfs
//! attributes (the Anker Nebula Capsule II's `nebula-mcu`). Settings → Projector appears only
//! when that directory exists. Every value is read from and written to the hardware itself, so
//! there is nothing to save here.
//!
//! `COUCHFIN_PROJECTOR_DIR` points somewhere else (tests, other devices with the same attributes).

use std::fs;
use std::path::PathBuf;

const DEFAULT_DIR: &str = "/sys/bus/serial/devices/serial1-0";
const BATTERY: &str = "/sys/class/power_supply/nebula-battery";

fn dir() -> PathBuf {
    std::env::var_os("COUCHFIN_PROJECTOR_DIR").map_or_else(|| PathBuf::from(DEFAULT_DIR), PathBuf::from)
}

/// Whether this device has projector controls.
pub fn present() -> bool {
    dir().join("autofocus").exists()
}

pub fn get(attr: &str) -> Option<String> {
    fs::read_to_string(dir().join(attr)).ok().map(|s| s.trim().to_string())
}

pub fn get_int(attr: &str) -> Option<i32> {
    get(attr)?.parse().ok()
}

pub fn set(attr: &str, value: impl std::fmt::Display) -> Result<(), String> {
    fs::write(dir().join(attr), format!("{value}\n")).map_err(|e| format!("{attr}: {e}"))
}

pub fn flag(attr: &str) -> bool {
    get_int(attr).unwrap_or(0) != 0
}

pub fn toggle(attr: &str) -> Result<bool, String> {
    let on = !flag(attr);
    set(attr, u8::from(on))?;
    Ok(on)
}

/// Picture orientation (`projection`, 1-based on the wire).
pub const PROJECTION: [&str; 4] = ["Front", "Rear", "Ceiling, front", "Ceiling, rear"];
/// `color_temp`, 1-based.
pub const COLOR_TEMP: [&str; 3] = ["Normal", "Cool", "Warm"];
/// `image_mode`, 0-based.
pub const IMAGE_MODE: [&str; 3] = ["Automatic", "Standard", "Battery saver"];

/// Manual keystone choices, -40..=40 in steps of 2.
pub fn keystone_values() -> Vec<i32> {
    (-20..=20).map(|i| i * 2).collect()
}

/// Focus motor steps per ◀ ▶ (and per ▲ ▼, the coarse ones).
pub const FOCUS_FINE: i32 = 2;
pub const FOCUS_COARSE: i32 = 10;

/// Moves the focus motor; positive is one way, negative the other.
pub fn focus_step(n: i32) -> Result<(), String> {
    set("focus_step", n)
}

/// "85 %, charging", or None without a battery.
pub fn battery() -> Option<String> {
    let cap = fs::read_to_string(format!("{BATTERY}/capacity")).ok()?;
    let status = fs::read_to_string(format!("{BATTERY}/status")).unwrap_or_default();
    let status = match status.trim() {
        "Charging" => ", charging",
        "Full" => ", full",
        "Discharging" => "",
        "Not charging" => ", plugged in",
        _ => "",
    };
    Some(format!("{} %{status}", cap.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_round_trip() {
        let d = std::env::temp_dir().join(format!("couchfin-projector-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        for (a, v) in [("autofocus", "1"), ("keystone", "-6"), ("projection", "1")] {
            fs::write(d.join(a), format!("{v}\n")).unwrap();
        }
        // SAFETY: tests in this module are the only users of the variable
        unsafe { std::env::set_var("COUCHFIN_PROJECTOR_DIR", &d) };
        assert!(present());
        assert!(flag("autofocus"));
        assert_eq!(toggle("autofocus"), Ok(false));
        assert!(!flag("autofocus"));
        assert_eq!(get_int("keystone"), Some(-6));
        set("keystone", 10).unwrap();
        assert_eq!(get_int("keystone"), Some(10));
        assert_eq!(keystone_values().len(), 41);
        fs::remove_dir_all(&d).unwrap();
    }
}
