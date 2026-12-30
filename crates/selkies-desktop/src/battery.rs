//! Battery and AC adapter reader backed by Linux `sysfs` (`/sys/class/power_supply/`).
//!
//! Reads battery charge, charging/AC status, and optional time remaining
//! without requiring UPower or D-Bus, so isolated `selkies session`
//! environments and containers with host sysfs expose accurate battery status while
//! headless hosts without system batteries stay idle with no wake-up timer.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::i18n::{tr, trf};

/// Default sysfs root for power supplies.
const SYSFS_POWER_SUPPLY: &str = "/sys/class/power_supply";
/// How often sysfs is polled when at least one system battery exists.
const POLL_INTERVAL: Duration = Duration::from_secs(20);
/// Low-battery warning threshold while discharging (percent, inclusive).
pub const LOW_PERCENT: u8 = 15;

/// Aggregate battery/AC state for the panel indicator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatteryStatus {
    /// At least one system battery is actively charging.
    Charging,
    /// Running on battery (discharging).
    Discharging,
    /// Connected to AC (or charging is paused/inhibited), not actively charging or full.
    PluggedIn,
    /// Battery is full.
    Full,
}

/// Snapshot of system battery status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatteryInfo {
    /// Aggregate state of charge in percent (0 to 100).
    pub percent: u8,
    /// Aggregate charging or AC status.
    pub status: BatteryStatus,
    /// Whether charging is inhibited or limited while plugged in (for example,
    /// Chromebook `inhibit-charge` or charge thresholds reporting `Discharging` /
    /// `Not charging` while AC is online).
    pub charge_inhibited: bool,
    /// Estimated minutes until full (when charging) or empty (when discharging),
    /// omitted when rate information is unavailable.
    pub time_remaining_mins: Option<u32>,
}

impl BatteryInfo {
    /// Whether the battery is discharging at or below [`LOW_PERCENT`].
    pub fn is_low(self) -> bool {
        self.status == BatteryStatus::Discharging && self.percent <= LOW_PERCENT
    }

    /// Localized human-readable status label.
    pub fn status_label(self) -> &'static str {
        match self.status {
            BatteryStatus::Charging => tr("Charging"),
            BatteryStatus::Discharging => tr("Discharging"),
            BatteryStatus::PluggedIn => {
                if self.charge_inhibited {
                    tr("Plugged in (charge inhibited)")
                } else {
                    tr("Plugged in")
                }
            }
            BatteryStatus::Full => tr("Full"),
        }
    }

    /// Localized time-remaining string (for example, `1h 25m remaining` or `35m until full`).
    pub fn time_label(self) -> Option<String> {
        let mins = self.time_remaining_mins?;
        let duration = format_duration(mins);
        match self.status {
            BatteryStatus::Charging => Some(trf("{time} until full", &[("time", &duration)])),
            BatteryStatus::Discharging => Some(trf("{time} remaining", &[("time", &duration)])),
            BatteryStatus::PluggedIn | BatteryStatus::Full => None,
        }
    }

    /// Concise single-line summary for tooltips and accessibility text.
    pub fn summary(self) -> String {
        let base = format!("{}% · {}", self.percent, self.status_label());
        match self.time_label() {
            Some(time) => format!("{base} · {time}"),
            None => base,
        }
    }
}

/// Formats minutes as `Xh Ym` or `Ym`.
fn format_duration(mins: u32) -> String {
    let hours = mins / 60;
    let rem = mins % 60;
    if hours > 0 {
        format!("{hours}h {rem:02}m")
    } else {
        format!("{rem}m")
    }
}

/// Polls Linux `sysfs` on a 20-second cadence when at least one system battery is present.
pub struct Battery {
    root: PathBuf,
    last_poll: Option<Instant>,
    seen: bool,
}

impl Battery {
    /// Creates a reader targeting `/sys/class/power_supply`.
    pub fn new() -> Battery {
        Self::with_root(PathBuf::from(SYSFS_POWER_SUPPLY))
    }

