//! Host load sensing, `maxLoad` config, and shell-admission decisions.
//!
//! Subagents are not counted. Shells (`bash` / background) wait behind
//! `maxLoad`; monitors are never queued. A decaying virtual load covers the
//! lag of the 1-minute load average after a burst of spawns.

use serde_json::{Map, Value};
use std::{fs, path::Path};

pub const VIRTUAL_LOAD_DECAY_MS: u64 = 15_000;
pub const ELEVATED_FRACTION: f64 = 0.7;
pub const DEFAULT_NICE: i32 = 0;
pub const ELEVATED_NICE: i32 = 10;
pub const LOWEST_NICE: i32 = 19;
pub const MAX_LOAD_STEP: f64 = 1.0;

/// How `maxLoad` is stored / shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MaxLoadSetting {
    /// Use logical CPU count.
    Auto,
    /// Disable load queueing and auto-renice.
    Off,
    /// Explicit positive threshold.
    Value(f64),
}

impl MaxLoadSetting {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        if s.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        if s.eq_ignore_ascii_case("off") {
            return Ok(Self::Off);
        }
        let n: f64 = s
            .parse()
            .map_err(|_| "max-load must be a positive number, auto, or off".to_string())?;
        if n > 0.0 && n.is_finite() {
            Ok(Self::Value(n))
        } else if n == 0.0 {
            Ok(Self::Auto)
        } else {
            Err("max-load must be a positive number, auto, or off".into())
        }
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        match value.get("maxLoad") {
            None => Ok(Self::Auto),
            Some(Value::Null) => Ok(Self::Off),
            Some(Value::String(s)) => Self::parse(s),
            Some(Value::Number(n)) => {
                let Some(f) = n.as_f64() else {
                    return Err(
                        "config.json maxLoad must be a positive number, 0/auto, or off".into(),
                    );
                };
                if f == 0.0 {
                    Ok(Self::Auto)
                } else if f > 0.0 && f.is_finite() {
                    Ok(Self::Value(f))
                } else {
                    Err("config.json maxLoad must be a positive number, 0/auto, or off".into())
                }
            }
            Some(_) => Err("config.json maxLoad must be a positive number, 0/auto, or off".into()),
        }
    }

    pub fn to_json(self) -> Value {
        match self {
            Self::Auto => Value::from(0),
            Self::Off => Value::Null,
            Self::Value(v) => serde_json::json!(v),
        }
    }

    pub fn display(self) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::Off => "off".into(),
            Self::Value(v) => format_load(v),
        }
    }

    /// `None` means queueing is disabled.
    pub fn effective(self, ncpu: usize) -> Option<f64> {
        match self {
            Self::Auto => Some(ncpu.max(1) as f64),
            Self::Off => None,
            Self::Value(v) => Some(v),
        }
    }
}

pub fn format_load(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{:.0}", v.round())
    } else {
        format!("{v:.1}")
    }
}

