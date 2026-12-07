use stratus_metrics::dec_executor_workers_busy;
use stratus_metrics::inc_executor_workers_busy;

// -----------------------------------------------------------------------------
// Executor pool busy workers gauge
// -----------------------------------------------------------------------------

/// Marks a worker of the given executor pool lane as busy by atomically incrementing the `executor_workers_busy` gauge.
/// Returns a guard that atomically decrements the gauge when dropped.
pub fn mark_executor_pool_busy(lane_label: &'static str) -> BusyGuard {
    inc_executor_workers_busy(1, lane_label);
    BusyGuard(lane_label)
}

/// Marks a worker of the given executor pool lane as free by atomically decrementing the `executor_workers_busy` gauge.
fn mark_executor_pool_free(lane_label: &'static str) {
    dec_executor_workers_busy(1, lane_label);
}

/// Guard that marks an executor pool worker of a lane as free when dropped.
pub struct BusyGuard(&'static str);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        mark_executor_pool_free(self.0);
    }
}
