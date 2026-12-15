//! In-memory power/temperature history with light JSON persistence.
//! Kept to the last 24 h of 1 s samples; only the last 2 h are written to
//! disk so restarts resume with recent context without a large file.

use std::collections::VecDeque;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::telemetry::Sample;

const MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;
const MAX_POINTS: usize = 86_400;
const SAVE_POINTS: usize = 7_200;
/// 1-minute points kept for Week/Month charts (35 days).
const LONG_MAX_AGE_MS: i64 = 35 * 24 * 60 * 60 * 1000;
const LONG_MAX_POINTS: usize = 35 * 24 * 60;

#[derive(Clone, Debug)]
pub struct Point {
    pub t_ms: i64,
    pub mw: i32,
    pub temp_c: Option<f64>,
    pub percent: i32,
}

#[derive(Default)]
pub struct History {
    /// 1-second points, last 24 h.
    points: VecDeque<Point>,
    /// 1-minute average points, last 35 days (Week/Month charts).
    long: VecDeque<Point>,
}

fn read_points(path: &std::path::Path) -> Vec<Point> {
    let Ok(bytes) = std::fs::read(path) else { return Vec::new() };
    let Ok(Value::Array(rows)) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    rows.iter().filter_map(point_from).collect()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl History {
    pub fn load() -> Self {
        let mut history = History::default();
        if let Some(path) = history_path() {
            history.points = read_points(&path).into();
        }
        if let Some(path) = long_path() {
            history.long = read_points(&path).into();
        }
        history.prune(now_ms());
        history
    }

    pub fn push(&mut self, sample: &Sample) {
        self.points.push_back(Point {
            t_ms: sample.t_ms,
            mw: sample.charge_mw,
            temp_c: sample.temp_c,
            percent: sample.percent,
        });
        self.prune(sample.t_ms);
    }

    fn prune(&mut self, now_ms: i64) {
        let cutoff = now_ms.saturating_sub(MAX_AGE_MS);
        while self.points.front().is_some_and(|p| p.t_ms < cutoff) {
            self.points.pop_front();
        }
        while self.points.len() > MAX_POINTS {
            self.points.pop_front();
        }
        let long_cutoff = now_ms.saturating_sub(LONG_MAX_AGE_MS);
        while self.long.front().is_some_and(|p| p.t_ms < long_cutoff) {
            self.long.pop_front();
        }
        while self.long.len() > LONG_MAX_POINTS {
            self.long.pop_front();
        }
    }

    /// Appends a 1-minute bucket point (replaces same-minute bucket if present).
    pub fn push_long(&mut self, point: Point) {
        if let Some(last) = self.long.back_mut() {
            if last.t_ms / 60_000 == point.t_ms / 60_000 {
                *last = point;
                return;
            }
        }
        let t_ms = point.t_ms;
        self.long.push_back(point);
        self.prune(t_ms);
    }

    /// Long (1-minute) points at or after `cutoff_ms`.
    pub fn long_since(&self, cutoff_ms: i64) -> Vec<Point> {
        self.long
            .iter()
            .filter(|p| p.t_ms >= cutoff_ms)
            .cloned()
            .collect()
    }

    /// 1-second points at or after `cutoff_ms`.
    pub fn since(&self, cutoff_ms: i64) -> Vec<Point> {
        self.points
            .iter()
            .filter(|p| p.t_ms >= cutoff_ms)
            .cloned()
            .collect()
    }

    /// Most recent points, oldest first (for charts).
    pub fn recent(&self, limit: usize) -> Vec<Point> {
        let skip = self.points.len().saturating_sub(limit);
        self.points.iter().skip(skip).cloned().collect()
    }

    pub fn save(&self) {
        self.save_long();
        let Some(path) = history_path() else { return };
        let rows: Vec<Value> = self
            .recent(SAVE_POINTS)
            .iter()
            .map(|p| {
                json!({
                    "t": p.t_ms,
                    "mw": p.mw,
                    "temp": p.temp_c,
                    "pct": p.percent,
                })
            })
            .collect();
        let Ok(bytes) = serde_json::to_vec(&rows) else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let temporary = path.with_extension("tmp");
        if std::fs::write(&temporary, bytes).is_ok() {
            let _ = std::fs::rename(&temporary, &path);
        }
    }

    fn save_long(&self) {
        let Some(path) = long_path() else { return };
        let rows: Vec<Value> = self
            .long
            .iter()
            .map(|p| json!({"t": p.t_ms, "mw": p.mw, "temp": p.temp_c, "pct": p.percent}))
            .collect();
        let Ok(bytes) = serde_json::to_vec(&rows) else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let temporary = path.with_extension("tmp");
        if std::fs::write(&temporary, bytes).is_ok() {
            let _ = std::fs::rename(&temporary, &path);
        }
    }
}

fn point_from(row: &Value) -> Option<Point> {
    Some(Point {
        t_ms: row["t"].as_i64()?,
        mw: row["mw"].as_i64()? as i32,
        temp_c: row["temp"].as_f64(),
        percent: row["pct"].as_i64().unwrap_or(0) as i32,
    })
}

pub fn app_dir() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("ChargerWatch"),
    )
}

fn history_path() -> Option<PathBuf> {
    Some(app_dir()?.join("history.json"))
}

fn long_path() -> Option<PathBuf> {
    Some(app_dir()?.join("history_long.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_keeps_last_day() {
        let mut history = History::default();
        for t in [0_i64, 1000, 2000] {
            history.push(&Sample {
                t_ms: t,
                charge_mw: -7000,
                percent: 60,
                ..Default::default()
            });
        }
        history.prune(MAX_AGE_MS + 1500);
        assert_eq!(history.points.len(), 1);
        assert_eq!(history.points.front().map(|p| p.t_ms), Some(2000));
    }

    #[test]
    fn point_roundtrip() {
        let row = json!({"t": 42_i64, "mw": -7068, "temp": 41.5, "pct": 61});
        let point = point_from(&row).expect("point");
        assert_eq!(point.mw, -7068);
        assert_eq!(point.temp_c, Some(41.5));
    }
}
