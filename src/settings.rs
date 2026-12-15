//! User settings from `%LOCALAPPDATA%\ChargerWatch\settings.json`.
//! Missing or malformed fields fall back to defaults; no UI in v1 —
//! edit the file and restart the app.

use serde_json::{Value, json};

use crate::history::app_dir;

#[derive(Clone, Debug)]
pub struct Settings {
    /// Adapter rating in watts. 0 = auto (learned peak charge rate).
    pub adapter_watts: u32,
    /// Spike threshold in watts vs. the rolling median.
    pub spike_threshold_w: f64,
    pub notify_spikes: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            adapter_watts: 0,
            spike_threshold_w: 15.0,
            notify_spikes: true,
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
        })
        .to_string()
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