pub fn ncpu() -> usize {
    if let Ok(v) = std::env::var("PI_FAMULUS_TEST_NCPU") {
        if let Ok(n) = v.parse::<usize>() {
            if n > 0 {
                return n;
            }
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Tests that pin `PI_FAMULUS_TEST_LOAD` own the whole effective load; virtual
/// spawn-burst is not added on top (otherwise a burst of NCPU shells queues
/// later starts even when the test said the host is idle).
pub fn test_load_pinned() -> bool {
    std::env::var("PI_FAMULUS_TEST_LOAD").is_ok()
}

pub fn loadavg_1m() -> f64 {
    if let Ok(v) = std::env::var("PI_FAMULUS_TEST_LOAD") {
        if let Ok(n) = v.parse::<f64>() {
            if n.is_finite() {
                return n.max(0.0);
            }
        }
    }
    #[cfg(unix)]
    {
        let mut avg = [0f64; 3];
        let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) };
        if n >= 1 {
            return avg[0].max(0.0);
        }
    }
    0.0
}

/// Linear decay from 1.0 at spawn to 0 after [`VIRTUAL_LOAD_DECAY_MS`].
pub fn virtual_remaining(spawned_at_ms: u64, now_ms: u64) -> f64 {
    if now_ms <= spawned_at_ms {
        return 1.0;
    }
    let elapsed = now_ms.saturating_sub(spawned_at_ms);
    if elapsed >= VIRTUAL_LOAD_DECAY_MS {
        0.0
    } else {
        1.0 - (elapsed as f64 / VIRTUAL_LOAD_DECAY_MS as f64)
    }
}

pub fn virtual_load(spawned_at: &[u64], now_ms: u64) -> f64 {
    spawned_at
        .iter()
        .map(|t| virtual_remaining(*t, now_ms))
        .sum()
}

/// Host load plus spawn-burst, unless a test pinned `PI_FAMULUS_TEST_LOAD`.
pub fn effective_load(virtual_load: f64) -> f64 {
    let host = loadavg_1m();
    if test_load_pinned() {
        host
    } else {
        host + virtual_load
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Admit {
    Run { nice: i32 },
    Queue,
}

/// Decide whether a new shell/monitor may start.
///
/// `max_load == None` disables queueing and auto-renice.
/// Monitors are never queued. If `running_managed_shells == 0`, shells are
/// always admitted (deadlock guard) even when the host is overloaded.
pub fn load_is_elevated(effective_load: f64, max_load: Option<f64>) -> bool {
    max_load.is_some_and(|max| effective_load >= max * ELEVATED_FRACTION)
}

pub fn admit(
    effective_load: f64,
    max_load: Option<f64>,
    running_managed_shells: usize,
    is_monitor: bool,
) -> Admit {
    let Some(max) = max_load else {
        return Admit::Run { nice: DEFAULT_NICE };
    };
    let elevated = max * ELEVATED_FRACTION;
    let nice = if effective_load >= elevated {
        ELEVATED_NICE
    } else {
        DEFAULT_NICE
    };
    if is_monitor {
        return Admit::Run { nice };
    }
    if running_managed_shells == 0 {
        return Admit::Run { nice };
    }
    if effective_load >= max {
        Admit::Queue
    } else {
        Admit::Run { nice }
    }
}

pub fn next_nice(current: i32) -> i32 {
    if current < ELEVATED_NICE {
        ELEVATED_NICE
    } else if current < LOWEST_NICE {
        LOWEST_NICE
    } else {
        LOWEST_NICE
    }
}

pub fn step_max_load(current: MaxLoadSetting, ncpu: usize, up: bool) -> MaxLoadSetting {
    let base = current.effective(ncpu).unwrap_or(ncpu.max(1) as f64);
    let next = if up {
        base + MAX_LOAD_STEP
    } else {
        (base - MAX_LOAD_STEP).max(MAX_LOAD_STEP)
    };
    MaxLoadSetting::Value(next)
}

pub fn config_value(path: &Path) -> Result<Value, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Map::new())),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn max_load(home: &Path) -> Result<MaxLoadSetting, String> {
    MaxLoadSetting::from_json(&config_value(&home.join("config.json"))?)
}

/// Set `maxLoad` under a cross-process lock and return the previous setting.
pub fn set_max_load(home: &Path, setting: MaxLoadSetting) -> Result<MaxLoadSetting, String> {
    fs::create_dir_all(home).map_err(|e| e.to_string())?;
    let _lock = ConfigLock::acquire(home)?;
    let path = home.join("config.json");
    let mut value = config_value(&path)?;
    let previous = MaxLoadSetting::from_json(&value)?;
    let object = value
        .as_object_mut()
        .ok_or("config.json must contain a JSON object")?;
    // Leave any stale maxAgents / maxTest* keys untouched.
    match setting {
        MaxLoadSetting::Auto => {
            object.insert("maxLoad".into(), Value::from(0));
        }
        MaxLoadSetting::Off => {
            object.insert("maxLoad".into(), Value::Null);
        }
        MaxLoadSetting::Value(v) => {
            object.insert("maxLoad".into(), serde_json::json!(v));
        }
    }
    let bytes = serde_json::to_vec_pretty(&value).map_err(|e| e.to_string())?;
    let tmp = home.join(format!("config.json.{}.tmp", std::process::id()));
    if let Err(error) = fs::write(&tmp, &bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    if let Err(error) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    if previous != setting {
        crate::events::emit(
            home,
            None,
            "load.changed",
            None,
            serde_json::json!({
                "previous": previous.display(),
                "maxLoad": setting.display(),
            }),
        );
    }
    Ok(previous)
}

struct ConfigLock {
    _guard: fd_lock::RwLockWriteGuard<'static, std::fs::File>,
}

impl ConfigLock {
    fn acquire(home: &Path) -> Result<Self, String> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(home.join("config.json.lock"))
            .map_err(|e| e.to_string())?;
        let lock: &'static mut fd_lock::RwLock<std::fs::File> =
            Box::leak(Box::new(fd_lock::RwLock::new(file)));
        match lock.write() {
            Ok(guard) => Ok(Self { _guard: guard }),
            Err(error) => Err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_auto_off_and_values() {
        assert_eq!(MaxLoadSetting::parse("auto").unwrap(), MaxLoadSetting::Auto);
        assert_eq!(MaxLoadSetting::parse("OFF").unwrap(), MaxLoadSetting::Off);
        assert_eq!(MaxLoadSetting::parse("0").unwrap(), MaxLoadSetting::Auto);
        assert_eq!(
            MaxLoadSetting::parse("8").unwrap(),
            MaxLoadSetting::Value(8.0)
        );
        assert_eq!(
            MaxLoadSetting::parse("2.5").unwrap(),
            MaxLoadSetting::Value(2.5)
        );
        assert!(MaxLoadSetting::parse("-1").is_err());
        assert!(MaxLoadSetting::parse("nope").is_err());
    }

    #[test]
    fn json_zero_is_auto_null_is_off_and_legacy_keys_are_ignored() {
        let v: Value = serde_json::json!({"maxAgents": 2, "maxTest": 1});
        assert_eq!(MaxLoadSetting::from_json(&v).unwrap(), MaxLoadSetting::Auto);
        let v: Value = serde_json::json!({"maxLoad": 0});
        assert_eq!(MaxLoadSetting::from_json(&v).unwrap(), MaxLoadSetting::Auto);
        let v: Value = serde_json::json!({"maxLoad": null});
        assert_eq!(MaxLoadSetting::from_json(&v).unwrap(), MaxLoadSetting::Off);
        let v: Value = serde_json::json!({"maxLoad": "off"});
        assert_eq!(MaxLoadSetting::from_json(&v).unwrap(), MaxLoadSetting::Off);
        let v: Value = serde_json::json!({"maxLoad": 3.5});
        assert_eq!(
            MaxLoadSetting::from_json(&v).unwrap(),
            MaxLoadSetting::Value(3.5)
        );
    }

    #[test]
    fn persist_round_trip_preserves_unrelated_and_legacy_keys() {
        let dir = std::env::temp_dir().join(format!("pi-famulus-load-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("config.json"),
            r#"{"maxAgents":9,"unrelated":true,"managerPath":"/tmp/m"}"#,
        )
        .unwrap();
        assert_eq!(max_load(&dir).unwrap(), MaxLoadSetting::Auto);
        set_max_load(&dir, MaxLoadSetting::Value(4.0)).unwrap();
        let value = config_value(&dir.join("config.json")).unwrap();
        assert_eq!(value["maxLoad"], 4.0);
        assert_eq!(value["maxAgents"], 9);
        assert_eq!(value["unrelated"], true);
        set_max_load(&dir, MaxLoadSetting::Off).unwrap();
        let value = config_value(&dir.join("config.json")).unwrap();
        assert!(value["maxLoad"].is_null());
        set_max_load(&dir, MaxLoadSetting::Auto).unwrap();
        let value = config_value(&dir.join("config.json")).unwrap();
        assert_eq!(value["maxLoad"], 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pinned_test_load_ignores_virtual_burst() {
        let prev = std::env::var("PI_FAMULUS_TEST_LOAD").ok();
        std::env::set_var("PI_FAMULUS_TEST_LOAD", "0");
        assert_eq!(effective_load(8.0), 0.0);
        std::env::set_var("PI_FAMULUS_TEST_LOAD", "10");
        assert_eq!(effective_load(8.0), 10.0);
        match prev {
            Some(v) => std::env::set_var("PI_FAMULUS_TEST_LOAD", v),
            None => std::env::remove_var("PI_FAMULUS_TEST_LOAD"),
        }
    }

    #[test]
    fn virtual_load_decays_over_15s() {
        assert_eq!(virtual_remaining(1000, 1000), 1.0);
        assert!((virtual_remaining(0, 7_500) - 0.5).abs() < 1e-9);
        assert_eq!(virtual_remaining(0, 15_000), 0.0);
        assert_eq!(virtual_remaining(0, 20_000), 0.0);
        assert_eq!(virtual_load(&[0, 0], 0), 2.0);
        assert!((virtual_load(&[0], 7_500) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn admit_normal_elevated_high_deadlock_and_monitor() {
        let max = Some(10.0);
        assert_eq!(admit(6.9, max, 3, false), Admit::Run { nice: 0 });
        assert_eq!(admit(7.0, max, 3, false), Admit::Run { nice: 10 });
        assert_eq!(admit(10.0, max, 3, false), Admit::Queue);
        assert_eq!(admit(99.0, max, 0, false), Admit::Run { nice: 10 });
        assert_eq!(admit(99.0, max, 3, true), Admit::Run { nice: 10 });
        assert_eq!(admit(99.0, None, 3, false), Admit::Run { nice: 0 });
        assert!(!load_is_elevated(6.9, Some(10.0)));
        assert!(load_is_elevated(7.0, Some(10.0)));
        assert!(!load_is_elevated(99.0, None));
    }

    #[test]
    fn nice_and_max_load_steps() {
        assert_eq!(next_nice(0), 10);
        assert_eq!(next_nice(10), 19);
        assert_eq!(next_nice(19), 19);
        assert_eq!(
            step_max_load(MaxLoadSetting::Auto, 8, true),
            MaxLoadSetting::Value(9.0)
        );
        assert_eq!(
            step_max_load(MaxLoadSetting::Value(2.0), 8, false),
            MaxLoadSetting::Value(1.0)
        );
        assert_eq!(
            step_max_load(MaxLoadSetting::Off, 4, true),
            MaxLoadSetting::Value(5.0)
        );
    }

    #[test]
    fn effective_auto_uses_ncpu() {
        assert_eq!(MaxLoadSetting::Auto.effective(8), Some(8.0));
        assert_eq!(MaxLoadSetting::Off.effective(8), None);
        assert_eq!(MaxLoadSetting::Value(2.5).effective(8), Some(2.5));
    }
}
