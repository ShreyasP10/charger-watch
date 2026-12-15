//! Laptop battery/charger telemetry.
//!
//! Primary source is the WinRT aggregate battery report (charge rate in mW,
//! signed: positive charging, negative discharging; design/full/remaining
//! capacity in mWh). Percent and AC-line state come from
//! `GetSystemPowerStatus`. Temperatures are not exposed by Windows for most
//! laptops, so they are read opportunistically from a locally running
//! LibreHardwareMonitor web server when present, and reported as unavailable
//! otherwise.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Devices::Power::Battery;
use windows::Foundation::IReference;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

#[derive(Clone, Debug, Default)]
pub struct Sample {
    pub t_ms: i64,
    pub percent: i32,
    pub ac_online: bool,
    /// Signed battery-terminal power: + charging, - discharging (mW).
    pub charge_mw: i32,
    pub remaining_mwh: Option<i32>,
    pub full_mwh: Option<i32>,
    pub design_mwh: Option<i32>,
    pub temp_c: Option<f64>,
}

impl Sample {
    pub fn charging(&self) -> bool {
        self.ac_online && self.charge_mw > 0
    }

    pub fn discharging(&self) -> bool {
        self.charge_mw < 0
    }

    /// Battery health from full-charge vs design capacity.
    pub fn health_percent(&self) -> Option<f64> {
        health_percent(self.full_mwh, self.design_mwh)
    }

    /// Minutes until full (charging) or empty (discharging), battery-side estimate.
    pub fn eta_minutes(&self) -> Option<i64> {
        eta_minutes(self.remaining_mwh, self.full_mwh, self.charge_mw)
    }
}

pub fn health_percent(full_mwh: Option<i32>, design_mwh: Option<i32>) -> Option<f64> {
    let (full, design) = (full_mwh?, design_mwh?);
    if design <= 0 || full < 0 {
        return None;
    }
    Some(f64::from(full) * 100.0 / f64::from(design))
}

pub fn eta_minutes(remaining_mwh: Option<i32>, full_mwh: Option<i32>, charge_mw: i32) -> Option<i64> {
    let remaining = remaining_mwh?;
    if charge_mw > 0 {
        let full = full_mwh?;
        Some((i64::from((full - remaining).max(0)) * 60) / i64::from(charge_mw))
    } else if charge_mw < 0 {
        Some((i64::from(remaining.max(0)) * 60) / i64::from(-charge_mw))
    } else {
        None
    }
}

pub fn format_watts(mw: i32) -> String {
    format!("{:.1}", f64::from(mw.abs()) / 1000.0)
}

pub fn format_eta(minutes: i64) -> String {
    if minutes >= 60 {
        format!("{}h {:02}m", minutes / 60, minutes % 60)
    } else {
        format!("{minutes}m")
    }
}

/// One-line glanceable summary for the strip window and tray tooltip.
pub fn strip_line(sample: &Sample) -> String {
    let sign = if sample.charge_mw > 0 { "+" } else if sample.charge_mw < 0 { "-" } else { "" };
    let mut line = if sample.ac_online {
        format!("AC {sign}{}W · {}%", format_watts(sample.charge_mw), sample.percent)
    } else {
        format!("{sign}{}W · {}%", format_watts(sample.charge_mw), sample.percent)
    };
    if let Some(temp) = sample.temp_c {
        line.push_str(&format!(" · {temp:.0}°C"));
    }
    line
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn reference_value(value: windows::core::Result<IReference<i32>>) -> Option<i32> {
    value.ok().and_then(|reference| reference.Value().ok())
}

pub fn poll_once() -> Sample {
    let mut sample = Sample {
        t_ms: now_ms(),
        ..Default::default()
    };

    unsafe {
        let mut power = SYSTEM_POWER_STATUS::default();
        if GetSystemPowerStatus(&mut power).is_ok() {
            sample.percent = i32::from(power.BatteryLifePercent);
            sample.ac_online = power.ACLineStatus == 1;
        }
    }

    if let Ok(battery) = Battery::AggregateBattery() {
        if let Ok(report) = battery.GetReport() {
            sample.charge_mw = reference_value(report.ChargeRateInMilliwatts()).unwrap_or(0);
            sample.remaining_mwh = reference_value(report.RemainingCapacityInMilliwattHours());
            sample.full_mwh = reference_value(report.FullChargeCapacityInMilliwattHours());
            sample.design_mwh = reference_value(report.DesignCapacityInMilliwattHours());
        }
    }

    sample.temp_c = lhm_temp_c();
    sample
}

/// Cached LibreHardwareMonitor temperature (queried at most every 5 s).
/// Returns None when no local LHM server answers.
fn lhm_temp_c() -> Option<f64> {
    static CACHE: Mutex<Option<(Instant, Option<f64>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().ok()?;
    if let Some((at, value)) = *cache {
        if at.elapsed() < Duration::from_secs(5) {
            return value;
        }
    }
    let value = fetch_lhm_temp_c();
    *cache = Some((Instant::now(), value));
    value
}

fn fetch_lhm_temp_c() -> Option<f64> {
    let addr: SocketAddr = "127.0.0.1:8085".parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(500))).ok()?;
    stream.write_all(b"GET /data.json HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").ok()?;
    let mut body = String::new();
    stream.take(1 << 20).read_to_string(&mut body).ok()?;
    let json_start = body.find('{')?;
    let value: serde_json::Value = serde_json::from_str(&body[json_start..]).ok()?;
    find_temp(&value)
}