    /// Creates a reader targeting a custom sysfs directory (for tests).
    pub fn with_root(root: PathBuf) -> Battery {
        Battery {
            root,
            last_poll: None,
            seen: false,
        }
    }

    /// Clears cached poll timing so the next `poll` reads sysfs immediately.
    pub fn reset(&mut self) {
        self.last_poll = None;
        self.seen = false;
    }

    /// Polls sysfs when due.
    ///
    /// Returns `None` when no poll was due, `Some(None)` when a poll ran and
    /// found no usable system battery, and `Some(Some(info))` when a poll ran
    /// and found a battery.
    pub fn poll(&mut self, now: Instant) -> Option<Option<BatteryInfo>> {
        if let Some(last) = self.last_poll
            && (!self.seen || now.duration_since(last) < POLL_INTERVAL)
        {
            return None;
        }
        self.last_poll = Some(now);
        let reading = read_from(&self.root);
        if reading.is_some() {
            self.seen = true;
        }
        Some(reading)
    }

    /// Next instant `poll` has work to do, or `None` when no system battery has been seen.
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        let Some(last) = self.last_poll else {
            return Some(now);
        };
        if self.seen {
            Some(last + POLL_INTERVAL)
        } else {
            None
        }
    }
}

/// Parsed sysfs `status` string for a single battery entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RawStatus {
    Charging,
    Discharging,
    NotCharging,
    Full,
    Unknown,
}

/// Raw sysfs properties read for a single system battery entry.
#[derive(Clone, Copy, Debug)]
struct RawBattery {
    capacity: Option<u8>,
    raw_status: RawStatus,
    charge_inhibited: bool,
    charge_control_end_threshold: Option<u8>,
    energy_now: Option<u64>,
    energy_full: Option<u64>,
    charge_now: Option<u64>,
    charge_full: Option<u64>,
    voltage_now: Option<u64>,
    power_now: Option<u64>,
    current_now: Option<u64>,
}

impl RawBattery {
    /// Percentage from `capacity`, or falling back to energy/charge ratios.
    fn percent(&self) -> Option<u8> {
        if let Some(cap) = self.capacity {
            return Some(cap);
        }
        if let (Some(now), Some(full)) = (self.energy_now, self.energy_full)
            && full > 0
        {
            return Some(rounded_percent(u128::from(now), u128::from(full)));
        }
        if let (Some(now), Some(full)) = (self.charge_now, self.charge_full)
            && full > 0
        {
            return Some(rounded_percent(u128::from(now), u128::from(full)));
        }
        None
    }

    /// `(now_uwh, full_uwh)` when energy (or charge + voltage) can be expressed in µWh.
    fn energy_uwh(&self) -> Option<(u128, u128)> {
        if let Some(full) = self.energy_full.filter(|&f| f > 0) {
            let now = self.energy_now.or_else(|| {
                self.capacity
                    .and_then(|c| u64::try_from(u128::from(full) * u128::from(c) / 100).ok())
            })?;
            return Some((u128::from(now), u128::from(full)));
        }
        if let (Some(full), Some(voltage)) = (
            self.charge_full.filter(|&f| f > 0),
            self.voltage_now.filter(|&v| v > 0),
        ) {
            let now = self.charge_now.or_else(|| {
                self.capacity
                    .and_then(|c| u64::try_from(u128::from(full) * u128::from(c) / 100).ok())
            })?;
            let e_now = u128::from(now) * u128::from(voltage) / 1_000_000;
            let e_full = u128::from(full) * u128::from(voltage) / 1_000_000;
            if e_full > 0 {
                return Some((e_now, e_full));
            }
        }
        None
    }

    /// `(now_uah, full_uah)` when charge can be expressed in µAh.
    fn charge_uah(&self) -> Option<(u128, u128)> {
        let full = self.charge_full.filter(|&f| f > 0)?;
        let now = self.charge_now.or_else(|| {
            self.capacity
                .and_then(|c| u64::try_from(u128::from(full) * u128::from(c) / 100).ok())
        })?;
        Some((u128::from(now), u128::from(full)))
    }

