//! User settings from `%LOCALAPPDATA%\ChargerWatch\settings.json`.
//! Missing or malformed fields fall back to defaults; no UI in v1 —
//! edit the file and restart the app.

use serde_json::{Value, json};

use crate::history::app_dir;

/// Where the taskbar strip sits on the primary display.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Placement {
    Left,
    #[default]
    Right,
    Off,
}

impl Placement {
    pub fn as_str(self) -> &'static str {
        match self {
            Placement::Left => "left",
            Placement::Right => "right",
            Placement::Off => "off",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Placement::Left => "Left",
            Placement::Right => "Right",
            Placement::Off => "Off",
        }
    }

    fn from_str(value: &str) -> Self {
        match value {
            "left" => Placement::Left,
            "off" => Placement::Off,
            _ => Placement::Right,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    /// Adapter rating in watts. 0 = auto (learned peak charge rate).
    pub adapter_watts: u32,
    /// Spike threshold in watts vs. the rolling median.
    pub spike_threshold_w: f64,
    pub notify_spikes: bool,
    pub placement: Placement,
    pub show_strip: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            adapter_watts: 0,
            spike_threshold_w: 15.0,
            notify_spikes: true,
            placement: Placement::Right,
            show_strip: true,
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        let Some(path) = app_dir().map(|dir| dir.join("settings.json")) else {
            return Self::default();
        };
        let Ok(bytes) = std::fs::read(&path) else {
            return Self::default();
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return Self::default();
        };
        parse(&value)
    }

    pub fn example_json() -> String {
        json!({
            "adapter_watts": Settings::default().adapter_watts,
            "spike_threshold_w": Settings::default().spike_threshold_w,
            "notify_spikes": Settings::default().notify_spikes,
            "placement": Settings::default().placement.as_str(),
            "show_strip": Settings::default().show_strip,
        })
        .to_string()
    }

    pub fn save(&self) -> bool {
        let Some(path) = app_dir().map(|dir| dir.join("settings.json")) else {
            return false;
        };
        let value = json!({
            "adapter_watts": self.adapter_watts,
            "spike_threshold_w": self.spike_threshold_w,
            "notify_spikes": self.notify_spikes,
            "placement": self.placement.as_str(),
            "show_strip": self.show_strip,
        });
        let Ok(bytes) = serde_json::to_vec_pretty(&value) else { return false };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, bytes).is_ok() && std::fs::rename(&temporary, &path).is_ok()
    }
}

fn parse(value: &Value) -> Settings {
    let mut settings = Settings::default();
    if let Some(watts) = value["adapter_watts"].as_u64() {
        settings.adapter_watts = watts.min(1000) as u32;
    }
    if let Some(threshold) = value["spike_threshold_w"].as_f64() {
        if threshold > 0.0 {
            settings.spike_threshold_w = threshold;
        }
    }
    if let Some(notify) = value["notify_spikes"].as_bool() {
        settings.notify_spikes = notify;
    }
    if let Some(placement) = value["placement"].as_str() {
        settings.placement = Placement::from_str(placement);
    }
    if let Some(show) = value["show_strip"].as_bool() {
        settings.show_strip = show;
    }
    settings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_partial_parse() {
        assert_eq!(Settings::default().adapter_watts, 0);
        let settings = parse(&json!({"adapter_watts": 100, "spike_threshold_w": 10.0}));
        assert_eq!(settings.adapter_watts, 100);
        assert_eq!(settings.spike_threshold_w, 10.0);
        assert!(settings.notify_spikes);

        let settings = parse(&json!({"adapter_watts": "bogus", "spike_threshold_w": -3.0}));
        assert_eq!(settings.adapter_watts, 0);
        assert_eq!(settings.spike_threshold_w, 15.0);
    }
}
