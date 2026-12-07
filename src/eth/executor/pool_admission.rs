use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use stratus_metrics as metrics;

use crate::eth::executor::config::PoolConfig;
use crate::eth::types::StateError;
use crate::eth::types::TargetState;
use crate::infra::metrics::BusyGuard;
use crate::infra::metrics::mark_executor_pool_busy;
use crate::utils::Semaphore;

/// Metric label of one pool gate: calls against present state, calls against past state and
/// inspections are limited and measured separately.
#[derive(Clone, Copy)]
pub(crate) enum GateLabel {
    CallPresent,
    CallPast,
    Inspector,
}

/// Admission gate of one pool lane (calls against present state, calls against past state,
/// inspections), counting in-flight tasks admitted by both the relaxed and throttled paths.
struct Gate {
    label: GateLabel,
    semaphore: Semaphore<i32>,
}

impl Gate {
    fn new(label: GateLabel, limit: usize) -> Self {
        // initialize the gauges so the lane series exist from startup
        metrics::set_executor_pool_inflight(0, label);
        metrics::set_executor_workers_busy(0, label);
        Self {
            label,
            semaphore: Semaphore::new(limit as i32),
        }
    }

    /// Relaxed admission: increments the in-flight count without checking the limit.
    fn admit_relaxed(&self) {
        self.semaphore.admit_relaxed();
        metrics::inc_executor_pool_inflight(1, self.label);
    }

    /// Throttled admission: blocks until the lane's in-flight count drops below its limit.
    /// Returns an error when the application starts shutting down.
    fn admit_throttled(&self) -> Result<(), StateError> {
        metrics::inc_executor_pool_waiting(1, self.label);
        let admission = self.semaphore.acquire_slot();
        metrics::dec_executor_pool_waiting(1, self.label);
        admission?;
        metrics::inc_executor_pool_inflight(1, self.label);
        Ok(())
    }

    /// Releases an admission slot of the lane.
    fn release(&self) {
        self.semaphore.release_slot();
        metrics::dec_executor_pool_inflight(1, self.label);
    }
}

/// Admission control of the unified EVM pool: tasks of any lane are admitted immediately while the
/// pool is below the busy threshold, and limited per lane above it.
pub struct PoolAdmission {
    call_present: Arc<Gate>,
    call_past: Arc<Gate>,
    inspector: Arc<Gate>,
    inflight_total: AtomicUsize,
    relaxed_limit: usize,
}

impl PoolAdmission {
    pub fn new(config: PoolConfig) -> Self {
        Self {
            call_present: Arc::new(Gate::new(GateLabel::CallPresent, config.call_present_limit())),
            call_past: Arc::new(Gate::new(GateLabel::CallPast, config.call_past_limit)),
            inspector: Arc::new(Gate::new(GateLabel::Inspector, config.inspector_limit)),
            inflight_total: AtomicUsize::new(0),
            relaxed_limit: config.relaxed_limit(),
        }
    }

    /// Admits a call task to the gate of the state it targets: immediately while the pool is below
    /// the busy threshold (even above the lane's limit), blocking on the lane's limit otherwise.
    /// Returns an error on shutdown.
    pub fn acquire(self: &Arc<Self>, target_state: TargetState) -> Result<PoolPermit, StateError> {
        let gate = match target_state {
            TargetState::Pending | TargetState::Latest | TargetState::LatestPinned(_) => &self.call_present,
            TargetState::Past(_) => &self.call_past,
        };
        self.acquire_gate(gate)
    }

    /// Admits an inspection task; see [`PoolAdmission::acquire`].
    pub fn acquire_inspect(self: &Arc<Self>) -> Result<PoolPermit, StateError> {
        self.acquire_gate(&self.inspector)
    }

    fn acquire_gate(self: &Arc<Self>, gate: &Arc<Gate>) -> Result<PoolPermit, StateError> {
        if self.inflight_total.load(Ordering::Relaxed) < self.relaxed_limit {
            metrics::inc_executor_pool_relaxed_admissions(gate.label);
            gate.admit_relaxed();
        } else {
            gate.admit_throttled()?;
        }
        self.inflight_total.fetch_add(1, Ordering::Relaxed);
        Ok(PoolPermit {
            admission: Arc::clone(self),
            gate: Arc::clone(gate),
        })
    }