    /// Whether a measurable power or current rate is available for this battery.
    fn has_rate(&self) -> bool {
        self.power_uw().is_some() || self.current_now.is_some_and(|c| c > 0)
    }

    /// Power rate in µW, directly from `power_now` or `current_now * voltage_now`.
    fn power_uw(&self) -> Option<u128> {
        if let Some(p) = self.power_now.filter(|&p| p > 0) {
            return Some(u128::from(p));
        }
        if let (Some(c), Some(v)) = (
            self.current_now.filter(|&c| c > 0),
            self.voltage_now.filter(|&v| v > 0),
        ) {
            let uw = u128::from(c) * u128::from(v) / 1_000_000;
            if uw > 0 {
                return Some(uw);
            }
        }
        None
    }
}

fn rounded_percent(now: u128, full: u128) -> u8 {
    u8::try_from(((now * 100 + full / 2) / full).min(100)).unwrap_or(100)
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// Reads a signed integer sysfs file and returns its unsigned magnitude, since
/// some battery drivers report discharging `current_now` or `power_now` as negative.
fn read_u64_abs(path: &Path) -> Option<u64> {
    read_trimmed(path)?.parse::<i64>().ok().map(i64::unsigned_abs)
}

fn parse_raw_status(text: &str) -> RawStatus {
    match text.trim().to_ascii_lowercase().as_str() {
        "charging" => RawStatus::Charging,
        "discharging" => RawStatus::Discharging,
        "not charging" => RawStatus::NotCharging,
        "full" => RawStatus::Full,
        _ => RawStatus::Unknown,
    }
}

/// Parses a `charge_behaviour` sysfs value, checking whether `[inhibit-charge]` /
/// `[inhibit-charge-awake]` (or bare `inhibit-charge` / `inhibit-charge-awake`) is selected.
fn is_charge_inhibited(text: &str) -> bool {
    let trimmed = text.trim();
    let active = if let Some(start) = trimmed.find('[')
        && let Some(end) = trimmed[start + 1..].find(']')
    {
        &trimmed[start + 1..start + 1 + end]
    } else {
        trimmed
    };
    active.eq_ignore_ascii_case("inhibit-charge") || active.eq_ignore_ascii_case("inhibit-charge-awake")
}

/// Reads and aggregates system batteries and external power supplies under `root`.
pub fn read_from(root: &Path) -> Option<BatteryInfo> {
    let entries = fs::read_dir(root).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    let mut saw_ac = false;
    let mut any_ac_online = false;
    let mut batteries = Vec::new();

    for dir in dirs {
        let Some(kind) = read_trimmed(&dir.join("type")) else {
            continue;
        };
        if kind != "Battery" {
            if read_trimmed(&dir.join("scope")).as_deref() == Some("Device") {
                continue;
            }
            // Note: output-only USB port controllers (e.g. `ucs1002`) without `scope = Device`
            // also expose `type = USB` with `online = 1`, which cannot be distinguished here
            // from USB-C PD chargers (`tcpm`).
            let online = read_trimmed(&dir.join("online"));
            if kind == "Mains" || online.is_some() {
                saw_ac = true;
                if online
                    .as_deref()
                    .and_then(|s| s.parse::<u32>().ok())
                    .is_some_and(|v| v > 0)
                {
                    any_ac_online = true;
                }
            }
            continue;
        }
        if read_trimmed(&dir.join("scope")).as_deref() == Some("Device") {
            continue;
        }
        if let Some(present) = read_trimmed(&dir.join("present"))
            && present != "1"
        {
            continue;
        }

        let raw = RawBattery {
            capacity: read_trimmed(&dir.join("capacity"))
                .and_then(|s| s.parse::<i64>().ok())
                .and_then(|v| u8::try_from(v.clamp(0, 100)).ok()),
            raw_status: read_trimmed(&dir.join("status"))
                .map(|s| parse_raw_status(&s))
                .unwrap_or(RawStatus::Unknown),
            charge_inhibited: read_trimmed(&dir.join("charge_behaviour"))
                .is_some_and(|s| is_charge_inhibited(&s)),
            charge_control_end_threshold: read_trimmed(&dir.join("charge_control_end_threshold"))
                .and_then(|s| s.parse::<i64>().ok())
                .and_then(|v| u8::try_from(v.clamp(0, 100)).ok()),
            energy_now: read_u64_abs(&dir.join("energy_now")),
            energy_full: read_u64_abs(&dir.join("energy_full")),
            charge_now: read_u64_abs(&dir.join("charge_now")),
            charge_full: read_u64_abs(&dir.join("charge_full")),
            voltage_now: read_u64_abs(&dir.join("voltage_now")),
            power_now: read_u64_abs(&dir.join("power_now")),
            current_now: read_u64_abs(&dir.join("current_now")),
        };

        if raw.percent().is_some() {
            batteries.push(raw);
        }
    }

    if batteries.is_empty() {
        return None;
    }

    let ac_online = saw_ac.then_some(any_ac_online);
    let percent = aggregate_percent(&batteries);
    let (status, charge_inhibited) = aggregate_status(&batteries, ac_online, percent);
    let time_remaining_mins = estimate_time_remaining(&batteries, status);

    Some(BatteryInfo {
        percent,
        status,
        charge_inhibited,
        time_remaining_mins,
    })
}

/// Aggregates state-of-charge percentage across one or more system batteries.
///
/// Prefers total `energy_now / energy_full` (in µWh), then `charge_now / charge_full`
/// (in µAh), and falls back to the unweighted mean of reported `capacity` values.
fn aggregate_percent(batteries: &[RawBattery]) -> u8 {
    if batteries.len() == 1 {
        return batteries[0].percent().unwrap_or(0);
    }

    let energies: Option<Vec<(u128, u128)>> = batteries.iter().map(RawBattery::energy_uwh).collect();
    if let Some(list) = energies {
        let now: u128 = list.iter().map(|(n, _)| *n).sum();
        let full: u128 = list.iter().map(|(_, f)| *f).sum();
        if full > 0 {
            return rounded_percent(now, full);
        }
    }

    let charges: Option<Vec<(u128, u128)>> = batteries.iter().map(RawBattery::charge_uah).collect();
    if let Some(list) = charges {
        let now: u128 = list.iter().map(|(n, _)| *n).sum();
        let full: u128 = list.iter().map(|(_, f)| *f).sum();
        if full > 0 {
            return rounded_percent(now, full);
        }
    }

    let sum: u32 = batteries
        .iter()
        .filter_map(RawBattery::percent)
        .map(u32::from)
        .sum();
    let len = u32::try_from(batteries.len()).unwrap_or(u32::MAX);
    u8::try_from(((sum + len / 2) / len).min(100)).unwrap_or(100)
}

/// Resolves aggregate charging status and `charge_inhibited` from battery states and AC online state.
///
/// `Charging` takes precedence. When AC is explicitly online (`Some(true)`), full batteries report
/// `Full`; an inhibited or idle/`Not charging` battery reports `PluggedIn` (marking `inhibited`
/// when `charge_behaviour` is `inhibit-charge` or `inhibit-charge-awake`, when a battery reaches
/// `charge_control_end_threshold`, or when charging is paused below 99%), whereas a battery
/// actively discharging with a measurable rate and no inhibition or threshold limit reports
/// `Discharging` so weak-charger drain still triggers low-battery warnings and time estimates. When
/// AC is explicitly offline (`Some(false)`), `Not charging` does not infer `PluggedIn`.
fn aggregate_status(batteries: &[RawBattery], ac_online: Option<bool>, percent: u8) -> (BatteryStatus, bool) {
    let any_charging = batteries.iter().any(|b| b.raw_status == RawStatus::Charging);
    let any_discharging = batteries.iter().any(|b| b.raw_status == RawStatus::Discharging);
    let any_not_charging = batteries.iter().any(|b| b.raw_status == RawStatus::NotCharging);
    let all_full = batteries.iter().all(|b| b.raw_status == RawStatus::Full);
    let inhibit_flag = batteries.iter().any(|b| b.charge_inhibited);

    if any_charging {
        return (BatteryStatus::Charging, false);
    }

    if ac_online == Some(true) {
        if all_full {
            return (BatteryStatus::Full, false);
        }
        let threshold_reached = batteries.iter().any(|b| {
            b.raw_status == RawStatus::Discharging
                && b.charge_control_end_threshold
                    .is_some_and(|t| b.percent().is_some_and(|p| p >= t))
        });
        let active_drain = any_discharging
            && !inhibit_flag
            && !threshold_reached
            && batteries
                .iter()
                .any(|b| b.raw_status == RawStatus::Discharging && b.has_rate());
        if active_drain {
            return (BatteryStatus::Discharging, false);
        }
        let inhibited =
            inhibit_flag || threshold_reached || any_discharging || (any_not_charging && percent < 99);
        return (BatteryStatus::PluggedIn, inhibited);
    }

    if any_discharging {
        (BatteryStatus::Discharging, false)
    } else if all_full {
        (BatteryStatus::Full, false)
    } else if (any_not_charging || inhibit_flag) && ac_online != Some(false) {
        (BatteryStatus::PluggedIn, inhibit_flag)
    } else {
        (BatteryStatus::Discharging, false)
    }
}

/// Estimates minutes until empty or full across `batteries`.
///
/// Uses energy/power (`µWh / µW`, or `charge * voltage` when energy/power are absent).
/// Omits estimates when batteries have conflicting charge/discharge directions, when
/// any battery in the active direction lacks energy/power/voltage, when total power is
/// below the noise floor (`10_000` µW = 10 mW), or when the estimate reaches 100 hours
/// (`6_000` minutes) or more.
fn estimate_time_remaining(batteries: &[RawBattery], status: BatteryStatus) -> Option<u32> {
    if !matches!(status, BatteryStatus::Charging | BatteryStatus::Discharging) {
        return None;
    }
    if status == BatteryStatus::Charging && batteries.iter().any(|b| b.raw_status == RawStatus::Discharging) {
        return None;
    }

    let active_raw = match status {
        BatteryStatus::Charging => RawStatus::Charging,
        BatteryStatus::Discharging => RawStatus::Discharging,
        _ => return None,
    };

    let mut total_energy_uwh: u128 = 0;
    let mut total_power_uw: u128 = 0;
    for bat in batteries {
        if status == BatteryStatus::Charging && bat.raw_status != RawStatus::Charging {
            continue;
        }
        let (e_now, e_full) = bat.energy_uwh()?;
        total_energy_uwh += match status {
            BatteryStatus::Discharging => e_now,
            BatteryStatus::Charging => e_full.saturating_sub(e_now),
            _ => 0,
        };
        if let Some(p) = bat.power_uw() {
            total_power_uw += p;
        } else if bat.raw_status == active_raw {
            return None;
        }
    }
    if total_energy_uwh > 0 && total_power_uw >= 10_000 {
        let hours = total_energy_uwh as f64 / total_power_uw as f64;
        if hours > 0.0 && hours < 100.0 {
            return Some((hours * 60.0).round().clamp(1.0, 6_000.0) as u32);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_supply(root: &Path, name: &str, files: &[(&str, &str)]) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        for (k, v) in files {
            fs::write(dir.join(k), format!("{v}\n")).unwrap();
        }
    }

    #[test]
    fn missing_directory_returns_none_and_no_deadline() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist");
        let mut reader = Battery::with_root(missing);
        let now = Instant::now();
        assert_eq!(reader.deadline(now), Some(now));
        assert_eq!(reader.poll(now), Some(None));
        assert_eq!(reader.deadline(now), None);
        assert_eq!(reader.poll(now + Duration::from_secs(60)), None);
    }

    #[test]
    fn normal_discharging_with_time_remaining() {
        let tmp = TempDir::new().unwrap();
        write_supply(tmp.path(), "AC", &[("type", "Mains"), ("online", "0")]);
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Discharging"),
                ("capacity", "42"),
                ("energy_now", "21000000"),
                ("energy_full", "50000000"),
                ("power_now", "10500000"),
            ],
        );

        let info = read_from(tmp.path()).expect("battery reading");
        assert_eq!(info.percent, 42);
        assert_eq!(info.status, BatteryStatus::Discharging);
        assert!(!info.charge_inhibited);
        assert_eq!(info.time_remaining_mins, Some(120));
    }

    #[test]
    fn charging_computes_time_until_full() {
        let tmp = TempDir::new().unwrap();
        write_supply(tmp.path(), "ADP1", &[("type", "Mains"), ("online", "1")]);
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Charging"),
                ("charge_now", "3000000"),
                ("charge_full", "4000000"),
                ("current_now", "2000000"),
                ("voltage_now", "12000000"),
            ],
        );

        let info = read_from(tmp.path()).expect("battery reading");
        assert_eq!(info.percent, 75);
        assert_eq!(info.status, BatteryStatus::Charging);
        assert!(!info.charge_inhibited);
        assert_eq!(info.time_remaining_mins, Some(30));
    }

    #[test]
    fn ac_online_with_discharging_or_inhibit_charge_reads_as_plugged_in() {
        let tmp = TempDir::new().unwrap();
        write_supply(tmp.path(), "AC0", &[("type", "Mains"), ("online", "1")]);
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Discharging"),
                ("capacity", "60"),
                ("charge_behaviour", "auto [inhibit-charge] force-discharge"),
            ],
        );

        let info = read_from(tmp.path()).expect("battery reading");
        assert_eq!(info.percent, 60);
        assert_eq!(info.status, BatteryStatus::PluggedIn);
        assert!(info.charge_inhibited);
        assert!(!info.is_low());
        assert_eq!(info.time_remaining_mins, None);
    }

    #[test]
    fn peripheral_device_scope_and_absent_batteries_are_filtered() {
        let tmp = TempDir::new().unwrap();
        write_supply(
            tmp.path(),
            "hid-112233-battery",
            &[
                ("type", "Battery"),
                ("scope", "Device"),
                ("present", "1"),
                ("status", "Discharging"),
                ("capacity", "20"),
            ],
        );
        write_supply(
            tmp.path(),
            "BAT1",
            &[
                ("type", "Battery"),
                ("present", "0"),
                ("status", "Unknown"),
                ("capacity", "0"),
            ],
        );

        assert_eq!(read_from(tmp.path()), None);

        // Absent `present` and absent `scope` is accepted as a system battery.
        write_supply(
            tmp.path(),
            "BAT0",
            &[("type", "Battery"), ("status", "Discharging"), ("capacity", "12")],
        );
        let info = read_from(tmp.path()).expect("system battery");
        assert_eq!(info.percent, 12);
        assert!(info.is_low());
        assert_eq!(info.time_remaining_mins, None);
    }

    #[test]
    fn multi_battery_aggregates_by_energy_totals() {
        let tmp = TempDir::new().unwrap();
        write_supply(tmp.path(), "AC", &[("type", "Mains"), ("online", "0")]);
        // BAT0: 40 Wh / 50 Wh (80%), BAT1: 10 Wh / 50 Wh (20%) -> total 50 Wh / 100 Wh (50%).
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Discharging"),
                ("capacity", "80"),
                ("energy_now", "40000000"),
                ("energy_full", "50000000"),
                ("power_now", "10000000"),
            ],
        );
        write_supply(
            tmp.path(),
            "BAT1",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Not charging"),
                ("capacity", "20"),
                ("energy_now", "10000000"),
                ("energy_full", "50000000"),
                ("power_now", "0"),
            ],
        );

        let info = read_from(tmp.path()).expect("aggregated battery");
        assert_eq!(info.percent, 50);
        assert_eq!(info.status, BatteryStatus::Discharging);
        assert_eq!(info.time_remaining_mins, Some(300));
    }

    #[test]
    fn polling_schedules_wakeup_only_when_battery_present() {
        let tmp = TempDir::new().unwrap();
        write_supply(
            tmp.path(),
            "BAT0",
            &[("type", "Battery"), ("status", "Discharging"), ("capacity", "88")],
        );
        let mut reader = Battery::with_root(tmp.path().to_path_buf());
        let t0 = Instant::now();
        assert!(reader.poll(t0).is_some());
        assert_eq!(reader.deadline(t0), Some(t0 + POLL_INTERVAL));
        assert!(reader.poll(t0 + Duration::from_secs(5)).is_none());

        write_supply(
            tmp.path(),
            "BAT0",
            &[("type", "Battery"), ("status", "Discharging"), ("capacity", "85")],
        );
        let updated = reader.poll(t0 + POLL_INTERVAL).flatten().unwrap();
        assert_eq!(updated.percent, 85);
    }

    #[test]
    fn usb_pd_supply_counts_as_ac_online() {
        let tmp = TempDir::new().unwrap();
        write_supply(
            tmp.path(),
            "ucsi-source-psy-1",
            &[("type", "USB_PD"), ("online", "1")],
        );
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Not charging"),
                ("capacity", "80"),
            ],
        );
        let info = read_from(tmp.path()).expect("battery reading");
        assert_eq!(info.status, BatteryStatus::PluggedIn);
        assert!(info.charge_inhibited);
    }

    #[test]
    fn offline_mains_with_not_charging_does_not_report_plugged_in() {
        let tmp = TempDir::new().unwrap();
        write_supply(tmp.path(), "AC", &[("type", "Mains"), ("online", "0")]);
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Not charging"),
                ("capacity", "55"),
            ],
        );
        let info = read_from(tmp.path()).expect("battery reading");
        assert_eq!(info.status, BatteryStatus::Discharging);
        assert!(!info.charge_inhibited);
    }

    #[test]
    fn weak_charger_discharging_with_rate_preserves_low_warning_and_time() {
        let tmp = TempDir::new().unwrap();
        write_supply(tmp.path(), "AC", &[("type", "Mains"), ("online", "1")]);
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Discharging"),
                ("capacity", "10"),
                ("energy_now", "5000000"),
                ("energy_full", "50000000"),
                ("power_now", "5000000"),
            ],
        );
        let info = read_from(tmp.path()).expect("battery reading");
        assert_eq!(info.status, BatteryStatus::Discharging);
        assert!(!info.charge_inhibited);
        assert!(info.is_low());
        assert_eq!(info.time_remaining_mins, Some(60));
    }

    #[test]
    fn two_discharging_batteries_with_missing_rate_omit_time() {
        let tmp = TempDir::new().unwrap();
        write_supply(tmp.path(), "AC", &[("type", "Mains"), ("online", "0")]);
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("energy_now", "20000000"),
                ("energy_full", "50000000"),
                ("power_now", "10000000"),
            ],
        );
        write_supply(
            tmp.path(),
            "BAT1",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("energy_now", "20000000"),
                ("energy_full", "50000000"),
            ],
        );
        let info = read_from(tmp.path()).expect("battery reading");
        assert_eq!(info.status, BatteryStatus::Discharging);
        assert_eq!(info.time_remaining_mins, None);
    }

    #[test]
    fn mixed_charging_and_discharging_batteries_omit_time() {
        let tmp = TempDir::new().unwrap();
        write_supply(tmp.path(), "AC", &[("type", "Mains"), ("online", "1")]);
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Charging"),
                ("energy_now", "20000000"),
                ("energy_full", "50000000"),
                ("power_now", "15000000"),
            ],
        );
        write_supply(
            tmp.path(),
            "BAT1",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("energy_now", "30000000"),
                ("energy_full", "50000000"),
                ("power_now", "5000000"),
            ],
        );
        let info = read_from(tmp.path()).expect("battery reading");
        assert_eq!(info.status, BatteryStatus::Charging);
        assert_eq!(info.time_remaining_mins, None);
    }

    #[test]
    fn charge_and_current_without_voltage_omits_time_remaining() {
        let tmp = TempDir::new().unwrap();
        write_supply(tmp.path(), "AC", &[("type", "Mains"), ("online", "0")]);
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("charge_now", "2000000"),
                ("charge_full", "4000000"),
                ("current_now", "1000000"),
            ],
        );
        let info = read_from(tmp.path()).expect("battery reading");
        assert_eq!(info.percent, 50);
        assert_eq!(info.time_remaining_mins, None);
    }

    #[test]
    fn usb_c_pd_online_pps_and_avs_values_count_as_ac_online() {
        for online in ["2", "3"] {
            let tmp = TempDir::new().unwrap();
            write_supply(
                tmp.path(),
                "tcpm-source-psy-0",
                &[("type", "USB"), ("online", online)],
            );
            write_supply(
                tmp.path(),
                "BAT0",
                &[
                    ("type", "Battery"),
                    ("present", "1"),
                    ("status", "Not charging"),
                    ("capacity", "80"),
                ],
            );
            let info = read_from(tmp.path()).expect("battery reading");
            assert_eq!(info.status, BatteryStatus::PluggedIn);
            assert!(info.charge_inhibited);
        }
    }

    #[test]
    fn inhibit_charge_awake_and_end_threshold_report_plugged_in() {
        let tmp = TempDir::new().unwrap();
        write_supply(tmp.path(), "AC", &[("type", "Mains"), ("online", "1")]);
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Discharging"),
                ("capacity", "80"),
                ("power_now", "5000000"),
                ("charge_behaviour", "auto [inhibit-charge-awake]"),
            ],
        );
        let info = read_from(tmp.path()).expect("battery reading");
        assert_eq!(info.status, BatteryStatus::PluggedIn);
        assert!(info.charge_inhibited);

        let tmp2 = TempDir::new().unwrap();
        write_supply(tmp2.path(), "AC", &[("type", "Mains"), ("online", "1")]);
        write_supply(
            tmp2.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Discharging"),
                ("capacity", "80"),
                ("power_now", "5000000"),
                ("charge_control_end_threshold", "80"),
            ],
        );
        let info2 = read_from(tmp2.path()).expect("battery reading");
        assert_eq!(info2.status, BatteryStatus::PluggedIn);
        assert!(info2.charge_inhibited);
    }

    #[test]
    fn seen_battery_recovers_after_transient_empty_reading() {
        let tmp = TempDir::new().unwrap();
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Discharging"),
                ("capacity", "70"),
            ],
        );
        let mut reader = Battery::with_root(tmp.path().to_path_buf());
        let t0 = Instant::now();
        assert!(reader.poll(t0).flatten().is_some());

        // Simulate transient absence (e.g. during resume).
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "0"),
                ("status", "Unknown"),
                ("capacity", "0"),
            ],
        );
        assert_eq!(reader.poll(t0 + POLL_INTERVAL), Some(None));
        assert_eq!(reader.deadline(t0 + POLL_INTERVAL), Some(t0 + POLL_INTERVAL * 2));

        // Battery returns on the next poll.
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Discharging"),
                ("capacity", "68"),
            ],
        );
        let recovered = reader.poll(t0 + POLL_INTERVAL * 2).flatten().unwrap();
        assert_eq!(recovered.percent, 68);
    }

    #[test]
    fn multi_battery_charging_ignores_non_charging_battery_remaining_energy() {
        let tmp = TempDir::new().unwrap();
        write_supply(tmp.path(), "AC", &[("type", "Mains"), ("online", "1")]);
        // BAT0: 40 Wh / 50 Wh (charging at 10 W -> 10 Wh / 10 W = 60 mins).
        write_supply(
            tmp.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Charging"),
                ("capacity", "80"),
                ("energy_now", "40000000"),
                ("energy_full", "50000000"),
                ("power_now", "10000000"),
            ],
        );
        // BAT1: 40 Wh / 50 Wh held at threshold (`Not charging`, 0 W) should not inflate time-to-full.
        write_supply(
            tmp.path(),
            "BAT1",
            &[
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Not charging"),
                ("capacity", "80"),
                ("energy_now", "40000000"),
                ("energy_full", "50000000"),
                ("power_now", "0"),
            ],
        );

        let info = read_from(tmp.path()).expect("aggregated battery");
        assert_eq!(info.status, BatteryStatus::Charging);
        assert_eq!(info.time_remaining_mins, Some(60));
    }
}