/// Walks a LibreHardwareMonitor data tree for a temperature sensor,
/// preferring battery, then CPU/GPU package sensors.
fn find_temp(value: &serde_json::Value) -> Option<f64> {
    let mut candidates: Vec<(String, f64)> = Vec::new();
    collect_temps(value, &mut candidates);
    let priority = |text: &str| -> usize {
        let text = text.to_ascii_lowercase();
        if text.contains("battery") {
            0
        } else if text.contains("cpu package") {
            1
        } else if text.contains("gpu core") || text.contains("gpu temperature") {
            2
        } else if text.contains("cpu core") || text.contains("core #1") {
            3
        } else {
            4
        }
    };
    candidates.sort_by_key(|(text, _)| priority(text));
    candidates.into_iter().next().map(|(_, temp)| temp)
}

fn collect_temps(value: &serde_json::Value, out: &mut Vec<(String, f64)>) {
    match value {
        serde_json::Value::Object(map) => {
            if let (Some(serde_json::Value::String(text)), Some(serde_json::Value::String(raw))) =
                (map.get("Text"), map.get("Value"))
            {
                if let Some(temp) = parse_temp_value(raw) {
                    out.push((text.clone(), temp));
                }
            }
            for child in map.values() {
                collect_temps(child, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_temps(item, out);
            }
        }
        _ => {}
    }
}

fn parse_temp_value(raw: &str) -> Option<f64> {
    let number: String = raw
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-' || *c == '.')
        .collect();
    if number.is_empty() || !raw.contains('°') {
        return None;
    }
    let temp: f64 = number.parse().ok()?;
    (0.0..=130.0).contains(&temp).then_some(temp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_and_eta_math() {
        assert_eq!(health_percent(Some(26908), Some(50014)).map(|v| v.round()), Some(54.0));
        assert_eq!(health_percent(None, Some(50014)), None);
        assert_eq!(eta_minutes(Some(16382), Some(26908), -7068), Some(139));
        assert_eq!(eta_minutes(Some(16382), Some(26908), 20000), Some(31));
        assert_eq!(eta_minutes(Some(16382), Some(26908), 0), None);
    }

    #[test]
    fn strip_line_formats_both_states() {
        let discharging = Sample { percent: 61, charge_mw: -7068, ..Default::default() };
        assert_eq!(strip_line(&discharging), "-7.1W · 61%");
        let charging = Sample {
            percent: 20,
            ac_online: true,
            charge_mw: 45000,
            temp_c: Some(41.6),
            ..Default::default()
        };
        assert_eq!(strip_line(&charging), "AC +45.0W · 20% · 42°C");
    }

    #[test]
    fn parses_lhm_temperatures() {
        let tree = serde_json::json!({
            "Text": "Sensor", "Children": [
                {"Text": "CPU Package", "Value": "62.0 °C"},
                {"Text": "GPU Core", "Value": "55.5 °C"},
                {"Text": "Fan", "Value": "1200 RPM"}
            ]
        });
        assert_eq!(find_temp(&tree), Some(62.0));
        assert_eq!(parse_temp_value("45 °C"), Some(45.0));
        assert_eq!(parse_temp_value("1200 RPM"), None);
        assert_eq!(parse_temp_value("999 °C"), None);
    }
}
