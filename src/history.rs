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

#[derive(Clone, Debug)]
pub struct Point {
    pub t_ms: i64,
    pub mw: i32,
    pub temp_c: Option<f64>,
    pub percent: i32,
}

#[derive(Default)]
pub struct History {
    points: VecDeque<Point>,
}

impl History {
    pub fn load() -> Self {
        let mut history = History::default();
        if let Some(path) = history_path() {
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(Value::Array(rows)) = serde_json::from_slice::<Value>(&bytes) {
                    for row in &rows {
                        if let Some(point) = point_from(row) {
                            history.points.push_back(point);
                        }
                    }
                }
            }
        }
        history.prune(i64::MAX);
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
    }

    /// Most recent points, oldest first (for charts).
    pub fn recent(&self, limit: usize) -> Vec<Point> {
        let skip = self.points.len().saturating_sub(limit);
        self.points.iter().skip(skip).cloned().collect()
    }

    pub fn save(&self) {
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
