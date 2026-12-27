//! Host and managed-task load sensing, `maxLoad` / `loadPolicy` config,
//! and shell-admission decisions.
//!
//! Subagents are not counted. Shells (`bash` / background) are scheduled
//! according to [`LoadPolicy`] (`hybrid`, `managed`, `host`) against `maxLoad`;
//! monitors are never queued.
//!
//! Two load signals are combined (both in logical-core units):
//! - **Host load**: real host CPU busy cores (`host_statistics` on macOS,
//!   `/proc/stat` on Linux, `GetSystemTimes` on Windows) calibrated with
//!   `getloadavg(1m)` only once host CPU is genuinely saturated (≥ 85% of
//!   `ncpu`), avoiding macOS I/O-wait loadavg inflation.
//! - **Managed load**: live CPU cores consumed by running managed shells
//!   (`live_cpu_percent / 100.0`), plus a short-lived startup estimate for
//!   live shells that have not yet completed two CPU samples. Exited shells
//!   and monitors contribute nothing.

use serde_json::{Map, Value};
use std::{fs, path::Path};

/// Hold the initial startup estimate steady while the 2s live CPU sampler
/// collects its first two samples for a freshly spawned shell.
pub const STARTUP_HOLD_MS: u64 = 3_000;
/// Total lifetime of the startup estimate for a live shell that still has no
/// live CPU sample (e.g. platforms without per-group CPU sampling).
pub const VIRTUAL_LOAD_DECAY_MS: u64 = 15_000;
pub const ELEVATED_FRACTION: f64 = 0.7;
/// Host CPU busy fraction above which `loadavg(1m)` run-queue depth is
/// trusted alongside CPU utilization.
pub const HOST_CPU_SATURATION_FRACTION: f64 = 0.85;
/// In `hybrid` mode, when the host is overloaded externally, managed shells
/// still run (reniced) until their own load reaches at least this fraction of
/// `maxLoad` (clamped to `[MANAGED_FLOOR_MIN, MANAGED_FLOOR_MAX]`, capped at `maxLoad`).
pub const MANAGED_FLOOR_FRACTION: f64 = 0.2;
pub const MANAGED_FLOOR_MIN: f64 = 1.0;
pub const MANAGED_FLOOR_MAX: f64 = 2.0;
/// EWMA weight for fresh host CPU interval samples.
pub const HOST_CPU_EWMA_ALPHA: f64 = 0.65;

pub const DEFAULT_NICE: i32 = 0;
pub const ELEVATED_NICE: i32 = 10;
pub const LOWEST_NICE: i32 = 19;
pub const MAX_LOAD_STEP: f64 = 1.0;

/// Shell admission policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoadPolicy {
    /// Queue when managed shell load hits `maxLoad`, OR when host load hits
    /// `maxLoad` and managed shells are actively consuming at least the
    /// managed floor (so idle I/O shells cannot deadlock the queue).
    #[default]
    Hybrid,
    /// Queue only when managed shell load itself hits `maxLoad`. High host
    /// load still triggers auto-renice (`nice 10`) without blocking spawns.
    Managed,
    /// Queue whenever calibrated host load (plus live unmeasured startup
    /// load) hits `maxLoad` and at least one managed shell is running.
    Host,
}

impl LoadPolicy {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hybrid" => Ok(Self::Hybrid),
            "managed" => Ok(Self::Managed),
            "host" => Ok(Self::Host),
            _ => Err("load-policy must be hybrid, managed, or host".into()),
        }
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        match value.get("loadPolicy") {
            None | Some(Value::Null) => Ok(Self::Hybrid),
            Some(Value::String(s)) => Self::parse(s)
                .map_err(|_| "config.json loadPolicy must be hybrid, managed, or host".into()),
            Some(_) => Err("config.json loadPolicy must be hybrid, managed, or host".into()),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hybrid => "hybrid",
            Self::Managed => "managed",
            Self::Host => "host",
        }
    }

    pub fn display(self) -> String {
        self.as_str().into()
    }
}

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

/// Tests that pin `PI_FAMULUS_TEST_LOAD` own the host load reading.
pub fn test_load_pinned() -> Option<f64> {
    let raw = std::env::var("PI_FAMULUS_TEST_LOAD").ok()?;
    let n = raw.parse::<f64>().ok()?;
    n.is_finite().then_some(n.max(0.0))
}

