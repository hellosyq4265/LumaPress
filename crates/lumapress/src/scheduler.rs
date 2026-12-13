//! Dispatches queued tasks within the GPU and CPU quotas (ADR 0003) and runs
//! each on its own thread: transcodes through `pipeline::transcode_file`,
//! recommendations through `recommend::run` (one at a time, ADR 0010). Slot
//! counts are read at every dispatch, so a change applies as soon as a slot
//! frees up and never interrupts a running task. A transcode starts only
//! when its volume has room for it (see `space`); otherwise it stays queued
//! and is looked at again at the next dispatch.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    thread,
    time::{Duration, Instant},
};

use lumapress_core::{
    command::Progress,
    encoder::{Encoder, Quota},
    identity::FileIdentity,
    pipeline::{self, Job, JobProgress, Outcome, PipelineError},
    predict::PredictProgress,
    probe::{ProbeDepth, Prober},
    publish::Savings,
    recommend::{
        self, RecommendCandidate, RecommendError, RecommendJob, RecommendOutcome, RecommendProgress,
    },
    recycle,
    route::SkipCode,
    tool::CancelToken,
    verify::{Report, Severity, Verdict},
};
use tokio::sync::Notify;

use crate::{
    db::{now, Db, NewAttempt, SqliteProbeCache},
    events::{Event, Events},
    group,
    model::{AttemptKind, PendingReason, Task, TaskKind, TaskProgress, TaskState},
    pause::{AutoBusyStatus, PauseReason, PauseState, QueueStatus},
    space::{self, Gate, SpaceStatus},
};

/// Safety net for missed wake-ups.
const IDLE_POLL: Duration = Duration::from_secs(30);
const PROGRESS_EVERY: Duration = Duration::from_secs(1);
const DAY_S: i64 = 86_400;

/// A queued task as dispatch sees it.
#[derive(Debug, Clone, Copy)]
pub struct Waiting {
    pub id: i64,
    pub quota: Quota,
    pub recommend: bool,
}

/// Picks the queued tasks to start, oldest first, given the free slots per
/// quota. A full quota does not hold back tasks of the other one; only one
/// recommendation runs at a time, and a waiting one goes before every
/// transcode, so a folder recommendation's 小组 reach their verdicts early
/// (ADR 0015). `room` is asked about every task in
/// order, with whether a slot is free for it (then it is about to start):
/// a task without room waits and leaves its slot to the next one.
pub fn pick(
    queued: &[Waiting],
    mut free_gpu: u32,
    mut free_cpu: u32,
    mut recommend_running: bool,
    mut room: impl FnMut(&Waiting, bool) -> bool,
) -> Vec<i64> {
    let mut picked = Vec::new();
    let recommendations = queued.iter().filter(|t| t.recommend);
    for t in recommendations.chain(queued.iter().filter(|t| !t.recommend)) {
        if t.recommend && recommend_running {
            continue;
        }
        let free = match t.quota {
            Quota::Gpu => &mut free_gpu,
            Quota::Cpu => &mut free_cpu,
        };
        if room(t, *free > 0) && *free > 0 {
            *free -= 1;
            recommend_running |= t.recommend;
            picked.push(t.id);
        }
    }
    picked
}