    /// Releases a slot taken by [`PoolAdmission::acquire`].
    fn release(&self, gate: &Gate) {
        gate.release();
        self.inflight_total.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Admission slot of a task in the unified EVM pool, released on drop.
pub struct PoolPermit {
    admission: Arc<PoolAdmission>,
    gate: Arc<Gate>,
}

impl PoolPermit {
    /// Marks a worker of the pool lane this permit was admitted to as busy for the duration of the guard.
    pub(crate) fn mark_busy(&self) -> BusyGuard {
        mark_executor_pool_busy(self.gate.label)
    }
}

impl Drop for PoolPermit {
    fn drop(&mut self) {
        self.admission.release(&self.gate);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::GlobalState;
    use crate::eth::types::BlockNumber;

    fn admission(workers: usize, busy_threshold: usize, call_past_limit: usize) -> Arc<PoolAdmission> {
        let config = PoolConfig {
            evm_workers: workers,
            call_present_limit: None,
            call_past_limit,
            inspector_limit: workers,
            evm_busy_threshold: busy_threshold,
        };
        Arc::new(PoolAdmission::new(config))
    }

    /// Spawns a thread acquiring a call-past permit; returns a channel the thread signals on completion.
    fn spawn_acquire(admission: &Arc<PoolAdmission>) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        let admission = Arc::clone(admission);
        std::thread::spawn(move || {
            let _permit = admission.acquire(TargetState::Past(BlockNumber::ZERO));
            let _ = tx.send(());
        });
        rx
    }

    #[test]
    fn test_relaxed_admission_above_lane_limit() {
        // busy threshold of 80% of 10 workers: any lane is admitted while total in-flight < 8
        let admission = admission(10, 80, 1);
        let permits: Vec<_> = (0..5).map(|_| admission.acquire(TargetState::Past(BlockNumber::ZERO)).unwrap()).collect();
        assert_eq!(permits.len(), 5);
    }

    #[test]
    fn test_throttled_admission_blocks_at_lane_limit() {
        // threshold 80% of 1 worker: relaxed limit 0, so every admission checks the lane limit
        let admission = admission(1, 80, 1);

        let first = admission.acquire(TargetState::Past(BlockNumber::ZERO)).unwrap();

        let rx = spawn_acquire(&admission);
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err(), "must block while the limit is held");

        drop(first);
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "must proceed after the permit is released");
    }

    #[test]
    fn test_relaxed_admissions_count_toward_lane_limit() {
        // bypass executions must already be accounted for when throttling starts
        let admission = admission(10, 80, 2);

        // 3 call-past tasks bypass the limit of 2 while total in-flight < 8
        let mut permits: Vec<_> = (0..3).map(|_| admission.acquire(TargetState::Past(BlockNumber::ZERO)).unwrap()).collect();

        // saturate the pool to the relaxed limit with inspection tasks
        let saturating: Vec<_> = (0..5).map(|_| admission.acquire_inspect().unwrap()).collect();
        assert_eq!(permits.len() + saturating.len(), 8);

        // new call-past tasks are throttled and the lane is already over its limit
        let rx = spawn_acquire(&admission);
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err(), "must block while over the limit");

        // still over the limit after releasing one bypass permit
        drop(permits.swap_remove(0));
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err(), "must still block while over the limit");

        // below the limit after releasing a second one
        drop(permits.swap_remove(0));
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "must proceed below the limit");
    }

    /// Ignored by default: `GlobalState` shutdown is process-global and cannot be reset, so this
    /// test would poison the other admission tests when run in parallel. Run with `--ignored`.
    #[test]
    #[ignore = "triggers process-global shutdown"]
    fn test_throttled_admission_fails_on_shutdown() {
        let admission = admission(10, 80, 1);

        let _first = admission.acquire(TargetState::Past(BlockNumber::ZERO)).unwrap();
        let saturating: Vec<_> = (0..7).map(|_| admission.acquire_inspect().unwrap()).collect();

        let rx = spawn_acquire(&admission);
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err(), "must block while over the limit");

        GlobalState::shutdown_from("test", "test_throttled_admission_returns_none_on_shutdown");
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "must return on shutdown");
        drop(saturating);
    }
}
