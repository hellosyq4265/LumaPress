//! Queue pause gate: tracks independent pause reasons (`Manual`, `AutoBusy`, …)
//! so scheduling resumes only when every active reason is cleared.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Why the scheduler is currently paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    /// Manually paused by the user (persisted across restarts).
    Manual,
    /// Automatically paused because another workload is using system resources.
    AutoBusy,
    /// Paused outside the configured daily running window.
    Scheduled,
}

/// Details of automatic resource-busy detection when active, cooling,
/// temporarily ignored, or reporting a detector error.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AutoBusyStatus {
    pub matched_processes: Vec<String>,
    /// Unix seconds when cooldown ends (`None` unless cooling).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_until: Option<i64>,
    /// Unix seconds until which auto-pause is temporarily ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored_until: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detector_error: Option<String>,
    /// Quantized external CPU usage percentage (excluding our own process tree).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_cpu_pct: Option<u8>,
    /// Linux PSI `some avg10` IO pressure percentage (diagnostic only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_pressure_avg10: Option<f64>,
}

/// Snapshot of whether the queue is paused and why, sent over `/api/system` and
/// `Event::QueueStatus`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct QueueStatus {
    pub paused: bool,
    pub reasons: Vec<PauseReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_busy: Option<AutoBusyStatus>,
}

/// Active pause reasons held inside the scheduler's dispatch state.
#[derive(Debug, Default)]
pub struct PauseState {
    reasons: BTreeSet<PauseReason>,
    auto_busy: Option<AutoBusyStatus>,
}

impl PauseState {
    pub fn new(manual_paused: bool) -> Self {
        let mut reasons = BTreeSet::new();
        if manual_paused {
            reasons.insert(PauseReason::Manual);
        }
        Self {
            reasons,
            auto_busy: None,
        }
    }

    pub fn is_paused(&self) -> bool {
        !self.reasons.is_empty()
    }

    /// Sets or clears `reason`. Returns `true` when the active set changed.
    pub fn set(&mut self, reason: PauseReason, active: bool) -> bool {
        let changed = if active {
            self.reasons.insert(reason)
        } else {
            self.reasons.remove(&reason)
        };
        if reason == PauseReason::AutoBusy && !active {
            self.auto_busy = None;
        }
        changed
    }

    /// Sets or clears `PauseReason::AutoBusy` along with its detail payload.
    /// Returns `true` when either the active reason set or `auto_busy` changed.
    pub fn set_auto_busy(&mut self, active: bool, detail: Option<AutoBusyStatus>) -> bool {
        let reason_changed = if active {
            self.reasons.insert(PauseReason::AutoBusy)
        } else {
            self.reasons.remove(&PauseReason::AutoBusy)
        };
        let detail_changed = self.auto_busy != detail;
        self.auto_busy = detail;
        reason_changed || detail_changed
    }

    pub fn status(&self) -> QueueStatus {
        QueueStatus {
            paused: !self.reasons.is_empty(),
            reasons: self.reasons.iter().copied().collect(),
            auto_busy: self.auto_busy.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_reasons_stack_and_clear_independently() {
        let mut gate = PauseState::new(false);
        assert!(!gate.is_paused());
        assert_eq!(
            gate.status(),
            QueueStatus {
                paused: false,
                reasons: vec![],
                auto_busy: None,
            }
        );

        assert!(gate.set(PauseReason::Manual, true));
        assert!(!gate.set(PauseReason::Manual, true));
        assert!(gate.is_paused());

        assert!(gate.set(PauseReason::AutoBusy, true));
        assert_eq!(
            gate.status(),
            QueueStatus {
                paused: true,
                reasons: vec![PauseReason::Manual, PauseReason::AutoBusy],
                auto_busy: None,
            }
        );

        // Clearing AutoBusy must not clear Manual.
        assert!(gate.set(PauseReason::AutoBusy, false));
        assert!(gate.is_paused());
        assert_eq!(gate.status().reasons, vec![PauseReason::Manual]);

        // Clearing Manual resumes the queue.
        assert!(gate.set(PauseReason::Manual, false));
        assert!(!gate.set(PauseReason::Manual, false));
        assert!(!gate.is_paused());
        assert!(gate.status().reasons.is_empty());
    }

    #[test]
    fn new_with_manual_paused_starts_paused() {
        let gate = PauseState::new(true);
        assert!(gate.is_paused());
        assert_eq!(gate.status().reasons, vec![PauseReason::Manual]);
    }
}