/// Optional test hook to pin managed shell load directly.
pub fn test_managed_load_pinned() -> Option<f64> {
    let raw = std::env::var("PI_FAMULUS_TEST_MANAGED_LOAD").ok()?;
    let n = raw.parse::<f64>().ok()?;
    n.is_finite().then_some(n.max(0.0))
}

pub fn loadavg_1m() -> f64 {
    if let Some(pinned) = test_load_pinned() {
        return pinned;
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

/// Tracks interval host CPU utilization in logical-core units.
#[derive(Clone, Debug, Default)]
pub struct HostCpuTracker {
    prev: Option<crate::sys::HostCpuTicks>,
    cores: Option<f64>,
}

impl HostCpuTracker {
    /// Update from the latest OS counter snapshot and return smoothed busy cores.
    pub fn update(&mut self, sample: Option<crate::sys::HostCpuTicks>, ncpu: usize) -> Option<f64> {
        let Some(curr) = sample else {
            return self.cores;
        };
        if let Some(prev) = self.prev {
            if let Some(frac) = curr.busy_fraction_since(prev) {
                let raw_cores = frac * (ncpu.max(1) as f64);
                self.cores = Some(match self.cores {
                    Some(old) => {
                        HOST_CPU_EWMA_ALPHA * raw_cores + (1.0 - HOST_CPU_EWMA_ALPHA) * old
                    }
                    None => raw_cores,
                });
            }
        }
        self.prev = Some(curr);
        self.cores
    }

    pub fn cores(&self) -> Option<f64> {
        self.cores
    }
}

/// Calibrated host load in logical-core units.
///
/// When real host CPU utilization is available:
/// - Below 85% of `ncpu`, trust real CPU busy cores (eliminates macOS I/O-wait
///   `loadavg` inflation).
/// - At or above 85% of `ncpu`, the host is genuinely CPU-saturated, so
///   `max(cpu_cores, load_1m)` also reflects run-queue depth above 100% CPU.
///
/// Falls back to `load_1m` before two host CPU samples exist or on platforms
/// without host CPU counters.
pub fn calibrated_host_load(load_1m: f64, host_cpu_cores: Option<f64>, ncpu: usize) -> f64 {
    match host_cpu_cores {
        Some(cpu) => {
            let cpu = cpu.max(0.0);
            let sat = (ncpu.max(1) as f64) * HOST_CPU_SATURATION_FRACTION;
            if cpu >= sat {
                cpu.max(load_1m)
            } else {
                cpu
            }
        }
        None => load_1m.max(0.0),
    }
}

/// Startup load estimate for a **currently running** shell whose live CPU has
/// not been sampled yet.
///
/// Holds at `1.0` for [`STARTUP_HOLD_MS`] (so rapid bursts are felt immediately
/// before the 2s CPU sampler has two points), then decays linearly to `0.0` at
/// [`VIRTUAL_LOAD_DECAY_MS`].
pub fn virtual_remaining(spawned_at_ms: u64, now_ms: u64) -> f64 {
    if now_ms <= spawned_at_ms {
        return 1.0;
    }
    let elapsed = now_ms.saturating_sub(spawned_at_ms);
    if elapsed <= STARTUP_HOLD_MS {
        1.0
    } else if elapsed >= VIRTUAL_LOAD_DECAY_MS {
        0.0
    } else {
        let decay_span = VIRTUAL_LOAD_DECAY_MS - STARTUP_HOLD_MS;
        1.0 - ((elapsed - STARTUP_HOLD_MS) as f64 / decay_span as f64)
    }
}

/// Snapshot of one running, non-queued managed shell for managed-load accounting.
#[derive(Clone, Copy, Debug)]
pub struct ManagedShellSample {
    pub started_at: u64,
    pub live_cpu_percent: Option<f64>,
    pub live_cpu_stale: bool,
    /// True for lightweight inspection commands (`ls`, `cat`, `ps`, …): they do
    /// not add startup virtual load before sampling, though real measured CPU
    /// is still counted if they run long enough to be sampled.
    pub lightweight: bool,
}

/// Breakdown of managed shell load in logical cores.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ManagedLoadBreakdown {
    /// Sum of measured `live_cpu_percent / 100.0` across sampled shells.
    pub measured_cores: f64,
    /// Sum of startup estimates across live shells not yet sampled.
    pub virtual_cores: f64,
}

impl ManagedLoadBreakdown {
    pub fn total(self) -> f64 {
        self.measured_cores + self.virtual_cores
    }
}

/// Compute managed shell load from currently running, non-queued managed shells.
///
/// Exited shells and monitors must not be passed in. When `suppress_virtual` is
/// true (used when `PI_FAMULUS_TEST_LOAD=0` pins an idle host for unrelated
/// hermetic tests), unsampled shells do not add startup virtual load.
pub fn compute_managed_load(
    shells: &[ManagedShellSample],
    now_ms: u64,
    suppress_virtual: bool,
) -> ManagedLoadBreakdown {
    if let Some(pinned) = test_managed_load_pinned() {
        return ManagedLoadBreakdown {
            measured_cores: pinned,
            virtual_cores: 0.0,
        };
    }
    let mut out = ManagedLoadBreakdown::default();
    for shell in shells {
        if let Some(pct) = shell.live_cpu_percent {
            if !shell.live_cpu_stale && pct.is_finite() {
                out.measured_cores += (pct / 100.0).max(0.0);
                continue;
            }
        }
        if !suppress_virtual && !shell.lightweight {
            out.virtual_cores += virtual_remaining(shell.started_at, now_ms);
        }
    }
    out
}

/// Minimum managed shell load required before external host overload triggers
/// queueing in [`LoadPolicy::Hybrid`].
pub fn managed_floor(max_load: f64) -> f64 {
    (max_load * MANAGED_FLOOR_FRACTION)
        .clamp(MANAGED_FLOOR_MIN, MANAGED_FLOOR_MAX)
        .min(max_load)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Admit {
    Run { nice: i32 },
    Queue,
}

/// All inputs to a single scheduling / auto-renice decision.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoadSnapshot {
    pub policy: LoadPolicy,
    pub host_load: f64,
    pub managed_load: f64,
    pub virtual_load: f64,
    pub max_load: Option<f64>,
    pub running_managed_shells: usize,
    pub host_pinned: bool,
}

impl LoadSnapshot {
    /// Calibrated host load plus unsampled live-shell startup load.
    ///
    /// Sampled managed shells are already reflected in `host_load`, so only
    /// `virtual_load` (unsampled live shells) is added to cover sampling lag.
    pub fn host_effective(self) -> f64 {
        if self.host_pinned {
            self.host_load
        } else {
            self.host_load + self.virtual_load
        }
    }

    /// Headline load figure evaluated against `maxLoad` for display and stats.
    pub fn effective_load(self) -> f64 {
        match self.policy {
            LoadPolicy::Hybrid => self.host_effective().max(self.managed_load),
            LoadPolicy::Managed => self.managed_load,
            LoadPolicy::Host => self.host_effective(),
        }
    }

    /// Whether load is elevated enough to auto-renice shells to [`ELEVATED_NICE`].
    pub fn is_elevated(self) -> bool {
        let Some(max) = self.max_load else {
            return false;
        };
        let elevated = max * ELEVATED_FRACTION;
        match self.policy {
            LoadPolicy::Hybrid | LoadPolicy::Managed => {
                self.managed_load >= elevated || self.host_effective() >= elevated
            }
            LoadPolicy::Host => self.host_effective() >= elevated,
        }
    }

    /// Decide whether a new shell/monitor may start immediately or must queue.
    ///
    /// - `max_load == None` disables queueing and auto-renice.
    /// - Monitors and lightweight commands (`ls`, `cat`, `ps`, …) are never
    ///   queued (they still inherit `nice 10` when load is elevated).
    /// - If `running_managed_shells == 0`, shells are always admitted
    ///   (deadlock guard) even when overloaded.
    pub fn admit(self, is_monitor: bool, is_lightweight: bool) -> Admit {
        let Some(max) = self.max_load else {
            return Admit::Run { nice: DEFAULT_NICE };
        };
        let nice = if self.is_elevated() {
            ELEVATED_NICE
        } else {
            DEFAULT_NICE
        };
        if is_monitor || is_lightweight || self.running_managed_shells == 0 {
            return Admit::Run { nice };
        }
        let should_queue = match self.policy {
            LoadPolicy::Hybrid => {
                self.managed_load >= max
                    || (self.host_effective() >= max && self.managed_load >= managed_floor(max))
            }
            LoadPolicy::Managed => self.managed_load >= max,
            LoadPolicy::Host => self.host_effective() >= max,
        };
        if should_queue {
            Admit::Queue
        } else {
            Admit::Run { nice }
        }
    }
}

pub fn next_nice(current: i32) -> i32 {
    if current < ELEVATED_NICE {
        ELEVATED_NICE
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

pub fn load_policy(home: &Path) -> Result<LoadPolicy, String> {
    LoadPolicy::from_json(&config_value(&home.join("config.json"))?)
}

/// Read both `maxLoad` and `loadPolicy` from `config.json` in one pass,
/// falling back to defaults if either is missing or invalid. Uses the
/// mtime-keyed config cache to avoid re-reading disk on every 500ms tick.
pub fn load_config(home: &Path) -> (MaxLoadSetting, LoadPolicy) {
    match crate::lifecycle::cached_config_json(home) {
        Some(val) => (
            MaxLoadSetting::from_json(&val).unwrap_or(MaxLoadSetting::Auto),
            LoadPolicy::from_json(&val).unwrap_or(LoadPolicy::Hybrid),
        ),
        None => (MaxLoadSetting::Auto, LoadPolicy::Hybrid),
    }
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
    object.insert("maxLoad".into(), setting.to_json());
    write_config_atomic(home, &path, &value)?;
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

/// Set `loadPolicy` under a cross-process lock and return the previous policy.
pub fn set_load_policy(home: &Path, policy: LoadPolicy) -> Result<LoadPolicy, String> {
    fs::create_dir_all(home).map_err(|e| e.to_string())?;
    let _lock = ConfigLock::acquire(home)?;
    let path = home.join("config.json");
    let mut value = config_value(&path)?;
    let previous = LoadPolicy::from_json(&value)?;
    let object = value
        .as_object_mut()
        .ok_or("config.json must contain a JSON object")?;
    object.insert("loadPolicy".into(), Value::String(policy.display()));
    write_config_atomic(home, &path, &value)?;
    if previous != policy {
        crate::events::emit(
            home,
            None,
            "load.changed",
            None,
            serde_json::json!({
                "previousPolicy": previous.display(),
                "loadPolicy": policy.display(),
            }),
        );
    }
    Ok(previous)
}

fn write_config_atomic(home: &Path, path: &Path, value: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let tmp = home.join(format!("config.json.{}.tmp", std::process::id()));
    if let Err(error) = fs::write(&tmp, &bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    Ok(())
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
    use crate::sys::HostCpuTicks;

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
    fn parse_load_policies() {
        assert_eq!(LoadPolicy::parse("hybrid").unwrap(), LoadPolicy::Hybrid);
        assert_eq!(LoadPolicy::parse("MANAGED").unwrap(), LoadPolicy::Managed);
        assert_eq!(LoadPolicy::parse("Host").unwrap(), LoadPolicy::Host);
        assert!(LoadPolicy::parse("other").is_err());
        assert_eq!(
            LoadPolicy::from_json(&serde_json::json!({})).unwrap(),
            LoadPolicy::Hybrid
        );
        assert_eq!(
            LoadPolicy::from_json(&serde_json::json!({"loadPolicy": "managed"})).unwrap(),
            LoadPolicy::Managed
        );
        assert!(LoadPolicy::from_json(&serde_json::json!({"loadPolicy": 123})).is_err());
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
    fn persist_round_trip_preserves_unrelated_and_policy_keys() {
        let dir = std::env::temp_dir().join(format!("pi-famulus-load-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("config.json"),
            r#"{"maxAgents":9,"unrelated":true,"managerPath":"/tmp/m"}"#,
        )
        .unwrap();
        assert_eq!(max_load(&dir).unwrap(), MaxLoadSetting::Auto);
        assert_eq!(load_policy(&dir).unwrap(), LoadPolicy::Hybrid);
        set_max_load(&dir, MaxLoadSetting::Value(4.0)).unwrap();
        set_load_policy(&dir, LoadPolicy::Managed).unwrap();
        let value = config_value(&dir.join("config.json")).unwrap();
        assert_eq!(value["maxLoad"], 4.0);
        assert_eq!(value["loadPolicy"], "managed");
        assert_eq!(value["maxAgents"], 9);
        assert_eq!(value["unrelated"], true);
        assert_eq!(
            load_config(&dir),
            (MaxLoadSetting::Value(4.0), LoadPolicy::Managed)
        );
        set_max_load(&dir, MaxLoadSetting::Off).unwrap();
        let value = config_value(&dir.join("config.json")).unwrap();
        assert!(value["maxLoad"].is_null());
        assert_eq!(value["loadPolicy"], "managed");
        set_max_load(&dir, MaxLoadSetting::Auto).unwrap();
        let value = config_value(&dir.join("config.json")).unwrap();
        assert_eq!(value["maxLoad"], 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn virtual_load_holds_during_startup_then_decays_to_zero() {
        assert_eq!(virtual_remaining(1000, 1000), 1.0);
        assert_eq!(virtual_remaining(1000, 2500), 1.0);
        assert_eq!(virtual_remaining(1000, 4000), 1.0);
        // Halfway between STARTUP_HOLD_MS (3s) and VIRTUAL_LOAD_DECAY_MS (15s) = 9s
        assert!((virtual_remaining(0, 9_000) - 0.5).abs() < 1e-9);
        assert_eq!(virtual_remaining(0, 15_000), 0.0);
        assert_eq!(virtual_remaining(0, 20_000), 0.0);
    }

    #[test]
    fn host_cpu_tracker_handles_deltas_wrapping_and_ewma() {
        let mut tracker = HostCpuTracker::default();
        let t1 = HostCpuTicks {
            user: u32::MAX as u64 - 10,
            system: 0,
            nice: 0,
            idle: 100,
            wraps_u32: true,
        };
        assert_eq!(tracker.update(Some(t1), 10), None);
        // 50 busy ticks wrapped across u32::MAX, 50 idle ticks -> 50% of 10 cores = 5.0
        let t2 = HostCpuTicks {
            user: 39,
            system: 0,
            nice: 0,
            idle: 150,
            wraps_u32: true,
        };
        let c1 = tracker.update(Some(t2), 10).unwrap();
        assert!((c1 - 5.0).abs() < 1e-9, "c1={c1}");
        // Next interval: 100% busy (10.0 cores) -> EWMA = 0.65 * 10 + 0.35 * 5 = 8.25
        let t3 = HostCpuTicks {
            user: 139,
            system: 0,
            nice: 0,
            idle: 150,
            wraps_u32: true,
        };
        let c2 = tracker.update(Some(t3), 10).unwrap();
        assert!((c2 - 8.25).abs() < 1e-9, "c2={c2}");
    }

    #[test]
    fn calibrated_host_load_ignores_macos_iowait_inflation_until_cpu_saturated() {
        // High loadavg (15.7) with low actual CPU (1.8 / 10 cores) -> trust CPU (1.8)
        assert!((calibrated_host_load(15.7, Some(1.8), 10) - 1.8).abs() < 1e-9);
        // High loadavg (15.7) with genuinely saturated CPU (9.0 / 10 >= 85%) -> max(9.0, 15.7)
        assert!((calibrated_host_load(15.7, Some(9.0), 10) - 15.7).abs() < 1e-9);
        // Saturated CPU (9.2) before loadavg catches up (3.0) -> 9.2
        assert!((calibrated_host_load(3.0, Some(9.2), 10) - 9.2).abs() < 1e-9);
        // No host CPU sample yet -> fallback to load_1m
        assert!((calibrated_host_load(6.5, None, 10) - 6.5).abs() < 1e-9);
    }

    #[test]
    fn compute_managed_load_mixes_measured_and_unsampled_live_shells() {
        let shells = [
            // Idle sampled dev server: 0.5% -> 0.005 cores
            ManagedShellSample {
                started_at: 0,
                live_cpu_percent: Some(0.5),
                live_cpu_stale: false,
                lightweight: false,
            },
            // Heavy sampled build: 350% -> 3.5 cores
            ManagedShellSample {
                started_at: 0,
                live_cpu_percent: Some(350.0),
                live_cpu_stale: false,
                lightweight: false,
            },
            // Fresh unsampled heavy shell: 1.0 virtual core
            ManagedShellSample {
                started_at: 9_000,
                live_cpu_percent: None,
                live_cpu_stale: false,
                lightweight: false,
            },
            // Fresh unsampled lightweight command (`ls`): 0.0 virtual core
            ManagedShellSample {
                started_at: 9_500,
                live_cpu_percent: None,
                live_cpu_stale: false,
                lightweight: true,
            },
        ];
        let b = compute_managed_load(&shells, 10_000, false);
        assert!((b.measured_cores - 3.505).abs() < 1e-9);
        assert!((b.virtual_cores - 1.0).abs() < 1e-9);
        assert!((b.total() - 4.505).abs() < 1e-9);

        let suppressed = compute_managed_load(&shells, 10_000, true);
        assert!((suppressed.measured_cores - 3.505).abs() < 1e-9);
        assert_eq!(suppressed.virtual_cores, 0.0);
    }

    #[test]
    fn hybrid_policy_handles_idle_shells_heavy_managed_and_host_overload() {
        let base = LoadSnapshot {
            policy: LoadPolicy::Hybrid,
            host_load: 1.8,
            managed_load: 0.01,
            virtual_load: 0.0,
            max_load: Some(10.0),
            running_managed_shells: 3,
            host_pinned: false,
        };
        // Normal host + idle managed shells -> nice 0
        assert_eq!(base.admit(false, false), Admit::Run { nice: 0 });

        // Host overloaded (14.0), but our 3 shells are idle (0.01 < floor 2.0) -> renice, do NOT queue!
        let host_busy_idle_managed = LoadSnapshot {
            host_load: 14.0,
            ..base
        };
        assert_eq!(
            host_busy_idle_managed.admit(false, false),
            Admit::Run { nice: 10 }
        );

        // Host overloaded (14.0) AND our shells consume >= floor (2.0) -> queue heavy shells!
        let host_busy_active_managed = LoadSnapshot {
            host_load: 14.0,
            managed_load: 2.0,
            ..base
        };
        assert_eq!(host_busy_active_managed.admit(false, false), Admit::Queue);
        // Lightweight commands (`ls`, `cat`, `ps`) are NEVER queued, only reniced!
        assert_eq!(
            host_busy_active_managed.admit(false, true),
            Admit::Run { nice: 10 }
        );

        // Host idle (2.0), but our own shells hit maxLoad (10.0) -> queue heavy immediately!
        let managed_saturated = LoadSnapshot {
            host_load: 2.0,
            managed_load: 10.0,
            ..base
        };
        assert_eq!(managed_saturated.admit(false, false), Admit::Queue);
        assert_eq!(
            managed_saturated.admit(false, true),
            Admit::Run { nice: 10 }
        );

        // Deadlock guard & monitor exemption still hold
        assert_eq!(
            LoadSnapshot {
                running_managed_shells: 0,
                ..host_busy_active_managed
            }
            .admit(false, false),
            Admit::Run { nice: 10 }
        );
        assert_eq!(
            host_busy_active_managed.admit(true, false),
            Admit::Run { nice: 10 }
        );
    }

    #[test]
    fn managed_and_host_policies_behave_as_specified() {
        // Managed policy: never queues on host overload alone, only renices
        let managed_host_hot = LoadSnapshot {
            policy: LoadPolicy::Managed,
            host_load: 20.0,
            managed_load: 4.0,
            virtual_load: 0.0,
            max_load: Some(10.0),
            running_managed_shells: 3,
            host_pinned: false,
        };
        assert_eq!(
            managed_host_hot.admit(false, false),
            Admit::Run { nice: 10 }
        );
        assert_eq!(
            LoadSnapshot {
                managed_load: 10.0,
                ..managed_host_hot
            }
            .admit(false, false),
            Admit::Queue
        );

        // Host policy: queues whenever host_effective >= maxLoad (even if managed_load is 0)
        let host_policy_hot = LoadSnapshot {
            policy: LoadPolicy::Host,
            host_load: 10.0,
            managed_load: 0.0,
            virtual_load: 0.0,
            max_load: Some(10.0),
            running_managed_shells: 1,
            host_pinned: false,
        };
        assert_eq!(host_policy_hot.admit(false, false), Admit::Queue);
        assert_eq!(host_policy_hot.admit(false, true), Admit::Run { nice: 10 });

        // Off disables both queueing and renice
        assert_eq!(
            LoadSnapshot {
                max_load: None,
                ..host_policy_hot
            }
            .admit(false, false),
            Admit::Run { nice: 0 }
        );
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
