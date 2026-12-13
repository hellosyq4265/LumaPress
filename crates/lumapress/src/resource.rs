//! Resource Watcher: detects external workloads (live transcoding, high
//! external CPU usage) outside our own process tree, enforces daily allowed
//! running windows (`PauseReason::Scheduled`), and drives `PauseReason::AutoBusy`
//! with trigger hysteresis, cooldown, temporary ignore, and detector-failure
//! degradation.

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tokio::sync::{watch, Notify};

use crate::{
    app::App,
    model::AutoPausePolicy,
    pause::{AutoBusyStatus, PauseReason, QueueStatus},
    scheduler::{AutoInterruptPolicy, Scheduler},
};

const ERROR_DEGRADE_AFTER: Duration = Duration::from_secs(120);
const SCHEDULE_POLL: Duration = Duration::from_secs(30);

/// Minimal process record extracted from `/proc/<pid>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub comm: String,
    /// Executable basename from `cmdline` argv[0], used when `comm` is
    /// truncated to Linux's 15-byte `TASK_COMM_LEN - 1` limit.
    pub exe_name: Option<String>,
    pub cpu_ticks: u64,
    pub child_reaped_ticks: u64,
    pub start_time: u64,
}

/// Cumulative CPU jiffies from `/proc/stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuStat {
    pub total: u64,
    pub busy: u64,
}

/// One sampling snapshot fed into [`BusyTracker::step`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SampleSnapshot {
    pub matched_processes: Vec<String>,
    /// `None` when CPU detection is disabled; `Some(Err(..))` when `/proc/stat`
    /// could not be read/parsed so process detection can continue independently.
    pub system_cpu: Option<Result<CpuStat, String>>,
    pub own_cpu: HashMap<(u32, u64), u64>,
    pub self_reaped_ticks: u64,
    pub io_pressure_avg10: Option<f64>,
}

/// Parses `/proc/<pid>/stat` into `(pid, ppid, comm, cpu_ticks, child_reaped_ticks, start_time)`.
///
/// The process name inside `(...)` may contain spaces or nested parentheses,
/// so we locate the first `(` and the last `)` before parsing the remaining
/// whitespace-separated fields.
pub fn parse_proc_stat(content: &str) -> Option<(u32, u32, String, u64, u64, u64)> {
    let open = content.find('(')?;
    let close = content.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid: u32 = content[..open].trim().parse().ok()?;
    let comm = content[open + 1..close].to_string();
    let rest = content.get(close + 1..)?.trim_start();
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // Fields after `)`: 0=state, 1=ppid, ..., 11=utime, 12=stime, 13=cutime, 14=cstime, ..., 19=starttime.
    let ppid: u32 = fields.get(1)?.parse().ok()?;
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let cutime: u64 = fields.get(13)?.parse().ok()?;
    let cstime: u64 = fields.get(14)?.parse().ok()?;
    let start_time: u64 = fields.get(19)?.parse().ok()?;
    Some((
        pid,
        ppid,
        comm,
        utime.saturating_add(stime),
        cutime.saturating_add(cstime),
        start_time,
    ))
}

/// Parses the aggregate `cpu ...` line from `/proc/stat`.
pub fn parse_system_cpu_stat(content: &str) -> Option<CpuStat> {
    let line = content.lines().find(|l| l.starts_with("cpu "))?;
    let vals: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    if vals.len() < 4 {
        return None;
    }
    let user = vals[0];
    let nice = vals[1];
    let system = vals[2];
    let idle = vals[3];
    let iowait = vals.get(4).copied().unwrap_or(0);
    let irq = vals.get(5).copied().unwrap_or(0);
    let softirq = vals.get(6).copied().unwrap_or(0);
    let steal = vals.get(7).copied().unwrap_or(0);
    // `guest` and `guest_nice` (indices 8, 9) are already included in `user`/`nice`.
    let busy = user
        .saturating_add(nice)
        .saturating_add(system)
        .saturating_add(irq)
        .saturating_add(softirq)
        .saturating_add(steal);
    let total = busy.saturating_add(idle).saturating_add(iowait);
    Some(CpuStat { total, busy })
}

/// Computes external CPU percentage `(0..=100)` by subtracting `own_ticks_delta`
/// from the system busy delta.
pub fn compute_external_cpu_pct(
    prev_sys: CpuStat,
    curr_sys: CpuStat,
    own_ticks_delta: u64,
) -> Option<u8> {
    let total_delta = curr_sys.total.checked_sub(prev_sys.total)?;
    let busy_delta = curr_sys.busy.checked_sub(prev_sys.busy)?;
    if total_delta == 0 {
        return None;
    }
    let ext_busy = busy_delta.saturating_sub(own_ticks_delta);
    let pct = (ext_busy as f64 / total_delta as f64) * 100.0;
    Some(pct.round().clamp(0.0, 100.0) as u8)
}