/// Whether a protective skip goes into the attempt records. Skips that
/// depend on the environment rather than the file are not recorded: the
/// marker already stops the monitor, an encoder or dovi_tool may become
/// available, and a blocking target may be moved away.
pub fn records_attempt(code: SkipCode) -> bool {
    !matches!(
        code,
        SkipCode::AlreadyProcessed
            | SkipCode::EncoderUnavailable
            | SkipCode::DoviToolUnavailable
            | SkipCode::TargetExists
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoInterruptPolicy {
    pub max_interrupts: u32,
    pub protect_progress_pct: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    UserCancel,
    Yield,
    Shutdown,
}

fn should_requeue(stop_reason: Option<StopReason>, stopping: &AtomicBool) -> bool {
    match stop_reason {
        Some(StopReason::UserCancel) => false,
        Some(StopReason::Yield | StopReason::Shutdown) => true,
        None => stopping.load(Ordering::SeqCst),
    }
}

struct Running {
    quota: Quota,
    /// Transcode source and its size, counted against free space.
    source: Option<(PathBuf, u64)>,
    observe: bool,
    recommend: bool,
    cancel: CancelToken,
    stop_reason: Option<StopReason>,
    settling: bool,
    progress: Option<TaskProgress>,
}

struct DispatchState {
    running: HashMap<i64, Running>,
    pause: PauseState,
    auto_interrupts: HashMap<i64, u32>,
}

struct Inner {
    db: Arc<Db>,
    events: Events,
    /// Encoders the startup trial found working; `None` skips the check.
    available: Option<Vec<Encoder>>,
    /// Scratch space of recommendations, one directory per task.
    work_dir: PathBuf,
    state: Mutex<DispatchState>,
    /// Queued transcodes waiting for space, as of the last dispatch.
    space: Mutex<SpaceStatus>,
    wake: Notify,
    /// Signalled whenever a task finishes.
    finished: Notify,
    stopping: AtomicBool,
}

#[derive(Clone)]
pub struct Scheduler {
    inner: Arc<Inner>,
}

impl Scheduler {
    pub fn new(
        db: Arc<Db>,
        events: Events,
        available: Option<Vec<Encoder>>,
        work_dir: PathBuf,
    ) -> Self {
        let manual_paused = match db.manual_paused() {
            Ok(p) => p,
            Err(e) => {
                tracing::error!("failed to read persisted manual_paused flag, failing closed: {e}");
                true
            }
        };
        Self {
            inner: Arc::new(Inner {
                db,
                events,
                available,
                work_dir,
                state: Mutex::new(DispatchState {
                    running: HashMap::new(),
                    pause: PauseState::new(manual_paused),
                    auto_interrupts: HashMap::new(),
                }),
                space: Mutex::new(SpaceStatus::default()),
                wake: Notify::new(),
                finished: Notify::new(),
                stopping: AtomicBool::new(false),
            }),
        }
    }

    /// The dispatch loop; returns after [`Scheduler::shutdown`].
    pub async fn run(&self) {
        while !self.inner.stopping.load(Ordering::SeqCst) {
            if let Err(e) = self.dispatch() {
                tracing::error!("dispatch failed: {e}");
            }
            let _ = tokio::time::timeout(IDLE_POLL, self.inner.wake.notified()).await;
        }
    }

    /// Asks the loop to look at the queue again.
    pub fn wake(&self) {
        self.inner.wake.notify_one();
    }

    pub fn is_running(&self, id: i64) -> bool {
        self.inner.lock().running.contains_key(&id)
    }

    pub fn progress(&self, id: i64) -> Option<TaskProgress> {
        self.inner
            .lock()
            .running
            .get(&id)
            .and_then(|r| r.progress)
    }

    pub fn running_ids(&self) -> Vec<i64> {
        self.inner.lock().running.keys().copied().collect()
    }

    /// Sources of the running transcodes and their sizes.
    pub fn running_sources(&self) -> Vec<(PathBuf, u64)> {
        self.inner
            .lock()
            .running
            .values()
            .filter_map(|r| r.source.clone())
            .collect()
    }

    pub fn queue_status(&self) -> QueueStatus {
        self.inner.lock().pause.status()
    }

    /// Updates a pause reason (`Manual`, `AutoBusy`, ...). When pausing with
    /// `interrupt_running`, running tasks are marked `StopReason::Yield` and
    /// cancelled so they return to `Queued`.
    pub fn set_pause(
        &self,
        reason: PauseReason,
        paused: bool,
        interrupt_running: bool,
    ) -> QueueStatus {
        let (changed, was_paused, status) = {
            let mut state = self.inner.lock();
            let was_paused = state.pause.is_paused();
            let changed = state.pause.set(reason, paused);
            if paused && interrupt_running {
                for r in state.running.values_mut() {
                    if r.stop_reason.is_none() {
                        r.stop_reason = Some(StopReason::Yield);
                    }
                    r.cancel.cancel();
                }
            }
            (changed, was_paused, state.pause.status())
        };
        if changed {
            self.inner
                .events
                .send(Event::QueueStatus { status: status.clone() });
        }
        if was_paused && !status.paused {
            self.wake();
        }
        status
    }

    /// Updates `PauseReason::AutoBusy` together with its detail payload.
    pub fn set_auto_busy(
        &self,
        paused: bool,
        detail: Option<AutoBusyStatus>,
        interrupt: Option<AutoInterruptPolicy>,
    ) -> QueueStatus {
        let (changed, was_paused, status) = {
            let mut state = self.inner.lock();
            let DispatchState {
                running,
                pause,
                auto_interrupts,
            } = &mut *state;
            let was_paused = pause.is_paused();
            let changed = pause.set_auto_busy(paused, detail);
            if paused {
                if let Some(pol) = interrupt.filter(|p| p.max_interrupts > 0) {
                    for (&id, r) in running.iter_mut() {
                        if r.stop_reason.is_some() || r.settling {
                            continue;
                        }
                        if r.progress
                            .and_then(|p| p.percent)
                            .is_some_and(|pct| pct >= f64::from(pol.protect_progress_pct))
                        {
                            continue;
                        }
                        let count = auto_interrupts.get(&id).copied().unwrap_or(0);
                        if count >= pol.max_interrupts {
                            continue;
                        }
                        r.stop_reason = Some(StopReason::Yield);
                        r.cancel.cancel();
                        auto_interrupts.insert(id, count + 1);
                    }
                }
            }
            (changed, was_paused, pause.status())
        };
        if changed {
            self.inner
                .events
                .send(Event::QueueStatus { status: status.clone() });
        }
        if was_paused && !status.paused {
            self.wake();
        }
        status
    }

    /// Drops any tracked automatic interruption count for a cancelled or
    /// deleted task so a reused SQLite row ID cannot inherit it.
    pub fn forget_task(&self, id: i64) {
        self.inner.lock().auto_interrupts.remove(&id);
    }

    pub fn space_status(&self) -> SpaceStatus {
        self.inner
            .space
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Cancels a running task; its state changes when the worker stops.
    /// False if it is not running or is already settling.
    pub fn cancel_running(&self, id: i64) -> bool {
        match self.inner.lock().running.get_mut(&id) {
            Some(r) if !r.settling => {
                // Upgrade any Yield to UserCancel so a user cancellation wins.
                r.stop_reason = Some(StopReason::UserCancel);
                r.cancel.cancel();
                true
            }
            _ => false,
        }
    }

    /// Stops dispatching, cancels every running task (they go back to the
    /// queue) and waits up to `grace` for the workers to clean up.
    pub async fn shutdown(&self, grace: Duration) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        self.wake();
        {
            let mut state = self.inner.lock();
            for r in state.running.values_mut() {
                if r.stop_reason.is_none() {
                    r.stop_reason = Some(StopReason::Shutdown);
                }
                r.cancel.cancel();
            }
        }
        let deadline = Instant::now() + grace;
        loop {
            let finished = self.inner.finished.notified();
            if self.inner.lock().running.is_empty() {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || tokio::time::timeout(left, finished).await.is_err() {
                tracing::warn!("shutdown: tasks still running after {grace:?}");
                return;
            }
        }
    }

    fn dispatch(&self) -> crate::db::Result<()> {
        let inner = &self.inner;
        if inner.stopping.load(Ordering::SeqCst) {
            return Ok(());
        }
        let settings = inner.db.server_settings()?;
        let scheduled_pause = if settings.auto_pause.schedule_enabled {
            let hour = inner.db.local_hour()?;
            !crate::resource::is_in_allowed_window(
                hour,
                settings.auto_pause.allow_start_hour,
                settings.auto_pause.allow_end_hour,
            )
        } else {
            false
        };
        let queued = inner.db.queued()?;
        let mut state = inner.lock();
        let sched_changed = state.pause.set(PauseReason::Scheduled, scheduled_pause);
        let sched_status = sched_changed.then(|| state.pause.status());
        let blocked = inner.stopping.load(Ordering::SeqCst) || state.pause.is_paused();
        if blocked {
            drop(state);
            if let Some(status) = sched_status {
                inner.events.send(Event::QueueStatus { status });
            }
            return Ok(());
        }
        if let Some(status) = sched_status {
            inner.events.send(Event::QueueStatus { status });
        }
        let running = &mut state.running;
        let used = |q: Quota| running.values().filter(|r| r.quota == q).count() as u32;
        let free_gpu = settings.gpu_slots.saturating_sub(used(Quota::Gpu));
        let free_cpu = settings.cpu_slots.saturating_sub(used(Quota::Cpu));
        let order: Vec<_> = queued
            .iter()
            .filter(|t| !running.contains_key(&t.id))
            .map(|t| Waiting {
                id: t.id,
                quota: t.quota,
                recommend: t.kind == TaskKind::Recommend,
            })
            .collect();
        let recommending = running.values().any(|r| r.recommend);
        let by_id: HashMap<i64, &Task> = queued.iter().map(|t| (t.id, t)).collect();
        let mut gate = Gate::new(space::lookup, settings.reserve_bytes());
        for (path, size) in running.values().filter_map(|r| r.source.as_ref()) {
            gate.commit(path, *size);
        }
        let mut sizes = HashMap::new();
        let mut waiting_tasks = Vec::new();
        let picked = pick(&order, free_gpu, free_cpu, recommending, |w, start| {
            let task = by_id[&w.id];
            if task.kind != TaskKind::Transcode {
                return true;
            }
            // A missing source fails at once, which is fine.
            let Some(size) = space::size_of(&task.path) else {
                return true;
            };
            // Without a slot it is only checked against what runs or is
            // starting, so a shortage shows whether or not slots are busy.
            let fits = if start {
                gate.take(&task.path, size)
            } else {
                gate.check(&task.path, size)
            };
            if fits {
                sizes.insert(w.id, size);
            } else {
                waiting_tasks.push(w.id);
            }
            fits
        });
        inner.set_space(SpaceStatus {
            shortages: gate.shortages(),
            waiting_tasks,
        });

        let mut observing = running.values().filter(|r| r.observe).count() as u32;
        let observed = inner.db.observed_count()?;
        for id in picked {
            if settings.auto_pause.schedule_enabled {
                let hour = inner.db.local_hour()?;
                if !crate::resource::is_in_allowed_window(
                    hour,
                    settings.auto_pause.allow_start_hour,
                    settings.auto_pause.allow_end_hour,
                ) {
                    let changed = state.pause.set(PauseReason::Scheduled, true);
                    let status = changed.then(|| state.pause.status());
                    drop(state);
                    if let Some(status) = status {
                        inner.events.send(Event::QueueStatus { status });
                    }
                    return Ok(());
                }
            }
            let task = queued
                .iter()
                .find(|t| t.id == id)
                .expect("picked from queue");
            let observe =
                task.kind == TaskKind::Transcode && observed + observing < settings.observe_first_n;
            if !inner.db.mark_running(id, observe)? {
                continue;
            }
            observing += u32::from(observe);
            let cancel = CancelToken::default();
            running.insert(
                id,
                Running {
                    quota: task.quota,
                    source: sizes.get(&id).map(|s| (task.path.clone(), *s)),
                    observe,
                    recommend: task.kind == TaskKind::Recommend,
                    cancel: cancel.clone(),
                    stop_reason: None,
                    settling: false,
                    progress: None,
                },
            );
            let task = inner.db.task(id)?.expect("task exists");
            inner.events.task_updated(&task);
            let worker = self.inner.clone();
            thread::Builder::new()
                .name(format!("task-{id}"))
                .spawn(move || worker.run_task(task, cancel))
                .expect("spawn worker thread");
        }
        Ok(())
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, DispatchState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_space(&self, status: SpaceStatus) {
        let mut current = self.space.lock().unwrap_or_else(|e| e.into_inner());
        if *current == status {
            return;
        }
        for s in &status.shortages {
            if !current.shortages.iter().any(|c| c.volume == s.volume) {
                tracing::warn!(
                    volume = %s.volume.display(),
                    free = s.free_bytes,
                    needed = s.needed_bytes,
                    "transcodes wait for free space"
                );
            }
        }
        *current = status.clone();
        drop(current);
        self.events.send(Event::SpaceStatus { status });
    }

    fn run_task(self: Arc<Self>, task: Task, cancel: CancelToken) {
        let id = task.id;
        tracing::info!(id, path = %task.path.display(), observe = task.observe, "task started");
        let settled = match task.kind {
            TaskKind::Transcode => {
                let result = self.transcode(&task, &cancel);
                self.settle(&task, &cancel, result)
            }
            TaskKind::Recommend => {
                let result = self.recommend(&task, &cancel);
                self.settle_recommend(&task, &cancel, result)
            }
        };
        if let Err(e) = settled {
            tracing::error!(id, "recording the task result failed: {e}");
        }
        self.lock().running.remove(&id);
        if let Ok(Some(t)) = self.db.task(id) {
            if !matches!(t.state, TaskState::Queued | TaskState::Running) {
                self.lock().auto_interrupts.remove(&id);
            }
            tracing::info!(id, state = ?t.state, "task finished");
            self.events.task_updated(&t);
        }
        self.finished.notify_waiters();
        self.wake.notify_one();
    }

    fn transcode(
        &self,
        task: &Task,
        cancel: &CancelToken,
    ) -> Result<(FileIdentity, Outcome), TaskError> {
        let identity = FileIdentity::of(&task.path)
            .map_err(|e| TaskError::Other(format!("无法读取源片：{e}")))?;
        let global = &task.snapshot.global;
        let prober =
            Prober::new(&global.ffprobe).with_cache(SqliteProbeCache::new(self.db.clone()));
        let job = Job {
            source: &task.path,
            snapshot: &task.snapshot,
            force: task.force,
            available: self.available.as_deref(),
            publish: !task.observe,
            cancel: Some(cancel),
        };
        let mut duration = None;
        // When the last report went out, and for which prediction sample
        // (`None`: the encode). A new step is reported at once.
        let mut last: Option<(Instant, Option<u32>)> = None;
        let outcome = pipeline::transcode_file(&prober, &job, |p: JobProgress| {
            let step = match p {
                JobProgress::Predicting(q) => Some(q.sample),
                JobProgress::Encoding(_) => None,
            };
            if last.is_some_and(|(t, s)| s == step && t.elapsed() < PROGRESS_EVERY) {
                return;
            }
            last = Some((Instant::now(), step));
            match p {
                JobProgress::Predicting(q) => self.report_prediction(task.id, q),
                JobProgress::Encoding(p) => {
                    // The full probe has just been cached; this is a lookup.
                    if duration.is_none() {
                        duration = prober
                            .cache
                            .as_ref()
                            .and_then(|c| c.get(&identity, ProbeDepth::Quick))
                            .and_then(|i| i.format.duration_s);
                    }
                    self.report_progress(task.id, p, duration);
                }
            }
        })
        .map_err(TaskError::Pipeline)?;
        Ok((identity, outcome))
    }

    fn report_progress(&self, id: i64, p: Progress, duration_s: Option<f64>) {
        let progress = TaskProgress {
            id,
            out_time_s: p.out_time_s,
            duration_s,
            percent: duration_s
                .filter(|d| *d > 0.0)
                .map(|d| (p.out_time_s / d * 100.0).clamp(0.0, 100.0)),
            speed: p.speed,
            recommend: None,
            predict: None,
        };
        self.send_progress(progress);
    }

    fn report_prediction(&self, id: i64, p: PredictProgress) {
        self.send_progress(TaskProgress {
            id,
            out_time_s: 0.0,
            duration_s: None,
            percent: Some(p.percent),
            speed: None,
            recommend: None,
            predict: Some(p),
        });
    }

    fn send_progress(&self, progress: TaskProgress) {
        if let Some(r) = self.lock().running.get_mut(&progress.id) {
            r.progress = Some(progress);
        }
        self.events.send(Event::TaskProgress(progress));
    }

    /// Writes the result: final state, attempt record, pending output.
    fn settle(
        &self,
        task: &Task,
        cancel: &CancelToken,
        result: Result<(FileIdentity, Outcome), TaskError>,
    ) -> crate::db::Result<()> {
        let db = &self.db;
        let id = task.id;
        let (identity, outcome) = match result {
            Ok(r) => r,
            Err(e)
                if cancel.is_cancelled()
                    && !matches!(e, TaskError::Pipeline(PipelineError::Publish(_))) =>
            {
                let mut state = self.lock();
                let stop_reason = state.running.get(&id).and_then(|r| r.stop_reason);
                if should_requeue(stop_reason, &self.stopping) {
                    // Yield or shutdown: back to the queue without recording an attempt.
                    db.requeue_interrupted(id)?;
                } else {
                    db.finish_task(id, TaskState::Cancelled, None, None)?;
                }
                if let Some(r) = state.running.get_mut(&id) {
                    r.settling = true;
                }
                return Ok(());
            }
            Err(e) => {
                tracing::warn!(id, "task failed: {e}");
                return db.finish_task(id, TaskState::Failed, None, Some(&e.to_string()));
            }
        };
        let attempt = |kind, code: Option<String>, message: &str| {
            db.record_attempt(&NewAttempt {
                identity,
                fingerprint: &task.fingerprint,
                path: &task.path,
                kind,
                code: code.as_deref(),
                message,
                task_id: Some(id),
            })
        };
        let pending_until = now() + i64::from(task.snapshot.global.pending_retention_days) * DAY_S;
        match &outcome {
            Outcome::Skipped { reason } => {
                if records_attempt(reason.code) {
                    let code = serde_json::to_value(reason.code)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned));
                    attempt(AttemptKind::Skipped, code, &reason.message)?;
                }
                db.finish_task(id, TaskState::Skipped, Some(&outcome), None)
            }
            Outcome::Rejected { candidate } => {
                attempt(
                    AttemptKind::Rejected,
                    None,
                    &rejected_message(&candidate.report),
                )?;
                if task.observe {
                    db.bump_observed_count()?;
                }
                db.mark_pending(
                    id,
                    &outcome,
                    candidate,
                    PendingReason::Rejected,
                    pending_until,
                )
            }
            Outcome::InsufficientSavings {
                savings,
                min_savings_pct,
                report,
            } => {
                attempt(
                    AttemptKind::InsufficientSavings,
                    None,
                    &insufficient_message(savings, *min_savings_pct, report),
                )?;
                db.finish_task(id, TaskState::InsufficientSavings, Some(&outcome), None)
            }
            Outcome::PredictedNoGain {
                estimate,
                min_savings_pct,
            } => {
                attempt(
                    AttemptKind::PredictedNoGain,
                    None,
                    &format!(
                        "预判收益不足：估算节省 {:.1}%（需要 {min_savings_pct}%）",
                        estimate.saved_pct
                    ),
                )?;
                db.finish_task(id, TaskState::InsufficientSavings, Some(&outcome), None)
            }
            Outcome::Verified { candidate } => {
                db.bump_observed_count()?;
                db.mark_pending(
                    id,
                    &outcome,
                    candidate,
                    PendingReason::Observation,
                    pending_until,
                )
            }
            Outcome::Published { .. } => {
                db.add_recycle_dir(&recycle::dir_for(&task.path, &task.snapshot.global))?;
                db.finish_task(id, TaskState::Published, Some(&outcome), None)
            }
        }
    }
}

/// The attempt message of a rejected candidate: its hard findings.
pub fn rejected_message(report: &Report) -> String {
    let hard: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Hard)
        .map(|f| f.message.as_str())
        .collect();
    format!("校验未通过：{}", hard.join("；"))
}

/// The attempt message of 收益不足, with the hard findings when the
/// candidate failed the checks as well.
pub fn insufficient_message(savings: &Savings, min_savings_pct: f64, report: &Report) -> String {
    let mut message = format!(
        "收益不足：节省 {:.1}%（需要 {min_savings_pct}%）",
        savings.saved_pct
    );
    if report.verdict == Verdict::Rejected {
        message.push('；');
        message.push_str(&rejected_message(report));
    }
    message
}

#[derive(Debug, thiserror::Error)]
enum TaskError {
    #[error(transparent)]
    Pipeline(PipelineError),
    #[error(transparent)]
    Recommend(RecommendError),
    #[error("{0}")]
    Other(String),
}

impl Inner {
    /// 样片推荐: samples, trials, scores. Measurements are stored and sent
    /// as they arrive, so the page fills in sample by sample.
    fn recommend(&self, task: &Task, cancel: &CancelToken) -> Result<RecommendOutcome, TaskError> {
        let id = task.id;
        let request = task.recommend.clone().unwrap_or_default();
        let prober = Prober::new(&task.snapshot.global.ffprobe)
            .with_cache(SqliteProbeCache::new(self.db.clone()));
        let workdir = self.work_dir.join(id.to_string());
        let job = RecommendJob {
            source: &task.path,
            snapshot: &task.snapshot,
            request: &request,
            workdir: &workdir,
            available: self.available.as_deref(),
            cancel: Some(cancel),
        };
        let mut last: Option<(Instant, RecommendProgress)> = None;
        recommend::run(
            &prober,
            &job,
            |p| {
                // Every change of step goes out; within a step, once a second.
                let same_step = last.is_some_and(|(at, q)| {
                    (q.stage, q.trial, q.sample) == (p.stage, p.trial, p.sample)
                        && at.elapsed() < PROGRESS_EVERY
                });
                if same_step {
                    return;
                }
                last = Some((Instant::now(), p));
                let progress = TaskProgress {
                    id,
                    out_time_s: 0.0,
                    duration_s: None,
                    percent: Some(p.percent),
                    speed: None,
                    recommend: Some(p),
                    predict: None,
                };
                self.send_progress(progress);
            },
            |rec| match self.db.set_recommendation(id, Some(rec)) {
                Ok(()) => {
                    if let Ok(Some(t)) = self.db.task(id) {
                        self.events.task_updated(&t);
                    }
                }
                Err(e) => tracing::warn!(id, "storing recommendation progress failed: {e}"),
            },
        )
        .map_err(TaskError::Recommend)
    }

    /// Writes a recommendation's result: candidates wait for a choice
    /// (待选择); no candidate is a failure, with the measurements kept.
    fn settle_recommend(
        &self,
        task: &Task,
        cancel: &CancelToken,
        result: Result<RecommendOutcome, TaskError>,
    ) -> crate::db::Result<()> {
        if task.group.is_some() {
            return self.settle_group(task, cancel, result);
        }
        let db = &self.db;
        let id = task.id;
        match result {
            Err(_) if cancel.is_cancelled() => {
                let mut state = self.lock();
                let stop_reason = state.running.get(&id).and_then(|r| r.stop_reason);
                if should_requeue(stop_reason, &self.stopping) {
                    db.requeue_interrupted(id)?;
                } else {
                    db.finish_task(id, TaskState::Cancelled, None, None)?;
                }
                if let Some(r) = state.running.get_mut(&id) {
                    r.settling = true;
                }
                Ok(())
            }
            Err(e) => {
                tracing::warn!(id, "recommendation failed: {e}");
                db.finish_task(id, TaskState::Failed, None, Some(&e.to_string()))
            }
            Ok(RecommendOutcome::Skipped { reason }) => db.finish_task(
                id,
                TaskState::Skipped,
                Some(&Outcome::Skipped { reason }),
                None,
            ),
            Ok(RecommendOutcome::Finished { recommendation }) => {
                if recommendation.candidates.is_empty() {
                    return db.finish_task(
                        id,
                        TaskState::Failed,
                        None,
                        Some(&no_candidate_message(&recommendation)),
                    );
                }
                let until = now() + i64::from(task.snapshot.global.pending_retention_days) * DAY_S;
                db.await_choice(id, &recommendation, until)
            }
        }
    }
}

impl Inner {
    /// A 小组's recommendation decides for its waiting transcodes (ADR
    /// 0015): they take the picked candidate's preset and quality and are
    /// queued, or end as 预判收益不足 (recorded, so the same settings skip
    /// them), or end with the failure (not recorded: a retry may do better).
    fn settle_group(
        &self,
        task: &Task,
        cancel: &CancelToken,
        result: Result<RecommendOutcome, TaskError>,
    ) -> crate::db::Result<()> {
        let db = &self.db;
        let id = task.id;
        let mut info = task.group.clone().expect("a 小组's recommendation");
        let failure = match result {
            Err(_) if cancel.is_cancelled() => {
                let mut state = self.lock();
                let stop_reason = state.running.get(&id).and_then(|r| r.stop_reason);
                if should_requeue(stop_reason, &self.stopping) {
                    // Back to the queue; the transcodes keep waiting.
                    db.requeue_interrupted(id)?;
                } else {
                    db.finish_task(id, TaskState::Cancelled, None, None)?;
                    self.settle_transcodes(id, None, TaskState::Cancelled, None)?;
                }
                if let Some(r) = state.running.get_mut(&id) {
                    r.settling = true;
                }
                return Ok(());
            }
            Err(e) => e.to_string(),
            Ok(RecommendOutcome::Skipped { reason }) => reason.message,
            Ok(RecommendOutcome::Finished { recommendation }) => {
                db.set_recommendation(id, Some(&recommendation))?;
                let min = task.snapshot.global.min_savings_pct;
                match group::judge(&recommendation.candidates, info.options.strategy, min) {
                    group::Verdict::Transcode(c) => {
                        info.pick = Some(c.clone());
                        db.set_group(id, &info)?;
                        db.finish_task(id, TaskState::Chosen, None, None)?;
                        self.settle_transcodes(id, Some(&c), TaskState::Queued, None)?;
                        return Ok(());
                    }
                    group::Verdict::NoGain {
                        candidate,
                        saved_pct,
                    } => {
                        let message = format!(
                            "预判收益不足：这组推荐的候选（{}）在样片上只节省 {saved_pct:.1}%（需要 {min}%）",
                            describe(&candidate)
                        );
                        info.pick = Some(candidate.clone());
                        db.set_group(id, &info)?;
                        db.finish_task(id, TaskState::InsufficientSavings, None, Some(&message))?;
                        let ended = self.settle_transcodes(
                            id,
                            Some(&candidate),
                            TaskState::InsufficientSavings,
                            Some(&message),
                        )?;
                        for t in ended {
                            let Ok(identity) = FileIdentity::of(&t.path) else {
                                continue;
                            };
                            db.record_attempt(&NewAttempt {
                                identity,
                                fingerprint: &t.fingerprint,
                                path: &t.path,
                                kind: AttemptKind::PredictedNoGain,
                                code: None,
                                message: &message,
                                task_id: Some(t.id),
                            })?;
                        }
                        return Ok(());
                    }
                    group::Verdict::NoCandidate => no_candidate_message(&recommendation),
                }
            }
        };
        let error = format!("推荐失败：{failure}");
        tracing::warn!(id, "{error}");
        db.finish_task(id, TaskState::Failed, None, Some(&error))?;
        self.settle_transcodes(id, None, TaskState::Failed, Some(&error))?;
        Ok(())
    }

    /// `Db::settle_group`, announcing every changed transcode.
    fn settle_transcodes(
        &self,
        group_id: i64,
        fill: Option<&RecommendCandidate>,
        to: TaskState,
        error: Option<&str>,
    ) -> crate::db::Result<Vec<Task>> {
        let changed = self.db.settle_group(group_id, fill, to, error)?;
        for t in &changed {
            self.events.task_updated(t);
        }
        Ok(changed)
    }
}

/// A candidate in a message: "预设 slow 质量 24", or "质量 24".
fn describe(c: &RecommendCandidate) -> String {
    match &c.preset {
        Some(p) => format!("预设 {p} 质量 {}", c.quality),
        None => format!("质量 {}", c.quality),
    }
}

/// Why a recommendation ended without candidates.
fn no_candidate_message(rec: &recommend::Recommendation) -> String {
    let best = rec
        .trials
        .iter()
        .filter_map(|t| t.min_score.map(|s| (s, t.quality)))
        .max_by(|a, b| a.0.total_cmp(&b.0));
    match best {
        Some((score, q)) => format!(
            "没有质量值能让每个样片都达到 VMAF {}：最好的是质量 {q}，最低样片分 {score:.2}",
            rec.target_vmaf
        ),
        None => format!("没有质量值能让每个样片都达到 VMAF {}", rec.target_vmaf),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting(list: &[(i64, Quota, bool)]) -> Vec<Waiting> {
        list.iter()
            .map(|&(id, quota, recommend)| Waiting {
                id,
                quota,
                recommend,
            })
            .collect()
    }

    #[test]
    fn pick_fills_each_quota_in_queue_order() {
        use Quota::{Cpu, Gpu};
        let q = waiting(&[
            (1, Gpu, false),
            (2, Gpu, false),
            (3, Cpu, false),
            (4, Gpu, false),
            (5, Cpu, false),
        ]);
        let all = |_: &Waiting, _| true;
        assert_eq!(pick(&q, 1, 1, false, all), [1, 3]);
        assert_eq!(pick(&q, 2, 0, false, all), [1, 2]);
        // A full GPU quota does not block CPU tasks behind GPU ones.
        assert_eq!(pick(&q, 0, 2, false, all), [3, 5]);
        assert_eq!(pick(&q, 0, 0, false, all), Vec::<i64>::new());
        assert_eq!(pick(&[], 3, 3, false, all), Vec::<i64>::new());
    }

    #[test]
    fn a_task_without_room_leaves_its_slot_to_the_next() {
        use Quota::Gpu;
        let q = waiting(&[(1, Gpu, false), (2, Gpu, false), (3, Gpu, false)]);
        let mut asked = Vec::new();
        let picked = pick(&q, 1, 0, false, |w, start| {
            asked.push((w.id, start));
            w.id != 1
        });
        assert_eq!(picked, [2]);
        // Task 3 is still asked, without a slot, so its shortage shows.
        assert_eq!(asked, [(1, true), (2, true), (3, false)]);
    }

    #[test]
    fn one_recommendation_at_a_time() {
        use Quota::Cpu;
        let q = waiting(&[(1, Cpu, true), (2, Cpu, true), (3, Cpu, false)]);
        let all = |_: &Waiting, _| true;
        // A second recommendation waits; the transcode behind it does not.
        assert_eq!(pick(&q, 0, 3, false, all), [1, 3]);
        assert_eq!(pick(&q, 0, 3, true, all), [3]);
        assert_eq!(pick(&q, 0, 1, false, all), [1]);
    }

    #[test]
    fn recommendations_go_before_older_transcodes() {
        use Quota::{Cpu, Gpu};
        let q = waiting(&[
            (1, Cpu, false),
            (2, Gpu, false),
            (3, Cpu, true),
            (4, Cpu, true),
        ]);
        let all = |_: &Waiting, _| true;
        // The CPU slot goes to the recommendation, still one at a time.
        assert_eq!(pick(&q, 1, 1, false, all), [3, 2]);
        assert_eq!(pick(&q, 1, 2, false, all), [3, 1, 2]);
        // While one runs, the transcodes take the slots in queue order.
        assert_eq!(pick(&q, 1, 1, true, all), [1, 2]);
    }

    #[test]
    fn environment_dependent_skips_are_not_recorded() {
        assert!(!records_attempt(SkipCode::AlreadyProcessed));
        assert!(!records_attempt(SkipCode::EncoderUnavailable));
        assert!(!records_attempt(SkipCode::TargetExists));
        assert!(!records_attempt(SkipCode::DoviToolUnavailable));
        assert!(records_attempt(SkipCode::Hdr));
        assert!(records_attempt(SkipCode::StreamNotSupportedInContainer));
    }

    fn test_db() -> Arc<Db> {
        Arc::new(Db::open_in_memory().unwrap())
    }

    fn dummy_task(path: &str, kind: TaskKind) -> crate::model::NewTask {
        use lumapress_core::settings::SettingsSnapshot;
        crate::model::NewTask {
            kind,
            source: crate::model::TaskSource::Manual,
            batch_id: None,
            monitor_id: None,
            path: PathBuf::from(path),
            force: false,
            snapshot: SettingsSnapshot::default(),
            recommend: None,
        }
    }

    #[test]
    fn pause_gate_blocks_dispatch_until_all_reasons_cleared() {
        let db = test_db();
        let events = Events::default();
        let sched = Scheduler::new(db.clone(), events, None, PathBuf::from("work"));
        let t = db.insert_task(&dummy_task("a.mkv", TaskKind::Transcode)).unwrap();

        sched.set_pause(PauseReason::Manual, true, false);
        sched.set_pause(PauseReason::AutoBusy, true, false);
        sched.dispatch().unwrap();
        assert_eq!(db.task(t.id).unwrap().unwrap().state, TaskState::Queued);

        // Clearing AutoBusy alone keeps the queue paused.
        let status = sched.set_pause(PauseReason::AutoBusy, false, false);
        assert!(status.paused);
        sched.dispatch().unwrap();
        assert_eq!(db.task(t.id).unwrap().unwrap().state, TaskState::Queued);
    }

    #[test]
    fn yield_upgrades_to_user_cancel_and_requeue_keeps_group_children() {
        use crate::group::{CandidateStrategy, GroupInfo, GroupRecommend};
        use crate::model::NewGroup;

        let db = test_db();
        let events = Events::default();
        let sched = Scheduler::new(db.clone(), events, None, PathBuf::from("work"));

        // 1. Yield -> UserCancel upgrade on a running entry.
        let cancel = CancelToken::default();
        sched.inner.lock().running.insert(
            99,
            Running {
                quota: Quota::Cpu,
                source: None,
                observe: false,
                recommend: false,
                cancel: cancel.clone(),
                stop_reason: None,
                settling: false,
                progress: None,
            },
        );
        sched.set_pause(PauseReason::Manual, true, true);
        assert_eq!(sched.inner.lock().running.get(&99).unwrap().stop_reason, Some(StopReason::Yield));
        assert!(cancel.is_cancelled());
        assert!(sched.cancel_running(99));
        assert_eq!(
            sched.inner.lock().running.get(&99).unwrap().stop_reason,
            Some(StopReason::UserCancel)
        );
        sched.inner.lock().running.remove(&99);

        // 2. Group recommendation settled with Yield keeps child transcodes awaiting_recommend.
        let (_, tasks) = db
            .insert_groups(
                std::path::Path::new("dir"),
                &[NewGroup {
                    info: GroupInfo {
                        dir: PathBuf::from("dir"),
                        width: 1920,
                        height: 1080,
                        range: "SDR".into(),
                        options: GroupRecommend {
                            target_vmaf: 95.0,
                            strategy: CandidateStrategy::Balanced,
                        },
                        pick: None,
                    },
                    fingerprint: "fp".into(),
                    recommend: dummy_task("dir/a.mkv", TaskKind::Recommend),
                    transcodes: vec![dummy_task("dir/b.mkv", TaskKind::Transcode)],
                }],
            )
            .unwrap();
        let rec_id = tasks[0].id;
        let child_id = tasks[1].id;
        assert!(db.mark_running(rec_id, false).unwrap());

        let rec_cancel = CancelToken::default();
        rec_cancel.cancel();
        sched.inner.lock().running.insert(
            rec_id,
            Running {
                quota: Quota::Cpu,
                source: None,
                observe: false,
                recommend: true,
                cancel: rec_cancel.clone(),
                stop_reason: Some(StopReason::Yield),
                settling: false,
                progress: None,
            },
        );
        let rec_task = db.task(rec_id).unwrap().unwrap();
        sched
            .inner
            .settle_recommend(&rec_task, &rec_cancel, Err(TaskError::Other("cancelled".into())))
            .unwrap();
        assert_eq!(db.task(rec_id).unwrap().unwrap().state, TaskState::Queued);
        assert_eq!(
            db.task(child_id).unwrap().unwrap().state,
            TaskState::AwaitingRecommend
        );
        assert!(!sched.cancel_running(rec_id));
        sched.inner.lock().running.remove(&rec_id);

        // 3. Publish errors are preserved as Failed even if Yield cancelled the token.
        let pub_task_row = db
            .insert_task(&dummy_task("pub.mkv", TaskKind::Transcode))
            .unwrap();
        assert!(db.mark_running(pub_task_row.id, false).unwrap());
        let pub_cancel = CancelToken::default();
        pub_cancel.cancel();
        sched.inner.lock().running.insert(
            pub_task_row.id,
            Running {
                quota: Quota::Cpu,
                source: None,
                observe: false,
                recommend: false,
                cancel: pub_cancel.clone(),
                stop_reason: Some(StopReason::Yield),
                settling: false,
                progress: None,
            },
        );
        let pub_task = db.task(pub_task_row.id).unwrap().unwrap();
        sched
            .inner
            .settle(
                &pub_task,
                &pub_cancel,
                Err(TaskError::Pipeline(PipelineError::Publish(
                    lumapress_core::publish::PublishError::TargetExists(PathBuf::from("pub.mkv")),
                ))),
            )
            .unwrap();
        assert_eq!(
            db.task(pub_task_row.id).unwrap().unwrap().state,
            TaskState::Failed
        );
        sched.inner.lock().running.remove(&pub_task_row.id);

        // 4. AutoInterruptPolicy protects high-progress tasks and caps repeat auto-interrupts.
        let low_cancel = CancelToken::default();
        let high_cancel = CancelToken::default();
        sched.inner.lock().running.insert(
            201,
            Running {
                quota: Quota::Cpu,
                source: None,
                observe: false,
                recommend: false,
                cancel: low_cancel.clone(),
                stop_reason: None,
                settling: false,
                progress: Some(TaskProgress {
                    id: 201,
                    out_time_s: 10.0,
                    duration_s: Some(100.0),
                    percent: Some(10.0),
                    speed: None,
                    recommend: None,
                    predict: None,
                }),
            },
        );
        sched.inner.lock().running.insert(
            202,
            Running {
                quota: Quota::Cpu,
                source: None,
                observe: false,
                recommend: false,
                cancel: high_cancel.clone(),
                stop_reason: None,
                settling: false,
                progress: Some(TaskProgress {
                    id: 202,
                    out_time_s: 80.0,
                    duration_s: Some(100.0),
                    percent: Some(80.0),
                    speed: None,
                    recommend: None,
                    predict: None,
                }),
            },
        );
        let pol = AutoInterruptPolicy {
            max_interrupts: 1,
            protect_progress_pct: 75,
        };
        sched.set_auto_busy(true, None, Some(pol));
        assert!(low_cancel.is_cancelled());
        assert!(!high_cancel.is_cancelled());

        // Second auto-interrupt for task 201 is blocked by max_interrupts = 1.
        let low_cancel2 = CancelToken::default();
        sched.inner.lock().running.insert(
            201,
            Running {
                quota: Quota::Cpu,
                source: None,
                observe: false,
                recommend: false,
                cancel: low_cancel2.clone(),
                stop_reason: None,
                settling: false,
                progress: None,
            },
        );
        sched.set_auto_busy(true, None, Some(pol));
        assert!(!low_cancel2.is_cancelled());

        // Manual immediate yield still interrupts regardless of auto caps.
        sched.set_pause(PauseReason::Manual, true, true);
        assert!(low_cancel2.is_cancelled());
        assert!(high_cancel.is_cancelled());
        sched.inner.lock().running.clear();
    }
}