/// Parses `some avg10=...` from `/proc/pressure/io`, rounded to 1 decimal place.
pub fn parse_psi_avg10(content: &str) -> Option<f64> {
    let line = content.lines().find(|l| l.starts_with("some "))?;
    for part in line.split_whitespace() {
        if let Some(v) = part.strip_prefix("avg10=") {
            let n: f64 = v.parse().ok()?;
            if n.is_finite() && n >= 0.0 {
                return Some((n * 10.0).round() / 10.0);
            }
        }
    }
    None
}

/// Returns whether local `hour` (0-23) falls inside `[start, end)`.
/// Supports wrap-around across midnight (e.g. `start = 23, end = 7`).
pub fn is_in_allowed_window(hour: u8, start: u8, end: u8) -> bool {
    if start == end {
        return true;
    }
    if start < end {
        hour >= start && hour < end
    } else {
        hour >= start || hour < end
    }
}

/// Builds our own process tree rooted at `self_pid` and returns:
/// `(matched_external_processes, own_cpu_ticks_by_pid_starttime)`.
pub fn inspect_entries(
    self_pid: u32,
    entries: &[ProcEntry],
    targets: &[String],
) -> (Vec<String>, HashMap<(u32, u64), u64>) {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for e in entries {
        children.entry(e.ppid).or_default().push(e.pid);
    }

    let mut own_tree = HashSet::new();
    let mut queue = VecDeque::from([self_pid]);
    while let Some(pid) = queue.pop_front() {
        if own_tree.insert(pid) {
            if let Some(kids) = children.get(&pid) {
                queue.extend(kids.iter().copied());
            }
        }
    }

    let mut own_cpu = HashMap::new();
    for e in entries {
        if own_tree.contains(&e.pid) {
            own_cpu.insert((e.pid, e.start_time), e.cpu_ticks);
        }
    }

    let normalized: HashSet<String> = targets
        .iter()
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if normalized.is_empty() {
        return (Vec::new(), own_cpu);
    }

    let mut matched = BTreeSet::new();
    for e in entries {
        if own_tree.contains(&e.pid) {
            continue;
        }
        let comm_lower = e.comm.to_ascii_lowercase();
        let exe_lower = e.exe_name.as_deref().map(str::to_ascii_lowercase);
        if normalized.contains(&comm_lower) {
            matched.insert(e.comm.clone());
        } else if let Some(ref exe) = exe_lower {
            if normalized.contains(exe) {
                matched.insert(e.exe_name.clone().unwrap_or_else(|| e.comm.clone()));
            }
        }
    }
    (matched.into_iter().collect(), own_cpu)
}

#[cfg(target_os = "linux")]
fn sample_snapshot(targets: &[String], need_cpu: bool) -> Result<SampleSnapshot, String> {
    let dir = std::fs::read_dir("/proc").map_err(|e| format!("无法读取 /proc：{e}"))?;
    let mut entries = Vec::new();
    for item in dir {
        let Ok(entry) = item else { continue };
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        let Ok(_pid) = s.parse::<u32>() else { continue };
        let path = entry.path();
        let Ok(stat) = std::fs::read_to_string(path.join("stat")) else {
            continue;
        };
        let Some((pid, ppid, comm, cpu_ticks, child_reaped_ticks, start_time)) =
            parse_proc_stat(&stat)
        else {
            continue;
        };
        let exe_name = if comm.len() >= 15 {
            std::fs::read(path.join("cmdline")).ok().and_then(|bytes| {
                let first = bytes.split(|&b| b == 0).next().unwrap_or(&[]);
                let arg0 = std::str::from_utf8(first).ok()?;
                std::path::Path::new(arg0)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_owned)
            })
        } else {
            None
        };
        entries.push(ProcEntry {
            pid,
            ppid,
            comm,
            exe_name,
            cpu_ticks,
            child_reaped_ticks,
            start_time,
        });
    }
    let self_pid = std::process::id();
    let self_reaped_ticks = entries
        .iter()
        .find(|e| e.pid == self_pid)
        .map(|e| e.child_reaped_ticks)
        .unwrap_or(0);
    let (matched_processes, own_cpu) = inspect_entries(self_pid, &entries, targets);
    let system_cpu = if need_cpu {
        Some(
            std::fs::read_to_string("/proc/stat")
                .map_err(|e| format!("无法读取 /proc/stat：{e}"))
                .and_then(|raw| {
                    parse_system_cpu_stat(&raw).ok_or_else(|| "无法解析 /proc/stat".to_string())
                }),
        )
    } else {
        None
    };
    let io_pressure_avg10 = std::fs::read_to_string("/proc/pressure/io")
        .ok()
        .and_then(|s| parse_psi_avg10(&s));
    Ok(SampleSnapshot {
        matched_processes,
        system_cpu,
        own_cpu,
        self_reaped_ticks,
        io_pressure_avg10,
    })
}

#[cfg(not(target_os = "linux"))]
fn sample_snapshot(_targets: &[String], _need_cpu: bool) -> Result<SampleSnapshot, String> {
    Ok(SampleSnapshot::default())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Idle,
    Suspected,
    Busy,
    Cooling { until: Instant, until_unix: i64 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrackerDecision {
    pub paused: bool,
    pub detail: Option<AutoBusyStatus>,
}

/// Pure hysteresis/cooldown state machine for `AutoBusy`.
#[derive(Debug)]
pub struct BusyTracker {
    phase: Phase,
    proc_hits: u32,
    cpu_busy: bool,
    cpu_hits: u32,
    last_matches: Vec<String>,
    last_ext_cpu_pct: Option<u8>,
    last_io_pressure: Option<f64>,
    prev_sys_cpu: Option<CpuStat>,
    prev_own_cpu: HashMap<(u32, u64), u64>,
    prev_reaped_ticks: Option<u64>,
    ignore: Option<(Instant, i64)>,
    error_since: Option<Instant>,
    cpu_error_since: Option<Instant>,
    last_error: Option<String>,
}

impl Default for BusyTracker {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            proc_hits: 0,
            cpu_busy: false,
            cpu_hits: 0,
            last_matches: Vec::new(),
            last_ext_cpu_pct: None,
            last_io_pressure: None,
            prev_sys_cpu: None,
            prev_own_cpu: HashMap::new(),
            prev_reaped_ticks: None,
            ignore: None,
            error_since: None,
            cpu_error_since: None,
            last_error: None,
        }
    }
}

impl BusyTracker {
    pub fn reset(&mut self) {
        self.phase = Phase::Idle;
        self.proc_hits = 0;
        self.cpu_busy = false;
        self.cpu_hits = 0;
        self.last_matches.clear();
        self.last_ext_cpu_pct = None;
        self.last_io_pressure = None;
        self.prev_sys_cpu = None;
        self.prev_own_cpu.clear();
        self.prev_reaped_ticks = None;
        self.error_since = None;
        self.cpu_error_since = None;
        self.last_error = None;
    }

    pub fn ignore_for(&mut self, now: Instant, now_unix: i64, secs: u64) {
        if secs == 0 {
            self.ignore = None;
        } else {
            self.ignore = Some((
                now + Duration::from_secs(secs),
                now_unix + i64::try_from(secs).unwrap_or(i64::MAX),
            ));
            self.reset();
        }
    }

    pub fn current_decision(&self, now: Instant) -> TrackerDecision {
        if let Some((until, until_unix)) = self.ignore {
            if now < until {
                return TrackerDecision {
                    paused: false,
                    detail: Some(AutoBusyStatus {
                        ignored_until: Some(until_unix),
                        ..Default::default()
                    }),
                };
            }
        }
        match self.phase {
            Phase::Busy => TrackerDecision {
                paused: true,
                detail: Some(AutoBusyStatus {
                    matched_processes: self.last_matches.clone(),
                    cooling_until: None,
                    ignored_until: None,
                    detector_error: self.last_error.clone(),
                    external_cpu_pct: self.last_ext_cpu_pct,
                    io_pressure_avg10: self.last_io_pressure,
                }),
            },
            Phase::Cooling { until_unix, .. } => TrackerDecision {
                paused: true,
                detail: Some(AutoBusyStatus {
                    matched_processes: self.last_matches.clone(),
                    cooling_until: Some(until_unix),
                    ignored_until: None,
                    detector_error: self.last_error.clone(),
                    external_cpu_pct: self.last_ext_cpu_pct,
                    io_pressure_avg10: self.last_io_pressure,
                }),
            },
            Phase::Idle | Phase::Suspected => TrackerDecision {
                paused: false,
                detail: self.last_error.as_ref().map(|err| AutoBusyStatus {
                    detector_error: Some(err.clone()),
                    ..Default::default()
                }),
            },
        }
    }

    pub fn step(
        &mut self,
        sample: Result<SampleSnapshot, String>,
        policy: &AutoPausePolicy,
        now: Instant,
        now_unix: i64,
    ) -> TrackerDecision {
        if let Some((until, _)) = self.ignore {
            if now >= until {
                self.ignore = None;
            }
        }
        if let Some((_, until_unix)) = self.ignore {
            return TrackerDecision {
                paused: false,
                detail: Some(AutoBusyStatus {
                    ignored_until: Some(until_unix),
                    ..Default::default()
                }),
            };
        }

        let snap = match sample {
            Ok(s) => {
                self.error_since = None;
                self.last_error = None;
                s
            }
            Err(err) => {
                let since = *self.error_since.get_or_insert(now);
                self.last_error = Some(err.clone());
                if now.duration_since(since) >= ERROR_DEGRADE_AFTER {
                    self.reset();
                    self.last_error = Some(err);
                    return self.current_decision(now);
                }
                return self.current_decision(now);
            }
        };

        // Update external CPU usage if enabled and system CPU stats are available.
        let mut ext_cpu_pct = None;
        if policy.cpu_enabled {
            match snap.system_cpu {
                Some(Ok(curr_sys)) => {
                    self.cpu_error_since = None;
                    if let Some(prev_sys) = self.prev_sys_cpu {
                        let mut own_delta = 0u64;
                        let mut disappeared_ticks = 0u64;
                        for (k, &curr_ticks) in &snap.own_cpu {
                            if let Some(&prev_ticks) = self.prev_own_cpu.get(k) {
                                own_delta =
                                    own_delta.saturating_add(curr_ticks.saturating_sub(prev_ticks));
                            } else {
                                // Newly spawned child in our tree: all its ticks occurred in this window.
                                own_delta = own_delta.saturating_add(curr_ticks);
                            }
                        }
                        for (k, &prev_ticks) in &self.prev_own_cpu {
                            if !snap.own_cpu.contains_key(k) {
                                disappeared_ticks = disappeared_ticks.saturating_add(prev_ticks);
                            }
                        }
                        if let Some(prev_reaped) = self.prev_reaped_ticks {
                            let reaped_delta = snap.self_reaped_ticks.saturating_sub(prev_reaped);
                            // Avoid double-counting ticks already accounted for while the child was alive.
                            own_delta = own_delta
                                .saturating_add(reaped_delta.saturating_sub(disappeared_ticks));
                        }
                        ext_cpu_pct = compute_external_cpu_pct(prev_sys, curr_sys, own_delta);
                    }
                    self.prev_sys_cpu = Some(curr_sys);
                    self.prev_own_cpu = snap.own_cpu;
                    self.prev_reaped_ticks = Some(snap.self_reaped_ticks);
                }
                Some(Err(err)) => {
                    let since = *self.cpu_error_since.get_or_insert(now);
                    self.last_error = Some(err);
                    if now.duration_since(since) >= ERROR_DEGRADE_AFTER {
                        self.cpu_busy = false;
                        self.cpu_hits = 0;
                        self.last_ext_cpu_pct = None;
                        self.prev_sys_cpu = None;
                        self.prev_own_cpu.clear();
                        self.prev_reaped_ticks = None;
                    }
                }
                None => {}
            }
        } else {
            self.prev_sys_cpu = None;
            self.prev_own_cpu.clear();
            self.prev_reaped_ticks = None;
            self.cpu_busy = false;
            self.cpu_hits = 0;
            self.cpu_error_since = None;
        }

        // Process signal.
        let proc_trigger_hits = policy.trigger_hits.max(1);
        if !snap.matched_processes.is_empty() {
            self.proc_hits = self.proc_hits.saturating_add(1);
            self.last_matches = snap.matched_processes;
        } else {
            self.proc_hits = 0;
            if matches!(self.phase, Phase::Idle | Phase::Suspected) {
                self.last_matches.clear();
            }
        }
        let proc_confirmed = self.proc_hits >= proc_trigger_hits;
        let proc_active = self.proc_hits > 0;

        // CPU signal with high/low hysteresis.
        let cpu_trigger_hits = policy.cpu_trigger_hits.max(1);
        if policy.cpu_enabled {
            if let Some(pct) = ext_cpu_pct {
                // Quantize to 5% buckets to avoid churning SSE on minor jitter.
                self.last_ext_cpu_pct = Some((pct / 5) * 5);
                if pct >= policy.cpu_high_pct {
                    self.cpu_busy = true;
                    self.cpu_hits = self.cpu_hits.saturating_add(1);
                } else if pct <= policy.cpu_low_pct {
                    self.cpu_busy = false;
                    self.cpu_hits = 0;
                } else if self.cpu_busy {
                    // In the hysteresis band while already busy: keep counting.
                    self.cpu_hits = self.cpu_hits.saturating_add(1);
                }
            }
        } else {
            self.last_ext_cpu_pct = None;
        }
        let cpu_confirmed = policy.cpu_enabled && self.cpu_busy && self.cpu_hits >= cpu_trigger_hits;
        let cpu_active = policy.cpu_enabled && self.cpu_busy;

        self.last_io_pressure = snap.io_pressure_avg10;

        let cooldown = Duration::from_secs(u64::from(policy.cooldown_secs));
        let cooldown_unix = i64::from(policy.cooldown_secs);

        if proc_confirmed || cpu_confirmed {
            self.phase = Phase::Busy;
        } else if proc_active || cpu_active {
            self.phase = match self.phase {
                Phase::Busy | Phase::Cooling { .. } => Phase::Busy,
                Phase::Idle | Phase::Suspected => Phase::Suspected,
            };
        } else {
            self.phase = match self.phase {
                Phase::Idle | Phase::Suspected => {
                    self.last_matches.clear();
                    self.last_ext_cpu_pct = None;
                    Phase::Idle
                }
                Phase::Busy => Phase::Cooling {
                    until: now + cooldown,
                    until_unix: now_unix + cooldown_unix,
                },
                Phase::Cooling { until, until_unix } => {
                    if now >= until {
                        self.last_matches.clear();
                        self.last_ext_cpu_pct = None;
                        Phase::Idle
                    } else {
                        Phase::Cooling { until, until_unix }
                    }
                }
            };
        }

        self.current_decision(now)
    }
}

/// Handle shared with `App` to apply temporary ignores and wake the watcher.
#[derive(Clone, Default)]
pub struct ResourceHandle {
    tracker: Arc<Mutex<BusyTracker>>,
    apply_lock: Arc<Mutex<()>>,
    wake: Arc<Notify>,
}

impl ResourceHandle {
    pub fn apply_ignore(&self, minutes: u32, scheduler: &Scheduler) -> QueueStatus {
        let _apply = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let now_unix = unix_now();
        let secs = u64::from(minutes) * 60;
        let decision = {
            let mut tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
            tracker.ignore_for(now, now_unix, secs);
            tracker.current_decision(now)
        };
        let status = scheduler.set_auto_busy(decision.paused, decision.detail, None);
        self.wake.notify_one();
        status
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub async fn run(app: Arc<App>, handle: ResourceHandle, mut shutdown: watch::Receiver<bool>) {
    let mut cfg = app.config_version.subscribe();
    loop {
        if *shutdown.borrow() {
            return;
        }
        let policy = match app.db.server_settings() {
            Ok(s) => s.auto_pause,
            Err(e) => {
                tracing::warn!("resource watcher failed to read settings: {e}");
                tokio::select! {
                    _ = shutdown.changed() => return,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => continue,
                }
            }
        };

        if policy.schedule_enabled {
            match app.db.local_hour() {
                Ok(hour) => {
                    let in_window =
                        is_in_allowed_window(hour, policy.allow_start_hour, policy.allow_end_hour);
                    app.scheduler
                        .set_pause(PauseReason::Scheduled, !in_window, false);
                }
                Err(e) => tracing::warn!("resource watcher failed to read local hour: {e}"),
            }
        } else {
            app.scheduler.set_pause(PauseReason::Scheduled, false, false);
        }

        if !policy.enabled {
            {
                let _apply = handle.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
                {
                    let mut tracker = handle.tracker.lock().unwrap_or_else(|e| e.into_inner());
                    tracker.reset();
                }
                app.scheduler.set_auto_busy(false, None, None);
            }
            if policy.schedule_enabled {
                tokio::select! {
                    _ = shutdown.changed() => return,
                    _ = cfg.changed() => continue,
                    _ = handle.wake.notified() => continue,
                    _ = tokio::time::sleep(SCHEDULE_POLL) => continue,
                }
            } else {
                tokio::select! {
                    _ = shutdown.changed() => return,
                    _ = cfg.changed() => continue,
                    _ = handle.wake.notified() => continue,
                }
            }
        }

        let targets = policy.process_names.clone();
        let need_cpu = policy.cpu_enabled;
        let gen_before = *cfg.borrow();
        let sample = tokio::task::spawn_blocking(move || sample_snapshot(&targets, need_cpu))
            .await
            .unwrap_or_else(|e| Err(format!("采样任务异常：{e}")));

        if *shutdown.borrow() || *cfg.borrow() != gen_before {
            continue;
        }

        {
            let _apply = handle.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
            let decision = {
                let mut tracker = handle.tracker.lock().unwrap_or_else(|e| e.into_inner());
                tracker.step(sample, &policy, Instant::now(), unix_now())
            };
            let interrupt = (policy.interrupt_running && policy.max_auto_interrupts > 0).then_some(
                AutoInterruptPolicy {
                    max_interrupts: policy.max_auto_interrupts,
                    protect_progress_pct: policy.protect_progress_pct,
                },
            );
            app.scheduler
                .set_auto_busy(decision.paused, decision.detail, interrupt);
        }

        let wait = Duration::from_secs(u64::from(policy.poll_secs.max(1)));
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = cfg.changed() => continue,
            _ = handle.wake.notified() => continue,
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(
        pid: u32,
        ppid: u32,
        comm: &str,
        exe_name: Option<&str>,
        cpu_ticks: u64,
        start_time: u64,
    ) -> ProcEntry {
        ProcEntry {
            pid,
            ppid,
            comm: comm.into(),
            exe_name: exe_name.map(str::to_owned),
            cpu_ticks,
            child_reaped_ticks: 0,
            start_time,
        }
    }

    #[test]
    fn parses_proc_stat_with_spaces_parentheses_and_cpu_fields() {
        // 19 fields after `state` (`S`): index 11=utime(120), 12=stime(30), 13=cutime(10), 14=cstime(5), 19=starttime(98765)
        let line = "4210 (Web Content (1)) S 1234 4210 1234 0 -1 4194304 0 0 0 0 120 30 10 5 20 0 1 0 98765 0 0";
        assert_eq!(
            parse_proc_stat(line),
            Some((4210, 1234, "Web Content (1)".into(), 150, 15, 98765))
        );
    }

    #[test]
    fn parses_system_cpu_and_computes_external_pct() {
        let s1 = parse_system_cpu_stat("cpu  100 0 50 800 50 0 0 0 0 0\n").unwrap();
        let s2 = parse_system_cpu_stat("cpu  200 0 100 1050 50 0 0 0 0 0\n").unwrap();
        // total delta = 1400 - 1000 = 400; busy delta = 300 - 150 = 150; own = 30 -> ext = 120/400 = 30%
        assert_eq!(compute_external_cpu_pct(s1, s2, 30), Some(30));
        // Counter regression returns None.
        assert_eq!(compute_external_cpu_pct(s2, s1, 0), None);
    }

    #[test]
    fn parses_psi_and_allowed_window() {
        let psi = "some avg10=12.34 avg60=5.00 avg300=1.00 total=12345\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        assert_eq!(parse_psi_avg10(psi), Some(12.3));

        // Daytime window [9, 18)
        assert!(!is_in_allowed_window(8, 9, 18));
        assert!(is_in_allowed_window(9, 9, 18));
        assert!(is_in_allowed_window(17, 9, 18));
        assert!(!is_in_allowed_window(18, 9, 18));

        // Overnight window [23, 7)
        assert!(is_in_allowed_window(23, 23, 7));
        assert!(is_in_allowed_window(0, 23, 7));
        assert!(is_in_allowed_window(6, 23, 7));
        assert!(!is_in_allowed_window(7, 23, 7));
        assert!(!is_in_allowed_window(15, 23, 7));
    }

    #[test]
    fn excludes_entire_own_process_tree() {
        let entries = vec![
            proc(100, 1, "lumapress", None, 10, 1),
            proc(101, 100, "sh", None, 20, 2),
            proc(102, 101, "ffmpeg", None, 30, 3), // grandchild of self -> excluded
            proc(200, 3921, "ffmpeg", None, 40, 4), // external ffmpeg -> matched
            proc(201, 3921, "trim-media", None, 50, 5), // not in target list
            proc(202, 3921, "very_long_execu", Some("custom_transcoder"), 60, 6),
        ];
        let targets = vec!["FFmpeg".into(), "custom_transcoder".into()];
        let (matched, own_cpu) = inspect_entries(100, &entries, &targets);
        assert_eq!(
            matched,
            vec!["custom_transcoder".to_string(), "ffmpeg".to_string()]
        );
        assert_eq!(own_cpu.get(&(100, 1)), Some(&10));
        assert_eq!(own_cpu.get(&(102, 3)), Some(&30));
        assert!(!own_cpu.contains_key(&(200, 4)));
    }

    #[test]
    fn tracker_hysteresis_cooldown_retrigger_and_ignore() {
        let policy = AutoPausePolicy {
            enabled: true,
            process_names: vec!["ffmpeg".into()],
            poll_secs: 3,
            trigger_hits: 2,
            cooldown_secs: 90,
            ..Default::default()
        };
        let mut tracker = BusyTracker::default();
        let t0 = Instant::now();

        let snap = |procs: Vec<&str>| {
            Ok(SampleSnapshot {
                matched_processes: procs.into_iter().map(str::to_owned).collect(),
                ..Default::default()
            })
        };

        // Hit 1: suspected, not paused yet.
        let d1 = tracker.step(snap(vec!["ffmpeg"]), &policy, t0, 1000);
        assert!(!d1.paused);

        // Hit 2: transitions to Busy.
        let d2 = tracker.step(snap(vec!["ffmpeg"]), &policy, t0 + Duration::from_secs(3), 1003);
        assert!(d2.paused);
        assert_eq!(
            d2.detail.as_ref().unwrap().matched_processes,
            vec!["ffmpeg".to_string()]
        );

        // External process disappears -> Cooling.
        let d3 = tracker.step(snap(vec![]), &policy, t0 + Duration::from_secs(6), 1006);
        assert!(d3.paused);
        assert_eq!(d3.detail.as_ref().unwrap().cooling_until, Some(1096));

        // Process reappears during cooldown -> back to Busy immediately.
        let d4 = tracker.step(snap(vec!["ffmpeg"]), &policy, t0 + Duration::from_secs(30), 1030);
        assert!(d4.paused);
        assert_eq!(d4.detail.as_ref().unwrap().cooling_until, None);

        // Temporary ignore clears pause immediately.
        tracker.ignore_for(t0 + Duration::from_secs(31), 1031, 1800);
        let d5 = tracker.step(snap(vec!["ffmpeg"]), &policy, t0 + Duration::from_secs(35), 1035);
        assert!(!d5.paused);
        assert_eq!(d5.detail.as_ref().unwrap().ignored_until, Some(2831));

        // After ignore expires, hits accumulate again and cooldown finishes normally.
        let _ = tracker.step(snap(vec!["ffmpeg"]), &policy, t0 + Duration::from_secs(1835), 2835);
        let d6 = tracker.step(snap(vec!["ffmpeg"]), &policy, t0 + Duration::from_secs(1838), 2838);
        assert!(d6.paused);
        let d7 = tracker.step(snap(vec![]), &policy, t0 + Duration::from_secs(1841), 2841);
        assert!(d7.paused);
        let d8 = tracker.step(snap(vec![]), &policy, t0 + Duration::from_secs(1932), 2932);
        assert!(!d8.paused);
        assert!(d8.detail.is_none());
    }

    #[test]
    fn tracker_cpu_hysteresis_subtracts_own_ticks() {
        let policy = AutoPausePolicy {
            enabled: true,
            process_names: vec![],
            cpu_enabled: true,
            cpu_high_pct: 75,
            cpu_low_pct: 50,
            cpu_trigger_hits: 2,
            cooldown_secs: 60,
            ..Default::default()
        };
        let mut tracker = BusyTracker::default();
        let t0 = Instant::now();

        // Baseline sample.
        let s0 = SampleSnapshot {
            system_cpu: Some(Ok(CpuStat { total: 1000, busy: 200 })),
            own_cpu: HashMap::from([((100, 1), 50)]),
            ..Default::default()
        };
        assert!(!tracker.step(Ok(s0), &policy, t0, 1000).paused);

        // High external CPU (delta total=100, busy=90, own=10 -> ext=80% >= 75%), hit 1.
        let s1 = SampleSnapshot {
            system_cpu: Some(Ok(CpuStat { total: 1100, busy: 290 })),
            own_cpu: HashMap::from([((100, 1), 60)]),
            io_pressure_avg10: Some(12.5),
            ..Default::default()
        };
        assert!(!tracker.step(Ok(s1), &policy, t0 + Duration::from_secs(3), 1003).paused);

        // Hit 2 (ext=80% >= 75%) -> Busy.
        let s2 = SampleSnapshot {
            system_cpu: Some(Ok(CpuStat { total: 1200, busy: 380 })),
            own_cpu: HashMap::from([((100, 1), 70)]),
            io_pressure_avg10: Some(15.0),
            ..Default::default()
        };
        let d2 = tracker.step(Ok(s2), &policy, t0 + Duration::from_secs(6), 1006);
        assert!(d2.paused);
        assert_eq!(d2.detail.as_ref().unwrap().external_cpu_pct, Some(80));
        assert_eq!(d2.detail.as_ref().unwrap().io_pressure_avg10, Some(15.0));

        // Band 60% (between 50 and 75) keeps Busy without cooling.
        let s3 = SampleSnapshot {
            system_cpu: Some(Ok(CpuStat { total: 1300, busy: 440 })),
            own_cpu: HashMap::from([((100, 1), 70)]),
            ..Default::default()
        };
        let d3 = tracker.step(Ok(s3), &policy, t0 + Duration::from_secs(9), 1009);
        assert!(d3.paused);
        assert_eq!(d3.detail.as_ref().unwrap().cooling_until, None);

        // Drops to 30% (<= 50%) -> Cooling.
        let s4 = SampleSnapshot {
            system_cpu: Some(Ok(CpuStat { total: 1400, busy: 470 })),
            own_cpu: HashMap::from([((100, 1), 70)]),
            ..Default::default()
        };
        let d4 = tracker.step(Ok(s4), &policy, t0 + Duration::from_secs(12), 1012);
        assert!(d4.paused);
        assert_eq!(d4.detail.as_ref().unwrap().cooling_until, Some(1072));
    }

    #[test]
    fn reaped_multi_sample_child_does_not_double_count_ticks() {
        let policy = AutoPausePolicy {
            enabled: true,
            process_names: vec![],
            cpu_enabled: true,
            cpu_high_pct: 75,
            cpu_low_pct: 50,
            cpu_trigger_hits: 1,
            cooldown_secs: 60,
            ..Default::default()
        };
        let mut tracker = BusyTracker::default();
        let t0 = Instant::now();

        // Child (200, start=1) starts with 0 ticks.
        let s0 = SampleSnapshot {
            system_cpu: Some(Ok(CpuStat { total: 1000, busy: 100 })),
            own_cpu: HashMap::from([((200, 1), 0)]),
            self_reaped_ticks: 0,
            ..Default::default()
        };
        assert!(!tracker.step(Ok(s0), &policy, t0, 1000).paused);

        // S1: child ran 50 ticks (already accounted for here); external = 0%.
        let s1 = SampleSnapshot {
            system_cpu: Some(Ok(CpuStat { total: 1100, busy: 150 })),
            own_cpu: HashMap::from([((200, 1), 50)]),
            self_reaped_ticks: 0,
            ..Default::default()
        };
        assert!(!tracker.step(Ok(s1), &policy, t0 + Duration::from_secs(3), 1003).paused);

        // S2: child ran 10 more ticks and exited; kernel adds all 60 to self_reaped_ticks.
        // External workload used 80 ticks out of 100 total -> ext = 80% >= 75%.
        let s2 = SampleSnapshot {
            system_cpu: Some(Ok(CpuStat { total: 1200, busy: 240 })),
            own_cpu: HashMap::new(),
            self_reaped_ticks: 60,
            ..Default::default()
        };
        let d2 = tracker.step(Ok(s2), &policy, t0 + Duration::from_secs(6), 1006);
        assert!(d2.paused);
        assert_eq!(d2.detail.as_ref().unwrap().external_cpu_pct, Some(80));
    }

    #[test]
    fn tracker_degrades_after_120s_of_errors() {
        let policy = AutoPausePolicy {
            enabled: true,
            trigger_hits: 1,
            ..Default::default()
        };
        let mut tracker = BusyTracker::default();
        let t0 = Instant::now();

        let busy_snap = SampleSnapshot {
            matched_processes: vec!["ffmpeg".into()],
            ..Default::default()
        };
        assert!(tracker.step(Ok(busy_snap.clone()), &policy, t0, 1000).paused);

        // Brief error keeps paused and reports detector_error.
        let d_err1 = tracker.step(
            Err("perm".into()),
            &policy,
            t0 + Duration::from_secs(10),
            1010,
        );
        assert!(d_err1.paused);
        assert_eq!(
            d_err1.detail.as_ref().unwrap().detector_error.as_deref(),
            Some("perm")
        );

        // After 120s of continuous errors, releases AutoBusy.
        let d_err2 = tracker.step(
            Err("perm".into()),
            &policy,
            t0 + Duration::from_secs(130),
            1130,
        );
        assert!(!d_err2.paused);
        assert_eq!(
            d_err2.detail.as_ref().unwrap().detector_error.as_deref(),
            Some("perm")
        );

        // Clearing ignore when no ignore is active preserves an active Busy state.
        let _ = tracker.step(
            Ok(busy_snap),
            &policy,
            t0 + Duration::from_secs(140),
            1140,
        );
        tracker.ignore_for(t0 + Duration::from_secs(141), 1141, 0);
        assert!(tracker.current_decision(t0 + Duration::from_secs(141)).paused);
    }
}
